-- Telegram Suite: widen INT4 timestamp/counter columns to BIGINT.
--
-- The 20261208000006 migration copied the original plugin's `INTEGER`
-- (INT4) unix-timestamp columns verbatim, but the Rust row structs
-- decode them as i64 (INT8) — sqlx refuses an INT4 -> i64 decode, so
-- every suite list endpoint 500s as soon as a row exists (empty lists
-- worked only because no row was ever decoded).
--
-- Do NOT fix this by editing 06: sqlx checksums applied migrations,
-- and staging already ran 06 — editing it makes the service refuse
-- to start ("previously applied but has been modified"). 06 stays
-- exactly as applied; this follow-up migration does the widening.
-- (Version 08, not 07: another worker's 20261208000007_topup_plan_fk
-- already occupies 07 on staging.)
-- ALTER ... TYPE BIGINT on an already-BIGINT column is a no-op, so
-- this is safe to run on both old and new installs.

ALTER TABLE v2_plugin_telegram_suite_kv
    ALTER COLUMN updated_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_delivery
    ALTER COLUMN attempts TYPE BIGINT,
    ALTER COLUMN created_at TYPE BIGINT,
    ALTER COLUMN updated_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_prefs
    ALTER COLUMN updated_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_checkin
    ALTER COLUMN created_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_jackpot
    ALTER COLUMN created_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_broadcast
    ALTER COLUMN total TYPE BIGINT,
    ALTER COLUMN queued TYPE BIGINT,
    ALTER COLUMN skipped TYPE BIGINT,
    ALTER COLUMN created_at TYPE BIGINT,
    ALTER COLUMN updated_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_report
    ALTER COLUMN created_at TYPE BIGINT;

ALTER TABLE v2_plugin_telegram_suite_audit
    ALTER COLUMN created_at TYPE BIGINT;
