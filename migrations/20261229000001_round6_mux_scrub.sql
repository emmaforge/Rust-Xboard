-- Round 6 V4 / E6-M3 (2026-12-29): clean stored dirty multiplex.
--
-- Save-time validation (round-5 U4) only governs new saves; rows
-- written before it (or imported) could still carry Brutal
-- (rejected on every protocol by operator decision), Vision+mux,
-- AnyTLS extra fields, unknown fields/protocols, or over-cap
-- counts, and were forwarded verbatim to RsNode (which rejects
-- the whole config) and subscriptions. Delivery-time cleaning
-- also exists; this migration makes the stored data itself
-- compliant. Mirrors ops_cli::sanitize_imported_multiplex.
-- The cleaned-row count is raised as a NOTICE so it is visible
-- in the migration log at upgrade time.

DO $$
DECLARE
    r RECORD;
    ps JSONB;
    mux JSONB;
    cleaned JSONB;
    ty TEXT;
    vision BOOLEAN;
    supports BOOLEAN;
    changed_rows BIGINT := 0;
BEGIN
    FOR r IN
        SELECT id, type, protocol_settings
        FROM v2_server
        WHERE protocol_settings ? 'multiplex'
          AND protocol_settings -> 'multiplex' IS NOT NULL
          AND protocol_settings -> 'multiplex' <> 'null'::jsonb
    LOOP
        ps := r.protocol_settings;
        mux := ps -> 'multiplex';
        ty := lower(trim(coalesce(r.type, '')));
        supports := ty IN ('vmess', 'vless', 'trojan', 'anytls');
        vision := coalesce(ps ->> 'flow', '') ILIKE 'xtls-rprx-vision%';

        IF jsonb_typeof(mux) = 'boolean' THEN
            IF mux = 'true'::jsonb AND (vision OR NOT supports) THEN
                mux := 'false'::jsonb;
            END IF;
        ELSIF jsonb_typeof(mux) = 'object' THEN
            -- Whitelist keys; Brutal stripped on every protocol.
            SELECT coalesce(jsonb_object_agg(k, v), '{}'::jsonb)
              INTO cleaned
              FROM jsonb_each(mux) AS e(k, v)
             WHERE k IN ('enabled', 'protocol', 'max_connections',
                         'min_streams', 'max_streams', 'padding');
            mux := cleaned;

            IF ty = 'anytls' THEN
                mux := mux - 'protocol' - 'padding'
                           - 'max_connections' - 'min_streams';
            END IF;

            IF mux ? 'protocol' AND mux -> 'protocol' <> 'null'::jsonb THEN
                IF lower(trim(coalesce(mux ->> 'protocol', '')))
                       IN ('smux', 'yamux', 'h2mux') THEN
                    mux := jsonb_set(mux, '{protocol}',
                        to_jsonb(lower(trim(mux ->> 'protocol'))));
                ELSE
                    mux := mux - 'protocol';
                END IF;
            END IF;

            -- Counts: clamp numerics, drop non-numerics.
            IF mux ? 'max_connections' THEN
                IF jsonb_typeof(mux -> 'max_connections') = 'number' THEN
                    mux := jsonb_set(mux, '{max_connections}',
                        to_jsonb(LEAST(GREATEST((mux ->> 'max_connections')::numeric, 0), 1024)::bigint));
                ELSIF mux -> 'max_connections' <> 'null'::jsonb THEN
                    mux := mux - 'max_connections';
                END IF;
            END IF;
            IF mux ? 'min_streams' THEN
                IF jsonb_typeof(mux -> 'min_streams') = 'number' THEN
                    mux := jsonb_set(mux, '{min_streams}',
                        to_jsonb(LEAST(GREATEST((mux ->> 'min_streams')::numeric, 0), 65535)::bigint));
                ELSIF mux -> 'min_streams' <> 'null'::jsonb THEN
                    mux := mux - 'min_streams';
                END IF;
            END IF;
            IF mux ? 'max_streams' THEN
                IF jsonb_typeof(mux -> 'max_streams') = 'number' THEN
                    mux := jsonb_set(mux, '{max_streams}',
                        to_jsonb(LEAST(GREATEST((mux ->> 'max_streams')::numeric, 0),
                                        CASE WHEN ty = 'anytls' THEN 1024 ELSE 65535 END)::bigint));
                ELSIF mux -> 'max_streams' <> 'null'::jsonb THEN
                    mux := mux - 'max_streams';
                END IF;
            END IF;

            -- max_connections XOR streams; min <= max.
            IF coalesce((mux ->> 'max_connections')::bigint, 0) > 0
               AND (coalesce((mux ->> 'min_streams')::bigint, 0) > 0
                    OR coalesce((mux ->> 'max_streams')::bigint, 0) > 0) THEN
                mux := mux - 'min_streams' - 'max_streams';
            END IF;
            IF coalesce((mux ->> 'max_streams')::bigint, 0) > 0
               AND coalesce((mux ->> 'min_streams')::bigint, 0)
                   > coalesce((mux ->> 'max_streams')::bigint, 0) THEN
                mux := jsonb_set(mux, '{min_streams}', mux -> 'max_streams');
            END IF;

            -- Non-boolean enabled/padding dropped.
            IF mux ? 'enabled'
               AND jsonb_typeof(mux -> 'enabled') NOT IN ('boolean', 'null') THEN
                mux := mux - 'enabled';
            END IF;
            IF mux ? 'padding'
               AND jsonb_typeof(mux -> 'padding') NOT IN ('boolean', 'null') THEN
                mux := mux - 'padding';
            END IF;

            IF coalesce((mux ->> 'enabled')::boolean, false)
               AND ((vision AND ty = 'vless') OR NOT supports) THEN
                mux := jsonb_set(mux, '{enabled}', 'false'::jsonb);
                mux := jsonb_set(mux, '{padding}', 'false'::jsonb);
            END IF;
            IF NOT coalesce((mux ->> 'enabled')::boolean, false)
               AND coalesce((mux ->> 'padding')::boolean, false) THEN
                mux := jsonb_set(mux, '{padding}', 'false'::jsonb);
            END IF;
        ELSE
            mux := NULL;
        END IF;

        IF mux IS NULL THEN
            ps := ps - 'multiplex';
        ELSE
            ps := jsonb_set(ps, '{multiplex}', mux);
        END IF;

        IF ps IS DISTINCT FROM r.protocol_settings THEN
            UPDATE v2_server SET protocol_settings = ps WHERE id = r.id;
            changed_rows := changed_rows + 1;
        END IF;
    END LOOP;
    RAISE NOTICE 'round6 mux scrub: % server row(s) cleaned', changed_rows;
END $$;
