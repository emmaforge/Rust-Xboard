-- Round 8 (2026-12-29): D8-P2-3 / D8-P2-7.
--   * listen_ip strict validation (round7 regex passed
--     999.999.999.999 and ':::'): parse via inet cast, drop invalid.
--   * network_settings.extra non-object stripped; xhttp Host header
--     inside extra stripped (save-time rule, stored rows too).
--   * tls string/bool normalized to 0/1/2, network/cipher lowercased
--     (E8-P2-7 stored side).
--   * Re-scrub telegram_id/discount/commission_rate/handling bps,
--     then NOT VALID CHECKs + VALIDATE so the invariants hold for
--     every future write, not just save-time validation.
-- Counts are RAISE NOTICE so they are visible in the migration log.

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    extra JSONB;
    lip TEXT;
    lip_ok BOOLEAN;
    changed_rows BIGINT := 0;
BEGIN
    FOR r IN SELECT id, protocol_settings FROM v2_server
    LOOP
        ps := r.protocol_settings;
        IF ps IS NULL OR jsonb_typeof(ps) <> 'object' THEN
            ps := '{}'::jsonb;
        END IF;

        -- Strict listen_ip.
        IF ps ? 'listen_ip' AND ps -> 'listen_ip' <> 'null'::jsonb THEN
            lip := trim(coalesce(ps ->> 'listen_ip', ''));
            lip_ok := FALSE;
            IF jsonb_typeof(ps -> 'listen_ip') = 'string' THEN
                IF lip = '' THEN
                    lip_ok := TRUE;
                ELSE
                    BEGIN
                        PERFORM lip::inet;
                        lip_ok := TRUE;
                    EXCEPTION WHEN OTHERS THEN
                        lip_ok := FALSE;
                    END;
                END IF;
            END IF;
            IF NOT lip_ok THEN
                ps := ps - 'listen_ip';
            END IF;
        END IF;

        -- network_settings.extra shape + xhttp Host strip.
        IF jsonb_typeof(ps -> 'network_settings') = 'object' THEN
            extra := ps #> '{network_settings,extra}';
            IF extra IS NOT NULL AND extra <> 'null'::jsonb THEN
                IF jsonb_typeof(extra) <> 'object' THEN
                    ps := ps #- '{network_settings,extra}';
                ELSIF lower(trim(coalesce(ps ->> 'network', ''))) = 'xhttp'
                      AND jsonb_typeof(extra -> 'headers') = 'object'
                      AND EXISTS (
                          SELECT 1 FROM jsonb_object_keys(extra -> 'headers') k
                          WHERE lower(k) = 'host'
                      ) THEN
                    ps := ps #- '{network_settings,extra}';
                END IF;
            END IF;
        END IF;

        -- tls normalization: "true"/true -> 1, "false"/false -> 0,
        -- "0"/"1"/"2" -> number; anything else dropped.
        IF ps ? 'tls' AND ps -> 'tls' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'tls') = 'boolean' THEN
                ps := jsonb_set(ps, '{tls}',
                    CASE WHEN (ps ->> 'tls')::boolean THEN '1'::jsonb ELSE '0'::jsonb END);
            ELSIF jsonb_typeof(ps -> 'tls') = 'string' THEN
                CASE trim(ps ->> 'tls')
                    WHEN 'true' THEN ps := jsonb_set(ps, '{tls}', '1'::jsonb);
                    WHEN 'false' THEN ps := jsonb_set(ps, '{tls}', '0'::jsonb);
                    WHEN '0' THEN ps := jsonb_set(ps, '{tls}', '0'::jsonb);
                    WHEN '1' THEN ps := jsonb_set(ps, '{tls}', '1'::jsonb);
                    WHEN '2' THEN ps := jsonb_set(ps, '{tls}', '2'::jsonb);
                    ELSE ps := ps - 'tls';
                END CASE;
            ELSIF jsonb_typeof(ps -> 'tls') = 'number' THEN
                IF (ps ->> 'tls')::numeric NOT IN (0, 1, 2) THEN
                    ps := ps - 'tls';
                END IF;
            ELSE
                ps := ps - 'tls';
            END IF;
        END IF;

        -- network/cipher lowercase.
        IF jsonb_typeof(ps -> 'network') = 'string' THEN
            ps := jsonb_set(ps, '{network}',
                to_jsonb(lower(trim(ps ->> 'network'))));
        END IF;
        IF jsonb_typeof(ps -> 'cipher') = 'string' THEN
            ps := jsonb_set(ps, '{cipher}',
                to_jsonb(lower(trim(ps ->> 'cipher'))));
        END IF;

        IF ps IS DISTINCT FROM r.protocol_settings THEN
            UPDATE v2_server SET protocol_settings = ps WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round8 scrub: % server row(s) listen_ip/extra/tls/network/cipher cleaned', changed_rows;
END $$;

DO $$
DECLARE
    n BIGINT;
BEGIN
    UPDATE v2_user SET telegram_id = NULL WHERE telegram_id <= 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round8 scrub: % user row(s) telegram_id <= 0 nulled', n;

    UPDATE v2_user
       SET discount = LEAST(GREATEST(discount, 0), 100)
     WHERE discount IS NOT NULL AND (discount < 0 OR discount > 100);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round8 scrub: % user row(s) discount clamped', n;

    UPDATE v2_user
       SET commission_rate = LEAST(GREATEST(commission_rate, 0), 100)
     WHERE commission_rate IS NOT NULL
       AND (commission_rate < 0 OR commission_rate > 100);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round8 scrub: % user row(s) commission_rate clamped', n;

    UPDATE v2_payment
       SET handling_fee_percent_bps = LEAST(GREATEST(handling_fee_percent_bps, 0), 10000)
     WHERE handling_fee_percent_bps IS NOT NULL
       AND (handling_fee_percent_bps < 0 OR handling_fee_percent_bps > 10000);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round8 scrub: % payment row(s) handling bps clamped', n;
END $$;

-- Invariants as CHECK constraints (NOT VALID + VALIDATE: no long
-- lock, existing rows proven by the scrub above).
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_v2_user_telegram_id_positive') THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_telegram_id_positive
            CHECK (telegram_id IS NULL OR telegram_id > 0) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_v2_user_discount_range') THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_discount_range
            CHECK (discount IS NULL OR (discount >= 0 AND discount <= 100)) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_v2_user_commission_rate_range') THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_commission_rate_range
            CHECK (commission_rate IS NULL OR (commission_rate >= 0 AND commission_rate <= 100)) NOT VALID;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'chk_v2_payment_handling_bps_range') THEN
        ALTER TABLE v2_payment
            ADD CONSTRAINT chk_v2_payment_handling_bps_range
            CHECK (handling_fee_percent_bps IS NULL
                   OR (handling_fee_percent_bps >= 0 AND handling_fee_percent_bps <= 10000)) NOT VALID;
    END IF;
END $$;

ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_telegram_id_positive;
ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_discount_range;
ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_commission_rate_range;
ALTER TABLE v2_payment VALIDATE CONSTRAINT chk_v2_payment_handling_bps_range;
