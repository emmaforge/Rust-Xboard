//! Admin two-factor authentication (TOTP, RFC 6238) — admin accounts only.
//!
//! Standard TOTP: 6 digits, 30-second steps, `otpauth://` QR code plus a
//! manual-entry secret, so any standards-compliant authenticator works
//! (iOS Passwords, Google Authenticator, Microsoft Authenticator, Authy,
//! 1Password, ...). Regular users are never affected.
//!
//! # Global switch
//!
//! The feature is gated by the `admin_two_factor_enabled` setting
//! (default **false**, toggled in Admin → Settings → Security). While the
//! switch is off, setup is refused and login never asks for a code, even
//! for admins who previously enabled 2FA. Once the switch is on, each admin
//! opts in individually from the same settings page.
//!
//! # Disable and re-enable (binding is persistent)
//!
//! Disabling 2FA from the admin's own account is a *soft* disable: the
//! stored secret and all recovery codes are kept, only `enabled` is
//! cleared. Re-enabling later (`reenable`, login password + one current
//! code from the stored secret) reuses the same authenticator binding
//! — no re-scan, and the remaining recovery codes stay valid (fresh
//! codes are issued only when none are left). `setup` + `confirm` on a
//! stored binding re-issues the same QR code (re-scan onto a new
//! device) and likewise keeps the codes. A consequence of this
//! persistence: disabling does NOT void a secret that may have leaked; voiding a compromised secret needs a fresh binding,
//! which the current setup flow deliberately does not create while a
//! stored secret exists.
//!
//! # Secret handling
//!
//! TOTP secrets are stored AES-256-GCM encrypted (`ring::aead`). The 32-byte
//! key comes from the `TWO_FACTOR_ENCRYPTION_KEY` environment variable
//! (base64); when it is missing or malformed every operation that needs the
//! secret fails closed — setup/confirm/verify return a 500 and login falls
//! back to *not* issuing a challenge only when no 2FA record is enabled
//! (an enabled record without a usable key cannot be verified, so login is
//! refused rather than bypassed — see `verify_login_code`).
//! Recovery codes are stored as Argon2id hashes (audit 2026-12-09: the old
//! plain SHA-256 hashes were ~40 bit and offline-brute-forceable). Rows
//! written before the change keep their SHA-256 hash and still verify
//! (dual-format verification in `consume_recovery_code`); new codes are
//! always Argon2id. One use each.
//!
//! # Anti-replay
//!
//! `last_used_step` records the 30s step of the last accepted TOTP code;
//! a code from an already-used step is rejected even inside its ±1-step
//! validity window. Recovery-code consumption is a single atomic
//! `UPDATE ... WHERE used_at IS NULL`, so a code can never be used twice.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use rand::RngExt;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::crypto::password::{hash_password_argon2_async, verify_password_async};
use crate::crypto::{constant_time_eq_str, sha256_hex};
use crate::db::{pg_kv_del, pg_kv_incr_with_ttl};
use crate::error::{AppError, AppResult};
use crate::settings::SettingService;

/// Global feature switch setting key (`Admin → Settings → Security`).
/// Default **false**; while off, the whole 2FA feature is inert.
pub const GLOBAL_SWITCH_KEY: &str = "admin_two_factor_enabled";

/// Environment variable holding the base64-encoded 32-byte AES-256-GCM key
/// used to encrypt stored TOTP secrets. Missing/invalid ⇒ fail closed.
pub const ENCRYPTION_KEY_ENV: &str = "TWO_FACTOR_ENCRYPTION_KEY";

/// TOTP parameters (RFC 6238): 6 digits, 30-second steps.
pub const TOTP_DIGITS: usize = 6;
pub const TOTP_STEP_SECONDS: i64 = 30;
/// Accept codes from the previous, current and next step (clock skew).
pub const TOTP_SKEW_STEPS: i64 = 1;
/// Recovery codes issued at enable time (shown once, single-use each).
pub const RECOVERY_CODE_COUNT: usize = 10;

const SECRET_BYTES_LEN: usize = 20;
const RECOVERY_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const MAX_CONFIRM_ATTEMPTS: i64 = 10;
const MAX_DISABLE_ATTEMPTS: i64 = 10;
const MAX_REENABLE_ATTEMPTS: i64 = 10;
const MAX_UNBIND_ATTEMPTS: i64 = 10;
const MAX_REBIND_ATTEMPTS: i64 = 10;
const MAX_SETUP_ATTEMPTS: i64 = 10;
const MAX_VERIFY_LOGIN_CODE_ATTEMPTS: i64 = 30;
const MAX_GLOBAL_SWITCH_ATTEMPTS: i64 = 10;
const ATTEMPT_TTL_SECS: u64 = 900; // 15-minute window for setup/disable guessing
const CONFIRM_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_CONFIRM_ATTEMPTS_";
const DISABLE_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_DISABLE_ATTEMPTS_";
const REENABLE_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_REENABLE_ATTEMPTS_";
const UNBIND_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_UNBIND_ATTEMPTS_";
const REBIND_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_REBIND_ATTEMPTS_";
const SETUP_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_SETUP_ATTEMPTS_";
const VERIFY_LOGIN_CODE_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_VERIFY_LOGIN_CODE_ATTEMPTS_";
const GLOBAL_SWITCH_ATTEMPTS_KEY_PREFIX: &str = "TWO_FACTOR_GLOBAL_SWITCH_ATTEMPTS_";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// Pure TOTP helpers (RFC 4226 / RFC 6238)
// =============================================================================

/// Generates a fresh 160-bit TOTP secret, base32-encoded without padding
/// (the form authenticator apps expect in `otpauth://` URLs).
pub fn generate_secret() -> String {
    let mut rng = rand::rng();
    let bytes: [u8; SECRET_BYTES_LEN] = rng.random();
    BASE32_NOPAD.encode(&bytes)
}

/// Decodes a base32 secret (padding tolerated) back to raw bytes.
pub fn decode_secret(secret_b32: &str) -> AppResult<Vec<u8>> {
    let normalized = secret_b32.trim().trim_end_matches('=').to_ascii_uppercase();
    BASE32_NOPAD
        .decode(normalized.as_bytes())
        .map_err(|_| AppError::validation("双因素认证密钥格式错误"))
}

/// Computes the 6-digit TOTP code for `secret` at Unix time `unix_secs`.
pub fn totp_code_at(secret: &[u8], unix_secs: i64) -> AppResult<String> {
    let counter = unix_secs.div_euclid(TOTP_STEP_SECONDS);
    let mut mac = Hmac::<Sha1>::new_from_slice(secret)
        .map_err(|_| AppError::Internal(anyhow::anyhow!("HMAC key error")))?;
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    // RFC 4226 dynamic truncation.
    let offset = (hash[hash.len() - 1] & 0x0f) as usize;
    let binary = ((u32::from(hash[offset] & 0x7f) << 24)
        | (u32::from(hash[offset + 1]) << 16)
        | (u32::from(hash[offset + 2]) << 8)
        | u32::from(hash[offset + 3]))
        % 10u32.pow(TOTP_DIGITS as u32);
    Ok(format!("{binary:0width$}", width = TOTP_DIGITS))
}

/// Verifies a 6-digit code against `secret` at `unix_secs`, accepting the
/// previous, current and next 30s step. Returns the matched step on success
/// (for anti-replay bookkeeping), `None` when the code does not match.
pub fn verify_totp_step(secret: &[u8], code: &str, unix_secs: i64) -> AppResult<Option<i64>> {
    let code = code.trim();
    if code.len() != TOTP_DIGITS || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let current_step = unix_secs.div_euclid(TOTP_STEP_SECONDS);
    for delta in -TOTP_SKEW_STEPS..=TOTP_SKEW_STEPS {
        let step = current_step + delta;
        let expected = totp_code_at(secret, step * TOTP_STEP_SECONDS)?;
        if constant_time_eq_str(&expected, code) {
            return Ok(Some(step));
        }
    }
    Ok(None)
}

/// Current Unix time in seconds.
pub fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Builds the `otpauth://` URL shown as a QR code and accepted by every
/// standard authenticator app (incl. iOS Passwords).
pub fn otpauth_url(secret_b32: &str, account: &str, issuer: &str) -> String {
    let label = format!("{}:{}", percent_encode(issuer), percent_encode(account));
    format!(
        "otpauth://totp/{label}?secret={secret_b32}&issuer={}&algorithm=SHA1&digits=6&period=30",
        percent_encode(issuer)
    )
}

/// Minimal percent-encoding for otpauth labels/issuer (RFC 3986 unreserved
/// kept as-is, everything else `%XX`).
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Renders the otpauth URL as an SVG QR code (server-side, no extra
/// frontend dependency; the SVG is embedded by the admin settings page).
pub fn qr_svg(otpauth: &str) -> AppResult<String> {
    let code = qrcode::QrCode::new(otpauth.as_bytes())
        .map_err(|e| AppError::Internal(anyhow::anyhow!("QR encode failed: {e}")))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .min_dimensions(200, 200)
        .build())
}

/// Generates `RECOVERY_CODE_COUNT` printable recovery codes (`XXXX-XXXX`,
/// unambiguous alphabet). Only the SHA-256 hashes are stored.
pub fn generate_recovery_codes() -> Vec<String> {
    let mut rng = rand::rng();
    (0..RECOVERY_CODE_COUNT)
        .map(|_| {
            let chars: String = (0..8)
                .map(|_| {
                    let idx = rng.random_range(0..RECOVERY_CODE_ALPHABET.len());
                    RECOVERY_CODE_ALPHABET[idx] as char
                })
                .collect();
            format!("{}-{}", &chars[..4], &chars[4..])
        })
        .collect()
}

/// Normalizes a recovery code for hashing/comparison (case-insensitive,
/// dash optional).
pub fn normalize_recovery_code(code: &str) -> String {
    code.trim().replace(['-', ' '], "").to_ascii_uppercase()
}

/// Legacy (pre-2026-12-09) recovery-code hash: bare SHA-256 of the
/// normalized code, no salt. Kept ONLY so the recovery codes issued before
/// the Argon2id change keep working — new codes must use
/// [`hash_recovery_code_argon2`]. Verification accepts both formats (see
/// [`verify_recovery_code_hash`]).
pub fn hash_recovery_code(code: &str) -> String {
    sha256_hex(&normalize_recovery_code(code))
}

/// Salted recovery-code hash for newly issued codes: Argon2id PHC string
/// (`$argon2id$v=19$...`, salt embedded). Runs on the blocking pool like
/// password hashing.
pub async fn hash_recovery_code_argon2(code: &str) -> AppResult<String> {
    hash_password_argon2_async(&normalize_recovery_code(code)).await
}

/// Whether a stored recovery-code hash is a modern Argon2id PHC string
/// (as opposed to a legacy 64-hex SHA-256 digest).
pub fn is_argon2_recovery_code_hash(stored_hash: &str) -> bool {
    stored_hash.trim_start().starts_with("$argon2")
}

/// Verifies a normalized recovery code against one stored hash, accepting
/// both the legacy SHA-256 format and the Argon2id PHC format. Pure helper
/// shared by the store implementations so the dual-format rule lives in
/// exactly one place.
pub async fn verify_recovery_code_hash(normalized_code: &str, stored_hash: &str) -> bool {
    if is_argon2_recovery_code_hash(stored_hash) {
        verify_password_async(normalized_code, stored_hash.trim(), None, None)
            .await
            .map(|o| o.valid)
            .unwrap_or(false)
    } else {
        constant_time_eq_str(
            &sha256_hex(normalized_code),
            &stored_hash.trim().to_ascii_lowercase(),
        )
    }
}

// =============================================================================
// Secret encryption (AES-256-GCM, ring)
// =============================================================================

/// Resolves the 32-byte encryption key from `TWO_FACTOR_ENCRYPTION_KEY`
/// (base64). `None` when missing or malformed — callers fail closed.
pub fn resolve_encryption_key() -> Option<[u8; 32]> {
    let raw = std::env::var(ENCRYPTION_KEY_ENV).ok()?;
    let bytes = B64.decode(raw.trim()).ok()?;
    <[u8; 32]>::try_from(bytes).ok()
}

fn encryption_key_or_err(key: &Option<[u8; 32]>) -> AppResult<[u8; 32]> {
    key.ok_or_else(|| {
        AppError::Internal(anyhow::anyhow!(
            "{ENCRYPTION_KEY_ENV} is not configured; two-factor authentication is unavailable"
        ))
    })
}

/// L07: AES-GCM additional authenticated data binding a ciphertext
/// to its owner and purpose, so a secret row copied onto another
/// admin's record (DB write access, restore mix-up) cannot decrypt.
fn secret_aad(user_id: i64) -> Vec<u8> {
    format!("xboard-2fa:v1:user:{user_id}").into_bytes()
}

/// Encrypts a base32 secret: `base64(12-byte nonce || ciphertext+tag)`.
/// Legacy form with empty AAD, kept for tests/fixtures; new bindings
/// use [`encrypt_secret_for_user`].
pub fn encrypt_secret(plaintext_b32: &str, key_bytes: &[u8; 32]) -> AppResult<String> {
    encrypt_secret_with_aad(plaintext_b32, key_bytes, &[])
}

/// L07: encrypt bound to `user_id` via AAD (see [`secret_aad`]).
pub fn encrypt_secret_for_user(
    plaintext_b32: &str,
    key_bytes: &[u8; 32],
    user_id: i64,
) -> AppResult<String> {
    encrypt_secret_with_aad(plaintext_b32, key_bytes, &secret_aad(user_id))
}

