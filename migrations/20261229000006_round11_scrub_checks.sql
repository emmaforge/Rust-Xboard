-- Round 11 (2026-12-29): staging R1 + D11-P1-1 + D11-P2-3.
-- New migration; applied 00003/00004/00005 are never edited
-- (checksum).
--
--   * R1: 00005's tls float rewrite (1.0 -> 1) never landed:
--     jsonb numeric equality ignores scale, so
--     '{"tls":1}'::jsonb IS DISTINCT FROM '{"tls":1.0}'::jsonb
--     is false and the UPDATE was skipped (proven on staging
--     PG). This migration repeats the scrub with a TEXT
--     comparison (ps::text), which sees the scale difference.
--   * D11-P1-1: hysteria/tuic/anytls carry tls as an OBJECT
--     ({server_name, allow_insecure, alpn, ech}). 00003's tls
--     branch stripped that object from stored rows; that data
--     is GONE and no migration can restore it. This migration
--     only (a) preserves/cleans object tls on those types from
--     now on, (b) strips the numeric form there and the object
--     form elsewhere, and (c) RAISEs an inventory count of
--     hysteria/tuic/anytls rows whose tls is missing/not an
--     object, so the operator knows how many nodes need their
--     SNI/alpn/ech re-entered in the panel (save-time accepts
--     the object again as of round 11). Inventory query:
--       SELECT id, type, name FROM v2_server
--        WHERE lower(btrim(coalesce(type, ''),
--                E' \t\n\r\f\x0B' || chr(133) || chr(160)
--                || chr(5760) || chr(8192) || chr(8193)
--                || chr(8194) || chr(8195) || chr(8196)
--                || chr(8197) || chr(8198) || chr(8199)
--                || chr(8200) || chr(8201) || chr(8202)
--                || chr(8232) || chr(8233) || chr(8239)
--                || chr(8287) || chr(12288)))
--              IN ('hysteria','hysteria2','tuic','anytls')
--          AND (protocol_settings IS NULL
--               OR jsonb_typeof(protocol_settings -> 'tls')
--                  IS DISTINCT FROM 'object');
--   * D11-P2-3: v2_user speed/device negative limits scrub to
--     NULL (unlimited, plan parity) + CHECK, same shape as
--     00005's plan limits.
--   * network/cipher trim uses full whitespace (btrim chars),
--     not PG trim()'s space-only (round-11 D observation).
--   * Round-13 D13-P2-1: the legacy `hysteria2` alias (accepted
--     by save/render) is an object-tls type here too, in the
--     NOTICE count and in the inventory query below; before
--     this, alias rows had their tls object stripped by the
--     numeric branch and were not inventoried.
--   * Round-13 D13-P2-2: `ws` is the Rust str::trim Unicode
--     White_Space set (incl. NBSP U+00A0 / U+3000), matching
--     importer/save/verify, not ASCII-only; type matching uses
--     btrim(type, ws) in both the NOTICE and the inventory
--     query so the two counts agree (incl. space/tab-wrapped
--     type). Python-only \x1c-\x1f and Unicode lower (Kelvin)
--     are NOT whitespace/lower here, same as Rust.

DO $$
DECLARE
    n BIGINT;
BEGIN
    UPDATE v2_user SET speed_limit = NULL WHERE speed_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round11 scrub: % user row(s) negative speed_limit nulled', n;
    UPDATE v2_user SET device_limit = NULL WHERE device_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round11 scrub: % user row(s) negative device_limit nulled', n;
    -- D12-P2-1: open-order snapshots copied the (then possibly
    -- negative) user limits; clawback restores them into
    -- v2_user and would hit the new CHECK. Same scrub.
    UPDATE v2_order_open_snapshot SET speed_limit = NULL WHERE speed_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round11 scrub: % snapshot row(s) negative speed_limit nulled', n;
    UPDATE v2_order_open_snapshot SET device_limit = NULL WHERE device_limit < 0;
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'round11 scrub: % snapshot row(s) negative device_limit nulled', n;
END $$;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
         WHERE conname = 'chk_v2_user_limits_nonnegative'
           AND conrelid = 'v2_user'::regclass
    ) THEN
        ALTER TABLE v2_user
            ADD CONSTRAINT chk_v2_user_limits_nonnegative
            CHECK ((speed_limit IS NULL OR speed_limit >= 0)
               AND (device_limit IS NULL OR device_limit >= 0)) NOT VALID;
    END IF;
END $$;

ALTER TABLE v2_user VALIDATE CONSTRAINT chk_v2_user_limits_nonnegative;

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    tls JSONB;
    cleaned JSONB;
    changed_rows BIGINT := 0;
    tls_inventory BIGINT := 0;
    -- PG E-string has no \v escape: E'...\v' is a literal 'v',
    -- which would make btrim strip leading/trailing 'v' from
    -- server_name/alpn/cipher. Vertical tab is \x0B.
    ws TEXT := E' \t\n\r\f\x0B' || chr(133) || chr(160)
        || chr(5760) || chr(8192) || chr(8193) || chr(8194)
        || chr(8195) || chr(8196) || chr(8197) || chr(8198)
        || chr(8199) || chr(8200) || chr(8201) || chr(8202)
        || chr(8232) || chr(8233) || chr(8239) || chr(8287)
        || chr(12288);
