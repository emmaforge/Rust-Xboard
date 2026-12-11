-- Subscription Risk Control (subscription_risk_control v1.0.1 port; admin
-- "订阅风控" page). Faithful port of the original plugin's two migrations
-- (2026_10_28_000001_create_subscription_risk_control_tables +
-- 2026_10_28_000002_add_subscription_risk_cooldowns), adapted to
-- PostgreSQL: the original stores unix-second integers (not timestamps),
-- so `created_at` / `blocked_until` / `first_success_at` / `expires_at` /
-- `rotated_at` / `cancelled_at` are BIGINT unix seconds; `user_id` is
-- BIGINT to match `v2_user.id` (the original uses unsigned int).
--
-- v2_subscription_risk_events: one row per evaluated pull (allow AND deny;
-- the response middleware later finalises allow rows to `failed` when the
-- subscription itself fails). `decision` is 'allow' | 'deny' | 'failed';
-- `reason` is 'ok' | 'unknown_ip' | 'excluded_admin' | 'ua_blacklist' |
-- 'ip_limit' | 'rate_limit' | 'evaluation_error' | 'subscription_failed'.
-- No FK to v2_user on purpose: the log must survive user deletion, same
-- as v2_subscribe_log. No `ip_region` column: the original stores none;
-- the admin page computes the region from the IP at display time.
--
-- v2_subscription_risk_burns: one row per user with an armed
-- burn-after-reading countdown. Only the SHA-256 of the token is stored,
-- never the token itself.
--
-- v2_subscription_risk_blocks: fixed-limit rows (rule 'ip_limit' |
-- 'rate_limit'); a repeat trigger never extends `blocked_until`.

CREATE TABLE IF NOT EXISTS v2_subscription_risk_events (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL,
    ip VARCHAR(128),
    user_agent VARCHAR(512),
    decision VARCHAR(16) NOT NULL,
    reason VARCHAR(32) NOT NULL,
    blocked_until BIGINT,
    response_status SMALLINT,
    created_at BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS src_events_user_decision_time
    ON v2_subscription_risk_events (user_id, decision, created_at);
CREATE INDEX IF NOT EXISTS src_events_user_ip_time
    ON v2_subscription_risk_events (user_id, ip, created_at);
CREATE INDEX IF NOT EXISTS src_events_time
    ON v2_subscription_risk_events (created_at);

CREATE TABLE IF NOT EXISTS v2_subscription_risk_burns (
    user_id BIGINT PRIMARY KEY,
    token_hash VARCHAR(64) NOT NULL,
    first_success_at BIGINT NOT NULL,
    expires_at BIGINT NOT NULL,
    rotated_at BIGINT,
    cancelled_at BIGINT
);
CREATE INDEX IF NOT EXISTS src_burns_expires
    ON v2_subscription_risk_burns (expires_at);

CREATE TABLE IF NOT EXISTS v2_subscription_risk_blocks (
    user_id BIGINT NOT NULL,
    rule VARCHAR(16) NOT NULL,
    triggered_at BIGINT NOT NULL,
    blocked_until BIGINT NOT NULL,
    PRIMARY KEY (user_id, rule)
);
CREATE INDEX IF NOT EXISTS src_blocks_until
    ON v2_subscription_risk_blocks (blocked_until);