fn encrypt_secret_with_aad(
    plaintext_b32: &str,
    key_bytes: &[u8; 32],
    aad: &[u8],
) -> AppResult<String> {
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key_bytes)
            .map_err(|_| AppError::Internal(anyhow::anyhow!("invalid 2FA encryption key")))?,
    );
    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill(&mut nonce_bytes);
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut data = plaintext_b32.as_bytes().to_vec();
    key.seal_in_place_append_tag(nonce, Aad::from(aad), &mut data)
        .map_err(|_| AppError::Internal(anyhow::anyhow!("2FA secret encryption failed")))?;
    let mut out = nonce_bytes.to_vec();
    out.extend_from_slice(&data);
    Ok(B64.encode(out))
}

/// Decrypts a value produced by [`encrypt_secret`] (legacy empty AAD).
pub fn decrypt_secret(ciphertext_b64: &str, key_bytes: &[u8; 32]) -> AppResult<String> {
    decrypt_secret_with_aad(ciphertext_b64, key_bytes, &[])
}

/// L07: decrypts a user-bound ciphertext, falling back to the legacy
/// empty-AAD form so secrets stored before this batch stay readable
/// (compatibility: a legacy binding keeps working; re-binding writes
/// the AAD form. A ciphertext transplanted from another user fails
/// both attempts unless it is itself a legacy row).
pub fn decrypt_secret_for_user(
    ciphertext_b64: &str,
    key_bytes: &[u8; 32],
    user_id: i64,
) -> AppResult<String> {
    decrypt_secret_with_aad(ciphertext_b64, key_bytes, &secret_aad(user_id))
        .or_else(|_| decrypt_secret_with_aad(ciphertext_b64, key_bytes, &[]))
}

fn decrypt_secret_with_aad(
    ciphertext_b64: &str,
    key_bytes: &[u8; 32],
    aad: &[u8],
) -> AppResult<String> {
    let raw = B64
        .decode(ciphertext_b64.trim())
        .map_err(|_| AppError::validation("双因素认证密钥数据损坏"))?;
    if raw.len() < 12 + 16 {
        return Err(AppError::validation("双因素认证密钥数据损坏"));
    }
    let (nonce_bytes, data) = raw.split_at(12);
    let key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key_bytes)
            .map_err(|_| AppError::Internal(anyhow::anyhow!("invalid 2FA encryption key")))?,
    );
    let nonce = Nonce::assume_unique_for_key(
        <[u8; 12]>::try_from(nonce_bytes)
            .map_err(|_| AppError::validation("双因素认证密钥数据损坏"))?,
    );
    let mut data = data.to_vec();
    let plain = key
        .open_in_place(nonce, Aad::from(aad), &mut data)
        .map_err(|_| AppError::validation("双因素认证密钥无法解密"))?;
    String::from_utf8(plain.to_vec()).map_err(|_| AppError::validation("双因素认证密钥数据损坏"))
}

// =============================================================================
// Storage abstraction
// =============================================================================

/// One row of `v2_admin_two_factor` (secret material stays in the store).
#[derive(Debug, Clone)]
pub struct TwoFactorRecord {
    pub user_id: i64,
    pub enabled: bool,
    pub last_used_step: i64,
    pub has_pending: bool,
}

/// Stored password material for the disable-flow re-check:
/// `(password_hash, password_algo, password_salt)`.
pub type PasswordHashParts = (String, Option<String>, Option<String>);

/// L06: a pending 2FA setup expires after 10 minutes
/// (`pending_created_at`, added by migration 20261228000002 -- the
/// applied 20261208000010 is untouched). Confirming an expired
/// pending is refused; the admin re-runs setup.
pub const PENDING_SETUP_TTL_SECS: i64 = 600;

pub trait TwoFactorStore: Send + Sync {
    fn get_record(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<TwoFactorRecord>>>;
    /// Whether ANY admin currently has an enabled 2FA binding (R-L3:
    /// switching the global switch off drops everyone's second factor,
    /// so it needs a code whenever anyone's binding is enabled — not
    /// just when the caller's own binding is enabled).
    fn any_enabled_binding_exists(&self) -> BoxFuture<'_, AppResult<bool>>;
    fn get_secret_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>>;
    fn get_pending_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>>;
    fn upsert_pending(
        &self,
        user_id: i64,
        pending_ciphertext: &str,
    ) -> BoxFuture<'_, AppResult<()>>;
    /// Atomically swaps a confirmed pending secret in, enables 2FA, records
    /// the used TOTP step and replaces recovery codes. Returns `false` when
    /// there is no pending setup to confirm. `expected_pending` is the exact
    /// pending ciphertext the caller verified the code against — the swap
    /// only happens when the pending still equals it, so a concurrent
    /// `setup`/`rebind_start` can never smuggle an unverified secret in
    /// (TOCTOU, audit pass 2 L-2). The swap also requires the used step to
    /// be newer than `last_used_step` (R-L2): `last_used_step` is monotonic
    /// and a confirm must never push it backwards.
    fn confirm_enable(
        &self,
        user_id: i64,
        used_step: i64,
        recovery_code_hashes: &[String],
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>>;
    /// Like [`Self::confirm_enable`], but keeps the existing recovery codes
    /// untouched (used when re-enabling a previously bound secret that
    /// still has unused codes). Returns `false` when there is no pending
    /// setup to confirm. Same `expected_pending` TOCTOU guard.
    fn confirm_enable_keep_codes(
        &self,
        user_id: i64,
        used_step: i64,
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>>;
    /// Re-enables a soft-disabled binding: sets `enabled = TRUE`, clears
    /// any pending setup and records the used TOTP step. Only succeeds
    /// when a stored secret exists, the binding is currently disabled, and
    /// the step is newer than `last_used_step` (anti-replay, audit pass 2
    /// L-1). Returns `false` otherwise.
    fn reenable(&self, user_id: i64, used_step: i64) -> BoxFuture<'_, AppResult<bool>>;
    /// Atomically records a used TOTP step; returns `false` when the step
    /// was already used (replay). The caller owns the `enabled` check:
    /// `verify_login_code` only claims for enabled bindings, while
    /// `setup()` deliberately claims the viewing code of a soft-disabled
    /// binding (R2-L8), so this method itself must not filter on
    /// `enabled`.
    fn claim_step(&self, user_id: i64, step: i64) -> BoxFuture<'_, AppResult<bool>>;
    /// Soft-disables 2FA: clears `enabled` (and any pending setup) but
    /// keeps the stored secret and all recovery codes, so a later
    /// re-enable reuses the same binding.
    fn soft_disable(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>>;
    /// Deletes the binding ENTIRELY: the stored secret, any pending
    /// setup and all recovery codes. Used by `unbind` — unlike
    /// `soft_disable`, nothing is kept, so the admin starts completely
    /// fresh (a later setup issues a brand-new secret and fresh codes).
    fn delete_binding(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>>;
    /// Atomically consumes one unused recovery code, given the NORMALIZED
    /// plaintext code. Verifies against both legacy SHA-256 hashes and
    /// Argon2id PHC hashes (see `verify_recovery_code_hash`). Returns
    /// `false` when no unused code matches.
    fn consume_recovery_code(
        &self,
        user_id: i64,
        normalized_code: &str,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn count_unused_recovery_codes(&self, user_id: i64) -> BoxFuture<'_, AppResult<i64>>;
    /// Returns `(password_hash, password_algo, password_salt)` for the
    /// disable-flow password re-check.
    fn get_user_password(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PasswordHashParts>>>;
    fn incr_attempts(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>>;
    fn clear_attempts(&self, key: &str) -> BoxFuture<'_, AppResult<()>>;
}

/// PostgreSQL implementation of [`TwoFactorStore`].
#[derive(Debug, Clone)]
pub struct PgTwoFactorStore {
    pool: PgPool,
}

impl PgTwoFactorStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl TwoFactorStore for PgTwoFactorStore {
    fn get_record(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<TwoFactorRecord>>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let row: Option<(bool, i64, Option<String>)> = sqlx::query_as(
                "SELECT enabled, last_used_step, \
                 CASE WHEN pending_created_at > NOW() - make_interval(secs => $2) \
                      THEN pending_secret_ciphertext END \
                 FROM v2_admin_two_factor WHERE user_id = $1",
            )
            .bind(user_id)
            .bind(PENDING_SETUP_TTL_SECS as f64)
            .fetch_optional(&pool)
            .await?;
            Ok(
                row.map(|(enabled, last_used_step, pending)| TwoFactorRecord {
                    user_id,
                    enabled,
                    last_used_step,
                    has_pending: pending.is_some(),
                }),
            )
        })
    }

    fn any_enabled_binding_exists(&self) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_admin_two_factor WHERE enabled = TRUE)",
            )
            .fetch_one(&pool)
            .await?;
            Ok(exists)
        })
    }

    fn get_secret_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let row: Option<(Option<String>,)> = sqlx::query_as(
                "SELECT secret_ciphertext FROM v2_admin_two_factor WHERE user_id = $1",
            )
            .bind(user_id)
            .fetch_optional(&pool)
            .await?;
            Ok(row.and_then(|(v,)| v))
        })
    }

    fn get_pending_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            // L06: expired pending setups read as absent.
            let row: Option<(Option<String>,)> = sqlx::query_as(
                "SELECT pending_secret_ciphertext FROM v2_admin_two_factor \
                 WHERE user_id = $1 \
                   AND pending_created_at > NOW() - make_interval(secs => $2)",
            )
            .bind(user_id)
            .bind(PENDING_SETUP_TTL_SECS as f64)
            .fetch_optional(&pool)
            .await?;
            Ok(row.and_then(|(v,)| v))
        })
    }

    fn upsert_pending(
        &self,
        user_id: i64,
        pending_ciphertext: &str,
    ) -> BoxFuture<'_, AppResult<()>> {
        let pool = self.pool.clone();
        let pending = pending_ciphertext.to_string();
        Box::pin(async move {
            sqlx::query(
                "INSERT INTO v2_admin_two_factor \
                     (user_id, pending_secret_ciphertext, pending_created_at) \
                 VALUES ($1, $2, NOW()) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                 pending_secret_ciphertext = EXCLUDED.pending_secret_ciphertext, \
                 pending_created_at = NOW(), updated_at = NOW()",
            )
            .bind(user_id)
            .bind(pending)
            .execute(&pool)
            .await?;
            Ok(())
        })
    }

    fn confirm_enable(
        &self,
        user_id: i64,
        used_step: i64,
        recovery_code_hashes: &[String],
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        let hashes = recovery_code_hashes.to_vec();
        let expected = expected_pending.to_string();
        Box::pin(async move {
            let mut tx = pool.begin().await?;
            let swapped: Option<(i64,)> = sqlx::query_as(
                "UPDATE v2_admin_two_factor SET \
                 secret_ciphertext = pending_secret_ciphertext, \
                 pending_secret_ciphertext = NULL, pending_created_at = NULL, \
                 enabled = TRUE, last_used_step = $2, updated_at = NOW() \
                 WHERE user_id = $1 AND pending_secret_ciphertext = $3 \
                 AND pending_created_at > NOW() - make_interval(secs => $4) \
                 AND last_used_step < $2 \
                 RETURNING user_id",
            )
            .bind(user_id)
            .bind(used_step)
            .bind(expected)
            .bind(PENDING_SETUP_TTL_SECS as f64)
            .fetch_optional(&mut *tx)
            .await?;
            if swapped.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            sqlx::query("DELETE FROM v2_admin_two_factor_recovery_codes WHERE user_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
            for hash in &hashes {
                sqlx::query(
                    "INSERT INTO v2_admin_two_factor_recovery_codes (user_id, code_hash) \
                     VALUES ($1, $2)",
                )
                .bind(user_id)
                .bind(hash)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    fn confirm_enable_keep_codes(
        &self,
        user_id: i64,
        used_step: i64,
        expected_pending: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        let expected = expected_pending.to_string();
        Box::pin(async move {
            let swapped: Option<(i64,)> = sqlx::query_as(
                "UPDATE v2_admin_two_factor SET \
                 secret_ciphertext = pending_secret_ciphertext, \
                 pending_secret_ciphertext = NULL, pending_created_at = NULL, \
                 enabled = TRUE, last_used_step = $2, updated_at = NOW() \
                 WHERE user_id = $1 AND pending_secret_ciphertext = $3 \
                 AND pending_created_at > NOW() - make_interval(secs => $4) \
                 AND last_used_step < $2 \
                 RETURNING user_id",
            )
            .bind(user_id)
            .bind(used_step)
            .bind(expected)
            .bind(PENDING_SETUP_TTL_SECS as f64)
            .fetch_optional(&pool)
            .await?;
            Ok(swapped.is_some())
        })
    }

    fn reenable(&self, user_id: i64, used_step: i64) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let reenabled: Option<(i64,)> = sqlx::query_as(
                "UPDATE v2_admin_two_factor SET enabled = TRUE, \
                 pending_secret_ciphertext = NULL, pending_created_at = NULL, \
                 last_used_step = $2, \
                 updated_at = NOW() \
                 WHERE user_id = $1 AND enabled = FALSE \
                 AND secret_ciphertext IS NOT NULL \
                 AND last_used_step < $2 \
                 RETURNING user_id",
            )
            .bind(user_id)
            .bind(used_step)
            .fetch_optional(&pool)
            .await?;
            Ok(reenabled.is_some())
        })
    }

    fn claim_step(&self, user_id: i64, step: i64) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            // R2-L8: no `enabled = TRUE` guard here — the caller owns
            // the enabled check. `verify_login_code` only calls this
            // for enabled bindings, while `setup()` deliberately
            // claims the viewing code of a SOFT-DISABLED binding so
            // the same code cannot be reused for `confirm()`.
            let res = sqlx::query(
                "UPDATE v2_admin_two_factor SET last_used_step = $2, updated_at = NOW() \
                 WHERE user_id = $1 AND last_used_step < $2",
            )
            .bind(user_id)
            .bind(step)
            .execute(&pool)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn soft_disable(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            sqlx::query(
                "UPDATE v2_admin_two_factor SET enabled = FALSE, \
                 pending_secret_ciphertext = NULL, pending_created_at = NULL, \
                 updated_at = NOW() \
                 WHERE user_id = $1",
            )
            .bind(user_id)
            .execute(&pool)
            .await?;
            Ok(())
        })
    }

    fn delete_binding(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            // One transaction: the row and its recovery codes must go
            // together — a half-deleted binding (secret gone, codes
            // left, or vice versa) must never be observable.
            let mut tx = pool.begin().await?;
            sqlx::query("DELETE FROM v2_admin_two_factor_recovery_codes WHERE user_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM v2_admin_two_factor WHERE user_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn consume_recovery_code(
        &self,
        user_id: i64,
        normalized_code: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let pool = self.pool.clone();
        let code = normalized_code.to_string();
        Box::pin(async move {
            // Dual-format verification (legacy SHA-256 rows + Argon2id rows):
            // fetch the unused hashes, verify in Rust, then atomically burn
            // exactly the matched row (`used_at IS NULL` guard, so a racing
            // second consume of the same code fails).
            let candidates: Vec<(i64, String)> = sqlx::query_as(
                "SELECT id, code_hash FROM v2_admin_two_factor_recovery_codes \
                 WHERE user_id = $1 AND used_at IS NULL",
            )
            .bind(user_id)
            .fetch_all(&pool)
            .await?;
            for (id, stored_hash) in &candidates {
                if verify_recovery_code_hash(&code, stored_hash).await {
                    let res = sqlx::query(
                        "UPDATE v2_admin_two_factor_recovery_codes SET used_at = NOW() \
                         WHERE id = $1 AND used_at IS NULL",
                    )
                    .bind(id)
                    .execute(&pool)
                    .await?;
                    return Ok(res.rows_affected() > 0);
                }
            }
            Ok(false)
        })
    }

    fn count_unused_recovery_codes(&self, user_id: i64) -> BoxFuture<'_, AppResult<i64>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM v2_admin_two_factor_recovery_codes \
                 WHERE user_id = $1 AND used_at IS NULL",
            )
            .bind(user_id)
            .fetch_one(&pool)
            .await?;
            Ok(n)
        })
    }

    fn get_user_password(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PasswordHashParts>>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let row: Option<PasswordHashParts> = sqlx::query_as(
                "SELECT password, password_algo, password_salt FROM v2_user WHERE id = $1",
            )
            .bind(user_id)
            .fetch_optional(&pool)
            .await?;
            Ok(row)
        })
    }

    fn incr_attempts(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
        let pool = self.pool.clone();
        let key = key.to_string();
        Box::pin(async move { pg_kv_incr_with_ttl(&pool, &key, ttl_secs).await })
    }

    fn clear_attempts(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
        let pool = self.pool.clone();
        let key = key.to_string();
        Box::pin(async move { pg_kv_del(&pool, &key).await })
    }
}

