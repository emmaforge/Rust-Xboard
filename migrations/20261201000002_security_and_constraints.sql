-- =============================================================================
-- Xboard Rust Security & Integrity Constraints Migration (20261201000002)
-- Addresses Audit Findings: M1, M2, B1, B2, B3, B7, B8
-- =============================================================================

-- 1. Ticket message explicit admin flag (Audit B1 / H6)
ALTER TABLE v2_ticket_message
    ADD COLUMN IF NOT EXISTS is_admin BOOLEAN NOT NULL DEFAULT FALSE;

-- 2. Deduplicate any legacy duplicate coupon codes before adding UNIQUE index (Audit M1)
-- Loop per duplicate row and probe suffixes until guaranteed collision-free within VARCHAR(64).
DO $$
DECLARE
    rec RECORD;
    seq INT;
    suffix TEXT;
    candidate VARCHAR(64);
BEGIN
    FOR rec IN
        SELECT c.id, c.code
        FROM v2_coupon c
        WHERE EXISTS (
            SELECT 1
            FROM v2_coupon newer
            WHERE newer.code = c.code
              AND newer.id > c.id
        )
        ORDER BY c.id ASC
    LOOP
        seq := 0;
        LOOP
            IF seq = 0 THEN
                suffix := '-dup-' || rec.id::text;
            ELSE
                suffix := '-dup-' || rec.id::text || '-' || seq::text;
            END IF;
            candidate := LEFT(rec.code, GREATEST(0, 64 - LENGTH(suffix))) || suffix;
            EXIT WHEN NOT EXISTS (
                SELECT 1 FROM v2_coupon WHERE code = candidate AND id <> rec.id
            );
            seq := seq + 1;
        END LOOP;
        UPDATE v2_coupon SET code = candidate WHERE id = rec.id;
    END LOOP;
END $$;

DROP INDEX IF EXISTS idx_v2_coupon_code;
CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_coupon_code
    ON v2_coupon (code);

-- 3. Cross-order payment callback replay prevention index (Audit M2)
-- Loop per duplicate row and probe suffixes until guaranteed collision-free within VARCHAR(255).
DO $$
DECLARE
    rec RECORD;
    seq INT;
    suffix TEXT;
    candidate VARCHAR(255);
BEGIN
    FOR rec IN
        SELECT o.id, o.payment_id, o.callback_no
        FROM v2_order o
        WHERE o.payment_id IS NOT NULL
          AND o.callback_no IS NOT NULL
          AND o.callback_no <> ''
          AND EXISTS (
              SELECT 1
              FROM v2_order earlier
              WHERE earlier.payment_id = o.payment_id
                AND earlier.callback_no = o.callback_no
                AND earlier.id < o.id
          )
        ORDER BY o.id ASC
    LOOP
        seq := 0;
        LOOP
            IF seq = 0 THEN
                suffix := '-dup-' || rec.id::text;
            ELSE
                suffix := '-dup-' || rec.id::text || '-' || seq::text;
            END IF;
            candidate := LEFT(rec.callback_no, GREATEST(0, 255 - LENGTH(suffix))) || suffix;
            EXIT WHEN NOT EXISTS (
                SELECT 1
                FROM v2_order
                WHERE payment_id = rec.payment_id
                  AND callback_no = candidate
                  AND id <> rec.id
            );
            seq := seq + 1;
        END LOOP;
        UPDATE v2_order SET callback_no = candidate WHERE id = rec.id;
    END LOOP;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_order_payment_callback
    ON v2_order (payment_id, callback_no)
    WHERE payment_id IS NOT NULL AND callback_no IS NOT NULL AND callback_no <> '';

-- 4. Foreign key on v2_order.plan_id -> v2_plan(id) ON DELETE RESTRICT (Audit B1)
-- Added NOT VALID first so legacy migrated datasets with historical deleted plans never fail,
-- while all new/updated orders strictly enforce plan referential integrity; validated immediately if clean.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'fk_v2_order_plan_id'
          AND conrelid = 'v2_order'::regclass
    ) THEN
        ALTER TABLE v2_order
            ADD CONSTRAINT fk_v2_order_plan_id
            FOREIGN KEY (plan_id) REFERENCES v2_plan(id) ON DELETE RESTRICT NOT VALID;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM v2_order o
        LEFT JOIN v2_plan p ON p.id = o.plan_id
        WHERE p.id IS NULL
    ) THEN
        ALTER TABLE v2_order VALIDATE CONSTRAINT fk_v2_order_plan_id;
    END IF;
END $$;

-- 5. Non-negative domain CHECK constraints on balances, traffic & order amounts (Audit B7)
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'chk_v2_user_non_negative_balances_and_traffic'
          AND conrelid = 'v2_user'::regclass
    ) THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_non_negative_balances_and_traffic
            CHECK (
                balance >= 0
                AND commission_balance >= 0
                AND u >= 0
                AND d >= 0
                AND transfer_enable >= 0
            ) NOT VALID;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM v2_user
        WHERE balance < 0 OR commission_balance < 0 OR u < 0 OR d < 0 OR transfer_enable < 0
    ) THEN
        ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_non_negative_balances_and_traffic;
    END IF;

    IF NOT EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'chk_v2_order_non_negative_amounts'
          AND conrelid = 'v2_order'::regclass
    ) THEN
        ALTER TABLE v2_order
            ADD CONSTRAINT chk_v2_order_non_negative_amounts
            CHECK (
                total_amount >= 0
                AND commission_balance >= 0
                AND (handling_amount IS NULL OR handling_amount >= 0)
                AND (balance_amount IS NULL OR balance_amount >= 0)
            ) NOT VALID;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM v2_order
        WHERE total_amount < 0
           OR commission_balance < 0
           OR COALESCE(handling_amount, 0) < 0
           OR COALESCE(balance_amount, 0) < 0
    ) THEN
        ALTER TABLE v2_order VALIDATE CONSTRAINT chk_v2_order_non_negative_amounts;
    END IF;
END $$;

-- 6. High-frequency composite & partial indexes for auth, node user sync, and stat retention (Audit B2, B3, B8)
CREATE INDEX IF NOT EXISTS idx_personal_access_tokens_lookup
    ON personal_access_tokens (token, tokenable_id);

CREATE INDEX IF NOT EXISTS idx_v2_user_active_group
    ON v2_user (group_id, expired_at)
    WHERE banned = FALSE;

CREATE INDEX IF NOT EXISTS idx_v2_order_payment_status
    ON v2_order (payment_id, status)
    WHERE payment_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_v2_stat_user_record_type_at
    ON v2_stat_user (record_type, record_at DESC);

CREATE INDEX IF NOT EXISTS idx_v2_stat_server_record_type_at
    ON v2_stat_server (record_type, record_at DESC);
