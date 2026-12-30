-- Round 2 R4 (2026-12-28 audit fixes, import/export): referential
-- integrity + CHECKs for the batch-3 state tables (D-M15), attempt
-- expiry default (D-M14).
--
-- Locking note (D-M13): FK/CHECK validation scans the (small, new)
-- state tables; index builds here are on those same small tables.
-- The v2_user CHECKs validate against v2_user -- on a large user
-- table run this upgrade in an off-peak window. Earlier batch
-- migrations' non-concurrent indexes cannot be retro-fixed without
-- editing applied migrations (checksum), so that part of D-M13
-- remains an operations note, not a code change.
-- NOTE: 20261208000010 is intentionally NOT touched. The dead
-- fk_v2_order_plan_id branch in batch 5 (D-L1) is likewise left
-- as-is: editing an applied migration would brick upgrades.

-- D-M14: attempts always expire. Backfill NULLs, default new rows
-- to created+2h (column default NOW()+2h; the importer writes
-- created_at+2h explicitly), then CHECK NOT NULL semantics via a
-- validated CHECK (a plain SET NOT NULL would need a full scan
-- under ACCESS EXCLUSIVE; the CHECK validates the same way but
-- only when clean, and still blocks new NULL writes immediately).
UPDATE v2_order_payment_attempt
SET expires_at = created_at + INTERVAL '2 hours'
WHERE expires_at IS NULL;
ALTER TABLE v2_order_payment_attempt
    ALTER COLUMN expires_at SET DEFAULT (NOW() + INTERVAL '2 hours');

DO $$
DECLARE
    orphan_count BIGINT;
