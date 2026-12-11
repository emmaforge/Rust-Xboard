-- Telegram Suite (telegram_suite port; admin "Telegram 增强" page). The
-- original plugin is TelegramSuite v1.0.1 ("Telegram 增强套件"), extending
-- the official Telegram Bot: admin /admin commands in private chat, user
-- self-service (/start menu, /account, /nodes, /invite, /tickets, ...),
-- daily check-in with streaks and rewards, day/week/month check-in and
-- traffic leaderboards, periodic jackpot draws, reminders (expiry 7/3/1d,
-- traffic 80%/95%), anomaly alerts, business reports, broadcasts, CSV
-- exports and config backup/restore.
--
-- All eight tables are copied verbatim from the original migration
-- (2026_10_29_000001_create_telegram_suite_tables.php), including its
-- unix-second integer timestamps and its `v2_plugin_telegram_suite_`
-- prefix. No foreign keys on purpose: suite rows must survive user
-- deletion, same as v2_subscribe_log and v2_admin_audit_log.
--
-- v2_plugin_telegram_suite_kv: generic key/value store (admin secondary
-- password hash, heartbeat timestamps, menu-command sync hash, unlock /
-- confirmation / claim state with expiry encoded in the JSON value).
-- v2_plugin_telegram_suite_delivery: deduped notification outbox
-- (dedupe_key unique); channel 'tg' | 'email'; status queued | sending |
-- sent | failed | skipped; attempts counts Bot API / SMTP tries (max 3).
-- v2_plugin_telegram_suite_prefs: per-user reminder preferences
-- (expire_enabled, traffic_enabled, digest_mode), defaults all on / off.
-- v2_plugin_telegram_suite_checkin: one row per user per day
-- (unique user_id + checkin_date); reward_amount is in base units
-- (bytes for traffic, cents for balance), same as the original.
-- v2_plugin_telegram_suite_jackpot: one row per drawn period
-- (unique period_type + period_key); at most one winner per period.
-- v2_plugin_telegram_suite_broadcast: broadcast jobs created from
-- /admin broadcast; the every-minute job advances cursor_user_id in
-- broadcast_batch_size steps until completed.
-- v2_plugin_telegram_suite_report: archived business reports, one row
-- per period (unique period_type + period_key); historical /admin
-- report queries prefer the archived text over recomputation.
-- v2_plugin_telegram_suite_audit: admin-action audit trail (admin
-- password set/change, unlocks, balance/traffic/reset/ban/unban,
-- broadcast/export/backup/restore/commission, check-in and jackpot).
--
-- The original install() also copied legacy TelegramCheckin history from
-- v2_plugin_telegram_checkin. The fork never shipped that plugin and has
-- no such table, so that step is skipped by design (nothing to copy).
CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_kv (
    key VARCHAR(128) PRIMARY KEY,
    value TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_delivery (
    id BIGSERIAL PRIMARY KEY,
    dedupe_key VARCHAR(191) UNIQUE NOT NULL,
    channel VARCHAR(12) NOT NULL,
    recipient VARCHAR(191) NOT NULL,
    kind VARCHAR(64) NOT NULL,
    status VARCHAR(16) NOT NULL,
    reason TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS tg_suite_delivery_kind_created_idx
    ON v2_plugin_telegram_suite_delivery (kind, created_at);
CREATE INDEX IF NOT EXISTS tg_suite_delivery_status_idx
    ON v2_plugin_telegram_suite_delivery (status, created_at);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_prefs (
    user_id BIGINT PRIMARY KEY,
    expire_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    traffic_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    digest_mode VARCHAR(12) NOT NULL DEFAULT 'off',
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_checkin (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL,
    checkin_date CHAR(10) NOT NULL,
    reward_type VARCHAR(20) NOT NULL DEFAULT 'traffic',
    reward_amount BIGINT NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    CONSTRAINT tg_suite_checkin_user_date_unique UNIQUE (user_id, checkin_date)
);
CREATE INDEX IF NOT EXISTS tg_suite_checkin_date_idx
    ON v2_plugin_telegram_suite_checkin (checkin_date);
CREATE INDEX IF NOT EXISTS tg_suite_checkin_user_idx
    ON v2_plugin_telegram_suite_checkin (user_id, checkin_date);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_jackpot (
    id BIGSERIAL PRIMARY KEY,
    period_type VARCHAR(8) NOT NULL,
    period_key VARCHAR(16) NOT NULL,
    user_id BIGINT NOT NULL,
    reward_type VARCHAR(8) NOT NULL,
    reward_amount BIGINT NOT NULL,
    created_at INTEGER NOT NULL,
    CONSTRAINT tg_suite_jackpot_period_unique UNIQUE (period_type, period_key)
);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_broadcast (
    id BIGSERIAL PRIMARY KEY,
    actor_telegram_id BIGINT NOT NULL,
    content TEXT NOT NULL,
    status VARCHAR(16) NOT NULL,
    cursor_user_id BIGINT NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    queued INTEGER NOT NULL DEFAULT 0,
    skipped INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_report (
    id BIGSERIAL PRIMARY KEY,
    period_type VARCHAR(8) NOT NULL,
    period_key VARCHAR(20) NOT NULL,
    content TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    CONSTRAINT tg_suite_report_period_unique UNIQUE (period_type, period_key)
);

CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_audit (
    id BIGSERIAL PRIMARY KEY,
    actor_telegram_id BIGINT,
    action VARCHAR(64) NOT NULL,
    target_user_id BIGINT,
    meta TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS tg_suite_audit_action_created_idx
    ON v2_plugin_telegram_suite_audit (action, created_at);
