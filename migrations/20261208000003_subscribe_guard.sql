-- Subscription anti-sharing log (SubscriptionGuard port; admin
-- "订阅防共享" page).
--
-- v2_subscribe_log: one row per subscription fetch, success and failure
-- alike. Columns mirror the original Xboard SubscriptionGuard plugin
-- (user_id, ip, ip_region, user_agent, created_at) with three deliberate
-- deviations:
--   * `token` is NOT stored. The original plugin stored the full 32-char
--     subscription token in the log; a token is a credential, so we store
--     only its first 8 characters (`token_prefix`) — enough to correlate a
--     row with a token, useless for impersonation (the remaining 96 bits
--     cannot be brute-forced). All queries filter by user_id/email/ip, the
--     token is never needed.
--   * `client` (e.g. "Clash Meta 1.18.0") is parsed from the User-Agent
--     for display; `user_agent` keeps the raw header (truncated to 500
--     chars, as in the original).
--   * `success` / `failure_reason` record failed fetches (invalid token,
--     banned, expired, quota exhausted); the original only saw
--     authenticated fetches. `user_id` is NULL for unknown tokens.
-- No FK to v2_user on purpose: the log must survive user deletion, same
-- as v2_user_login_log and v2_admin_audit_log.
--
-- v2_subscribe_abuse: one row per user ever flagged (user_id unique),
-- updated in place on each new detection; `ip_list` is the offending IP
-- list (ip + region + pull count) as JSONB, `details` holds the
-- detection context (window, threshold, per-IP stats) as JSONB.
-- `created_at` doubles as the 1-hour no-repeat-punishment marker: while a
-- fresh row exists, the user is not punished again. Unbanning deletes the
-- row, which clears the marker.
CREATE TABLE IF NOT EXISTS v2_subscribe_log (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT,
    ip VARCHAR(45),
    ip_region VARCHAR(255),
    user_agent TEXT,
    client VARCHAR(64),
    token_prefix VARCHAR(8),
    success BOOLEAN NOT NULL DEFAULT TRUE,
    failure_reason VARCHAR(255),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_subscribe_log_user_created
    ON v2_subscribe_log (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_subscribe_log_created
    ON v2_subscribe_log (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_subscribe_log_ip
    ON v2_subscribe_log (ip);

CREATE TABLE IF NOT EXISTS v2_subscribe_abuse (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL UNIQUE,
    unique_ip_count SMALLINT NOT NULL DEFAULT 0,
    ip_list JSONB NOT NULL DEFAULT '[]'::jsonb,
    action_taken VARCHAR(32) NOT NULL DEFAULT '',
    details JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_subscribe_abuse_created
    ON v2_subscribe_abuse (created_at DESC);
