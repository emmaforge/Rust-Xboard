-- Round 9 (2026-12-29): D9-P2-4 / D9-P2-5 + A9-P2-2 dead-letter +
-- coupon-limit restore snapshot.
--
-- Why a NEW migration instead of editing 20261229000003: 00003 was
-- already applied on the staging database (round-8 staging
-- validation, all_success=true). Editing an applied migration
-- changes its checksum and sqlx refuses to start on any database
-- that already ran it. Production has not applied 00003 yet, but
-- one binary must boot against both, so corrections land here.
--
--   * listen_ip strict IpAddr shape: PG inet accepts CIDR
--     (10.0.0.1/24) and abbreviated IPv4 (127.1); Rust IpAddr,
--     save-time validation and the node all reject them.
--   * network/cipher empty or invalid values stripped (save-time
--     whitelist parity; 00003 only lowercased).
--   * handling_fee_fixed scrub + CHECK (00003 covered bps only).
--   * v2_order.coupon_limit_deducted: whether order creation
--     actually deducted the coupon use-limit, so cancel/refund
--     restore cannot inflate the limit for orders that never
--     deducted (legacy/unlimited coupons).
--   * v2_payment_reconciliation.payment_id nullable so dead-letter
--     callbacks with no payment row still leave a reconciliation
--     record instead of vanishing.

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    lip TEXT;
    lip_ok BOOLEAN;
    parts TEXT[];
    part TEXT;
    changed_rows BIGINT := 0;
BEGIN
    FOR r IN SELECT id, protocol_settings FROM v2_server
    LOOP
        ps := r.protocol_settings;
        IF ps IS NULL OR jsonb_typeof(ps) <> 'object' THEN
            CONTINUE;
        END IF;

        IF ps ? 'listen_ip' AND ps -> 'listen_ip' <> 'null'::jsonb THEN
            lip := trim(coalesce(ps ->> 'listen_ip', ''));
            lip_ok := FALSE;
            IF jsonb_typeof(ps -> 'listen_ip') = 'string' THEN
                IF lip = '' THEN
                    lip_ok := TRUE;
                ELSIF lip LIKE '%/%' OR lip LIKE '%\%%' THEN
                    lip_ok := FALSE;
                ELSIF lip LIKE '%:%' THEN
                    BEGIN
                        PERFORM lip::inet;
                        lip_ok := TRUE;
                    EXCEPTION WHEN OTHERS THEN
                        lip_ok := FALSE;
                    END;
                ELSE
                    parts := string_to_array(lip, '.');
                    IF array_length(parts, 1) = 4 THEN
                        lip_ok := TRUE;
                        FOREACH part IN ARRAY parts LOOP
                            IF part !~ '^(0|[1-9][0-9]{0,2})$'
                               OR part::int > 255 THEN
                                lip_ok := FALSE;
                            END IF;
                        END LOOP;
                    END IF;
                END IF;
            END IF;
            IF NOT lip_ok THEN
                ps := ps - 'listen_ip';
            END IF;
        END IF;

        -- network whitelist (save-time parity).
        IF ps ? 'network' AND ps -> 'network' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'network') <> 'string'
               OR lower(trim(ps ->> 'network')) NOT IN
                  ('tcp','ws','grpc','http','h2','xhttp','httpupgrade','kcp','quic') THEN
                ps := ps - 'network';
            END IF;
        END IF;

        -- cipher shape (save-time parity).
        IF ps ? 'cipher' AND ps -> 'cipher' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'cipher') <> 'string'
               OR trim(ps ->> 'cipher') = ''
               OR length(trim(ps ->> 'cipher')) > 64
               OR lower(trim(ps ->> 'cipher')) !~ '^[a-z0-9._-]+$' THEN
                ps := ps - 'cipher';
            END IF;
        END IF;

        IF ps IS DISTINCT FROM r.protocol_settings THEN
            UPDATE v2_server SET protocol_settings = ps WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round9 scrub: % server row(s) listen_ip/network/cipher cleaned', changed_rows;
END $$;

DO $$
DECLARE
    n BIGINT;
BEGIN
    UPDATE v2_payment
       SET handling_fee_fixed = LEAST(GREATEST(handling_fee_fixed, 0), 10000000)
     WHERE handling_fee_fixed IS NOT NULL
       AND (handling_fee_fixed < 0 OR handling_fee_fixed > 10000000);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round9 scrub: % payment row(s) handling fixed clamped', n;
END $$;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conname = 'chk_v2_payment_handling_fixed_range'
           AND conrelid = 'v2_payment'::regclass
    ) THEN
        ALTER TABLE v2_payment
            ADD CONSTRAINT chk_v2_payment_handling_fixed_range
            CHECK (handling_fee_fixed IS NULL
                   OR (handling_fee_fixed >= 0 AND handling_fee_fixed <= 10000000)) NOT VALID;
    END IF;
END $$;

ALTER TABLE v2_payment VALIDATE CONSTRAINT chk_v2_payment_handling_fixed_range;

-- Coupon use-limit deduction snapshot.
ALTER TABLE v2_order
    ADD COLUMN IF NOT EXISTS coupon_limit_deducted BOOLEAN NOT NULL DEFAULT FALSE;

-- Backfill approximation for pre-existing rows: orders still
-- pending/paid with a coupon most likely deducted at creation
-- (creation deducted unconditionally for limited coupons).
-- Terminal orders never restore again, so they stay FALSE.
UPDATE v2_order
   SET coupon_limit_deducted = TRUE
 WHERE coupon_id IS NOT NULL AND status IN (0, 1);

-- Dead-letter reconciliation rows without a payment.
ALTER TABLE v2_payment_reconciliation
    ALTER COLUMN payment_id DROP NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_payment_recon_dead_letter
    ON v2_payment_reconciliation (order_id, callback_no)
    WHERE payment_id IS NULL;
