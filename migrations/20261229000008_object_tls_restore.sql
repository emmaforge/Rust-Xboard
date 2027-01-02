-- Object-tls restore (2027-01-02): companion to
-- 20261228000008_object_tls_snapshot.sql. Runs after every scrub
-- (00003 stripped the object tls, 00006 preserves/cleans it from
-- then on) and puts back the snapshot verbatim for
-- hysteria/hysteria2/tuic/anytls rows whose tls is now missing
-- or not an object. Rows whose object tls survived (installs
-- already past 00003, or operator re-entered values) are left
-- untouched. The snapshot is the operator's own pre-upgrade
-- config, restored as-is -- the same values the panel accepted
-- before the upgrade.

DO $$
DECLARE
    n BIGINT := 0;
    ws TEXT := E' \t\n\r\f\x0B' || chr(133) || chr(160)
        || chr(5760) || chr(8192) || chr(8193) || chr(8194)
        || chr(8195) || chr(8196) || chr(8197) || chr(8198)
        || chr(8199) || chr(8200) || chr(8201) || chr(8202)
        || chr(8232) || chr(8233) || chr(8239) || chr(8287)
        || chr(12288);
BEGIN
    IF to_regclass('_object_tls_snapshot') IS NOT NULL THEN
        UPDATE v2_server s
           SET protocol_settings =
               jsonb_set(
                   CASE WHEN jsonb_typeof(s.protocol_settings) = 'object'
                        THEN s.protocol_settings ELSE '{}'::jsonb END,
                   '{tls}', snap.tls)
          FROM _object_tls_snapshot snap
         WHERE snap.server_id = s.id
           AND lower(btrim(coalesce(s.type, ''), ws))
               IN ('hysteria', 'hysteria2', 'tuic', 'anytls')
           AND jsonb_typeof(s.protocol_settings -> 'tls')
               IS DISTINCT FROM 'object';
        GET DIAGNOSTICS n = ROW_COUNT;
        DROP TABLE _object_tls_snapshot;
    END IF;
    RAISE NOTICE 'object-tls restore: % row(s) tls object restored', n;
END $$;
