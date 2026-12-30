-- Round 3 (2026-12-28 audit, D3-M7): NOT VALID constraint visibility.
--
-- Earlier migrations add FK/CHECK constraints NOT VALID and validate
-- them only when existing data is clean; dirty rows leave the
-- constraint NOT VALID with no NOTICE, so operators had no way to
-- learn which constraints never validated (new writes are still
-- checked, but historical rows are not covered).
--
-- This migration re-attempts validation for every NOT VALID
-- constraint in the public schema and RAISEs a WARNING naming each
-- one that still cannot validate (with its table), plus a NOTICE
-- summary. It never fails the upgrade: a still-dirty constraint
-- stays NOT VALID exactly as before, now loudly.
--
-- Cleanup queries for the known cases (run manually, then
-- ALTER TABLE ... VALIDATE CONSTRAINT ...):
--   snapshot plan orphans (fk_snapshot_plan, ON DELETE SET NULL):
--     SELECT s.id, s.plan_id FROM v2_order_open_snapshot s
--     LEFT JOIN v2_plan p ON p.id = s.plan_id
--     WHERE s.plan_id IS NOT NULL AND p.id IS NULL;
--     -- fix: UPDATE v2_order_open_snapshot SET plan_id = NULL
--     --      WHERE plan_id NOT IN (SELECT id FROM v2_plan);
--   negative user balances/traffic (chk_v2_user_*): a user with
--   negative balance/transfer cannot be (re)opened cleanly until
--   the row is corrected; list with:
--     SELECT id, balance, commission_balance, transfer_enable, u, d
--     FROM v2_user
--     WHERE balance < 0 OR commission_balance < 0
--        OR transfer_enable < 0 OR u < 0 OR d < 0;
--   generic inventory of what remains unvalidated:
--     SELECT conrelid::regclass AS table_name, conname
--     FROM pg_constraint
--     WHERE NOT convalidated
--       AND connamespace = 'public'::regnamespace;
DO $$
DECLARE
    rec RECORD;
    validated_count INTEGER := 0;
    still_invalid INTEGER := 0;
BEGIN
    FOR rec IN
        SELECT c.conname, c.conrelid::regclass AS table_name
        FROM pg_constraint c
        WHERE NOT c.convalidated
          AND c.connamespace = 'public'::regnamespace
        ORDER BY c.conrelid::regclass::text, c.conname
    LOOP
        BEGIN
            EXECUTE format('ALTER TABLE %s VALIDATE CONSTRAINT %I',
                           rec.table_name, rec.conname);
            validated_count := validated_count + 1;
            RAISE NOTICE 'round3: validated previously NOT VALID constraint % on %',
                rec.conname, rec.table_name;
        EXCEPTION WHEN OTHERS THEN
            still_invalid := still_invalid + 1;
            RAISE WARNING 'round3: constraint % on % is STILL NOT VALID (dirty historical rows); new writes are checked, old rows are not. See migration 20261228000005 header for cleanup queries. Error: %',
                rec.conname, rec.table_name, SQLERRM;
        END;
    END LOOP;
    RAISE NOTICE 'round3 NOT VALID sweep: % validated, % still NOT VALID',
        validated_count, still_invalid;
END $$;
