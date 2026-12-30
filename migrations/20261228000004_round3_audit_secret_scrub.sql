-- Round 3 S2 / P0-2 (2026-12-28): scrub secrets already stored in
-- v2_admin_audit_log.request_data. Before this fix,
-- sanitize_audit_payload did not match key_content / cert_content /
-- dns_env / psk / auth, so saving a node in cert "content" mode wrote
-- the certificate private key PEM into the audit table, where the
-- audit query returned it verbatim. The code fix stops new rows;
-- this migration cleans the rows already on disk.
--
-- The scrub mirrors the (fixed) sanitize_audit_payload rules:
-- sensitive key names are dropped at any depth, and any string value
-- containing a PEM private-key block is dropped whatever its field
-- name. Only rows whose text form mentions a suspect marker are
-- rewritten; untouched rows keep their exact payload.
--
-- NOTE: this cleans the live table only. Old database backups taken
-- before this migration still contain the leaked keys -- rotate any
-- node certificate whose private key was saved through the admin
-- panel, and treat pre-fix backups as secret material.

CREATE OR REPLACE FUNCTION pg_temp.xboard_scrub_audit_jsonb(val JSONB)
RETURNS JSONB
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    k TEXT;
    v JSONB;
    out_obj JSONB;
    elem JSONB;
    out_arr JSONB;
    lower_k TEXT;
BEGIN
    IF val IS NULL THEN
        RETURN NULL;
    END IF;
    IF jsonb_typeof(val) = 'object' THEN
        out_obj := '{}'::jsonb;
        FOR k, v IN SELECT * FROM jsonb_each(val) LOOP
            lower_k := lower(k);
            IF lower_k = 'key'
               OR lower_k LIKE '%\_key'
               OR lower_k LIKE '%password%'
               OR lower_k LIKE '%token%'
               OR lower_k LIKE '%secret%'
               OR lower_k = 'code'
               OR lower_k LIKE '%\_code'
               OR lower_k LIKE '%authorization%'
               OR lower_k LIKE '%cookie%'
               OR lower_k LIKE '%private%'
               OR lower_k LIKE '%credential%'
               OR lower_k LIKE '%otp%'
               OR lower_k LIKE '%totp%'
               OR lower_k LIKE '%recovery%'
               OR lower_k LIKE '%signature%'
               OR lower_k IN ('secure_path', 'frontend_admin_path',
                              'key_content', 'cert_content', 'dns_env',
                              'psk', 'auth')
               OR lower_k LIKE '%\_psk'
               OR lower_k LIKE '%\_auth'
               OR lower_k LIKE 'auth\_%'
            THEN
                CONTINUE;
            END IF;
            IF jsonb_typeof(v) = 'string'
               AND (v #>> '{}') LIKE '%PRIVATE KEY-----%'
            THEN
                CONTINUE;
            END IF;
            out_obj := out_obj || jsonb_build_object(
                k, pg_temp.xboard_scrub_audit_jsonb(v));
        END LOOP;
        RETURN out_obj;
    ELSIF jsonb_typeof(val) = 'array' THEN
        out_arr := '[]'::jsonb;
        FOR elem IN SELECT * FROM jsonb_array_elements(val) LOOP
            out_arr := out_arr || jsonb_build_array(
                pg_temp.xboard_scrub_audit_jsonb(elem));
        END LOOP;
        RETURN out_arr;
    ELSE
        RETURN val;
    END IF;
END;
$$;

UPDATE v2_admin_audit_log
SET request_data = pg_temp.xboard_scrub_audit_jsonb(request_data)
WHERE request_data IS NOT NULL
  AND (
       request_data::text LIKE '%key_content%'
    OR request_data::text LIKE '%cert_content%'
    OR request_data::text LIKE '%dns_env%'
    OR request_data::text LIKE '%PRIVATE KEY-----%'
    OR request_data::text LIKE '%"psk"%'
    OR request_data::text LIKE '%"auth"%'
  );

DROP FUNCTION pg_temp.xboard_scrub_audit_jsonb(JSONB);
