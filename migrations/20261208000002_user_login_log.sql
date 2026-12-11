-- User login attempt log (admin "用户登录日志" page).
--
-- One row per login attempt, success and failure alike, recorded from the
-- passport login flow. Passwords are never stored here — failures record
-- only the attempted email and a short failure reason.
-- `user_id` is NULL when the email does not belong to any account.
-- No FK to v2_user on purpose: the log must survive user deletion, same
-- as v2_admin_audit_log.
CREATE TABLE IF NOT EXISTS v2_user_login_log (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT,
    email VARCHAR(255) NOT NULL,
    ip VARCHAR(45),
    user_agent TEXT,
    success BOOLEAN NOT NULL DEFAULT FALSE,
    failure_reason VARCHAR(255),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_user_login_log_user_created
    ON v2_user_login_log (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_user_login_log_created
    ON v2_user_login_log (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_user_login_log_email
    ON v2_user_login_log (email);
