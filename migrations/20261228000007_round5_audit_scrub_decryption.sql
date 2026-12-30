-- Round 5 U1 / D5-M1+M4 (2026-12-29): audit scrub, third pass.
--
-- 00004/00006 mirror sanitize_audit_payload but neither knew the
-- VLESS encryption server private key
-- (protocol_settings.encryption.decryption, exact key match; the
-- paired client-side `encryption` public key stays). Any admin save
-- of an encryption-enabled VLESS node before this fix wrote that
-- private key into v2_admin_audit_log.request_data. Treat such keys
-- as exposed: rotate the node's encryption key pair (operator
-- reminder; this migration only removes the stored copies).
-- passwd/pwd/dsn exact keys are added at the same time.
--
-- D5-M4 fixes vs 00006: the scrub runs ONCE per row (CTE) instead of
-- up to three times, and uri redaction mirrors sanitize_audit_uri
-- fully -- query/fragment dropped, the segment after /api/v1|v2/
-- masked wherever it appears (full URLs included, no ^ anchor), and
-- any remaining >=24-char token-shaped segment masked. For very
-- large audit tables raise MIGRATION_STATEMENT_TIMEOUT_SECS before
-- upgrading (see docs/migration-operations.md).
--
-- Already-clean rows are not rewritten (IS DISTINCT FROM guard).

CREATE OR REPLACE FUNCTION pg_temp.xboard_scrub_audit_jsonb_v3(val JSONB)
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
                              'psk', 'auth', 'decryption',
                              'passwd', 'pwd', 'dsn', 'passphrase',
                              'salt', 'database_url', 'signing_key')
               OR lower_k LIKE '%\_psk'
               OR lower_k LIKE '%\_auth'
               OR lower_k LIKE 'auth\_%'
            THEN
                CONTINUE;
            END IF;
            IF jsonb_typeof(v) = 'string'
               AND (v #>> '{}') LIKE '%PRIVATE KEY%'
            THEN
                CONTINUE;
            END IF;
            out_obj := out_obj || jsonb_build_object(
                k, pg_temp.xboard_scrub_audit_jsonb_v3(v));
        END LOOP;
        RETURN out_obj;
    ELSIF jsonb_typeof(val) = 'array' THEN
        out_arr := '[]'::jsonb;
        FOR elem IN SELECT * FROM jsonb_array_elements(val) LOOP
            -- Round-4 T3: bare PEM string elements are dropped, not
            -- recursed into and returned verbatim (00004 hole).
            IF jsonb_typeof(elem) = 'string'
               AND (elem #>> '{}') LIKE '%PRIVATE KEY%'
            THEN
                CONTINUE;
            END IF;
            out_arr := out_arr || jsonb_build_array(
                pg_temp.xboard_scrub_audit_jsonb_v3(elem));
        END LOOP;
        RETURN out_arr;
    ELSIF jsonb_typeof(val) = 'string'
          AND (val #>> '{}') LIKE '%PRIVATE KEY%' THEN
        RETURN 'null'::jsonb;
    ELSE
        RETURN val;
    END IF;
END;
$$;

CREATE OR REPLACE FUNCTION pg_temp.xboard_scrub_audit_uri_v3(uri TEXT)
RETURNS TEXT
LANGUAGE plpgsql
IMMUTABLE
AS $$
DECLARE
    path TEXT;
    segments TEXT[];
    i INTEGER;
    seg TEXT;
BEGIN
    IF uri IS NULL THEN
        RETURN NULL;
    END IF;
    path := btrim(split_part(split_part(uri, '?', 1), '#', 1));
    segments := string_to_array(path, '/');
    -- Mask the secure_path segment after api/v1|v2 wherever it sits
    -- (leading slash, full URL, or bare path).
    FOR i IN 1 .. coalesce(array_length(segments, 1), 0) - 2 LOOP
        IF segments[i] = 'api'
           AND segments[i + 1] IN ('v1', 'v2')
           AND segments[i + 2] <> ''
           AND segments[i + 2] <> '{secure_path}' THEN
            segments[i + 2] := '{secure_path}';
            EXIT;
        END IF;
    END LOOP;
    FOR i IN 1 .. coalesce(array_length(segments, 1), 0) LOOP
        seg := segments[i];
        IF length(seg) >= 24
           AND seg ~ '^[A-Za-z0-9._-]+$'
           AND seg ~ '[0-9]'
           AND seg ~ '[A-Za-z]' THEN
            segments[i] := '***';
        END IF;
    END LOOP;
    RETURN array_to_string(segments, '/');
END;
$$;


WITH cleaned AS (
    SELECT id,
           pg_temp.xboard_scrub_audit_jsonb_v3(request_data) AS cleaned_data,
           pg_temp.xboard_scrub_audit_uri_v3(uri) AS cleaned_uri
    FROM v2_admin_audit_log
)
UPDATE v2_admin_audit_log AS log
SET request_data = CASE
        WHEN cleaned.cleaned_data = 'null'::jsonb THEN NULL
        ELSE cleaned.cleaned_data
    END,
    uri = cleaned.cleaned_uri
FROM cleaned
WHERE log.id = cleaned.id
  AND ((CASE WHEN cleaned.cleaned_data = 'null'::jsonb THEN NULL
             ELSE cleaned.cleaned_data END)
       IS DISTINCT FROM log.request_data
       OR cleaned.cleaned_uri IS DISTINCT FROM log.uri);

DROP FUNCTION pg_temp.xboard_scrub_audit_jsonb_v3(JSONB);
DROP FUNCTION pg_temp.xboard_scrub_audit_uri_v3(TEXT);
