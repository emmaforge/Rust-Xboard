-- Round 7 (2026-12-29): stored-data scrub for values that save-time
-- validation now rejects but legacy/imported rows may still carry.
--   * D7-P1-2: handling_fee_percent_bps clamped to 0..=10000,
--     handling_fee_fixed negative -> 0, user discount /
--     commission_rate clamped to 0..=100.
--   * D7-P1-1 / E7-P2-6: telegram_id <= 0 means unbound -> NULL
--     (unique index then cannot collide on 0).
--   * D7-P2-5: mux scrub fork fixes vs 20261229000001 (which is
--     already applied and must not change): flow compared after
--     trim (leading-space Vision slipped through), non-integer
--     counts dropped instead of rounded by ::bigint, and shape
--     fields (listen_ip / finalmask / tls_settings /
--     network_settings / flow type / custom_outbounds /
--     custom_routes / non-object protocol_settings) cleaned like
--     ops_cli::sanitize_imported_server_shapes.
-- Counts are RAISE NOTICE so they are visible in the migration log.

DO $$
DECLARE
    n BIGINT;
BEGIN
    UPDATE v2_payment
       SET handling_fee_percent_bps = LEAST(GREATEST(handling_fee_percent_bps, 0), 10000)
     WHERE handling_fee_percent_bps IS NOT NULL
       AND (handling_fee_percent_bps < 0 OR handling_fee_percent_bps > 10000);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round7 scrub: % payment row(s) handling bps clamped', n;

    UPDATE v2_payment SET handling_fee_fixed = 0 WHERE handling_fee_fixed < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round7 scrub: % payment row(s) handling fixed clamped', n;

    UPDATE v2_user
       SET discount = LEAST(GREATEST(discount, 0), 100)
     WHERE discount IS NOT NULL AND (discount < 0 OR discount > 100);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round7 scrub: % user row(s) discount clamped', n;

    UPDATE v2_user
       SET commission_rate = LEAST(GREATEST(commission_rate, 0), 100)
     WHERE commission_rate IS NOT NULL
       AND (commission_rate < 0 OR commission_rate > 100);
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round7 scrub: % user row(s) commission_rate clamped', n;

    UPDATE v2_user SET telegram_id = NULL WHERE telegram_id <= 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round7 scrub: % user row(s) telegram_id <= 0 nulled', n;
END $$;

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    mux JSONB;
    ty TEXT;
    vision BOOLEAN;
    supports BOOLEAN;
    changed_rows BIGINT := 0;
    field TEXT;
BEGIN
    FOR r IN SELECT id, type, protocol_settings, custom_outbounds, custom_routes
               FROM v2_server
    LOOP
        ps := r.protocol_settings;
        ty := lower(trim(coalesce(r.type, '')));
        supports := ty IN ('vmess', 'vless', 'trojan', 'anytls');

        -- Non-object protocol_settings -> {}.
        IF ps IS NULL OR jsonb_typeof(ps) <> 'object' THEN
            ps := '{}'::jsonb;
        END IF;

        -- Shape fields (mirror sanitize_imported_server_shapes).
        FOREACH field IN ARRAY ARRAY['tls_settings', 'network_settings', 'finalmask'] LOOP
            IF ps ? field AND ps -> field <> 'null'::jsonb
               AND jsonb_typeof(ps -> field) <> 'object' THEN
                ps := ps - field;
            END IF;
        END LOOP;
        IF ps ? 'flow' AND ps -> 'flow' <> 'null'::jsonb
           AND jsonb_typeof(ps -> 'flow') <> 'string' THEN
            ps := ps - 'flow';
        END IF;
        IF ps ? 'listen_ip' AND ps -> 'listen_ip' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'listen_ip') <> 'string'
               OR (trim(ps ->> 'listen_ip') <> ''
                   AND trim(ps ->> 'listen_ip') !~ '^([0-9]{1,3}\.){3}[0-9]{1,3}$'
                   AND trim(ps ->> 'listen_ip') !~ '^[0-9a-fA-F:]+$') THEN
                ps := ps - 'listen_ip';
            END IF;
        END IF;

        -- Mux fork fixes: trimmed flow, non-integer counts dropped.
        vision := trim(coalesce(ps ->> 'flow', '')) ILIKE 'xtls-rprx-vision%';
        mux := ps -> 'multiplex';
        IF mux IS NOT NULL AND mux <> 'null'::jsonb THEN
            IF jsonb_typeof(mux) = 'boolean' THEN
                IF mux = 'true'::jsonb AND (vision OR NOT supports) THEN
                    mux := 'false'::jsonb;
                END IF;
                ps := jsonb_set(ps, '{multiplex}', mux);
            ELSIF jsonb_typeof(mux) = 'object' THEN
                FOREACH field IN ARRAY ARRAY['max_connections', 'min_streams', 'max_streams'] LOOP
                    IF mux ? field AND mux -> field <> 'null'::jsonb THEN
                        IF jsonb_typeof(mux -> field) <> 'number'
                           OR (mux ->> field)::numeric <> trunc((mux ->> field)::numeric) THEN
                            mux := mux - field;
                        END IF;
                    END IF;
                END LOOP;
                IF jsonb_typeof(mux -> 'enabled') = 'boolean'
                   AND (mux ->> 'enabled')::boolean
                   AND ((vision AND ty = 'vless') OR NOT supports) THEN
                    mux := jsonb_set(mux, '{enabled}', 'false'::jsonb);
                    mux := jsonb_set(mux, '{padding}', 'false'::jsonb);
                END IF;
                ps := jsonb_set(ps, '{multiplex}', mux);
            ELSE
                ps := ps - 'multiplex';
            END IF;
        END IF;

        IF ps IS DISTINCT FROM r.protocol_settings
           OR (r.custom_outbounds IS NOT NULL
               AND jsonb_typeof(r.custom_outbounds) <> 'array')
           OR (r.custom_routes IS NOT NULL
               AND jsonb_typeof(r.custom_routes) <> 'array') THEN
            UPDATE v2_server
               SET protocol_settings = ps,
                   custom_outbounds = CASE
                       WHEN custom_outbounds IS NOT NULL
                            AND jsonb_typeof(custom_outbounds) <> 'array'
                       THEN NULL ELSE custom_outbounds END,
                   custom_routes = CASE
                       WHEN custom_routes IS NOT NULL
                            AND jsonb_typeof(custom_routes) <> 'array'
                       THEN NULL ELSE custom_routes END
             WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round7 scrub: % server row(s) shape/mux cleaned', changed_rows;
END $$;
