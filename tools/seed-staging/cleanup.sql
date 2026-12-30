-- xboard-rust staging seed cleanup (see generate_seed.py).
BEGIN;
-- Delete this seed run (idempotent; safe to run on its own).
DO $$ BEGIN IF to_regclass('public.v2_subscribe_log') IS NOT NULL THEN DELETE FROM v2_subscribe_log WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%'); END IF; END $$;
DO $$ BEGIN IF to_regclass('public.v2_subscribe_abuse') IS NOT NULL THEN DELETE FROM v2_subscribe_abuse WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%'); END IF; END $$;
DO $$ BEGIN IF to_regclass('public.v2_user_login_log') IS NOT NULL THEN DELETE FROM v2_user_login_log WHERE email LIKE 'test%@example.com' AND (ip LIKE '203.0.113.%' OR ip LIKE '198.51.100.%'); END IF; END $$;
DELETE FROM v2_stat_user WHERE user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%');
DELETE FROM v2_stat_server WHERE server_id IN (SELECT id FROM v2_server WHERE name LIKE 'test-node-%' AND (host LIKE '203.0.113.%' OR host LIKE '198.51.100.%'));
-- v2_stat: intentionally NOT deleted (shared daily aggregates, no seed marker).
DELETE FROM v2_order WHERE trade_no LIKE 'TEST-%' AND user_id IN (SELECT id FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%');
DELETE FROM v2_admin_audit_log WHERE request_data->>'seed' = 'staging-2026-12-08';
DELETE FROM v2_user WHERE email LIKE 'test%@example.com' AND remarks LIKE '[test data]%';
DELETE FROM v2_server WHERE name LIKE 'test-node-%' AND (host LIKE '203.0.113.%' OR host LIKE '198.51.100.%');
DELETE FROM v2_plan WHERE name LIKE 'test-plan-%' AND content LIKE '[test data]%';
COMMIT;

SELECT 'cleanup done' AS result;
