-- Admin two-factor authentication (TOTP, RFC 6238) — admin accounts only.
--
-- `v2_admin_two_factor` holds one row per admin: the TOTP secret is stored
-- AES-256-GCM encrypted (never plaintext; key from the
-- `TWO_FACTOR_ENCRYPTION_KEY` env var, see `two_factor` in `crates/core`),
-- `enabled` flips only after the admin confirms a code from their
-- authenticator app. `pending_secret_ciphertext` holds a fresh secret while
-- a (re-)setup is in progress, so starting a new setup never invalidates
-- the currently working secret until the new one is confirmed.
-- `last_used_step` is the anti-replay guard: a TOTP code from an
-- already-used 30s step is rejected even inside its validity window.
-- `v2_admin_two_factor_recovery_codes` holds SHA-256 hashes of the 10
-- one-time recovery codes issued at enable time; each hash is usable once
-- (`used_at` set on consume). Plaintext codes are shown to the admin exactly
-- once and never stored.
CREATE TABLE IF NOT EXISTS v2_admin_two_factor (
    user_id BIGINT PRIMARY KEY REFERENCES v2_user(id) ON DELETE CASCADE,
    secret_ciphertext TEXT,
    pending_secret_ciphertext TEXT,
    enabled BOOLEAN NOT NULL DEFAULT FALSE,
    last_used_step BIGINT NOT NULL DEFAULT -1,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_admin_two_factor_recovery_codes (
    id BIGSERIAL PRIMARY KEY,
    user_id BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    code_hash TEXT NOT NULL,
    used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_admin_two_factor_recovery_codes_user
    ON v2_admin_two_factor_recovery_codes (user_id, used_at);
