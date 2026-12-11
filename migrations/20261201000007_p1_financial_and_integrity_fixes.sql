-- =============================================================================
-- Xboard Rust P1 Financial Integrity, Payment Snapshots, Reconciliation & FK Hardening
-- Migration: 20261201000007
-- =============================================================================

-- 1. Independent commission payout idempotency constraint on `v2_commission_log`.
--    Mark any legacy duplicate rows (without deleting historical audit records), then
--    enforce a strict partial unique index on `(trade_no, invite_user_id)` so a settled
--    order can never pay out twice to the same inviter even if status flags are mutated.
ALTER TABLE v2_commission_log
    ADD COLUMN IF NOT EXISTS is_legacy_duplicate BOOLEAN NOT NULL DEFAULT FALSE;

WITH ranked AS (
    SELECT id,
           ROW_NUMBER() OVER (PARTITION BY trade_no, invite_user_id ORDER BY id ASC) AS rn
    FROM v2_commission_log
    WHERE NOT is_legacy_duplicate
)
UPDATE v2_commission_log c
SET is_legacy_duplicate = TRUE
FROM ranked r
WHERE c.id = r.id
  AND r.rn > 1;

CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_commission_log_trade_inviter
    ON v2_commission_log (trade_no, invite_user_id)
    WHERE NOT is_legacy_duplicate;

