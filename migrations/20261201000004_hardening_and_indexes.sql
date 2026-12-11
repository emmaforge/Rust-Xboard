-- =============================================================================
-- Xboard Rust Data Integrity, Lease Reliability, Traffic Dedup & Index Hardening
-- Migration: 20261201000004
-- =============================================================================

-- 1. Protect financial history: change user foreign keys on `v2_order` and
--    `v2_commission_log` from `ON DELETE CASCADE` to `ON DELETE RESTRICT`.
DO $$
DECLARE
    r RECORD;
BEGIN
    -- 1a. v2_order.user_id -> v2_user(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_order'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'user_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_order DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_order'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'user_id'
    ) THEN
        ALTER TABLE v2_order
            ADD CONSTRAINT fk_v2_order_user_id_restrict
            FOREIGN KEY (user_id) REFERENCES v2_user(id) ON DELETE RESTRICT;
    END IF;

    -- 1b. v2_commission_log.user_id -> v2_user(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_commission_log'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'user_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_commission_log DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_commission_log'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'user_id'
    ) THEN
        ALTER TABLE v2_commission_log
            ADD CONSTRAINT fk_v2_commission_log_user_id_restrict
            FOREIGN KEY (user_id) REFERENCES v2_user(id) ON DELETE RESTRICT;
    END IF;

    -- 1c. v2_commission_log.invite_user_id -> v2_user(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_commission_log'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'invite_user_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_commission_log DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_commission_log'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_user'::regclass
          AND a.attname = 'invite_user_id'
    ) THEN
        ALTER TABLE v2_commission_log
            ADD CONSTRAINT fk_v2_commission_log_invite_user_id_restrict
            FOREIGN KEY (invite_user_id) REFERENCES v2_user(id) ON DELETE RESTRICT;
    END IF;
END $$;

-- 2. Enforce unique Telegram binding per account (safely detach any legacy duplicates first).
UPDATE v2_user u
SET telegram_id = NULL, updated_at = NOW()
WHERE u.telegram_id IS NOT NULL
  AND EXISTS (
      SELECT 1
      FROM v2_user earlier
      WHERE earlier.telegram_id = u.telegram_id
        AND earlier.id < u.id
  );

DROP INDEX IF EXISTS idx_v2_user_telegram_id;
CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_user_telegram_id
    ON v2_user (telegram_id)
    WHERE telegram_id IS NOT NULL;

-- 3. Performance indexes for plan capacity, order capacity reservation, and revenue stats.
CREATE INDEX IF NOT EXISTS idx_v2_user_plan_expired
    ON v2_user (plan_id, expired_at)
    WHERE plan_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_v2_order_plan_pending_user
    ON v2_order (plan_id, user_id)
    WHERE status IN (0, 1);

CREATE INDEX IF NOT EXISTS idx_v2_order_paid_effective_at
    ON v2_order ((COALESCE(paid_at, created_at)))
    WHERE status NOT IN (0, 2);

CREATE INDEX IF NOT EXISTS idx_v2_commission_log_created_at
    ON v2_commission_log (created_at);

-- 4. Transactional idempotency log for node traffic report batches.
CREATE TABLE IF NOT EXISTS v2_traffic_report_dedup (
    server_id BIGINT NOT NULL,
    batch_id VARCHAR(128) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (server_id, batch_id)
);
CREATE INDEX IF NOT EXISTS idx_traffic_report_dedup_created
    ON v2_traffic_report_dedup (created_at);

-- 5. Lease ownership & stale recovery columns/indexes for PostgreSQL job & traffic-check queues.
ALTER TABLE v2_async_job
    ADD COLUMN IF NOT EXISTS lease_token UUID;
CREATE INDEX IF NOT EXISTS idx_async_job_stale_lease
    ON v2_async_job (locked_at)
    WHERE status = 1;

ALTER TABLE v2_traffic_pending_check
    ADD COLUMN IF NOT EXISTS locked_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS lease_token UUID;
CREATE INDEX IF NOT EXISTS idx_traffic_pending_check_claim
    ON v2_traffic_pending_check (locked_at, enqueued_at);
