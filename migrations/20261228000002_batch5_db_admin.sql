-- Batch 5 (audit 2026-12-28): DB/admin/migration leftovers.
-- M20/M21/L06/L24/L25. Does NOT modify any applied migration
-- (in particular 20261208000010_admin_two_factor.sql stays untouched);
-- the 2FA pending TTL column is added here instead.

-- L06: pending 2FA setup expiry. Existing pending rows are stamped
-- with their last update time, so a stale pending setup expires
-- immediately on upgrade and the admin simply re-runs setup.
ALTER TABLE v2_admin_two_factor
    ADD COLUMN IF NOT EXISTS pending_created_at TIMESTAMPTZ;
UPDATE v2_admin_two_factor
    SET pending_created_at = updated_at
    WHERE pending_secret_ciphertext IS NOT NULL
      AND pending_created_at IS NULL;

-- L25: v2_settings name case duplicates. Reads fold to LOWER(name),
-- so two rows differing only by case made the effective value depend
-- on scan order. Keep, per lower(name): the exact-lowercase row if
-- present, else the most recently updated; delete the rest. Then a
-- unique index on LOWER(name) makes duplicates impossible. Writers
-- use ON CONFLICT (LOWER(name)) from this batch on.
DELETE FROM v2_settings s
WHERE EXISTS (
    SELECT 1 FROM v2_settings keep
    WHERE LOWER(keep.name) = LOWER(s.name)
      AND keep.id <> s.id
      AND (
          (keep.name = LOWER(keep.name) AND s.name <> LOWER(s.name))
          OR ((keep.name = LOWER(keep.name)) = (s.name = LOWER(s.name))
              AND (keep.updated_at, keep.id) > (s.updated_at, s.id))
      )
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_settings_lower_name
    ON v2_settings (LOWER(name));

-- L24: re-check NOT VALID constraints from 20261201000002 and the
-- batch-3 debt check. Each is validated now if the historical rows
-- are clean; if dirty rows remain the constraint stays NOT VALID
-- (new/updated rows are still enforced) and a WARNING names the
-- dirty-row count so the operator can clean and re-validate with
-- the queries in docs/migration-operations.md. Validation takes a
-- SHARE UPDATE EXCLUSIVE lock (writes continue) but scans the table;
-- on a very large table run it manually off-peak instead and set
-- MIGRATION_STATEMENT_TIMEOUT_SECS accordingly (M20).
DO $$
DECLARE
    dirty BIGINT;
BEGIN
    IF EXISTS (SELECT 1 FROM pg_constraint
               WHERE conname = 'fk_v2_order_plan_id'
                 AND conrelid = 'v2_order'::regclass AND NOT convalidated) THEN
        SELECT COUNT(*) INTO dirty FROM v2_order o
            LEFT JOIN v2_plan p ON p.id = o.plan_id WHERE p.id IS NULL;
        IF dirty = 0 THEN
            ALTER TABLE v2_order VALIDATE CONSTRAINT fk_v2_order_plan_id;
        ELSE
            RAISE WARNING 'L24: fk_v2_order_plan_id still NOT VALID, % orders reference missing plans', dirty;
        END IF;
    END IF;

    IF EXISTS (SELECT 1 FROM pg_constraint
               WHERE conname = 'chk_v2_user_non_negative_balances_and_traffic'
                 AND conrelid = 'v2_user'::regclass AND NOT convalidated) THEN
        SELECT COUNT(*) INTO dirty FROM v2_user
            WHERE balance < 0 OR commission_balance < 0 OR u < 0 OR d < 0
               OR transfer_enable < 0;
        IF dirty = 0 THEN
            ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_non_negative_balances_and_traffic;
        ELSE
            RAISE WARNING 'L24: chk_v2_user_non_negative_balances_and_traffic still NOT VALID, % dirty users', dirty;
        END IF;
    END IF;

    IF EXISTS (SELECT 1 FROM pg_constraint
               WHERE conname = 'chk_v2_order_non_negative_amounts'
                 AND conrelid = 'v2_order'::regclass AND NOT convalidated) THEN
        SELECT COUNT(*) INTO dirty FROM v2_order
            WHERE total_amount < 0 OR commission_balance < 0
               OR COALESCE(handling_amount, 0) < 0
               OR COALESCE(balance_amount, 0) < 0;
        IF dirty = 0 THEN
            ALTER TABLE v2_order VALIDATE CONSTRAINT chk_v2_order_non_negative_amounts;
        ELSE
            RAISE WARNING 'L24: chk_v2_order_non_negative_amounts still NOT VALID, % dirty orders', dirty;
        END IF;
    END IF;

    IF EXISTS (SELECT 1 FROM pg_constraint
               WHERE conname = 'chk_v2_user_non_negative_debt'
                 AND conrelid = 'v2_user'::regclass AND NOT convalidated) THEN
        SELECT COUNT(*) INTO dirty FROM v2_user
            WHERE commission_debt < 0 OR balance_debt < 0;
        IF dirty = 0 THEN
            ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_non_negative_debt;
        ELSE
            RAISE WARNING 'L24: chk_v2_user_non_negative_debt still NOT VALID, % dirty users', dirty;
        END IF;
    END IF;
END $$;

-- M24: prefix/exact admin search support. Substring ILIKE still
-- scans (see docs for the optional pg_trgm CONCURRENTLY indexes);
-- these expression indexes serve the exact-email and prefix paths
-- the admin filter now prefers, and are cheap on user-sized tables.
CREATE INDEX IF NOT EXISTS idx_v2_user_lower_email
    ON v2_user (LOWER(email));
CREATE INDEX IF NOT EXISTS idx_v2_user_email_pattern
    ON v2_user (email varchar_pattern_ops);