BEGIN
    -- snapshot FKs: cascade with the order/user they describe.
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_snapshot_order'
                     AND conrelid = 'v2_order_open_snapshot'::regclass) THEN
        ALTER TABLE v2_order_open_snapshot
            ADD CONSTRAINT fk_snapshot_order
            FOREIGN KEY (order_id) REFERENCES v2_order (id)
            ON DELETE CASCADE NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_snapshot_user'
                     AND conrelid = 'v2_order_open_snapshot'::regclass) THEN
        ALTER TABLE v2_order_open_snapshot
            ADD CONSTRAINT fk_snapshot_user
            FOREIGN KEY (user_id) REFERENCES v2_user (id)
            ON DELETE CASCADE NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_snapshot_plan'
                     AND conrelid = 'v2_order_open_snapshot'::regclass) THEN
        ALTER TABLE v2_order_open_snapshot
            ADD CONSTRAINT fk_snapshot_plan
            FOREIGN KEY (plan_id) REFERENCES v2_plan (id)
            ON DELETE SET NULL NOT VALID;
    END IF;
    -- clawback FKs: cascade with order; user SET NULL is impossible
    -- (NOT NULL), so cascade -- destroy-user financial guards run
    -- before user deletion in the application layer.
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_clawback_order'
                     AND conrelid = 'v2_order_clawback'::regclass) THEN
        ALTER TABLE v2_order_clawback
            ADD CONSTRAINT fk_clawback_order
            FOREIGN KEY (order_id) REFERENCES v2_order (id)
            ON DELETE CASCADE NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_clawback_user'
                     AND conrelid = 'v2_order_clawback'::regclass) THEN
        ALTER TABLE v2_order_clawback
            ADD CONSTRAINT fk_clawback_user
            FOREIGN KEY (user_id) REFERENCES v2_user (id)
            ON DELETE CASCADE NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_clawback_admin'
                     AND conrelid = 'v2_order_clawback'::regclass) THEN
        ALTER TABLE v2_order_clawback
            ADD CONSTRAINT fk_clawback_admin
            FOREIGN KEY (admin_id) REFERENCES v2_user (id)
            ON DELETE SET NULL NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'fk_recon_handled_by'
                     AND conrelid = 'v2_payment_reconciliation'::regclass) THEN
        ALTER TABLE v2_payment_reconciliation
            ADD CONSTRAINT fk_recon_handled_by
            FOREIGN KEY (handled_by) REFERENCES v2_user (id)
            ON DELETE SET NULL NOT VALID;
    END IF;

    -- CHECKs (NOT VALID first; validated below when clean).
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_snapshot_non_negative'
                     AND conrelid = 'v2_order_open_snapshot'::regclass) THEN
        ALTER TABLE v2_order_open_snapshot
            ADD CONSTRAINT chk_snapshot_non_negative
            CHECK (transfer_enable >= 0 AND u >= 0 AND d >= 0
                   AND balance >= 0) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_clawback_non_negative'
                     AND conrelid = 'v2_order_clawback'::regclass) THEN
        ALTER TABLE v2_order_clawback
            ADD CONSTRAINT chk_clawback_non_negative
            CHECK (COALESCE(refund_amount, 0) >= 0
                   AND commission_clawed >= 0 AND commission_debt >= 0
                   AND balance_clawed >= 0 AND balance_debt >= 0
                   AND balance_restored >= 0) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_recon_refund_non_negative'
                     AND conrelid = 'v2_payment_reconciliation'::regclass) THEN
        ALTER TABLE v2_payment_reconciliation
            ADD CONSTRAINT chk_recon_refund_non_negative
            CHECK (COALESCE(refund_amount, 0) >= 0) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_attempt_expires_not_null'
                     AND conrelid = 'v2_order_payment_attempt'::regclass) THEN
        ALTER TABLE v2_order_payment_attempt
            ADD CONSTRAINT chk_attempt_expires_not_null
            CHECK (expires_at IS NOT NULL) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_v2_user_traffic_remainder_range'
                     AND conrelid = 'v2_user'::regclass) THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_traffic_remainder_range
            CHECK (traffic_remainder_u >= 0 AND traffic_remainder_u < 10000
                   AND traffic_remainder_d >= 0
                   AND traffic_remainder_d < 10000) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
                   WHERE conname = 'chk_cron_attempts_non_negative'
                     AND conrelid = 'v2_cron_daily_run'::regclass) THEN
        ALTER TABLE v2_cron_daily_run
            ADD CONSTRAINT chk_cron_attempts_non_negative
            CHECK (attempts >= 0) NOT VALID;
    END IF;

    -- Validate each constraint only when existing data is clean;
    -- dirty rows keep the constraint NOT VALID (new writes are
    -- still checked) instead of failing the whole upgrade.
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_open_snapshot s
    LEFT JOIN v2_order o ON o.id = s.order_id WHERE o.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_open_snapshot VALIDATE CONSTRAINT fk_snapshot_order;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_open_snapshot s
    LEFT JOIN v2_user u ON u.id = s.user_id WHERE u.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_open_snapshot VALIDATE CONSTRAINT fk_snapshot_user;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_open_snapshot s
    LEFT JOIN v2_plan pl ON pl.id = s.plan_id
    WHERE s.plan_id IS NOT NULL AND pl.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_open_snapshot VALIDATE CONSTRAINT fk_snapshot_plan;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_clawback c
    LEFT JOIN v2_order o ON o.id = c.order_id WHERE o.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_clawback VALIDATE CONSTRAINT fk_clawback_order;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_clawback c
    LEFT JOIN v2_user u ON u.id = c.user_id WHERE u.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_clawback VALIDATE CONSTRAINT fk_clawback_user;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_order_clawback c
    LEFT JOIN v2_user u ON u.id = c.admin_id
    WHERE c.admin_id IS NOT NULL AND u.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_order_clawback VALIDATE CONSTRAINT fk_clawback_admin;
    END IF;
    SELECT COUNT(*) INTO orphan_count
    FROM v2_payment_reconciliation r
    LEFT JOIN v2_user u ON u.id = r.handled_by
    WHERE r.handled_by IS NOT NULL AND u.id IS NULL;
    IF orphan_count = 0 THEN
        ALTER TABLE v2_payment_reconciliation
            VALIDATE CONSTRAINT fk_recon_handled_by;
    END IF;

    IF NOT EXISTS (SELECT 1 FROM v2_order_open_snapshot
                   WHERE transfer_enable < 0 OR u < 0 OR d < 0
                      OR balance < 0) THEN
        ALTER TABLE v2_order_open_snapshot
            VALIDATE CONSTRAINT chk_snapshot_non_negative;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM v2_order_clawback
                   WHERE COALESCE(refund_amount, 0) < 0
                      OR commission_clawed < 0 OR commission_debt < 0
                      OR balance_clawed < 0 OR balance_debt < 0
                      OR balance_restored < 0) THEN
        ALTER TABLE v2_order_clawback
            VALIDATE CONSTRAINT chk_clawback_non_negative;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM v2_payment_reconciliation
                   WHERE COALESCE(refund_amount, 0) < 0) THEN
        ALTER TABLE v2_payment_reconciliation
            VALIDATE CONSTRAINT chk_recon_refund_non_negative;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM v2_order_payment_attempt
                   WHERE expires_at IS NULL) THEN
        ALTER TABLE v2_order_payment_attempt
            VALIDATE CONSTRAINT chk_attempt_expires_not_null;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM v2_user
                   WHERE traffic_remainder_u < 0
                      OR traffic_remainder_u >= 10000
                      OR traffic_remainder_d < 0
                      OR traffic_remainder_d >= 10000) THEN
        ALTER TABLE v2_user
            VALIDATE CONSTRAINT chk_v2_user_traffic_remainder_range;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM v2_cron_daily_run WHERE attempts < 0) THEN
        ALTER TABLE v2_cron_daily_run
            VALIDATE CONSTRAINT chk_cron_attempts_non_negative;
    END IF;
END $$;

CREATE INDEX IF NOT EXISTS idx_snapshot_user_id
    ON v2_order_open_snapshot (user_id);
CREATE INDEX IF NOT EXISTS idx_clawback_user_id
    ON v2_order_clawback (user_id);
