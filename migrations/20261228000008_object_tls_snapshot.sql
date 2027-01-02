-- Object-tls snapshot (2027-01-02): protect hysteria/hysteria2/
-- tuic/anytls rows from 20261229000003 (round8 scrub), whose tls
-- branch only knew the numeric 0/1/2 form (vless/trojan) and
-- stripped the OBJECT form ({server_name, allow_insecure, alpn,
-- ech}) those types carry. 00003 is already applied on upgraded
-- installs and must never be edited (sqlx checksum), and a
-- migration numbered after it runs too late to save the data,
-- so this snapshot is numbered BEFORE 00003 and the companion
-- restore is 20261229000008_object_tls_restore.sql, numbered
-- after every scrub. On installs already past 00003 this pair
-- is a no-op: the snapshot copies the current object tls and
-- the restore finds it still present, then drops the table.

DROP TABLE IF EXISTS _object_tls_snapshot;

CREATE TABLE _object_tls_snapshot (
    server_id BIGINT PRIMARY KEY,
    tls JSONB NOT NULL
);

DO $$
DECLARE
    n BIGINT;
    ws TEXT := E' \t\n\r\f\x0B' || chr(133) || chr(160)
        || chr(5760) || chr(8192) || chr(8193) || chr(8194)
        || chr(8195) || chr(8196) || chr(8197) || chr(8198)
        || chr(8199) || chr(8200) || chr(8201) || chr(8202)
        || chr(8232) || chr(8233) || chr(8239) || chr(8287)
        || chr(12288);
BEGIN
    INSERT INTO _object_tls_snapshot (server_id, tls)
    SELECT id, protocol_settings -> 'tls'
      FROM v2_server
     WHERE lower(btrim(coalesce(type, ''), ws))
           IN ('hysteria', 'hysteria2', 'tuic', 'anytls')
       AND jsonb_typeof(protocol_settings -> 'tls') = 'object';
    GET DIAGNOSTICS n = ROW_COUNT;
    RAISE NOTICE 'object-tls snapshot: % row(s) preserved before round8 scrub', n;
END $$;