// =============================================================================
// Service
// =============================================================================

/// Two-factor status for one admin (admin settings page).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorStatus {
    /// Global feature switch (`admin_two_factor_enabled`).
    pub globally_enabled: bool,
    /// This admin has confirmed 2FA.
    pub enabled: bool,
    /// A setup is in progress (QR shown, not yet confirmed).
    pub has_pending: bool,
    /// This admin has a stored secret from an earlier binding, even if
    /// currently disabled (soft-disabled bindings can be re-enabled
    /// without a re-scan).
    pub has_binding: bool,
    /// Unused recovery codes remaining.
    pub unused_recovery_codes: i64,
}

/// Setup or rebind response with an otpauth URL, SVG QR code, and manual-entry secret.
/// Setup can return an existing binding after password and current-code verification.
/// Rebind returns a new pending secret.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorSetupResponse {
    pub otpauth_url: String,
    pub qr_svg: String,
    pub secret: String,
}

/// Two-factor authentication service (admin accounts only).
#[derive(Clone)]
pub struct TwoFactorService {
    store: Arc<dyn TwoFactorStore>,
    settings: SettingService,
    enc_key: Option<[u8; 32]>,
}

impl TwoFactorService {
    pub fn new(
        store: Arc<dyn TwoFactorStore>,
        settings: SettingService,
        enc_key: Option<[u8; 32]>,
    ) -> Self {
        Self {
            store,
            settings,
            enc_key,
        }
    }

    /// Production constructor: encryption key resolved from the environment.
    pub fn from_pg(pool: PgPool, settings: SettingService) -> Self {
        Self::new(
            Arc::new(PgTwoFactorStore::new(pool)),
            settings,
            resolve_encryption_key(),
        )
    }

    /// Global feature switch (`admin_two_factor_enabled`, default false).
    pub async fn globally_enabled(&self) -> AppResult<bool> {
        self.settings.get_bool(GLOBAL_SWITCH_KEY, false).await
    }

