-- Round 10 (2026-12-29): C10-P1-2 plan limit CHECKs + D10-P2-5
-- protocol_settings scrub residue. New migration; applied
-- 00003/00004 are never edited (checksum).
--
--   * v2_plan speed/device/capacity limits: negative values have
--     no meaning (NULL/0 = unlimited for speed/device, NULL =
--     unlimited and 0 = sold out for capacity). Scrub negatives
--     to the meaning-preserving value (speed/device -> NULL,
--     capacity -> 0 sold-out), then CHECK >= 0 so no write path
--     (import, direct SQL, future code) can reintroduce them.
--     Frontend strict parse + save_plan validation are the other
--     two layers.
--   * tls float shape (1.0 / 2.00): 00003 kept numeric 0/1/2 by
--     value, so jsonb 1.0 survived; consumers read as_i64() ->
--     None -> silently TLS off, and save-time rejects it. Rewrite
--     numeric tls to the integer form; strip other numerics.
--   * network/cipher: 00004 validated lower(trim(...)) but did not
--     write the normalized value back; a direct-DB " WS " between
--     00003 and now survives verbatim. Write back trim+lower
--     (save-time parity), strip invalid shapes like 00004.

DO $$
DECLARE
    n BIGINT;
BEGIN
    UPDATE v2_plan SET speed_limit = NULL WHERE speed_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round10 scrub: % plan row(s) negative speed_limit nulled', n;
    UPDATE v2_plan SET device_limit = NULL WHERE device_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round10 scrub: % plan row(s) negative device_limit nulled', n;
    UPDATE v2_plan SET capacity_limit = 0 WHERE capacity_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round10 scrub: % plan row(s) negative capacity_limit set sold-out (0)', n;
END $$;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conname = 'chk_v2_plan_limits_nonnegative'
           AND conrelid = 'v2_plan'::regclass
    ) THEN
        ALTER TABLE v2_plan
            ADD CONSTRAINT chk_v2_plan_limits_nonnegative
            CHECK ((speed_limit IS NULL OR speed_limit >= 0)
               AND (device_limit IS NULL OR device_limit >= 0)
               AND (capacity_limit IS NULL OR capacity_limit >= 0)) NOT VALID;
    END IF;
END $$;

ALTER TABLE v2_plan VALIDATE CONSTRAINT chk_v2_plan_limits_nonnegative;

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    changed_rows BIGINT := 0;
BEGIN
    FOR r IN SELECT id, protocol_settings FROM v2_server
    LOOP
        ps := r.protocol_settings;
        IF ps IS NULL OR jsonb_typeof(ps) <> 'object' THEN
            CONTINUE;
        END IF;

        -- tls numeric -> integer form (1.0 -> 1); other numerics strip.
        IF ps ? 'tls' AND ps -> 'tls' <> 'null'::jsonb
           AND jsonb_typeof(ps -> 'tls') = 'number' THEN
            IF (ps ->> 'tls')::numeric IN (0, 1, 2) THEN
                ps := jsonb_set(ps, '{tls}',
                    to_jsonb(((ps ->> 'tls')::numeric)::int));
            ELSE
                ps := ps - 'tls';
            END IF;
        END IF;

        -- network: write back trim+lower, strip invalid.
        IF ps ? 'network' AND ps -> 'network' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'network') <> 'string'
               OR lower(trim(ps ->> 'network')) NOT IN
                  ('tcp','ws','grpc','http','h2','xhttp','httpupgrade','kcp','quic') THEN
                ps := ps - 'network';
            ELSE
                ps := jsonb_set(ps, '{network}',
                    to_jsonb(lower(trim(ps ->> 'network'))));
            END IF;
        END IF;

        -- cipher: write back trim+lower, strip invalid.
        IF ps ? 'cipher' AND ps -> 'cipher' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'cipher') <> 'string'
               OR trim(ps ->> 'cipher') = ''
               OR length(trim(ps ->> 'cipher')) > 64
               OR lower(trim(ps ->> 'cipher')) !~ '^[a-z0-9._-]+$' THEN
                ps := ps - 'cipher';
            ELSE
                ps := jsonb_set(ps, '{cipher}',
                    to_jsonb(lower(trim(ps ->> 'cipher'))));
            END IF;
        END IF;

        IF ps IS DISTINCT FROM r.protocol_settings THEN
            UPDATE v2_server SET protocol_settings = ps WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round10 scrub: % server row(s) tls/network/cipher normalized', changed_rows;
END $$;
