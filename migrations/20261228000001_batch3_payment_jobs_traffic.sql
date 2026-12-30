-- Batch 3 (2026-12-28 audit fixes): payment clawback, checkout attempt
-- expiry/idempotency, reconciliation handling metadata, traffic-rate
-- remainder carry, cron catch-up state.
-- NOTE: 20261208000010 is intentionally NOT touched.

-- M05/L12: checkout attempts expire (order timeout window) and may carry a
-- client idempotency key so double-clicks reuse one attempt/session.
ALTER TABLE v2_order_payment_attempt
    ADD COLUMN IF NOT EXISTS expires_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS idempotency_key VARCHAR(128),
    ADD COLUMN IF NOT EXISTS pay_result JSONB;
UPDATE v2_order_payment_attempt
SET expires_at = created_at + INTERVAL '2 hours'
WHERE expires_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_order_payment_attempt_idempotency
    ON v2_order_payment_attempt (order_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL AND idempotency_key <> '';
CREATE INDEX IF NOT EXISTS idx_v2_order_payment_attempt_expiry
    ON v2_order_payment_attempt (order_id, payment_id, expires_at DESC);

-- M03: reconciliation handling metadata. Marking `refunded` here is ONLY a
-- local registration that the operator refunded at the gateway; the panel
-- never calls a gateway refund API.
ALTER TABLE v2_payment_reconciliation
    ADD COLUMN IF NOT EXISTS handled_by BIGINT,
    ADD COLUMN IF NOT EXISTS handled_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS gateway_refund_no VARCHAR(255),
    ADD COLUMN IF NOT EXISTS refund_amount BIGINT;

-- M03: pre-open entitlement snapshot (written in the same transaction that
-- opens the order) so a later manual clawback can roll back exactly what
-- this order granted. Orders opened before this migration have no snapshot;
-- clawback falls back to duration subtraction / expiry (see fix-batch3.md).
CREATE TABLE IF NOT EXISTS v2_order_open_snapshot (
    order_id        BIGINT PRIMARY KEY,
    user_id         BIGINT NOT NULL,
    plan_id         BIGINT,
    group_id        BIGINT,
    expired_at      TIMESTAMPTZ,
    transfer_enable BIGINT NOT NULL DEFAULT 0,
    u               BIGINT NOT NULL DEFAULT 0,
    d               BIGINT NOT NULL DEFAULT 0,
    speed_limit     INTEGER,
    device_limit    INTEGER,
    next_reset_at   TIMESTAMPTZ,
    balance         BIGINT NOT NULL DEFAULT 0,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- M03: one clawback per order, ever (idempotency anchor). The row is
-- inserted first inside the clawback transaction; a repeat click finds it
-- and returns the recorded result without touching money/entitlements again.
CREATE TABLE IF NOT EXISTS v2_order_clawback (
    id                  BIGSERIAL PRIMARY KEY,
    order_id            BIGINT NOT NULL UNIQUE,
    trade_no            VARCHAR(64) NOT NULL,
    user_id             BIGINT NOT NULL,
    admin_id            BIGINT,
    gateway_refund_no   VARCHAR(255),
    refund_amount       BIGINT,
    entitlement_action  VARCHAR(64) NOT NULL DEFAULT '',
    commission_clawed   BIGINT NOT NULL DEFAULT 0,
    commission_debt     BIGINT NOT NULL DEFAULT 0,
    balance_clawed      BIGINT NOT NULL DEFAULT 0,
    balance_debt        BIGINT NOT NULL DEFAULT 0,
    balance_restored    BIGINT NOT NULL DEFAULT 0,
    notes               TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- M03: clawback shortfalls become explicit debt instead of negative
-- balances (the non-negative CHECK on balance/commission_balance stays).
-- Future commission settlement / balance credits offset debt first where
-- implemented (commission settlement does; see admin_ops).
ALTER TABLE v2_user
    ADD COLUMN IF NOT EXISTS commission_debt BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS balance_debt BIGINT NOT NULL DEFAULT 0;
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'chk_v2_user_non_negative_debt'
          AND conrelid = 'v2_user'::regclass
    ) THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_non_negative_debt
            CHECK (commission_debt >= 0 AND balance_debt >= 0) NOT VALID;
    END IF;
END $$;

-- M31: per-user traffic-rate remainder carry. Remainder is stored in
-- "bps-bytes" numerator units (raw*rate_bps mod 10000, always < 10000 per
-- direction after each commit), so small high-frequency reports at a
-- fractional rate eventually charge whole bytes instead of flooring to 0.
ALTER TABLE v2_user
    ADD COLUMN IF NOT EXISTS traffic_remainder_u BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS traffic_remainder_d BIGINT NOT NULL DEFAULT 0;

-- M17: durable cron catch-up state for daily jobs. A daily slot that was
-- missed (process down at fire time) or failed is retried by the catch-up
-- sweep until it succeeds for that Beijing date; success is recorded here
-- in addition to the slot lock (which only prevents concurrent runs).
CREATE TABLE IF NOT EXISTS v2_cron_daily_run (
    job_name    VARCHAR(128) NOT NULL,
    run_date    DATE NOT NULL,
    success     BOOLEAN NOT NULL DEFAULT FALSE,
    attempts    INT NOT NULL DEFAULT 0,
    last_error  TEXT,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (job_name, run_date)
);

-- M18: version guard for online_count writes so a stale coalesced write
-- cannot overwrite a newer count. Monotonic per user, bumped by writers
-- that carry a version; legacy writers leave it unchanged.
ALTER TABLE v2_user
    ADD COLUMN IF NOT EXISTS online_count_version BIGINT NOT NULL DEFAULT 0;