    fn confirm_attempts_key(admin_id: i64) -> String {
        format!("{CONFIRM_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    fn disable_attempts_key(admin_id: i64) -> String {
        format!("{DISABLE_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    fn reenable_attempts_key(admin_id: i64) -> String {
        format!("{REENABLE_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    fn unbind_attempts_key(admin_id: i64) -> String {
        format!("{UNBIND_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    fn rebind_attempts_key(admin_id: i64) -> String {
        format!("{REBIND_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    fn setup_attempts_key(admin_id: i64) -> String {
        format!("{SETUP_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    /// Attempt-counter key for one kind of login-code guess. TOTP and
    /// recovery codes use separate budgets (AM-L2): exhausting the
    /// TOTP budget must never block the recovery-code escape hatch
    /// (lost phone, clock skew), and vice versa.
    fn verify_login_code_attempts_key(admin_id: i64, kind: &str) -> String {
        format!("{VERIFY_LOGIN_CODE_ATTEMPTS_KEY_PREFIX}{kind}_{admin_id}")
    }

    fn step_up_attempts_key(admin_id: i64) -> String {
        format!("two_factor:step_up_attempts:{admin_id}")
    }

    fn global_switch_attempts_key(admin_id: i64) -> String {
        format!("{GLOBAL_SWITCH_ATTEMPTS_KEY_PREFIX}{admin_id}")
    }

    async fn check_attempts(&self, key: &str, max: i64) -> AppResult<()> {
        let n = self.store.incr_attempts(key, ATTEMPT_TTL_SECS).await?;
        if n > max {
            return Err(AppError::TooManyRequests(
                "验证尝试过于频繁，请稍后再试".to_string(),
            ));
        }
        Ok(())
    }

    pub async fn status(&self, admin_id: i64) -> AppResult<TwoFactorStatus> {
        let globally_enabled = self.globally_enabled().await?;
        let record = self.store.get_record(admin_id).await?;
        let has_binding = self.store.get_secret_ciphertext(admin_id).await?.is_some();
        let unused = match &record {
            Some(_) => self.store.count_unused_recovery_codes(admin_id).await?,
            None => 0,
        };
        Ok(TwoFactorStatus {
            globally_enabled,
            enabled: record.as_ref().is_some_and(|r| r.enabled),
            has_pending: record.as_ref().is_some_and(|r| r.has_pending),
            has_binding,
            unused_recovery_codes: unused,
        })
    }

    /// Starts (or restarts) setup. If this admin has bound a secret
    /// before, the stored secret is reused — the QR code and manual
    /// secret are the same as the original binding, so the authenticator
    /// app keeps working without a re-scan. Only an admin who never
    /// bound a secret gets a fresh one. The working secret, if any,
    /// keeps working until confirm. Requires the global switch.
    ///
    /// Audit pass 2 H-2 / pass 1 M1, completed by regression audit
    /// R-M3 / R-L3: re-issuing a secret ALWAYS requires re-authentication
    /// now. A first-time setup needs the admin's password (a stolen
    /// session alone must not be able to bind the attacker's authenticator
    /// and lock the real admin out); a stored binding needs the password,
    /// plus the current TOTP code — while enabled, or while soft-disabled
    /// (the authenticator still holds that secret, so a code from it is
    /// available; the password+code `reenable` path is the only way to
    /// turn a soft-disabled binding back on — the old code-only shortcut
    /// was removed).
    pub async fn setup(
        &self,
        admin_id: i64,
        account: &str,
        issuer: &str,
        password: Option<&str>,
        code: Option<&str>,
    ) -> AppResult<TwoFactorSetupResponse> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        let key = encryption_key_or_err(&self.enc_key)?;
        let secret = match self.store.get_secret_ciphertext(admin_id).await? {
            Some(ciphertext) => {
                self.check_attempts(&Self::setup_attempts_key(admin_id), MAX_SETUP_ATTEMPTS)
                    .await?;
                let record = self.store.get_record(admin_id).await?;
                let enabled = record.as_ref().is_some_and(|r| r.enabled);
                let Some(pw) = password.filter(|s| !s.trim().is_empty()) else {
                    return Err(AppError::business(
                        400,
                        400003,
                        "已有双因素绑定，查看密钥前需要密码确认",
                    ));
                };
                if !self.check_password(admin_id, pw).await? {
                    return Err(AppError::business(400, 400003, "密码或验证码错误"));
                }
                // The stored secret is decrypted once for both branches
                // below (the enabled branch re-verifies through
                // `verify_login_code`, which decrypts again).
                let secret = decrypt_secret_for_user(&ciphertext, &key, admin_id)?;
                if enabled {
                    let Some(c) = code.filter(|s| !s.trim().is_empty()) else {
                        return Err(AppError::business(
                            400,
                            400003,
                            "双因素已启用，查看密钥前需要当前验证码",
                        ));
                    };
                    if !self.verify_login_code(admin_id, c).await? {
                        return Err(AppError::business(400, 400003, "密码或验证码错误"));
                    }
                } else {
                    // R-L3: a soft-disabled binding must not be re-issued
                    // on password alone — the code from the stored secret
                    // is the second factor that proves the requester still
                    // holds the authenticator.
                    let Some(c) = code.filter(|s| !s.trim().is_empty()) else {
                        return Err(AppError::business(
                            400,
                            400003,
                            "绑定未启用，查看密钥前需要当前验证码",
                        ));
                    };
                    let secret_bytes = decode_secret(&secret)?;
                    let Some(step) = verify_totp_step(&secret_bytes, c, now_unix_secs())? else {
                        return Err(AppError::business(400, 400003, "密码或验证码错误"));
                    };
                    if record.as_ref().is_some_and(|r| step <= r.last_used_step) {
                        return Err(AppError::business(400, 400003, "密码或验证码错误"));
                    }
                    // R2-L8: consume the viewing code, like the enabled
                    // branch does through `verify_login_code`. Without
                    // this the same code could be reused for `confirm()`
                    // in the same window; after claiming, confirm needs
                    // the next code, exactly as on the enabled path.
                    if !self.store.claim_step(admin_id, step).await? {
                        return Err(AppError::business(400, 400003, "密码或验证码错误"));
                    }
                }
                // Reuse the stored binding: the same ciphertext becomes
                // pending (no need to decrypt and re-encrypt it).
                self.store.upsert_pending(admin_id, &ciphertext).await?;
                self.store
                    .clear_attempts(&Self::setup_attempts_key(admin_id))
                    .await?;
                secret
            }
            None => {
                // R-L9: first-time setup is rate-limited like re-issue, so
                // a stolen session cannot spam `setup` to overwrite
                // another in-flight registration's pending secret.
                self.check_attempts(&Self::setup_attempts_key(admin_id), MAX_SETUP_ATTEMPTS)
                    .await?;
                // R-M3: a never-bound admin needs the password too (T-5:
                // no bootstrap flow calls `setup()` — admins always set
                // 2FA from the settings page after logging in, so no
                // password-less bootstrap exception is needed).
                let Some(pw) = password.filter(|s| !s.trim().is_empty()) else {
                    return Err(AppError::business(
                        400,
                        400003,
                        "首次设置双因素认证需要密码确认",
                    ));
                };
                if !self.check_password(admin_id, pw).await? {
                    return Err(AppError::business(400, 400003, "密码或验证码错误"));
                }
                let secret = generate_secret();
                let ciphertext = encrypt_secret_for_user(&secret, &key, admin_id)?;
                self.store.upsert_pending(admin_id, &ciphertext).await?;
                self.store
                    .clear_attempts(&Self::setup_attempts_key(admin_id))
                    .await?;
                secret
            }
        };
        self.store
            .clear_attempts(&Self::confirm_attempts_key(admin_id))
            .await?;
        let otpauth = otpauth_url(&secret, account, issuer);
        let svg = qr_svg(&otpauth)?;
        Ok(TwoFactorSetupResponse {
            otpauth_url: otpauth,
            qr_svg: svg,
            secret,
        })
    }

    /// R2-L8: `confirm_enable` returns false both when the pending
    /// secret no longer matches and when a concurrent confirm already
    /// claimed this step. The two cases need different guidance: a
    /// claimed step means the binding was just enabled by the other
    /// confirm and the admin only needs a fresh code from the
    /// authenticator; a pending mismatch means the QR must be
    /// regenerated. (The pre-check above already rejects steps at or
    /// below `last_used_step`, so reaching here with `last_used_step
    /// >= step` means a concurrent confirm won between the check and
    /// the atomic `UPDATE`.)
    async fn confirm_enable_failed_error(&self, admin_id: i64, step: i64) -> AppError {
        match self.store.get_record(admin_id).await {
            Ok(Some(record)) if record.last_used_step >= step => AppError::business(
                400,
                400003,
                "该验证码已被另一路确认使用，请使用验证器上的下一枚新码",
            ),
            _ => AppError::validation("请先生成双因素认证密钥"),
        }
    }

    /// Confirms a pending setup with one TOTP code from the secret.
    /// On success enables 2FA. Recovery codes: when the admin still has
    /// unused codes from an earlier binding they are kept and an empty
    /// list is returned; only when none are left are 10 fresh codes
    /// generated and returned (shown once — the caller must display
    /// them; they are never returned again).
    pub async fn confirm(
        &self,
        admin_id: i64,
        code: &str,
        password: Option<&str>,
    ) -> AppResult<Vec<String>> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        self.check_attempts(&Self::confirm_attempts_key(admin_id), MAX_CONFIRM_ATTEMPTS)
            .await?;
        // L06: confirm re-checks the login password (setup already
        // required it, but a pending secret could otherwise be
        // confirmed by whoever holds the session + authenticator
        // within the pending TTL window).
        let Some(pw) = password.filter(|s| !s.trim().is_empty()) else {
            return Err(AppError::business(
                400,
                400003,
                "确认双因素认证需要密码确认",
            ));
        };
        if !self.check_password(admin_id, pw).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        let key = encryption_key_or_err(&self.enc_key)?;
        let Some(pending) = self.store.get_pending_ciphertext(admin_id).await? else {
            return Err(AppError::validation(
                "双因素认证密钥不存在或已过期（10 分钟），请重新生成",
            ));
        };
        let secret_b32 = decrypt_secret_for_user(&pending, &key, admin_id)?;
        let secret = decode_secret(&secret_b32)?;
        let Some(step) = verify_totp_step(&secret, code, now_unix_secs())? else {
            return Err(AppError::business(400, 400003, "验证码错误"));
        };
        // R-L2: the confirming step must be newer than `last_used_step`
        // — the same anti-replay bar as login (`verify_login_code`) and
        // re-enable. Without this, a code from the previous window could
        // confirm a setup and push the counter backwards, reviving an
        // already-used code for login replay. (No record yet on a first
        // setup: nothing to compare against.)
        if let Some(record) = self.store.get_record(admin_id).await?
            && step <= record.last_used_step
        {
            return Err(AppError::business(400, 400003, "验证码错误"));
        }
        // Re-enabling a previously bound secret keeps its remaining
        // recovery codes: the pending secret is byte-identical to the
        // stored one only on the re-enable path (setup reuses the stored
        // ciphertext verbatim). A fresh binding — first setup, or a
        // re-bind — always has a different pending ciphertext and gets
        // fresh codes; so does a re-enable whose codes are all used up.
        let reuse_binding =
            self.store.get_secret_ciphertext(admin_id).await?.as_deref() == Some(pending.as_str());
        if reuse_binding && self.store.count_unused_recovery_codes(admin_id).await? > 0 {
            let confirmed = self
                .store
                .confirm_enable_keep_codes(admin_id, step, &pending)
                .await?;
            if !confirmed {
                return Err(self.confirm_enable_failed_error(admin_id, step).await);
            }
            self.store
                .clear_attempts(&Self::confirm_attempts_key(admin_id))
                .await?;
            return Ok(Vec::new());
        }
        let codes = generate_recovery_codes();
        // New codes are stored as salted Argon2id hashes (audit pass 1 M4);
        // legacy SHA-256 rows keep verifying through `consume_recovery_code`.
        let mut hashes = Vec::with_capacity(codes.len());
        for code in &codes {
            hashes.push(hash_recovery_code_argon2(code).await?);
        }
        let confirmed = self
            .store
            .confirm_enable(admin_id, step, &hashes, &pending)
            .await?;
        if !confirmed {
            return Err(self.confirm_enable_failed_error(admin_id, step).await);
        }
        self.store
            .clear_attempts(&Self::confirm_attempts_key(admin_id))
            .await?;
        Ok(codes)
    }

    /// Verifies one TOTP code *or* recovery code for login / disable flows.
    /// TOTP codes are anti-replay guarded by `last_used_step`; recovery
    /// codes are consumed atomically. Returns `true` on success.
    /// When the encryption key is unusable, verification fails closed
    /// (returns `false`) — login is refused rather than bypassed.
    ///
    /// Audit pass 1 L4 / pass 2 L-3: the recovery-code path now has its own
    /// defences instead of relying on the caller — the global switch must
    /// be on, the binding must be enabled (a disabled binding can no longer
    /// burn a code, and a recovery code can never re-enable anything by
    /// itself), and recovery guesses are rate-limited here (30 per 15 min
    /// per admin) on top of the callers' own limits.
    pub async fn verify_login_code(&self, admin_id: i64, code: &str) -> AppResult<bool> {
        let code = code.trim();
        if code.is_empty() {
            return Ok(false);
        }
        if !self.globally_enabled().await? {
            return Ok(false);
        }
        // Recovery codes are `XXXX-XXXX` (8 letters/digits); TOTP is 6 digits.
        let looks_like_recovery =
            code.len() != TOTP_DIGITS || !code.bytes().all(|b| b.is_ascii_digit());
        if looks_like_recovery {
            self.check_attempts(
                &Self::verify_login_code_attempts_key(admin_id, "recovery"),
                MAX_VERIFY_LOGIN_CODE_ATTEMPTS,
            )
            .await?;
            let record = self.store.get_record(admin_id).await?;
            let Some(_record) = record.filter(|r| r.enabled) else {
                // Disabled (or never bound): do not burn a code.
                return Ok(false);
            };
            let normalized = normalize_recovery_code(code);
            let ok = self
                .store
                .consume_recovery_code(admin_id, &normalized)
                .await?;
            if ok {
                self.store
                    .clear_attempts(&Self::verify_login_code_attempts_key(admin_id, "recovery"))
                    .await?;
            }
            return Ok(ok);
        }
        // AI-L3: the TOTP branch is rate-limited the same way as the
        // recovery-code branch above (30 per 15 min per admin). Without
        // this, a password holder could mint unlimited fresh challenges
        // (5 guesses each) by re-logging in.
        self.check_attempts(
            &Self::verify_login_code_attempts_key(admin_id, "totp"),
            MAX_VERIFY_LOGIN_CODE_ATTEMPTS,
        )
        .await?;
        let Some(key) = self.enc_key else {
            return Ok(false);
        };
        let record = self.store.get_record(admin_id).await?;
        let Some(record) = record.filter(|r| r.enabled) else {
            return Ok(false);
        };
        if code.len() != TOTP_DIGITS {
            return Ok(false);
        }
        let Some(ciphertext) = self.store.get_secret_ciphertext(admin_id).await? else {
            return Ok(false);
        };
        let secret_b32 = match decrypt_secret_for_user(&ciphertext, &key, admin_id) {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        let secret = match decode_secret(&secret_b32) {
            Ok(s) => s,
            Err(_) => return Ok(false),
        };
        let now = now_unix_secs();
        let Some(step) = verify_totp_step(&secret, code, now)? else {
            return Ok(false);
        };
        if step <= record.last_used_step {
            return Ok(false);
        }
        let claimed = self.store.claim_step(admin_id, step).await?;
        if claimed {
            self.store
                .clear_attempts(&Self::verify_login_code_attempts_key(admin_id, "totp"))
                .await?;
        }
        Ok(claimed)
    }

    /// Whether this admin has 2FA enabled (and the global switch is on).
    /// Used by the login flow to decide whether to issue a challenge.
    pub async fn login_requires_code(&self, admin_id: i64) -> AppResult<bool> {
        if !self.globally_enabled().await? {
            return Ok(false);
        }
        let record = self.store.get_record(admin_id).await?;
        Ok(record.is_some_and(|r| r.enabled))
    }

    /// Step-up re-authentication for high-impact admin actions
    /// (self-update execute/rollback, H12): the admin password is
    /// ALWAYS required (a stolen session token alone cannot trigger
    /// an update), and when this admin has 2FA enabled a valid
    /// TOTP/recovery code is required too. Rate-limited like the
    /// other identity checks; the error never says which half failed.
    pub async fn verify_step_up(
        &self,
        admin_id: i64,
        password: &str,
        code: Option<&str>,
    ) -> AppResult<()> {
        self.check_attempts(&Self::step_up_attempts_key(admin_id), MAX_DISABLE_ATTEMPTS)
            .await?;
        if password.is_empty() || !self.check_password(admin_id, password).await? {
            return Err(AppError::business(403, 403003, "密码或验证码错误"));
        }
        if self.login_requires_code(admin_id).await? {
            let code = code.unwrap_or("").trim();
            if code.is_empty() || !self.verify_login_code(admin_id, code).await? {
                return Err(AppError::business(403, 403003, "密码或验证码错误"));
            }
        }
        self.store
            .clear_attempts(&Self::step_up_attempts_key(admin_id))
            .await?;
        Ok(())
    }

    /// Verifies the admin's password (disable / re-bind identity check).
    /// Returns `false` when there is no password record or it does not
    /// match. The caller keeps the error generic on purpose, so a failed
    /// attempt does not reveal which half was wrong.
    async fn check_password(&self, admin_id: i64, password: &str) -> AppResult<bool> {
        let pwd_ok = match self.store.get_user_password(admin_id).await? {
            Some((hash, algo, salt)) => {
                verify_password_async(password, &hash, algo.as_deref(), salt.as_deref())
                    .await
                    .map(|o| o.valid)
                    .unwrap_or(false)
            }
            None => false,
        };
        Ok(pwd_ok)
    }

    /// Disables 2FA: requires the admin's password plus one valid TOTP
    /// code (or an unused recovery code). Soft-disables: only `enabled`
    /// is cleared, the secret and all recovery codes are kept, so
    /// re-enabling later reuses the same binding.
    pub async fn disable(&self, admin_id: i64, password: &str, code: &str) -> AppResult<()> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        self.check_attempts(&Self::disable_attempts_key(admin_id), MAX_DISABLE_ATTEMPTS)
            .await?;
        if !self.check_password(admin_id, password).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        if !self.verify_login_code(admin_id, code).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        self.store.soft_disable(admin_id).await?;
        self.store
            .clear_attempts(&Self::disable_attempts_key(admin_id))
            .await?;
        Ok(())
    }

    /// Verifies a TOTP code directly against the stored secret, without
    /// claiming the step and without requiring the binding to be
    /// enabled. Used by `reenable` and `unbind` for soft-disabled
    /// bindings, where `verify_login_code` refuses (pass 2 L-3: a
    /// disabled binding must not burn a code). Returns the matched step
    /// (`None` when the code does not match or is a replay). The caller
    /// owns the step: `reenable` passes it to the atomic store swap,
    /// `unbind` deletes the row so no claim is needed.
    async fn verify_stored_totp_step(&self, admin_id: i64, code: &str) -> AppResult<Option<i64>> {
        let key = encryption_key_or_err(&self.enc_key)?;
        let Some(ciphertext) = self.store.get_secret_ciphertext(admin_id).await? else {
            return Ok(None);
        };
        let secret_b32 = decrypt_secret_for_user(&ciphertext, &key, admin_id)?;
        let secret = decode_secret(&secret_b32)?;
        let Some(step) = verify_totp_step(&secret, code, now_unix_secs())? else {
            return Ok(None);
        };
        // Audit pass 2 L-1: a code from an already-used step must not
        // re-enable / unbind (same anti-replay bar as login).
        if let Some(record) = self.store.get_record(admin_id).await?
            && step <= record.last_used_step
        {
            return Ok(None);
        }
        Ok(Some(step))
    }

    /// Re-enables a previously bound (soft-disabled) 2FA with the
    /// admin's login password plus one code from the stored secret.
    /// No new QR code, no new recovery codes — the existing binding
    /// and its remaining recovery codes simply become active again.
    /// Requires the global switch; the code must come from the
    /// authenticator app (a recovery code cannot re-enable — use
    /// re-bind for that case). The password bar matches disable /
    /// re-bind: a stolen session alone must not be able to turn a
    /// soft-disabled binding back on, and a bare code must not either
    /// (the settings page has exactly one re-enable path, this one —
    /// the old code-only shortcut is gone).
    pub async fn reenable(&self, admin_id: i64, password: &str, code: &str) -> AppResult<()> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        self.check_attempts(
            &Self::reenable_attempts_key(admin_id),
            MAX_REENABLE_ATTEMPTS,
        )
        .await?;
        if !self.check_password(admin_id, password).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        let record = self.store.get_record(admin_id).await?;
        let Some(record) = record else {
            return Err(AppError::validation("请先完成双因素认证绑定"));
        };
        if record.enabled {
            return Err(AppError::validation("双因素认证已启用"));
        }
        if self.store.get_secret_ciphertext(admin_id).await?.is_none() {
            return Err(AppError::validation("请先完成双因素认证绑定"));
        }
        let Some(step) = self.verify_stored_totp_step(admin_id, code).await? else {
            return Err(AppError::business(400, 400003, "验证码错误"));
        };
        let reenabled = self.store.reenable(admin_id, step).await?;
        if !reenabled {
            return Err(AppError::validation("请先完成双因素认证绑定"));
        }
        self.store
            .clear_attempts(&Self::reenable_attempts_key(admin_id))
            .await?;
        Ok(())
    }

    /// Unbinds 2FA entirely: deletes the stored secret, any pending
    /// setup and all recovery codes, so the admin starts completely
    /// fresh (a later setup issues a brand-new secret and fresh codes).
    /// Unlike `disable` (soft-disable, binding kept for re-enable),
    /// nothing survives. Available whenever a binding exists, enabled
    /// or soft-disabled. Requires the global switch plus the login
    /// password and one current code (same bar as disable / re-bind).
    /// An enabled binding also accepts an unused recovery code as the
    /// code (through `verify_login_code`); a soft-disabled binding
    /// needs a TOTP code from the authenticator, because a disabled
    /// binding must not burn a recovery code (pass 2 L-3) — an admin
    /// who lost the authenticator while disabled can re-enable first
    /// with the authenticator, or ask for DB-level removal.
    pub async fn unbind(&self, admin_id: i64, password: &str, code: &str) -> AppResult<()> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        self.check_attempts(&Self::unbind_attempts_key(admin_id), MAX_UNBIND_ATTEMPTS)
            .await?;
        if !self.check_password(admin_id, password).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        let record = self.store.get_record(admin_id).await?;
        let Some(record) = record else {
            return Err(AppError::validation("尚未绑定双因素认证"));
        };
        if self.store.get_secret_ciphertext(admin_id).await?.is_none() {
            return Err(AppError::validation("尚未绑定双因素认证"));
        }
        let verified = if record.enabled {
            self.verify_login_code(admin_id, code).await?
        } else {
            self.verify_stored_totp_step(admin_id, code)
                .await?
                .is_some()
        };
        if !verified {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        self.store.delete_binding(admin_id).await?;
        self.store
            .clear_attempts(&Self::unbind_attempts_key(admin_id))
            .await?;
        Ok(())
    }

    /// Starts a re-bind: verifies the admin's identity (password + one
    /// valid TOTP code or an unused recovery code — the same bar as
    /// disable), then generates a brand-new secret that is stored as
    /// *pending* and returned with its QR code. The old secret keeps
    /// working until the new one is confirmed; confirming voids the old
    /// secret and all old recovery codes and issues 10 fresh ones.
    pub async fn rebind_start(
        &self,
        admin_id: i64,
        account: &str,
        issuer: &str,
        password: &str,
        code: &str,
    ) -> AppResult<TwoFactorSetupResponse> {
        if !self.globally_enabled().await? {
            return Err(AppError::business(400, 400002, "管理员双因素认证未开启"));
        }
        self.check_attempts(&Self::rebind_attempts_key(admin_id), MAX_REBIND_ATTEMPTS)
            .await?;
        let record = self.store.get_record(admin_id).await?;
        if !record.is_some_and(|r| r.enabled) {
            return Err(AppError::validation("请先启用双因素认证"));
        }
        if !self.check_password(admin_id, password).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        if !self.verify_login_code(admin_id, code).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        // Fresh secret — never the stored one.
        let key = encryption_key_or_err(&self.enc_key)?;
        let secret = generate_secret();
        let ciphertext = encrypt_secret_for_user(&secret, &key, admin_id)?;
        self.store.upsert_pending(admin_id, &ciphertext).await?;
        self.store
            .clear_attempts(&Self::confirm_attempts_key(admin_id))
            .await?;
        self.store
            .clear_attempts(&Self::rebind_attempts_key(admin_id))
            .await?;
        let otpauth = otpauth_url(&secret, account, issuer);
        let svg = qr_svg(&otpauth)?;
        Ok(TwoFactorSetupResponse {
            otpauth_url: otpauth,
            qr_svg: svg,
            secret,
        })
    }

    /// Flips the global `admin_two_factor_enabled` switch through the
    /// dedicated endpoint (audit pass 1 M2: the key is a protected config
    /// key and can no longer be changed through the generic config API).
    /// Turning the switch ON needs the admin's password. Turning it OFF —
    /// which silently drops the second factor for every admin — needs the
    /// password plus a current code whenever ANY admin has an enabled
    /// binding (R-L3: previously only the caller's own binding counted,
    /// so a never-bound admin could switch off everyone's second factor
    /// with just a password). When the caller has no enabled binding of
    /// their own, there is no code of theirs to verify, so the request is
    /// refused outright — another admin with an enabled binding must do
    /// it instead.
    pub async fn set_global_enabled(
        &self,
        admin_id: i64,
        enabled: bool,
        password: &str,
        code: Option<&str>,
    ) -> AppResult<bool> {
        self.check_attempts(
            &Self::global_switch_attempts_key(admin_id),
            MAX_GLOBAL_SWITCH_ATTEMPTS,
        )
        .await?;
        if !self.check_password(admin_id, password).await? {
            return Err(AppError::business(400, 400003, "密码或验证码错误"));
        }
        if !enabled {
            let caller_has_enabled_binding = self
                .store
                .get_record(admin_id)
                .await?
                .is_some_and(|r| r.enabled);
            if self.store.any_enabled_binding_exists().await? {
                if !caller_has_enabled_binding {
                    return Err(AppError::business(
                        400,
                        400003,
                        "已有管理员启用双因素认证，关闭总开关需要一位已启用双因素的管理员提供当前验证码",
                    ));
                }
                let Some(c) = code.filter(|s| !s.trim().is_empty()) else {
                    return Err(AppError::business(
                        400,
                        400003,
                        "关闭双因素总开关需要当前验证码",
                    ));
                };
                if !self.verify_login_code(admin_id, c).await? {
                    return Err(AppError::business(400, 400003, "密码或验证码错误"));
                }
            }
        }
        self.settings
            .set(GLOBAL_SWITCH_KEY, serde_json::json!(enabled))
            .await?;
        self.store
            .clear_attempts(&Self::global_switch_attempts_key(admin_id))
            .await?;
        Ok(enabled)
    }

    /// Issuer shown in authenticator apps (site name from settings).
    pub async fn issuer(&self) -> AppResult<String> {
        self.settings.get_string("app_name", "XBoard").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::password::hash_password_argon2_async;
    use crate::settings::{SettingService, SettingStore};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    // RFC 6238 test vector secret (ASCII "12345678901234567890").
    const RFC_SECRET_B32: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    const RFC_SECRET_BYTES: &[u8] = b"12345678901234567890";

    struct FakeSettingStore {
        rows: Mutex<HashMap<String, Option<String>>>,
    }

    impl SettingStore for FakeSettingStore {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            Box::pin(async move { Ok(None) })
        }

        fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async move { Ok(()) })
        }

        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            Box::pin(async move { Ok(self.rows.lock().unwrap().clone()) })
        }

        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            let owned = entries.to_vec();
            Box::pin(async move {
                let mut db = self.rows.lock().unwrap();
                for (k, v) in owned {
                    db.insert(k, v);
                }
                Ok(())
            })
        }

        fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
            let key = name.to_ascii_lowercase();
            Box::pin(async move {
                self.rows.lock().unwrap().remove(&key);
                Ok(())
            })
        }
    }

    /// Fake row: `(secret, pending_secret, enabled, last_used_step)`.
    #[derive(Clone, Default)]
    struct FakeTwoFactorRow {
        pending_created_at: Option<i64>,
        secret: Option<String>,
        pending: Option<String>,
        enabled: bool,
        last_used_step: i64,
    }

    struct FakeTwoFactorStore {
        records: Mutex<HashMap<i64, FakeTwoFactorRow>>,
        codes: Mutex<HashMap<i64, Vec<(String, bool)>>>,
        passwords: Mutex<HashMap<i64, PasswordHashParts>>,
        attempts: Mutex<HashMap<String, i64>>,
    }

    impl FakeTwoFactorStore {
        fn new() -> Self {
            Self {
                records: Mutex::new(HashMap::new()),
                codes: Mutex::new(HashMap::new()),
                passwords: Mutex::new(HashMap::new()),
                attempts: Mutex::new(HashMap::new()),
            }
        }
    }

    impl TwoFactorStore for FakeTwoFactorStore {
        fn get_record(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<TwoFactorRecord>>> {
            Box::pin(async move {
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&user_id)
                    .map(|r| TwoFactorRecord {
                        user_id,
                        enabled: r.enabled,
                        last_used_step: r.last_used_step,
                        has_pending: r.pending.is_some()
                            && r.pending_created_at
                                .is_some_and(|t| t > now_unix_secs() - PENDING_SETUP_TTL_SECS),
                    }))
            })
        }

        fn any_enabled_binding_exists(&self) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async move { Ok(self.records.lock().unwrap().values().any(|r| r.enabled)) })
        }

        fn get_secret_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
            Box::pin(async move {
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&user_id)
                    .and_then(|r| r.secret.clone()))
            })
        }

        fn get_pending_ciphertext(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
            Box::pin(async move {
                Ok(self.records.lock().unwrap().get(&user_id).and_then(|r| {
                    let fresh = r
                        .pending_created_at
                        .is_some_and(|t| t > now_unix_secs() - PENDING_SETUP_TTL_SECS);
                    if fresh { r.pending.clone() } else { None }
                }))
            })
        }

        fn upsert_pending(
            &self,
            user_id: i64,
            pending_ciphertext: &str,
        ) -> BoxFuture<'_, AppResult<()>> {
            let pending = pending_ciphertext.to_string();
            Box::pin(async move {
                let mut records = self.records.lock().unwrap();
                records
                    .entry(user_id)
                    .and_modify(|r| {
                        r.pending = Some(pending.clone());
                        r.pending_created_at = Some(now_unix_secs());
                    })
                    .or_insert(FakeTwoFactorRow {
                        pending: Some(pending),
                        pending_created_at: Some(now_unix_secs()),
                        last_used_step: -1,
                        ..Default::default()
                    });
                Ok(())
            })
        }

        fn confirm_enable(
            &self,
            user_id: i64,
            used_step: i64,
            recovery_code_hashes: &[String],
            expected_pending: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let hashes = recovery_code_hashes.to_vec();
            let expected = expected_pending.to_string();
            Box::pin(async move {
                let mut records = self.records.lock().unwrap();
                let Some(entry) = records.get_mut(&user_id) else {
                    return Ok(false);
                };
                let Some(pending) = entry.pending.clone() else {
                    return Ok(false);
                };
                // TOCTOU guard: only the pending the caller verified may be enabled.
                if pending != expected {
                    return Ok(false);
                }
                // R-L2: the used step must be newer than `last_used_step`
                // (mirrors the `AND last_used_step < $2` SQL guard) — a
                // confirm must never push the counter backwards.
                if entry.last_used_step >= used_step {
                    return Ok(false);
                }
                if !entry
                    .pending_created_at
                    .is_some_and(|t| t > now_unix_secs() - PENDING_SETUP_TTL_SECS)
                {
                    return Ok(false);
                }
                entry.pending = None;
                entry.pending_created_at = None;
                entry.secret = Some(pending);
                entry.enabled = true;
                entry.last_used_step = used_step;
                drop(records);
                let mut codes = self.codes.lock().unwrap();
                codes.insert(user_id, hashes.into_iter().map(|h| (h, false)).collect());
                Ok(true)
            })
        }

        fn confirm_enable_keep_codes(
            &self,
            user_id: i64,
            used_step: i64,
            expected_pending: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let expected = expected_pending.to_string();
            Box::pin(async move {
                let mut records = self.records.lock().unwrap();
                let Some(entry) = records.get_mut(&user_id) else {
                    return Ok(false);
                };
                let Some(pending) = entry.pending.clone() else {
                    return Ok(false);
                };
                if pending != expected {
                    return Ok(false);
                }
                // R-L2: same monotonicity guard as `confirm_enable`.
                if entry.last_used_step >= used_step {
                    return Ok(false);
                }
                if !entry
                    .pending_created_at
                    .is_some_and(|t| t > now_unix_secs() - PENDING_SETUP_TTL_SECS)
                {
                    return Ok(false);
                }
                entry.pending = None;
                entry.pending_created_at = None;
                entry.secret = Some(pending);
                entry.enabled = true;
                entry.last_used_step = used_step;
                Ok(true)
            })
        }

        fn reenable(&self, user_id: i64, used_step: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async move {
                let mut records = self.records.lock().unwrap();
                let Some(entry) = records.get_mut(&user_id) else {
                    return Ok(false);
                };
                if entry.enabled || entry.secret.is_none() || entry.last_used_step >= used_step {
                    return Ok(false);
                }
                entry.enabled = true;
                entry.pending = None;
                entry.pending_created_at = None;
                entry.last_used_step = used_step;
                Ok(true)
            })
        }

        fn claim_step(&self, user_id: i64, step: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async move {
                let mut records = self.records.lock().unwrap();
                let Some(entry) = records.get_mut(&user_id) else {
                    return Ok(false);
                };
                // R2-L8: no `enabled` guard (mirrors the PG store) —
                // the caller owns that check; `setup()` claims the
                // viewing code of a soft-disabled binding on purpose.
                if entry.last_used_step >= step {
                    return Ok(false);
                }
                entry.last_used_step = step;
                Ok(true)
            })
        }

        fn soft_disable(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async move {
                if let Some(entry) = self.records.lock().unwrap().get_mut(&user_id) {
                    entry.enabled = false;
                    entry.pending = None;
                    entry.pending_created_at = None;
                }
                Ok(())
            })
        }

        fn delete_binding(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async move {
                self.records.lock().unwrap().remove(&user_id);
                self.codes.lock().unwrap().remove(&user_id);
                Ok(())
            })
        }

        fn consume_recovery_code(
            &self,
            user_id: i64,
            normalized_code: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let code = normalized_code.to_string();
            Box::pin(async move {
                // Clone the unused hashes out of the lock first: Argon2
                // verification awaits, and a std MutexGuard is not Send.
                let candidates: Vec<String> = self
                    .codes
                    .lock()
                    .unwrap()
                    .get(&user_id)
                    .map(|list| {
                        list.iter()
                            .filter(|(_, used)| !used)
                            .map(|(h, _)| h.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let mut matched: Option<String> = None;
                for h in &candidates {
                    // Dual-format verification, mirroring the PG implementation:
                    // Argon2id PHC hashes verify via Argon2, legacy rows via
                    // SHA-256 of the normalized code.
                    let ok = if is_argon2_recovery_code_hash(h) {
                        verify_password_async(&code, h, None, None)
                            .await
                            .map(|o| o.valid)
                            .unwrap_or(false)
                    } else {
                        constant_time_eq_str(&sha256_hex(&code), &h.to_ascii_lowercase())
                    };
                    if ok {
                        matched = Some(h.clone());
                        break;
                    }
                }
                let Some(hash) = matched else {
                    return Ok(false);
                };
                let mut codes = self.codes.lock().unwrap();
                let Some(list) = codes.get_mut(&user_id) else {
                    return Ok(false);
                };
                for (h, used) in list.iter_mut() {
                    if *h == hash && !*used {
                        *used = true;
                        return Ok(true);
                    }
                }
                Ok(false)
            })
        }

        fn count_unused_recovery_codes(&self, user_id: i64) -> BoxFuture<'_, AppResult<i64>> {
            Box::pin(async move {
                Ok(self
                    .codes
                    .lock()
                    .unwrap()
                    .get(&user_id)
                    .map(|list| list.iter().filter(|(_, used)| !used).count() as i64)
                    .unwrap_or(0))
            })
        }

        fn get_user_password(
            &self,
            user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<PasswordHashParts>>> {
            Box::pin(async move { Ok(self.passwords.lock().unwrap().get(&user_id).cloned()) })
        }

        fn incr_attempts(&self, key: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
            let key = key.to_string();
            Box::pin(async move {
                let mut attempts = self.attempts.lock().unwrap();
                let n = attempts.entry(key).or_insert(0);
                *n += 1;
                Ok(*n)
            })
        }

        fn clear_attempts(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
            let key = key.to_string();
            Box::pin(async move {
                self.attempts.lock().unwrap().remove(&key);
                Ok(())
            })
        }
    }

    fn test_settings(globally_on: bool) -> SettingService {
        let mut rows = HashMap::new();
        rows.insert(GLOBAL_SWITCH_KEY.to_string(), Some(globally_on.to_string()));
        rows.insert("app_name".to_string(), Some("TestPanel".to_string()));
        SettingService::with_store(
            Arc::new(FakeSettingStore {
                rows: Mutex::new(rows),
            }),
            Duration::from_secs(60),
        )
    }

    fn test_key() -> [u8; 32] {
        [7u8; 32]
    }

    fn build_service(globally_on: bool) -> (TwoFactorService, Arc<FakeTwoFactorStore>) {
        let store = Arc::new(FakeTwoFactorStore::new());
        let svc =
            TwoFactorService::new(store.clone(), test_settings(globally_on), Some(test_key()));
        (svc, store)
    }

    /// Sets the test password `correct-password-1` for `admin_id` in the
    /// fake store (first-time setup requires it since R-M3).
    async fn set_test_password(store: &Arc<FakeTwoFactorStore>, admin_id: i64) {
        let hash = hash_password_argon2_async("correct-password-1")
            .await
            .unwrap();
        store
            .passwords
            .lock()
            .unwrap()
            .insert(admin_id, (hash, None, None));
    }

    /// Returns a TOTP code for a step strictly newer than `after_step`
    /// that `verify_totp_step` still accepts (within ±1 step of wall
    /// time), waiting for the wall clock to advance if needed, plus the
    /// step the code belongs to. A confirm / login code must be both
    /// in-window and newer than `last_used_step`; once a future step has
    /// been claimed, the only way to get such a code inside a test is to
    /// wait out the window (at most ~30 s).
    async fn fresh_code_after(secret: &[u8], after_step: i64) -> (String, i64) {
        loop {
            let now = now_unix_secs();
            let cur = now.div_euclid(TOTP_STEP_SECONDS);
            // A code for the next wall step is always in-window (±1) and
            // is newer than `after_step` as soon as the wall step has
            // caught up with it.
            if cur + 1 > after_step {
                let step = cur + 1;
                return (
                    totp_code_at(secret, step * TOTP_STEP_SECONDS).unwrap(),
                    step,
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[test]
    fn totp_matches_rfc6238_vector() {
        // RFC 6238 Appendix B: secret "12345678901234567890", T0=0, X=30,
        // T=59 -> TOTP 287082 (SHA1, 8 digits truncated here to 6: 287082).
        let code = totp_code_at(RFC_SECRET_BYTES, 59).unwrap();
        assert_eq!(code, "287082");
        // T=1111111109 -> 081804 (8-digit 07081804).
        assert_eq!(
            totp_code_at(RFC_SECRET_BYTES, 1_111_111_109).unwrap(),
            "081804"
        );
        // T=1234567890 -> 89005924 (8 digits); 6-digit form is 89005924 % 10^6.
        assert_eq!(
            totp_code_at(RFC_SECRET_BYTES, 1_234_567_890).unwrap(),
            "005924"
        );
    }

    #[test]
    fn base32_roundtrip_and_rfc_secret() {
        assert_eq!(decode_secret(RFC_SECRET_B32).unwrap(), RFC_SECRET_BYTES);
        let secret = generate_secret();
        assert_eq!(secret.len(), 32);
        let bytes = decode_secret(&secret).unwrap();
        assert_eq!(bytes.len(), 20);
        assert_eq!(BASE32_NOPAD.encode(&bytes), secret);
    }

    #[test]
    fn totp_verify_accepts_adjacent_steps_only() {
        let now = 1_234_567_890;
        let code = totp_code_at(RFC_SECRET_BYTES, now).unwrap();
        // Current step.
        assert_eq!(
            verify_totp_step(RFC_SECRET_BYTES, &code, now).unwrap(),
            Some(now / 30)
        );
        // One step earlier / later still accepted (clock skew).
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, &code, now - 30)
                .unwrap()
                .is_some()
        );
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, &code, now + 30)
                .unwrap()
                .is_some()
        );
        // Two steps away: rejected.
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, &code, now - 61)
                .unwrap()
                .is_none()
        );
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, &code, now + 61)
                .unwrap()
                .is_none()
        );
        // Wrong code / wrong shape rejected.
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, "000000", now)
                .unwrap()
                .is_none()
        );
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, "12345", now)
                .unwrap()
                .is_none()
        );
        assert!(
            verify_totp_step(RFC_SECRET_BYTES, "abcdef", now)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn secret_encryption_roundtrips_and_detects_tampering() {
        let key = test_key();
        let secret = generate_secret();
        let ct = encrypt_secret(&secret, &key).unwrap();
        assert_ne!(ct, secret);
        assert_eq!(decrypt_secret(&ct, &key).unwrap(), secret);
        // Flipping one ciphertext byte must fail (GCM tag check).
        let mut raw = B64.decode(&ct).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 1;
        assert!(decrypt_secret(&B64.encode(raw), &key).is_err());
        // Wrong key must fail.
        assert!(decrypt_secret(&ct, &[9u8; 32]).is_err());
    }

    #[test]
    fn secret_aad_binds_user_and_legacy_still_reads() {
        let key = test_key();
        let secret = generate_secret();
        let ct = encrypt_secret_for_user(&secret, &key, 42).unwrap();
        assert_eq!(decrypt_secret_for_user(&ct, &key, 42).unwrap(), secret);
        // Transplanted to another user: must fail (L07).
        assert!(decrypt_secret_for_user(&ct, &key, 43).is_err());
        // Legacy empty-AAD ciphertext stays readable for its owner.
        let legacy = encrypt_secret(&secret, &key).unwrap();
        assert_eq!(decrypt_secret_for_user(&legacy, &key, 42).unwrap(), secret);
    }

    #[test]
    fn otpauth_url_and_qr_svg() {
        let url = otpauth_url(RFC_SECRET_B32, "admin@example.com", "TestPanel");
        assert!(url.starts_with("otpauth://totp/TestPanel:admin%40example.com?"));
        assert!(url.contains("secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"));
        assert!(url.contains("issuer=TestPanel"));
        let svg = qr_svg(&url).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn recovery_codes_are_unique_and_normalized() {
        let codes = generate_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        for code in &codes {
            assert_eq!(code.len(), 9);
            assert_eq!(&code[4..5], "-");
        }
        let unique: std::collections::HashSet<_> = codes.iter().collect();
        assert_eq!(unique.len(), RECOVERY_CODE_COUNT);
        assert_eq!(normalize_recovery_code("ab12-cd34"), "AB12CD34");
        assert_eq!(normalize_recovery_code("ab12cd34"), "AB12CD34");
        assert_eq!(
            hash_recovery_code("ab12-cd34"),
            hash_recovery_code("AB12CD34")
        );
    }

    #[tokio::test]
    async fn setup_confirm_verify_disable_full_flow() {
        let (svc, store) = build_service(true);
        let admin_id = 42;
        // First-time setup needs the password (R-M3).
        set_test_password(&store, admin_id).await;

        // Setup returns QR + secret; nothing enabled yet.
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        assert!(!setup.secret.is_empty());
        assert!(setup.qr_svg.contains("<svg"));
        let status = svc.status(admin_id).await.unwrap();
        assert!(!status.enabled);
        assert!(status.has_pending);

        // Wrong code is rejected.
        assert!(
            svc.confirm(admin_id, "000000", Some("correct-password-1"))
                .await
                .is_err()
        );

        // Correct code from the issued secret enables 2FA + 10 recovery codes.
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        let status = svc.status(admin_id).await.unwrap();
        assert!(status.enabled);
        assert!(!status.has_pending);
        assert_eq!(status.unused_recovery_codes, 10);

        // The confirm code cannot be replayed for login (anti-replay).
        assert!(!svc.verify_login_code(admin_id, &code).await.unwrap());

        // A fresh code from the next step works once, then replays fail.
        let next_code = totp_code_at(&secret_bytes, now + 30).unwrap();
        let login_step = (now + 30).div_euclid(TOTP_STEP_SECONDS);
        assert!(svc.verify_login_code(admin_id, &next_code).await.unwrap());
        assert!(!svc.verify_login_code(admin_id, &next_code).await.unwrap());

        // A recovery code works once and only once.
        let recovery = codes[0].clone();
        assert!(svc.verify_login_code(admin_id, &recovery).await.unwrap());
        assert!(!svc.verify_login_code(admin_id, &recovery).await.unwrap());
        assert_eq!(svc.status(admin_id).await.unwrap().unused_recovery_codes, 9);

        // Disable needs the password.
        // Wrong password → rejected, 2FA stays on.
        let code2 = totp_code_at(&secret_bytes, now_unix_secs()).unwrap();
        assert!(
            svc.disable(admin_id, "wrong-password", &code2)
                .await
                .is_err()
        );
        assert!(svc.status(admin_id).await.unwrap().enabled);
        // Correct password + an unused recovery code disables.
        let recovery2 = codes[1].clone();
        svc.disable(admin_id, "correct-password-1", &recovery2)
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(!status.enabled);
        assert!(status.has_binding);
        // Soft-disable: the secret and the remaining recovery codes are
        // kept (8 left: 10 minus one used for login, one for disable).
        assert_eq!(status.unused_recovery_codes, 8);
        assert!(
            store
                .get_secret_ciphertext(admin_id)
                .await
                .unwrap()
                .is_some()
        );

        // Re-enable via setup + confirm reuses the same secret: no
        // re-scan, no fresh recovery codes. Setup with a stored (disabled)
        // binding now requires the password plus a current code (audit
        // pass 2 H-2 + R-L3).
        // The viewing code must be newer than the step the last login
        // claimed (R-L2); the disable used a recovery code, so no TOTP
        // step was claimed there.
        let (view_code, view_step) = fresh_code_after(&secret_bytes, login_step).await;
        let setup2 = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some(&view_code),
            )
            .await
            .unwrap();
        assert_eq!(setup2.secret, setup.secret);
        // The confirming code must be newer than the step the viewing
        // code claimed (R2-L8: setup consumes the viewing code, like
        // the enabled branch does through `verify_login_code`), so
        // wait out the window if needed.
        let (code3, confirm_step2) = fresh_code_after(&secret_bytes, view_step).await;
        let codes3 = svc
            .confirm(admin_id, &code3, Some("correct-password-1"))
            .await
            .unwrap();
        assert!(codes3.is_empty());
        let status = svc.status(admin_id).await.unwrap();
        assert!(status.enabled);
        assert_eq!(status.unused_recovery_codes, 8);

        // The old authenticator still works for login after re-enable.
        let (login_code, _) = fresh_code_after(&secret_bytes, confirm_step2).await;
        assert!(svc.verify_login_code(admin_id, &login_code).await.unwrap());
        // And one of the kept recovery codes still works.
        let recovery3 = codes[2].clone();
        assert!(svc.verify_login_code(admin_id, &recovery3).await.unwrap());
        assert_eq!(svc.status(admin_id).await.unwrap().unused_recovery_codes, 7);
    }

    #[tokio::test]
    async fn ai_l3_totp_login_code_attempts_are_capped() {
        // AI-L3: the TOTP branch of verify_login_code used to skip the
        // per-admin attempt cap the recovery-code branch has, so a
        // password holder could mint unlimited fresh challenges.
        let (svc, store) = build_service(true);
        let admin_id = 44;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        svc.confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        let key = TwoFactorService::verify_login_code_attempts_key(admin_id, "totp");

        // A few wrong TOTP guesses accumulate, then a valid code succeeds
        // and clears the counter (mirror of the recovery-code branch).
        for _ in 0..5 {
            assert!(!svc.verify_login_code(admin_id, "000000").await.unwrap());
        }
        assert_eq!(*store.attempts.lock().unwrap().get(&key).unwrap(), 5);
        let (valid, _) = fresh_code_after(&secret_bytes, confirm_step).await;
        assert!(svc.verify_login_code(admin_id, &valid).await.unwrap());
        assert!(store.attempts.lock().unwrap().get(&key).is_none());

        // 30 wrong guesses are tolerated, the 31st trips the cap.
        for _ in 0..MAX_VERIFY_LOGIN_CODE_ATTEMPTS {
            assert!(!svc.verify_login_code(admin_id, "000000").await.unwrap());
        }
        assert!(svc.verify_login_code(admin_id, "000000").await.is_err());
    }

    #[tokio::test]
    async fn am_l2_totp_and_recovery_attempts_are_separate() {
        // AM-L2: TOTP and recovery-code guesses used to share one
        // 30-per-15-min budget, so 30 failed TOTP guesses blocked the
        // recovery-code escape hatch (lost phone, clock skew) — and
        // vice versa. The budgets are separate now.
        let (svc, store) = build_service(true);

        // Exhaust the TOTP budget, then a valid recovery code must
        // still work on its own budget.
        let admin_id = 46;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert!(!codes.is_empty());
        for _ in 0..MAX_VERIFY_LOGIN_CODE_ATTEMPTS {
            assert!(!svc.verify_login_code(admin_id, "000000").await.unwrap());
        }
        assert!(svc.verify_login_code(admin_id, "000000").await.is_err());
        let recovery = codes[0].clone();
        assert!(
            svc.verify_login_code(admin_id, &recovery).await.unwrap(),
            "exhausted TOTP budget must not block a valid recovery code"
        );

        // The other way round, on a second admin (the first admin's
        // TOTP budget is still exhausted for the 15-min window):
        // exhaust the recovery budget, then a valid TOTP code must
        // still work on its own budget.
        let admin_id = 47;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        svc.confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        for _ in 0..MAX_VERIFY_LOGIN_CODE_ATTEMPTS {
            assert!(!svc.verify_login_code(admin_id, "XXXX-XXXX").await.unwrap());
        }
        assert!(svc.verify_login_code(admin_id, "XXXX-XXXX").await.is_err());
        let (valid, _) = fresh_code_after(&secret_bytes, confirm_step).await;
        assert!(
            svc.verify_login_code(admin_id, &valid).await.unwrap(),
            "exhausted recovery budget must not block a valid TOTP code"
        );
    }

    #[tokio::test]
    async fn reenable_without_qr_reuses_binding() {
        let (svc, store) = build_service(true);
        let admin_id = 43;
        set_test_password(&store, admin_id).await;
        // Never bound: re-enable is refused (even with the right password).
        assert!(
            svc.reenable(admin_id, "correct-password-1", "123456")
                .await
                .is_err()
        );
        // Bind first (first-time setup needs the password, R-M3).
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes.len(), 10);
        // `confirm` claimed the code's step (R-L2), so every later code
        // in this test must come from a strictly newer step.
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        // Soft-disable with a recovery code.
        svc.disable(admin_id, "correct-password-1", &codes[0])
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(!status.enabled);
        assert!(status.has_binding);
        assert_eq!(status.unused_recovery_codes, 9);
        // Wrong password cannot re-enable, even with a valid code —
        // re-enable needs password + code (same bar as disable / re-bind).
        let (reenable_code, reenable_step) = fresh_code_after(&secret_bytes, confirm_step).await;
        assert!(
            svc.reenable(admin_id, "wrong-password", &reenable_code)
                .await
                .is_err()
        );
        assert!(!svc.status(admin_id).await.unwrap().enabled);
        // Wrong code cannot re-enable.
        assert!(
            svc.reenable(admin_id, "correct-password-1", "000000")
                .await
                .is_err()
        );
        assert!(!svc.status(admin_id).await.unwrap().enabled);
        // Password + one code from the old authenticator re-enables, no
        // QR involved. The code must come from a step newer than the
        // confirm step (R-L2): a same-window code would be refused as
        // already used.
        svc.reenable(admin_id, "correct-password-1", &reenable_code)
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(status.enabled);
        assert_eq!(status.unused_recovery_codes, 9);
        // The old authenticator still logs in afterwards.
        let (login_code, _) = fresh_code_after(&secret_bytes, reenable_step).await;
        assert!(svc.verify_login_code(admin_id, &login_code).await.unwrap());
        // Re-enable while already enabled is refused.
        assert!(
            svc.reenable(admin_id, "correct-password-1", &login_code)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rebind_issues_fresh_secret_and_voids_old() {
        let (svc, store) = build_service(true);
        let admin_id = 44;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes.len(), 10);
        // Wrong password / wrong code are refused.
        assert!(
            svc.rebind_start(
                admin_id,
                "admin@example.com",
                "TestPanel",
                "wrong-password",
                &codes[0]
            )
            .await
            .is_err()
        );
        assert!(
            svc.rebind_start(
                admin_id,
                "admin@example.com",
                "TestPanel",
                "correct-password-1",
                "000000"
            )
            .await
            .is_err()
        );
        // Password + an unused recovery code starts a re-bind with a
        // brand-new secret.
        let setup2 = svc
            .rebind_start(
                admin_id,
                "admin@example.com",
                "TestPanel",
                "correct-password-1",
                &codes[0],
            )
            .await
            .unwrap();
        assert_ne!(setup2.secret, setup.secret);
        // The old secret still logs in until the new one is confirmed...
        let old_next = totp_code_at(&secret_bytes, now + 30).unwrap();
        let old_login_step = (now + 30).div_euclid(TOTP_STEP_SECONDS);
        assert!(svc.verify_login_code(admin_id, &old_next).await.unwrap());
        // ...but an old code cannot confirm the new binding.
        assert!(
            svc.confirm(admin_id, &old_next, Some("correct-password-1"))
                .await
                .is_err()
        );
        // Confirm with the new secret's code: 10 fresh codes. The
        // confirming code must be newer than the last login step (R-L2).
        let new_bytes = decode_secret(&setup2.secret).unwrap();
        let (new_code, confirm_step) = fresh_code_after(&new_bytes, old_login_step).await;
        let codes2 = svc
            .confirm(admin_id, &new_code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes2.len(), 10);
        assert!(codes2.iter().all(|c| !codes.contains(c)));
        // Old recovery codes are dead; new ones work.
        assert!(!svc.verify_login_code(admin_id, &codes[2]).await.unwrap());
        assert!(svc.verify_login_code(admin_id, &codes2[0]).await.unwrap());
        // Old TOTP is dead; new TOTP works.
        let old_code = totp_code_at(&secret_bytes, now_unix_secs() + 30).unwrap();
        assert!(!svc.verify_login_code(admin_id, &old_code).await.unwrap());
        let (new_login, _) = fresh_code_after(&new_bytes, confirm_step).await;
        assert!(svc.verify_login_code(admin_id, &new_login).await.unwrap());
        assert_eq!(svc.status(admin_id).await.unwrap().unused_recovery_codes, 9);
    }

    #[tokio::test]
    async fn codes_exhausted_reenable_issues_fresh_codes() {
        let (svc, store) = build_service(true);
        let admin_id = 45;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        // Burn all 10 recovery codes.
        for c in &codes {
            assert!(svc.verify_login_code(admin_id, c).await.unwrap());
        }
        assert_eq!(svc.status(admin_id).await.unwrap().unused_recovery_codes, 0);
        // Disable with a fresh TOTP code, then re-enable: fresh codes.
        let disable_at = now_unix_secs() + 30;
        let disable_code = totp_code_at(&secret_bytes, disable_at).unwrap();
        let disable_step = disable_at.div_euclid(TOTP_STEP_SECONDS);
        svc.disable(admin_id, "correct-password-1", &disable_code)
            .await
            .unwrap();
        // The viewing code must be newer than the step the disable just
        // claimed (R-L2).
        let (view_code, view_step) = fresh_code_after(&secret_bytes, disable_step).await;
        let setup2 = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some(&view_code),
            )
            .await
            .unwrap();
        assert_eq!(setup2.secret, setup.secret);
        // The confirming code must be newer than the step the viewing
        // code claimed (R2-L8: setup consumes the viewing code, like
        // the enabled branch does through `verify_login_code`).
        let (code2, _) = fresh_code_after(&secret_bytes, view_step).await;
        let codes2 = svc
            .confirm(admin_id, &code2, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes2.len(), 10);
        assert!(codes2.iter().all(|c| !codes.contains(c)));
        assert_eq!(
            svc.status(admin_id).await.unwrap().unused_recovery_codes,
            10
        );
    }

    #[tokio::test]
    async fn global_switch_off_blocks_everything() {
        let (svc, _store) = build_service(false);
        assert!(!svc.globally_enabled().await.unwrap());
        assert!(
            svc.setup(1, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
        assert!(
            svc.confirm(1, "123456", Some("correct-password-1"))
                .await
                .is_err()
        );
        assert!(svc.disable(1, "x", "123456").await.is_err());
        assert!(svc.reenable(1, "x", "123456").await.is_err());
        assert!(svc.unbind(1, "x", "123456").await.is_err());
        assert!(
            svc.rebind_start(1, "admin@example.com", "TestPanel", "x", "123456")
                .await
                .is_err()
        );
        assert!(!svc.login_requires_code(1).await.unwrap());
    }

    #[tokio::test]
    async fn setup_without_key_fails_closed() {
        let store = Arc::new(FakeTwoFactorStore::new());
        let svc = TwoFactorService::new(store, test_settings(true), None);
        assert!(
            svc.setup(1, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn pending_setup_does_not_break_working_secret() {
        let (svc, store) = build_service(true);
        let admin_id = 7;
        // Enable 2FA first (first-time setup needs the password, R-M3).
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "a@b.c",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let code = totp_code_at(&secret_bytes, now_unix_secs()).unwrap();
        svc.confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert!(svc.status(admin_id).await.unwrap().enabled);
        // Start a re-setup but abandon it: old secret must keep working.
        // Re-issuing the stored secret while enabled needs password + a
        // current code (audit pass 2 H-2).
        let reauth_at = now_unix_secs() + 30;
        let reauth_code = totp_code_at(&secret_bytes, reauth_at).unwrap();
        let reauth_step = reauth_at.div_euclid(TOTP_STEP_SECONDS);
        let _setup2 = svc
            .setup(
                admin_id,
                "a@b.c",
                "TestPanel",
                Some("correct-password-1"),
                Some(&reauth_code),
            )
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(status.enabled);
        assert!(status.has_pending);
        // The pending secret is byte-identical to the stored binding, and a
        // code from it confirms — the old secret keeps working. The
        // confirming code must be newer than the re-auth step (R-L2).
        let stored_secret = store.get_secret_ciphertext(admin_id).await.unwrap();
        let pending_secret = store.get_pending_ciphertext(admin_id).await.unwrap();
        assert_eq!(pending_secret, stored_secret);
        let (confirm_code, _) = fresh_code_after(&secret_bytes, reauth_step).await;
        svc.confirm(admin_id, &confirm_code, Some("correct-password-1"))
            .await
            .unwrap();
        assert!(svc.status(admin_id).await.unwrap().enabled);
    }

    #[tokio::test]
    async fn setup_with_stored_binding_requires_password_and_code() {
        // Audit pass 2 H-2 / pass 1 M1: a stored secret is no longer
        // handed out on a bare session — password first, plus the current
        // code while the binding is enabled.
        let (svc, store) = build_service(true);
        let admin_id = 46;
        set_test_password(&store, admin_id).await;
        // First-time setup needs the password too (R-M3): no password
        // and a wrong password are both refused.
        assert!(
            svc.setup(admin_id, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("wrong-password"),
                None
            )
            .await
            .is_err()
        );
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        svc.confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert!(svc.status(admin_id).await.unwrap().enabled);

        // Enabled binding: no password -> refused; password only -> refused;
        // password + wrong code -> refused.
        assert!(
            svc.setup(admin_id, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None
            )
            .await
            .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some("000000")
            )
            .await
            .is_err()
        );
        // Password + a fresh current code -> the stored secret is returned.
        let reauth_at = now + 30;
        let reauth_step = reauth_at.div_euclid(TOTP_STEP_SECONDS);
        let reauth = totp_code_at(&secret_bytes, reauth_at).unwrap();
        let setup2 = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some(&reauth),
            )
            .await
            .unwrap();
        assert_eq!(setup2.secret, setup.secret);

        // Soft-disable, then setup needs the password AND a current code
        // (R-L3): password alone no longer re-issues the secret.
        // The disabling code must be newer than the step the re-auth
        // just claimed (R-L2).
        let (disable_code, disable_step) = fresh_code_after(&secret_bytes, reauth_step).await;
        svc.disable(admin_id, "correct-password-1", &disable_code)
            .await
            .unwrap();
        assert!(
            svc.setup(admin_id, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("wrong-password"),
                None
            )
            .await
            .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None
            )
            .await
            .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some("000000")
            )
            .await
            .is_err()
        );
        // The soft-disabled viewing code must be newer than the step
        // the disable just claimed (R-L2).
        let (view_code, _) = fresh_code_after(&secret_bytes, disable_step).await;
        let setup3 = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                Some(&view_code),
            )
            .await
            .unwrap();
        assert_eq!(setup3.secret, setup.secret);
    }

    #[tokio::test]
    async fn new_recovery_codes_are_argon2_and_legacy_sha256_still_verifies() {
        // Audit pass 1 M4: fresh codes are salted Argon2id; the 10 legacy
        // SHA-256 codes an admin already holds must keep working.
        let (svc, store) = build_service(true);
        let admin_id = 47;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let code = totp_code_at(&secret_bytes, now_unix_secs()).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        // Stored hashes are Argon2id PHC strings, not bare SHA-256.
        let stored: Vec<(String, bool)> =
            store.codes.lock().unwrap().get(&admin_id).cloned().unwrap();
        assert_eq!(stored.len(), RECOVERY_CODE_COUNT);
        assert!(
            stored.iter().all(|(h, _)| h.starts_with("$argon2id$")),
            "new recovery codes must be Argon2id-hashed"
        );
        // A new (Argon2) code verifies once.
        assert!(svc.verify_login_code(admin_id, &codes[0]).await.unwrap());
        assert!(!svc.verify_login_code(admin_id, &codes[0]).await.unwrap());
        // A legacy SHA-256 code (as issued before the change) still verifies.
        let legacy_code = "ZZZZ-9999";
        store
            .codes
            .lock()
            .unwrap()
            .get_mut(&admin_id)
            .unwrap()
            .push((hash_recovery_code(legacy_code), false));
        assert!(svc.verify_login_code(admin_id, legacy_code).await.unwrap());
        assert!(!svc.verify_login_code(admin_id, legacy_code).await.unwrap());
        // Disabled binding: a recovery code is NOT burned (pass 2 L-3).
        let hash = hash_password_argon2_async("correct-password-1")
            .await
            .unwrap();
        store
            .passwords
            .lock()
            .unwrap()
            .insert(admin_id, (hash, None, None));
        let now = now_unix_secs();
        let disable_code = totp_code_at(&secret_bytes, now + 30).unwrap();
        svc.disable(admin_id, "correct-password-1", &disable_code)
            .await
            .unwrap();
        let unused_before = svc.status(admin_id).await.unwrap().unused_recovery_codes;
        assert!(!svc.verify_login_code(admin_id, &codes[1]).await.unwrap());
        assert_eq!(
            svc.status(admin_id).await.unwrap().unused_recovery_codes,
            unused_before,
            "disabled binding must not burn a recovery code"
        );
    }

    #[tokio::test]
    async fn reenable_rejects_replayed_step() {
        // Audit pass 2 L-1: re-enable must honour last_used_step.
        let (svc, store) = build_service(true);
        let admin_id = 48;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let codes = svc
            .confirm(
                admin_id,
                &totp_code_at(&secret_bytes, now).unwrap(),
                Some("correct-password-1"),
            )
            .await
            .unwrap();
        // Disable with a recovery code: no TOTP step is claimed, so
        // `last_used_step` stays at the confirm step.
        svc.disable(admin_id, "correct-password-1", &codes[0])
            .await
            .unwrap();
        // Re-enable with a code from the SAME step confirm used: replay,
        // refused (the step is not newer than `last_used_step`).
        assert!(
            svc.reenable(
                admin_id,
                "correct-password-1",
                &totp_code_at(&secret_bytes, now).unwrap()
            )
            .await
            .is_err()
        );
        assert!(!svc.status(admin_id).await.unwrap().enabled);
        // A code one step ahead (always within the ±1 acceptance window)
        // re-enables.
        svc.reenable(
            admin_id,
            "correct-password-1",
            &totp_code_at(&secret_bytes, now_unix_secs() + 30).unwrap(),
        )
        .await
        .unwrap();
        assert!(svc.status(admin_id).await.unwrap().enabled);
    }

    #[tokio::test]
    async fn unbind_deletes_binding_and_codes() {
        let (svc, store) = build_service(true);
        let admin_id = 51;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let code = totp_code_at(&secret_bytes, now).unwrap();
        let codes = svc
            .confirm(admin_id, &code, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes.len(), 10);
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        // Password + a fresh TOTP code unbinds: secret and codes are gone.
        let (unbind_code, _) = fresh_code_after(&secret_bytes, confirm_step).await;
        svc.unbind(admin_id, "correct-password-1", &unbind_code)
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(!status.enabled);
        assert!(!status.has_binding);
        assert_eq!(status.unused_recovery_codes, 0);
        assert!(
            store
                .get_secret_ciphertext(admin_id)
                .await
                .unwrap()
                .is_none()
        );
        // A later setup issues a brand-new secret (not the deleted one)
        // and fresh recovery codes.
        let setup2 = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        assert_ne!(setup2.secret, setup.secret);
        let new_bytes = decode_secret(&setup2.secret).unwrap();
        let (code2, _) = fresh_code_after(&new_bytes, confirm_step).await;
        let codes2 = svc
            .confirm(admin_id, &code2, Some("correct-password-1"))
            .await
            .unwrap();
        assert_eq!(codes2.len(), 10);
        assert!(svc.status(admin_id).await.unwrap().enabled);
    }

    #[tokio::test]
    async fn unbind_requires_password_and_code() {
        let (svc, store) = build_service(true);
        let admin_id = 52;
        set_test_password(&store, admin_id).await;
        // Never bound: refused.
        assert!(
            svc.unbind(admin_id, "correct-password-1", "123456")
                .await
                .is_err()
        );
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let codes = svc
            .confirm(
                admin_id,
                &totp_code_at(&secret_bytes, now).unwrap(),
                Some("correct-password-1"),
            )
            .await
            .unwrap();
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        let (code, _) = fresh_code_after(&secret_bytes, confirm_step).await;
        // Wrong password refused; binding survives.
        assert!(svc.unbind(admin_id, "wrong-password", &code).await.is_err());
        assert!(svc.status(admin_id).await.unwrap().has_binding);
        // Wrong code refused; binding survives.
        assert!(
            svc.unbind(admin_id, "correct-password-1", "000000")
                .await
                .is_err()
        );
        assert!(svc.status(admin_id).await.unwrap().has_binding);
        // While enabled, an unused recovery code also works as the code.
        svc.unbind(admin_id, "correct-password-1", &codes[0])
            .await
            .unwrap();
        assert!(!svc.status(admin_id).await.unwrap().has_binding);
    }

    #[tokio::test]
    async fn unbind_works_when_soft_disabled() {
        let (svc, store) = build_service(true);
        let admin_id = 53;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let codes = svc
            .confirm(
                admin_id,
                &totp_code_at(&secret_bytes, now).unwrap(),
                Some("correct-password-1"),
            )
            .await
            .unwrap();
        let confirm_step = now.div_euclid(TOTP_STEP_SECONDS);
        // Soft-disable with a recovery code.
        svc.disable(admin_id, "correct-password-1", &codes[0])
            .await
            .unwrap();
        assert!(!svc.status(admin_id).await.unwrap().enabled);
        assert!(svc.status(admin_id).await.unwrap().has_binding);
        // A recovery code can NOT unbind a disabled binding (pass 2
        // L-3): only a TOTP code from the authenticator works here.
        assert!(
            svc.unbind(admin_id, "correct-password-1", &codes[1])
                .await
                .is_err()
        );
        assert!(svc.status(admin_id).await.unwrap().has_binding);
        // Password + a fresh TOTP code unbinds.
        let (code, _) = fresh_code_after(&secret_bytes, confirm_step).await;
        svc.unbind(admin_id, "correct-password-1", &code)
            .await
            .unwrap();
        let status = svc.status(admin_id).await.unwrap();
        assert!(!status.enabled);
        assert!(!status.has_binding);
        assert_eq!(status.unused_recovery_codes, 0);
    }

    #[tokio::test]
    async fn confirm_enable_refuses_stale_pending() {
        // Audit pass 2 L-2 (TOCTOU): confirm_enable only swaps the exact
        // pending ciphertext the caller verified against.
        let (_svc, store) = build_service(true);
        let admin_id = 49;
        store.upsert_pending(admin_id, "pending-1").await.unwrap();
        store.upsert_pending(admin_id, "pending-2").await.unwrap();
        assert!(
            !store
                .confirm_enable(admin_id, 100, &[], "pending-1")
                .await
                .unwrap(),
            "stale pending must not confirm"
        );
        assert!(
            store
                .confirm_enable(admin_id, 100, &[], "pending-2")
                .await
                .unwrap(),
            "current pending must confirm"
        );
        assert!(
            !store
                .confirm_enable_keep_codes(admin_id, 101, "pending-2")
                .await
                .unwrap(),
            "no pending left after confirm"
        );
    }

    #[tokio::test]
    async fn global_switch_flip_needs_password_and_code_to_disable() {
        // Audit pass 1 M2: the global switch no longer flips through the
        // generic config API; this dedicated path needs a password, and a
        // current code to turn it OFF while this admin has an enabled binding.
        let (svc, store) = build_service(true);
        let admin_id = 50;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        svc.confirm(
            admin_id,
            &totp_code_at(&secret_bytes, now).unwrap(),
            Some("correct-password-1"),
        )
        .await
        .unwrap();

        assert!(
            svc.set_global_enabled(admin_id, false, "wrong-password", None)
                .await
                .is_err()
        );
        assert!(
            svc.set_global_enabled(admin_id, false, "correct-password-1", None)
                .await
                .is_err(),
            "disabling needs a current code while bound"
        );
        assert!(
            svc.set_global_enabled(admin_id, false, "correct-password-1", Some("000000"))
                .await
                .is_err()
        );
        let code = totp_code_at(&secret_bytes, now + 30).unwrap();
        assert!(
            !svc.set_global_enabled(admin_id, false, "correct-password-1", Some(&code))
                .await
                .unwrap()
        );
        assert!(!svc.globally_enabled().await.unwrap());
        // Re-enabling needs the password only (no code can be verified
        // while the switch is off).
        assert!(
            svc.set_global_enabled(admin_id, true, "correct-password-1", None)
                .await
                .unwrap()
        );
        assert!(svc.globally_enabled().await.unwrap());
    }

    #[tokio::test]
    async fn first_setup_requires_password_and_is_rate_limited() {
        // R-M3: a stolen session alone must not bind an attacker's
        // authenticator; R-L9: first-time setup is rate-limited like
        // re-issue, so repeated calls cannot overwrite an in-flight
        // registration's pending secret.
        let (svc, store) = build_service(true);
        let admin_id = 51;
        set_test_password(&store, admin_id).await;
        // No password / wrong password: refused, nothing pending.
        assert!(
            svc.setup(admin_id, "admin@example.com", "TestPanel", None, None)
                .await
                .is_err()
        );
        assert!(
            svc.setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("wrong-password"),
                None
            )
            .await
            .is_err()
        );
        assert!(!svc.status(admin_id).await.unwrap().has_pending);
        // Correct password: fresh secret issued.
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        assert!(!setup.secret.is_empty());
        // Rate limit: 10 setup attempts per 15 minutes; the 11th call
        // (counting the three above + a success, which clears the
        // counter, so 10 fresh failures) is refused as too many
        // requests. Use a second admin to count cleanly.
        let admin_id = 52;
        set_test_password(&store, admin_id).await;
        for _ in 0..MAX_SETUP_ATTEMPTS {
            assert!(
                svc.setup(admin_id, "admin@example.com", "TestPanel", None, None)
                    .await
                    .is_err()
            );
        }
        let err = svc
            .setup(admin_id, "admin@example.com", "TestPanel", None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::AppError::TooManyRequests(_)),
            "expected TooManyRequests, got {err:?}"
        );
    }

    #[tokio::test]
    async fn confirm_rejects_stale_step_after_counter_advanced() {
        // R-L2: a code from an already-used step must not confirm a
        // setup — otherwise the counter is pushed backwards and the used
        // code becomes valid for login again.
        let (svc, store) = build_service(true);
        let admin_id = 53;
        set_test_password(&store, admin_id).await;
        let setup = svc
            .setup(
                admin_id,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        let now = now_unix_secs();
        let first_code = totp_code_at(&secret_bytes, now).unwrap();
        svc.confirm(admin_id, &first_code, Some("correct-password-1"))
            .await
            .unwrap();
        // Advance the counter with a login from the next step.
        let next_code = totp_code_at(&secret_bytes, now + 30).unwrap();
        assert!(svc.verify_login_code(admin_id, &next_code).await.unwrap());
        // Re-setup (enabled binding: password + a current code), then try
        // to confirm with the ORIGINAL code — its step is behind the
        // counter, so confirm must refuse even though the code is still
        // inside the ±1 TOTP window. The re-auth code must be newer than
        // the step the login just claimed (R-L2).
        let login_step = (now + 30).div_euclid(TOTP_STEP_SECONDS);
        let (reauth, _) = fresh_code_after(&secret_bytes, login_step).await;
        svc.setup(
            admin_id,
            "admin@example.com",
            "TestPanel",
            Some("correct-password-1"),
            Some(&reauth),
        )
        .await
        .unwrap();
        assert!(
            svc.confirm(admin_id, &first_code, Some("correct-password-1"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn global_switch_off_refused_for_admin_without_binding() {
        // R-L3: switching the global switch off drops EVERY admin's
        // second factor, so a never-bound admin must not be able to do
        // it with just their password while another admin's binding is
        // enabled — there is no code of theirs to verify.
        let (svc, store) = build_service(true);
        let bound_admin = 54;
        let unbound_admin = 55;
        set_test_password(&store, bound_admin).await;
        set_test_password(&store, unbound_admin).await;
        let setup = svc
            .setup(
                bound_admin,
                "admin@example.com",
                "TestPanel",
                Some("correct-password-1"),
                None,
            )
            .await
            .unwrap();
        let secret_bytes = decode_secret(&setup.secret).unwrap();
        svc.confirm(
            bound_admin,
            &totp_code_at(&secret_bytes, now_unix_secs()).unwrap(),
            Some("correct-password-1"),
        )
        .await
        .unwrap();
        assert!(svc.status(bound_admin).await.unwrap().enabled);
        // The unbound admin cannot switch it off, with or without a
        // (meaningless) code.
        assert!(
            svc.set_global_enabled(unbound_admin, false, "correct-password-1", None)
                .await
                .is_err()
        );
        assert!(
            svc.set_global_enabled(unbound_admin, false, "correct-password-1", Some("123456"))
                .await
                .is_err()
        );
        assert!(svc.globally_enabled().await.unwrap());
        // The bound admin can, with password + a current code.
        let code = totp_code_at(&secret_bytes, now_unix_secs() + 30).unwrap();
        assert!(
            !svc.set_global_enabled(bound_admin, false, "correct-password-1", Some(&code))
                .await
                .unwrap()
        );
        assert!(!svc.globally_enabled().await.unwrap());
    }
}