-- 2. Durable payment reconciliation / pending-refund queue for verified gateway callbacks
--    that arrive after an order was cancelled (or duplicate settlement on a completed order).
CREATE TABLE IF NOT EXISTS v2_payment_reconciliation (
    id           BIGSERIAL PRIMARY KEY,
    order_id     BIGINT NOT NULL REFERENCES v2_order(id) ON DELETE RESTRICT,
    trade_no     VARCHAR(36) NOT NULL,
    user_id      BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE RESTRICT,
    payment_id   BIGINT NOT NULL REFERENCES v2_payment(id) ON DELETE RESTRICT,
    callback_no  VARCHAR(255) NOT NULL,
    paid_amount  BIGINT NOT NULL CHECK (paid_amount >= 0),
    order_status SMALLINT NOT NULL,
    reason       VARCHAR(64) NOT NULL,
    status       VARCHAR(32) NOT NULL DEFAULT 'pending_refund',
    notes        TEXT,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_payment_reconciliation_dedup
    ON v2_payment_reconciliation (order_id, payment_id, callback_no);
CREATE INDEX IF NOT EXISTS idx_v2_payment_reconciliation_status_created
    ON v2_payment_reconciliation (status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_payment_reconciliation_payment_id
    ON v2_payment_reconciliation (payment_id);

-- 3. Preserve per-checkout payment channel and fee/amount snapshots so switching channels
--    on re-checkout or disabling a channel for new transactions never breaks settlement
--    of already-issued payment pages.
CREATE TABLE IF NOT EXISTS v2_order_payment_attempt (
    id              BIGSERIAL PRIMARY KEY,
    order_id        BIGINT NOT NULL REFERENCES v2_order(id) ON DELETE CASCADE,
    trade_no        VARCHAR(36) NOT NULL,
    payment_id      BIGINT NOT NULL REFERENCES v2_payment(id) ON DELETE RESTRICT,
    payment_method  VARCHAR(64) NOT NULL,
    payment_uuid    VARCHAR(36) NOT NULL,
    total_amount    BIGINT NOT NULL CHECK (total_amount >= 0),
    handling_amount BIGINT CHECK (handling_amount IS NULL OR handling_amount >= 0),
    payable_amount  BIGINT NOT NULL CHECK (payable_amount >= 0),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_order_payment_attempt_order_payment
    ON v2_order_payment_attempt (order_id, payment_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS idx_v2_order_payment_attempt_payment_id
    ON v2_order_payment_attempt (payment_id);
CREATE INDEX IF NOT EXISTS idx_v2_order_payment_attempt_trade_no
    ON v2_order_payment_attempt (trade_no);

-- Backfill snapshots for any existing pending/processing orders that already bound a channel.
INSERT INTO v2_order_payment_attempt (
    order_id, trade_no, payment_id, payment_method, payment_uuid,
    total_amount, handling_amount, payable_amount, created_at
)
SELECT
    o.id,
    o.trade_no,
    o.payment_id,
    p.payment,
    p.uuid,
    o.total_amount,
    o.handling_amount,
    o.total_amount + COALESCE(o.handling_amount, 0),
    COALESCE(o.updated_at, o.created_at)
FROM v2_order o
JOIN v2_payment p ON p.id = o.payment_id
WHERE o.payment_id IS NOT NULL
  AND o.status IN (0, 1)
  AND NOT EXISTS (
      SELECT 1
      FROM v2_order_payment_attempt a
      WHERE a.order_id = o.id
        AND a.payment_id = o.payment_id
  );

-- Switch `v2_order.payment_id -> v2_payment(id)` from `ON DELETE SET NULL` to `ON DELETE RESTRICT`
-- so deleting an active/historical channel cannot orphan orders or nullify bindings.
DO $$
DECLARE
    r RECORD;
BEGIN
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_order'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_payment'::regclass
          AND a.attname = 'payment_id'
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
          AND c.confrelid = 'v2_payment'::regclass
          AND a.attname = 'payment_id'
    ) THEN
        ALTER TABLE v2_order
            ADD CONSTRAINT fk_v2_order_payment_id_restrict
            FOREIGN KEY (payment_id) REFERENCES v2_payment(id) ON DELETE RESTRICT;
    END IF;
END $$;

-- 4. Protect gift card redemption audit history: switch foreign keys on
--    `v2_gift_card_usage.code_id`, `v2_gift_card_usage.template_id`, and
--    `v2_gift_card_code.template_id` from `ON DELETE CASCADE` to `ON DELETE RESTRICT`.
CREATE INDEX IF NOT EXISTS idx_gift_usage_code_id
    ON v2_gift_card_usage (code_id);

DO $$
DECLARE
    r RECORD;
BEGIN
    -- 4a. v2_gift_card_usage.code_id -> v2_gift_card_code(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_usage'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_code'::regclass
          AND a.attname = 'code_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_gift_card_usage DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_usage'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_code'::regclass
          AND a.attname = 'code_id'
    ) THEN
        ALTER TABLE v2_gift_card_usage
            ADD CONSTRAINT fk_v2_gift_card_usage_code_id_restrict
            FOREIGN KEY (code_id) REFERENCES v2_gift_card_code(id) ON DELETE RESTRICT;
    END IF;

    -- 4b. v2_gift_card_usage.template_id -> v2_gift_card_template(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_usage'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_template'::regclass
          AND a.attname = 'template_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_gift_card_usage DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_usage'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_template'::regclass
          AND a.attname = 'template_id'
    ) THEN
        ALTER TABLE v2_gift_card_usage
            ADD CONSTRAINT fk_v2_gift_card_usage_template_id_restrict
            FOREIGN KEY (template_id) REFERENCES v2_gift_card_template(id) ON DELETE RESTRICT;
    END IF;

    -- 4c. v2_gift_card_code.template_id -> v2_gift_card_template(id) ON DELETE RESTRICT
    FOR r IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_code'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_template'::regclass
          AND a.attname = 'template_id'
          AND c.confdeltype <> 'r'
    LOOP
        EXECUTE format('ALTER TABLE v2_gift_card_code DROP CONSTRAINT %I', r.conname);
    END LOOP;
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint c
        JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'v2_gift_card_code'::regclass
          AND c.contype = 'f'
          AND c.confrelid = 'v2_gift_card_template'::regclass
          AND a.attname = 'template_id'
    ) THEN
        ALTER TABLE v2_gift_card_code
            ADD CONSTRAINT fk_v2_gift_card_code_template_id_restrict
            FOREIGN KEY (template_id) REFERENCES v2_gift_card_template(id) ON DELETE RESTRICT;
    END IF;
END $$;
