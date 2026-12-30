-- Round 4 T3 / D4-M2+L10 (2026-12-28): full-table audit scrub.
--
-- 00004 cleaned only rows whose text matched a narrow, case-sensitive
-- pre-screen (key_content / cert_content / dns_env / PRIVATE KEY /
-- "psk" / "auth"). Rows carrying only foo_psk, auth_token,
-- Key_Content (case variant), password/token/secret keys, or a bare
-- PEM string inside an array never entered that UPDATE. 00004 is
-- already applied on staging, so its checksum must not change; this
-- migration re-runs the scrub over the WHOLE table with no
-- pre-screen, with the array-PEM hole closed, and also redacts the
-- uri column (real secure_path segment + query string, matching the
-- {secure_path} shape live writes store -- D4-L10).
--
-- Rows whose payload/uri are already clean are not rewritten
-- (IS DISTINCT FROM guard), so untouched rows keep their exact
-- payload and updated_at.
--
-- NOTE: same backup caveat as 00004 -- pre-fix backups still contain
-- the leaked material; rotate exposed node certificates and treat
-- old backups as secret material.

CREATE OR REPLACE FUNCTION pg_temp.xboard_scrub_audit_jsonb_v2(val JSONB)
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
                k, pg_temp.xboard_scrub_audit_jsonb_v2(v));
        END LOOP;
        RETURN out_obj;
    ELSIF jsonb_typeof(val) = 'array' THEN
        out_arr := '[]'::jsonb;
        FOR elem IN SELECT * FROM jsonb_array_elements(val) LOOP
            -- Round-4 T3: bare PEM string elements are dropped, not
            -- recursed into and returned verbatim (00004 hole).
            IF jsonb_typeof(elem) = 'string'
               AND (elem #>> '{}') LIKE '%PRIVATE KEY-----%'
            THEN
                CONTINUE;
            END IF;
            out_arr := out_arr || jsonb_build_array(
                pg_temp.xboard_scrub_audit_jsonb_v2(elem));
        END LOOP;
        RETURN out_arr;
    ELSIF jsonb_typeof(val) = 'string'
          AND (val #>> '{}') LIKE '%PRIVATE KEY-----%' THEN
        RETURN 'null'::jsonb;
    ELSE
        RETURN val;
    END IF;
END;
$$;

-- request_data: whole table, no marker pre-screen.
UPDATE v2_admin_audit_log
SET request_data = CASE
        WHEN pg_temp.xboard_scrub_audit_jsonb_v2(request_data) = 'null'::jsonb
            THEN NULL
        ELSE pg_temp.xboard_scrub_audit_jsonb_v2(request_data)
    END
WHERE request_data IS NOT NULL
  AND pg_temp.xboard_scrub_audit_jsonb_v2(request_data)
      IS DISTINCT FROM request_data;

DROP FUNCTION pg_temp.xboard_scrub_audit_jsonb_v2(JSONB);

-- uri: drop query/fragment, mask the secure_path segment after
-- /api/v1/ or /api/v2/ (already-masked rows are unchanged).
UPDATE v2_admin_audit_log
SET uri = regexp_replace(
        split_part(split_part(uri, '?', 1), '#', 1),
        '^(/api/v[12]/)[^/]+',
        '\1{secure_path}')
WHERE uri IS DISTINCT FROM regexp_replace(
        split_part(split_part(uri, '?', 1), '#', 1),
        '^(/api/v[12]/)[^/]+',
        '\1{secure_path}');