BEGIN
    FOR r IN SELECT id, type, protocol_settings FROM v2_server
    LOOP
        ps := r.protocol_settings;
        IF ps IS NULL OR jsonb_typeof(ps) <> 'object' THEN
            -- D12-P2-3: header inventory SQL counts these rows;
            -- NOTICE must use the same scope.
            IF lower(btrim(coalesce(r.type, ''), ws)) IN ('hysteria', 'hysteria2', 'tuic', 'anytls') THEN
                tls_inventory := tls_inventory + 1;
            END IF;
            CONTINUE;
        END IF;

        IF lower(btrim(coalesce(r.type, ''), ws)) IN ('hysteria', 'hysteria2', 'tuic', 'anytls') THEN
            -- Object-tls types: preserve + clean known fields.
            IF NOT (ps ? 'tls') OR ps -> 'tls' = 'null'::jsonb
               OR jsonb_typeof(ps -> 'tls') <> 'object' THEN
                tls_inventory := tls_inventory + 1;
                IF ps ? 'tls' AND ps -> 'tls' <> 'null'::jsonb THEN
                    ps := ps - 'tls';
                END IF;
            ELSE
                tls := ps -> 'tls';
                IF tls ? 'server_name' AND tls -> 'server_name' <> 'null'::jsonb THEN
                    IF jsonb_typeof(tls -> 'server_name') <> 'string'
                       OR octet_length(btrim(tls ->> 'server_name', ws)) > 1024 THEN
                        tls := tls - 'server_name';
                    ELSE
                        tls := jsonb_set(tls, '{server_name}',
                            to_jsonb(btrim(tls ->> 'server_name', ws)));
                    END IF;
                END IF;
                IF tls ? 'allow_insecure'
                   AND tls -> 'allow_insecure' <> 'null'::jsonb THEN
                    CASE
                        WHEN jsonb_typeof(tls -> 'allow_insecure') = 'boolean' THEN
                            NULL;
                        WHEN btrim(tls ->> 'allow_insecure', ws) IN ('true', '1') THEN
                            tls := jsonb_set(tls, '{allow_insecure}', 'true'::jsonb);
                        WHEN btrim(tls ->> 'allow_insecure', ws) IN ('false', '0') THEN
                            tls := jsonb_set(tls, '{allow_insecure}', 'false'::jsonb);
                        ELSE
                            tls := tls - 'allow_insecure';
                    END CASE;
                END IF;
                IF tls ? 'alpn' AND tls -> 'alpn' <> 'null'::jsonb THEN
                    IF jsonb_typeof(tls -> 'alpn') = 'array' THEN
                        SELECT coalesce(jsonb_agg(to_jsonb(x) ORDER BY ord), '[]'::jsonb)
                          INTO cleaned
                          FROM (
                              SELECT btrim(elem #>> '{}', ws) AS x, ord
                                FROM jsonb_array_elements(tls -> 'alpn')
                                     WITH ORDINALITY AS t(elem, ord)
                               WHERE jsonb_typeof(elem) = 'string'
                                 AND btrim(elem #>> '{}', ws) <> ''
                                 AND octet_length(btrim(elem #>> '{}', ws)) <= 64
                               ORDER BY ord
                               LIMIT 16
                          ) s;
                        tls := jsonb_set(tls, '{alpn}', cleaned);
                    ELSIF jsonb_typeof(tls -> 'alpn') = 'string' THEN
                        SELECT coalesce(jsonb_agg(to_jsonb(x) ORDER BY ord), '[]'::jsonb)
                          INTO cleaned
                          FROM (
                              SELECT btrim(part, ws) AS x, ord
                                FROM regexp_split_to_table(tls ->> 'alpn', ',')
                                     WITH ORDINALITY AS t(part, ord)
                               WHERE btrim(part, ws) <> ''
                                 AND octet_length(btrim(part, ws)) <= 64
                               ORDER BY ord
                               LIMIT 16
                          ) s;
                        tls := jsonb_set(tls, '{alpn}', cleaned);
                    ELSE
                        tls := tls - 'alpn';
                    END IF;
                END IF;
                IF tls ? 'ech' AND tls -> 'ech' <> 'null'::jsonb THEN
                    IF jsonb_typeof(tls -> 'ech') <> 'object' THEN
                        tls := tls - 'ech';
                    ELSE
                        IF tls #> '{ech,enabled}' IS NOT NULL
                           AND tls #> '{ech,enabled}' <> 'null'::jsonb THEN
                            CASE
                                WHEN jsonb_typeof(tls #> '{ech,enabled}') = 'boolean' THEN
                                    NULL;
                                WHEN btrim(tls #>> '{ech,enabled}', ws) IN ('true', '1') THEN
                                    tls := jsonb_set(tls, '{ech,enabled}', 'true'::jsonb);
                                WHEN btrim(tls #>> '{ech,enabled}', ws) IN ('false', '0') THEN
                                    tls := jsonb_set(tls, '{ech,enabled}', 'false'::jsonb);
                                ELSE
                                    tls := tls #- '{ech,enabled}';
                            END CASE;
                        END IF;
                        IF tls #> '{ech,config}' IS NOT NULL
                           AND tls #> '{ech,config}' <> 'null'::jsonb
                           AND (jsonb_typeof(tls #> '{ech,config}') <> 'string'
                                OR octet_length(tls #>> '{ech,config}') > 16384) THEN
                            tls := tls #- '{ech,config}';
                        END IF;
                        IF tls #> '{ech,key}' IS NOT NULL
                           AND tls #> '{ech,key}' <> 'null'::jsonb
                           AND (jsonb_typeof(tls #> '{ech,key}') <> 'string'
                                OR octet_length(tls #>> '{ech,key}') > 16384) THEN
                            tls := tls #- '{ech,key}';
                        END IF;
                    END IF;
                END IF;
                IF octet_length(tls::text) > 32768 THEN
                    ps := ps - 'tls';
                    tls_inventory := tls_inventory + 1;
                ELSE
                    ps := jsonb_set(ps, '{tls}', tls);
                END IF;
            END IF;
        ELSE
            -- Numeric-tls types: 0/1/2 only (float form rewritten
            -- to integer; bool/string normalized; object stripped).
            IF ps ? 'tls' AND ps -> 'tls' <> 'null'::jsonb THEN
                IF jsonb_typeof(ps -> 'tls') = 'number' THEN
                    IF (ps ->> 'tls')::numeric IN (0, 1, 2) THEN
                        ps := jsonb_set(ps, '{tls}',
                            to_jsonb(((ps ->> 'tls')::numeric)::int));
                    ELSE
                        ps := ps - 'tls';
                    END IF;
                ELSIF jsonb_typeof(ps -> 'tls') = 'boolean' THEN
                    ps := jsonb_set(ps, '{tls}',
                        CASE WHEN (ps ->> 'tls')::boolean
                             THEN '1'::jsonb ELSE '0'::jsonb END);
                ELSIF jsonb_typeof(ps -> 'tls') = 'string' THEN
                    CASE btrim(ps ->> 'tls', ws)
                        WHEN 'true' THEN ps := jsonb_set(ps, '{tls}', '1'::jsonb);
                        WHEN 'false' THEN ps := jsonb_set(ps, '{tls}', '0'::jsonb);
                        WHEN '0' THEN ps := jsonb_set(ps, '{tls}', '0'::jsonb);
                        WHEN '1' THEN ps := jsonb_set(ps, '{tls}', '1'::jsonb);
                        WHEN '2' THEN ps := jsonb_set(ps, '{tls}', '2'::jsonb);
                        ELSE ps := ps - 'tls';
                    END CASE;
                ELSE
                    ps := ps - 'tls';
                END IF;
            END IF;
        END IF;

        -- network: write back trim+lower (full whitespace), strip invalid.
        IF ps ? 'network' AND ps -> 'network' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'network') <> 'string'
               OR btrim(ps ->> 'network', ws) !~ '^[A-Za-z0-9]+$'
               OR lower(btrim(ps ->> 'network', ws)) NOT IN
                  ('tcp','ws','grpc','http','h2','xhttp','httpupgrade','kcp','quic') THEN
                ps := ps - 'network';
            ELSE
                ps := jsonb_set(ps, '{network}',
                    to_jsonb(lower(btrim(ps ->> 'network', ws))));
            END IF;
        END IF;

        -- cipher: write back trim+lower (full whitespace), strip invalid.
        IF ps ? 'cipher' AND ps -> 'cipher' <> 'null'::jsonb THEN
            IF jsonb_typeof(ps -> 'cipher') <> 'string'
               OR btrim(ps ->> 'cipher', ws) = ''
               OR length(btrim(ps ->> 'cipher', ws)) > 64
               OR btrim(ps ->> 'cipher', ws) !~ '^[A-Za-z0-9._-]+$' THEN
                ps := ps - 'cipher';
            ELSE
                ps := jsonb_set(ps, '{cipher}',
                    to_jsonb(lower(btrim(ps ->> 'cipher', ws))));
            END IF;
        END IF;

        -- R1: TEXT comparison -- jsonb equality ignores numeric
        -- scale (1 vs 1.0), text does not.
        IF ps::text IS DISTINCT FROM r.protocol_settings::text THEN
            UPDATE v2_server SET protocol_settings = ps WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round11 scrub: % server row(s) tls/network/cipher normalized', changed_rows;
    RAISE NOTICE 'round11 inventory: % hysteria/tuic/anytls row(s) without object tls (SNI/alpn/ech may need re-entry; see migration header query)', tls_inventory;
END $$;
