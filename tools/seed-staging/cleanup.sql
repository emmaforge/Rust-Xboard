-- xboard-rust staging seed cleanup (see generate_seed.py).
BEGIN;
DO $$ BEGIN IF to_regclass('v2_subscribe_log') IS NOT NULL THEN DELETE FROM v2_subscribe_log WHERE user_id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%'); END IF; END $$;
DO $$ BEGIN IF to_regclass('v2_subscribe_abuse') IS NOT NULL THEN DELETE FROM v2_subscribe_abuse WHERE user_id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%'); END IF; END $$;
DO $$ BEGIN IF to_regclass('v2_user_login_log') IS NOT NULL THEN DELETE FROM v2_user_login_log WHERE user_id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%') OR (user_id IS NULL AND email = 'test99@example.com' AND ip = '203.0.113.34' AND failure_reason = 'account does not exist'); END IF; END $$;
DELETE FROM v2_stat_user WHERE user_id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%');
DELETE FROM v2_stat_server WHERE server_id IN (SELECT id FROM v2_server WHERE (name = 'test-node-japan01' AND host = '203.0.113.11') OR (name = 'test-node-singapore02' AND host = '203.0.113.12') OR (name = 'test-node-usa03' AND host = '203.0.113.13'));
-- v2_stat: intentionally NOT deleted (shared daily aggregates, no seed marker).
DELETE FROM v2_order WHERE trade_no LIKE 'TEST-%' AND user_id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%');
DELETE FROM v2_admin_audit_log WHERE request_data->>'seed' = 'staging-2026-12-08';
DELETE FROM v2_user WHERE id IN (SELECT id FROM v2_user WHERE email ~ '^test(0[1-9]|1[0-9]|20)@example[.]com$' AND remarks LIKE '[test data]%');
DELETE FROM v2_server WHERE (name = 'test-node-japan01' AND host = '203.0.113.11') OR (name = 'test-node-singapore02' AND host = '203.0.113.12') OR (name = 'test-node-usa03' AND host = '203.0.113.13');
DELETE FROM v2_plan WHERE name IN ('test-plan-basic', 'test-plan-standard', 'test-plan-flagship') AND content LIKE '[test data]%';
COMMIT;

SELECT 'cleanup done' AS result;
