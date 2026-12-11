-- xboard-rust staging seed cleanup (see generate_seed.py).
BEGIN;
-- Delete this seed run (idempotent; safe to run on its own).
DO $$ BEGIN IF to_regclass('public.v2_subscribe_log') IS NOT NULL THEN DELETE FROM v2_subscribe_log WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com'); END IF; END $$;
DO $$ BEGIN IF to_regclass('public.v2_subscribe_abuse') IS NOT NULL THEN DELETE FROM v2_subscribe_abuse WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com'); END IF; END $$;
DO $$ BEGIN IF to_regclass('public.v2_user_login_log') IS NOT NULL THEN DELETE FROM v2_user_login_log WHERE email LIKE 'test%@example.com'; END IF; END $$;
DELETE FROM v2_stat_user WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com');
DELETE FROM v2_stat_server WHERE server_id IN (SELECT id FROM v2_server WHERE name LIKE 'test-node-%');
DELETE FROM v2_stat WHERE record_type = 'd' AND record_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' - INTERVAL '35 days';
DELETE FROM v2_order WHERE trade_no LIKE 'TEST-%';
DELETE FROM v2_admin_audit_log WHERE request_data->>'seed' = 'staging-2026-12-08';
DELETE FROM v2_user WHERE email LIKE 'test%@example.com';
DELETE FROM v2_server WHERE name LIKE 'test-node-%';
DELETE FROM v2_plan WHERE name LIKE 'test-plan-%';
COMMIT;

SELECT 'cleanup done' AS result;
