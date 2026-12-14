use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::AuthService;
use crate::crypto::password::{
    PasswordVerifyOutcome, dummy_verify_password_async, hash_password_argon2_async,
    is_legacy_password_algo, validate_login_password, validate_new_password, verify_password_async,
};
use crate::crypto::{constant_time_eq_str, sha256_hex};
use crate::db::{pg_kv_del, pg_kv_get, pg_kv_incr_with_ttl, pg_kv_set, pg_kv_set_nx, pg_kv_take};
use crate::error::{AppError, AppResult};
use crate::models::{Plan, User};
use crate::security::{frontend_page_url, frontend_url, sanitize_relative_redirect};
use crate::services::captcha::{CaptchaPayload, CaptchaService};
use crate::services::guest::{get_email_whitelist_suffixes, plan_transfer_to_bytes};
use crate::services::ip_ban::{self, IpBanConfig};
use crate::services::mail::{MailService, SendMailRequest};
use crate::services::two_factor::TwoFactorService;
use crate::services::{
    cache_keys, random_hex_32, random_six_digit_code, validate_and_normalize_email,
    verify_email_suffix,
};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const SESSION_TTL_SECONDS: i64 = 7 * 86_400; // 7 days (`C1` / `L4`)
const MAX_EMAIL_CODE_ATTEMPTS: i64 = 5;
const MAX_SEND_EMAIL_PER_IP: i64 = 15;
const MAX_LOGIN_ERRORS_PER_IP: i64 = 20;
/// Lifetime of a pending 2FA challenge issued after password login.
const TWO_FACTOR_CHALLENGE_TTL_SECONDS: u64 = 300;
/// Max code guesses per 2FA challenge (then the challenge is discarded).
const MAX_TWO_FACTOR_ATTEMPTS: i64 = 5;

// =============================================================================
// Request & Response DTOs (with utoipa OpenAPI schemas)
// =============================================================================

/// Authentication payload returned on successful register, login, or magic-link verify
/// (`App\Services\AuthService::generateAuthData`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuthDataResponse {
    /// 32-char subscription token (`user.token`)
    pub token: String,
    /// Bearer session credential (`"Bearer <token>"`)
    pub auth_data: String,
    /// Administrator flag
    pub is_admin: bool,
}

/// Request body for `POST /passport/comm/sendEmailVerify`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct SendEmailVerifyRequest {
    pub email: String,
    pub turnstile_token: Option<String>,
    pub recaptcha_data: Option<String>,
    pub recaptcha_v3_token: Option<String>,
}

/// Request body for `POST /passport/comm/pv`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct InvitePvRequest {
    pub invite_code: Option<String>,
}

/// Request body for `POST /passport/auth/register`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
    pub invite_code: Option<String>,
    pub email_code: Option<String>,
    pub turnstile_token: Option<String>,
    pub recaptcha_data: Option<String>,
    pub recaptcha_v3_token: Option<String>,
}

/// Request body for `POST /passport/auth/login`.
/// The captcha token fields mirror `RegisterRequest`: when captcha is
/// enabled the login page must solve a challenge first (anti-abuse), and
/// `login()` verifies the token before any credential check.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
    pub turnstile_token: Option<String>,
    pub recaptcha_data: Option<String>,
    pub recaptcha_v3_token: Option<String>,
}

/// Request body for `POST /passport/auth/loginTwoFactor` — completes a
/// password login that was challenged for a second factor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TwoFactorLoginRequest {
    /// Short-lived challenge token returned by `login` when 2FA is required.
    pub two_factor_token: String,
    /// 6-digit TOTP code from the authenticator app, or a recovery code.
    pub code: String,
}

/// Outcome of a password login: either a session, or a 2FA challenge.
#[derive(Debug, Clone)]
pub enum LoginOutcome {
    Authenticated(AuthDataResponse),
    RequiresTwoFactor { challenge_token: String },
}

/// Response body for `POST /passport/auth/login`. `token`/`auth_data` are
/// empty while a second factor is pending (kept as required strings so
/// existing login consumers keep compiling); `requires_two_factor` tells
/// the client to show the code step.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LoginResponse {
    pub requires_two_factor: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_factor_token: Option<String>,
    pub token: String,
    pub auth_data: String,
    pub is_admin: bool,
}

/// Request body for `POST /passport/auth/forget`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ForgetPasswordRequest {
    pub email: String,
    pub password: String,
    pub email_code: String,
}

/// Request body for `POST /passport/auth/loginWithMailLink`.
/// R-L7: the magic-link endpoint takes the same captcha fields as
/// `sendEmailVerify` — without them it was an unauthenticated,
/// captcha-free mail sender (spam / phishing abuse).
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct MailLinkRequest {
    pub email: String,
    pub redirect: Option<String>,
    pub turnstile_token: Option<String>,
    pub recaptcha_data: Option<String>,
    pub recaptcha_v3_token: Option<String>,
}

/// Request body for `POST /passport/auth/getQuickLoginUrl`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct QuickLoginUrlRequest {
    pub auth_data: Option<String>,
    pub redirect: Option<String>,
}

/// Query parameters for `GET /passport/auth/token2Login`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct Token2LoginQuery {
    pub token: Option<String>,
    pub verify: Option<String>,
    pub redirect: Option<String>,
}

/// Outcome of `GET /passport/auth/token2Login`.
#[derive(Debug, Clone)]
pub enum Token2LoginOutcome {
    Redirect(String),
    Authenticated(AuthDataResponse),
}

// =============================================================================
// Storage Abstraction for Passport Operations
// =============================================================================

#[derive(Debug, Clone)]
pub struct CreateUserSpec {
    pub email: String,
    pub password_hash: String,
    pub invite_code: Option<String>,
    pub invite_force: bool,
    pub invite_never_expire: bool,
    pub uuid: Uuid,
    pub subscription_token: String,
    pub remind_expire: bool,
    pub remind_traffic: bool,
    pub plan_id: Option<i64>,
    pub group_id: Option<i64>,
    pub transfer_enable: i64,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub expired_at: Option<DateTime<Utc>>,
    pub last_login_ip: Option<String>,
}

/// One login attempt for `v2_user_login_log` (admin "用户登录日志" page).
/// Passwords are never recorded — failures carry only the attempted email
/// and a short failure reason. `user_id` is `None` when the email belongs
/// to no account.
#[derive(Debug, Clone)]
pub struct NewLoginAttempt {
    pub user_id: Option<i64>,
    pub email: String,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub success: bool,
    pub failure_reason: Option<String>,
}

pub trait PassportStore: Send + Sync {
    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>>;
    fn cache_set(&self, key: &str, value: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<()>>;
    fn cache_del(&self, key: &str) -> BoxFuture<'_, AppResult<()>>;
    /// Atomically retrieves and removes `key` (`GETDEL` / Lua script) so one-time tokens cannot be replayed concurrently (`M13`).
    fn cache_take(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>>;
    /// Atomically sets `key` only when absent or expired (`SET key val NX EX ttl`).
    fn cache_set_nx(
        &self,
        key: &str,
        value: &str,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move {
            if self.cache_get(&k).await?.is_some() {
                return Ok(false);
            }
            self.cache_set(&k, &v, ttl_secs).await?;
            Ok(true)
        })
    }
    /// Atomically increments an integer rate/failure counter inside a fixed TTL window.
    fn cache_incr_with_ttl(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
        let k = key.to_string();
        Box::pin(async move {
            let current = self
                .cache_get(&k)
                .await?
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let next = current.saturating_add(1);
            self.cache_set(&k, &next.to_string(), ttl_secs).await?;
            Ok(next)
        })
    }

    fn user_exists_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<bool>>;
    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;

    fn increment_invite_pv(&self, code: &str) -> BoxFuture<'_, AppResult<()>>;

    /// Atomically validates/consumes invite code and inserts `v2_user` inside a DB transaction.
    fn create_user_transactional(&self, spec: CreateUserSpec) -> BoxFuture<'_, AppResult<User>>;

    /// Updates `last_login_at`, `last_login_ip`, and optionally upgrades legacy password hash to Argon2id.
    fn record_login<'a>(
        &'a self,
        user_id: i64,
        upgraded_hash: Option<&'a str>,
        client_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Upgrades ONLY the stored password hash (clearing legacy
    /// `password_algo` / `password_salt`) without touching
    /// `last_login_at` / `last_login_ip`. Used when a 2FA challenge is
    /// issued for a legacy-hash admin (AJ-L1): the rehash must land at
    /// challenge-issue time, because the plaintext password is not
    /// available later at verify time, while no successful login may be
    /// recorded yet. This is a required method (AM-L3): a silent
    /// no-op default would let a future store implementation drop the
    /// rehash without a compiler error — the same silent-drop shape
    /// AJ-L1 itself fixed.
    fn update_password_hash<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Appends one row to `v2_user_login_log`. Best-effort by contract:
    /// callers ignore the result, so a logging failure never breaks login.
    /// The default is a no-op (test harnesses); the PG store persists it.
    fn record_login_attempt<'a>(
        &'a self,
        _attempt: &'a NewLoginAttempt,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Resets user password, clears legacy algo/salt, and revokes existing sessions.
    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Creates a Sanctum-compatible `personal_access_tokens` entry and returns its `id`.
    /// `ip_address` / `user_agent` are the login client IP and raw User-Agent;
    /// `None` leaves the columns NULL (rendered as unknown device/IP).
    fn create_session_token<'a>(
        &'a self,
        user_id: i64,
        device_name: &'a str,
        token_sha256_hex: &'a str,
        expires_at: DateTime<Utc>,
        ip_address: Option<&'a str>,
        user_agent: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<i64>>;
}

/// Production PostgreSQL implementation of `PassportStore`.
/// Verification codes, one-time magic/quick-login tokens, send cooldowns, and login failure
/// counters are always persisted in PostgreSQL `v2_ephemeral_kv` with atomic `DELETE ... RETURNING`
/// so live toggling of optional Redis caching never invalidates in-flight codes or tokens.
pub struct PgRedisPassportStore {
    db: PgPool,
}

impl PgRedisPassportStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl PassportStore for PgRedisPassportStore {
    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { pg_kv_get(&self.db, &k).await })
    }

    fn cache_set(&self, key: &str, value: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move { pg_kv_set(&self.db, &k, &v, ttl_secs).await })
    }

    fn cache_del(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        Box::pin(async move { pg_kv_del(&self.db, &k).await })
    }

    fn cache_take(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { pg_kv_take(&self.db, &k).await })
    }

    fn cache_set_nx(
        &self,
        key: &str,
        value: &str,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move { pg_kv_set_nx(&self.db, &k, &v, ttl_secs).await })
    }

    fn cache_incr_with_ttl(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
        let k = key.to_string();
        Box::pin(async move { pg_kv_incr_with_ttl(&self.db, &k, ttl_secs).await })
    }

    fn user_exists_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<bool>> {
        let e = email.to_string();
        Box::pin(async move {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE email = $1)")
                    .bind(&e)
                    .fetch_one(&self.db)
                    .await?;
            Ok(exists)
        })
    }

    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let e = email.to_string();
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1")
                .bind(&e)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async move {
            let row: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(plan_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn increment_invite_pv(&self, code: &str) -> BoxFuture<'_, AppResult<()>> {
        let c = code.to_string();
        Box::pin(async move {
            sqlx::query(
                "UPDATE v2_invite_code SET pv = pv + 1, updated_at = NOW() WHERE code = $1",
            )
            .bind(&c)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn create_user_transactional(&self, spec: CreateUserSpec) -> BoxFuture<'_, AppResult<User>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;

            // Resolve & lock invite code inside transaction (`SELECT ... FOR UPDATE`)
            let mut invite_user_id: Option<i64> = None;
            if let Some(ref raw_code) = spec.invite_code {
                let trimmed_code = raw_code.trim();
                if !trimmed_code.is_empty() {
                    let invite_row: Option<(i64, i64)> = sqlx::query_as(
                        r#"
                        SELECT id, user_id
                        FROM v2_invite_code
                        WHERE code = $1 AND status = FALSE
                        FOR UPDATE
                        "#,
                    )
                    .bind(trimmed_code)
                    .fetch_optional(&mut *tx)
                    .await?;

                    match invite_row {
                        Some((inv_id, inviter_uid)) => {
                            if !spec.invite_never_expire {
                                sqlx::query(
                                    "UPDATE v2_invite_code SET status = TRUE, updated_at = NOW() WHERE id = $1",
                                )
                                .bind(inv_id)
                                .execute(&mut *tx)
                                .await?;
                            }
                            invite_user_id = Some(inviter_uid);
                        }
                        None if spec.invite_force => {
                            return Err(AppError::business(400, 400001, "Invalid invitation code"));
                        }
                        None => {}
                    }
                }
            }

            let insert_res: Result<User, sqlx::Error> = sqlx::query_as(
                r#"
                INSERT INTO v2_user (
                    invite_user_id, email, password, uuid, token,
                    remind_expire, remind_traffic, plan_id, group_id,
                    transfer_enable, speed_limit, device_limit, expired_at,
                    last_login_at, last_login_ip, created_at, updated_at
                )
                VALUES (
                    $1, $2, $3, $4, $5,
                    $6, $7, $8, $9,
                    $10, $11, $12, $13,
                    NOW(), $14, NOW(), NOW()
                )
                RETURNING *
                "#,
            )
            .bind(invite_user_id)
            .bind(&spec.email)
            .bind(&spec.password_hash)
            .bind(spec.uuid)
            .bind(&spec.subscription_token)
            .bind(spec.remind_expire)
            .bind(spec.remind_traffic)
            .bind(spec.plan_id)
            .bind(spec.group_id)
            .bind(spec.transfer_enable)
            .bind(spec.speed_limit)
            .bind(spec.device_limit)
            .bind(spec.expired_at)
            .bind(spec.last_login_ip.as_deref())
            .fetch_one(&mut *tx)
            .await;

            let user = match insert_res {
                Ok(u) => u,
                Err(sqlx::Error::Database(db_err)) if db_err.code().as_deref() == Some("23505") => {
                    return Err(AppError::business(400, 400201, "Email already exists"));
                }
                Err(other) => return Err(AppError::Database(other)),
            };

            tx.commit().await?;
            Ok(user)
        })
    }

    fn record_login<'a>(
        &'a self,
        user_id: i64,
        upgraded_hash: Option<&'a str>,
        client_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            match upgraded_hash {
                Some(new_hash) => {
                    sqlx::query(
                        r#"
                        UPDATE v2_user
                        SET password = $1,
                            password_algo = NULL,
                            password_salt = NULL,
                            last_login_at = NOW(),
                            last_login_ip = COALESCE($2, last_login_ip),
                            updated_at = NOW()
                        WHERE id = $3
                        "#,
                    )
                    .bind(new_hash)
                    .bind(client_ip)
                    .bind(user_id)
                    .execute(&self.db)
                    .await?;
                }
                None => {
                    sqlx::query(
                        r#"
                        UPDATE v2_user
                        SET last_login_at = NOW(),
                            last_login_ip = COALESCE($1, last_login_ip),
                            updated_at = NOW()
                        WHERE id = $2
                        "#,
                    )
                    .bind(client_ip)
                    .bind(user_id)
                    .execute(&self.db)
                    .await?;
                }
            }
            Ok(())
        })
    }

    /// AJ-L1: hash-only upgrade for the 2FA-challenge path — same
    /// password/algo/salt columns as the `Some` arm of `record_login`,
    /// but WITHOUT the `last_login_at` / `last_login_ip` update: the
    /// login has not completed yet (2FA pending), so nothing about a
    /// successful login may be recorded.
    fn update_password_hash<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            sqlx::query(
                r#"
                UPDATE v2_user
                SET password = $1,
                    password_algo = NULL,
                    password_salt = NULL,
                    updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(new_argon2_hash)
            .bind(user_id)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn record_login_attempt<'a>(
        &'a self,
        attempt: &'a NewLoginAttempt,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_user_login_log
                    (user_id, email, ip, user_agent, success, failure_reason, created_at)
                VALUES ($1, $2, $3, $4, $5, $6, NOW())
                "#,
            )
            .bind(attempt.user_id)
            .bind(&attempt.email)
            .bind(attempt.ip.as_deref())
            .bind(attempt.user_agent.as_deref())
            .bind(attempt.success)
            .bind(attempt.failure_reason.as_deref())
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            sqlx::query(
                r#"
                UPDATE v2_user
                SET password = $1,
                    password_algo = NULL,
                    password_salt = NULL,
                    updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(new_argon2_hash)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;

            sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;

            tx.commit().await?;
            Ok(())
        })
    }

    fn create_session_token<'a>(
        &'a self,
        user_id: i64,
        device_name: &'a str,
        token_sha256_hex: &'a str,
        expires_at: DateTime<Utc>,
        ip_address: Option<&'a str>,
        user_agent: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<i64>> {
        Box::pin(async move {
            let id: i64 = sqlx::query_scalar(
                r#"
                INSERT INTO personal_access_tokens (
                    tokenable_type, tokenable_id, name, token, abilities, expires_at, ip_address, user_agent, created_at, updated_at
                )
                VALUES ('App\Models\User', $1, $2, $3, '["*"]'::jsonb, $4, $5, $6, NOW(), NOW())
                RETURNING id
                "#,
            )
            .bind(user_id)
            .bind(device_name)
            .bind(token_sha256_hex)
            .bind(expires_at)
            .bind(ip_address)
            .bind(user_agent)
            .fetch_one(&self.db)
            .await?;
            Ok(id)
        })
    }
}

// =============================================================================
// PassportService (Register, Login, Email Verify, Forget, Magic Link, Quick URL)
// =============================================================================

#[derive(Clone)]
pub struct PassportService {
    settings: SettingService,
    captcha: CaptchaService,
    mail: MailService,
    auth: AuthService,
    store: Arc<dyn PassportStore>,
    /// Admin 2FA service (`None` in unit tests / minimal harnesses — login
    /// then behaves exactly as before, never issuing a challenge).
    two_factor: Option<Arc<TwoFactorService>>,
}

impl PassportService {
    pub fn new(
        settings: SettingService,
        captcha: CaptchaService,
        mail: MailService,
        auth: AuthService,
        store: Arc<dyn PassportStore>,
        two_factor: Option<Arc<TwoFactorService>>,
    ) -> Self {
        Self {
            settings,
            captcha,
            mail,
            auth,
            store,
            two_factor,
        }
    }

    /// Issues a Sanctum-compatible stateful session token (`AuthService::generateAuthData`).
    async fn issue_auth_data(
        &self,
        user: &User,
        ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<AuthDataResponse> {
        let plain_secret = format!("{}{}", random_hex_32(), random_hex_32());
        let token_hash = sha256_hex(&plain_secret);
        let device_name = &random_hex_32()[..20];
        let expires_at = Utc::now() + Duration::seconds(SESSION_TTL_SECONDS);

        let _session_id = self
            .store
            .create_session_token(
                user.id,
                device_name,
                &token_hash,
                expires_at,
                ip,
                user_agent,
            )
            .await?;

        Ok(AuthDataResponse {
            token: user.token.clone(),
            auth_data: format!("Bearer {plain_secret}"),
            is_admin: user.is_admin,
        })
    }

    fn validate_email_input(raw: &str) -> AppResult<String> {
        if raw.trim().is_empty() {
            return Err(AppError::validation("Email can not be empty"));
        }
        validate_and_normalize_email(raw)
            .ok_or_else(|| AppError::validation("Email format is incorrect"))
    }

    /// 1. `POST /passport/comm/sendEmailVerify` (`Passport\CommController@sendEmailVerify`).
    pub async fn send_email_verify(
        &self,
        req: &SendEmailVerifyRequest,
        client_ip: Option<&str>,
    ) -> AppResult<bool> {
        let email = Self::validate_email_input(&req.email)?;

        // Risk-control 1: Human captcha verification FIRST (R3-L4, same
        // order as `send_login_mail_link`): no IP quota is consumed
        // before the challenge passes — a failed captcha used to burn
        // one send from the shared 15/10-min budget, so 15 failures
        // could lock the whole IP (CGNAT / shared egress) out of
        // registration codes for 10 minutes.
        self.captcha
            .verify(&CaptchaPayload {
                turnstile_token: req.turnstile_token.clone(),
                recaptcha_data: req.recaptcha_data.clone(),
                recaptcha_v3_token: req.recaptcha_v3_token.clone(),
                remote_ip: client_ip.map(str::to_string),
            })
            .await?;

        // Per-IP email verification send rate limit (`H1`)
        if let Some(ip) = client_ip.filter(|s| !s.trim().is_empty()) {
            let ip_key = cache_keys::send_email_ip_limit(ip);
            // R2-L5: atomic INCR inside the fixed 600 s window (the
            // production store implements it as one INCR + EXPIRE-on-first
            // Lua/statement, so concurrent sends cannot read the same
            // count and slip past the cap). Fail-closed on cache errors,
            // as the old read path was.
            let sent = self.store.cache_incr_with_ttl(&ip_key, 600).await?;
            if sent > MAX_SEND_EMAIL_PER_IP {
                return Err(AppError::TooManyRequests(
                    "Email verification code has been sent too frequently, please try again later"
                        .to_string(),
                ));
            }
        }

        // Risk-control 2: Email suffix whitelist (bypassed for already-registered users resetting password)
        if self
            .settings
            .get_bool("email_whitelist_enable", false)
            .await?
        {
            let is_registered = self.store.user_exists_by_email(&email).await?;
            if !is_registered {
                let suffixes = get_email_whitelist_suffixes(&self.settings).await?;
                if !verify_email_suffix(&req.email, &suffixes) {
                    return Err(AppError::business(
                        400,
                        400001,
                        "Email suffix is not in whitelist",
                    ));
                }
            }
        }

        // Risk-control 3: atomic 60-second per-email send cooldown (`SET NX EX 60`)
        let cooldown_key = cache_keys::last_send_email_verify_timestamp(&email);
        let acquired = self
            .store
            .cache_set_nx(&cooldown_key, &Utc::now().timestamp().to_string(), 60)
            .await?;
        if !acquired {
            return Err(AppError::business(
                400,
                400001,
                "Email verification code has been sent, please request again later",
            ));
        }

        let code = random_six_digit_code();
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self.settings.get_string("app_url", "").await?;
        let subject = format!("{app_name}Email verification code");

        let mut vars = HashMap::with_capacity(3);
        vars.insert("name".to_string(), app_name);
        vars.insert("code".to_string(), code.clone());
        vars.insert("url".to_string(), frontend_url(&app_url));

        self.store
            .cache_set(&cache_keys::email_verify_code(&email), &code, 300)
            .await?;
        let _ = self
            .store
            .cache_del(&cache_keys::email_verify_attempts(&email))
            .await;

        // `MailService::send_email` returns `Ok(Some(err_msg))` when the SMTP
        // transport itself failed (e.g. SMTP unconfigured) — that is a real
        // send failure, not a success. Only `Ok(None)` means the code was
        // actually sent. Treating `Ok(Some(..))` as success used to show
        // "code sent" while the user never received anything.
        match self
            .mail
            .send_email(SendMailRequest {
                email,
                subject,
                template_name: "verify".to_string(),
                template_vars: vars,
            })
            .await
        {
            Ok(None) => {}
            Ok(Some(msg)) => {
                let _ = self.store.cache_del(&cooldown_key).await;
                return Err(AppError::business(500, 500, format!("发送失败: {msg}")));
            }
            Err(err) => {
                let _ = self.store.cache_del(&cooldown_key).await;
                return Err(err);
            }
        }

        Ok(true)
    }

    /// 2. `POST /passport/comm/pv` (`Passport\CommController@pv`).
    pub async fn record_invite_pv(&self, req: &InvitePvRequest) -> AppResult<bool> {
        if let Some(ref code) = req.invite_code {
            let trimmed = code.trim();
            if !trimmed.is_empty() && trimmed.len() <= 64 {
                self.store.increment_invite_pv(trimmed).await?;
            }
        }
        Ok(true)
    }

    /// 3. `POST /passport/auth/register` (`AuthController@register` + `RegisterService`).
    pub async fn register(
        &self,
        req: &RegisterRequest,
        client_ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<AuthDataResponse> {
        let email = Self::validate_email_input(&req.email)?;
        validate_new_password(&req.password)?;

        // Branch 1: Per-IP registration rate limit — enforced
        // atomically just before user creation below (INT1-M1), NOT
        // here. The old code read the count here with a plain
        // `cache_get` and only incremented after creation, so every
        // request in a concurrent burst read the same pre-burst count
        // and sailed past the cap. Incrementing first (and rejecting
        // when the returned count exceeds the cap) closes the burst,
        // mirroring `send_email_verify`. Only requests that pass every
        // validation branch below reach the increment, so failed
        // validations do not consume a slot.
        let ip_limit_enabled = self
            .settings
            .get_bool("register_limit_by_ip_enable", true)
            .await?;
        let ip_key = client_ip.map(cache_keys::register_ip_rate_limit);

        // Branch 2: Human captcha verification — only when email verification
        // is OFF. When `email_verify` is ON, the challenge already happened
        // at the send-code step (`send_email_verify` Risk-control 1) and the
        // one-time email code is itself the credential, so one registration
        // flow is challenged exactly once; verifying here again would reject
        // the request because that token was already consumed. When email
        // verification is OFF there is no send-code step, so registration
        // itself must carry the challenge.
        if !self.settings.get_bool("email_verify", false).await? {
            self.captcha
                .verify(&CaptchaPayload {
                    turnstile_token: req.turnstile_token.clone(),
                    recaptcha_data: req.recaptcha_data.clone(),
                    recaptcha_v3_token: req.recaptcha_v3_token.clone(),
                    remote_ip: client_ip.map(str::to_string),
                })
                .await?;
        }

        // Branch 3: Email suffix whitelist
        if self
            .settings
            .get_bool("email_whitelist_enable", false)
            .await?
        {
            let suffixes = get_email_whitelist_suffixes(&self.settings).await?;
            if !verify_email_suffix(&req.email, &suffixes) {
                return Err(AppError::business(
                    400,
                    400001,
                    "Email suffix is not in the Whitelist",
                ));
            }
        }

        // Branch 4: Gmail alias dot/plus restriction
        if self
            .settings
            .get_bool("email_gmail_limit_enable", false)
            .await?
        {
            let prefix = req.email.split('@').next().unwrap_or("");
            if prefix.contains('.') || prefix.contains('+') {
                return Err(AppError::business(
                    400,
                    400001,
                    "Gmail alias is not supported",
                ));
            }
        }

        // Branch 5: Registration closed switch
        if self.settings.get_bool("stop_register", false).await? {
            return Err(AppError::business(400, 400001, "Registration has closed"));
        }

        // Branch 6: Forced invitation code presence
        let invite_force = self.settings.get_bool("invite_force", false).await?;
        let clean_invite = req
            .invite_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if invite_force && clean_invite.is_none() {
            return Err(AppError::validation(
                "You must use the invitation code to register",
            ));
        }

        // Branch 7: Email verification code check (with brute-force attempt cap `L15` + atomic consume `M13`)
        let email_verify_enabled = self.settings.get_bool("email_verify", false).await?;
        let verify_key = cache_keys::email_verify_code(&email);
        let attempts_key = cache_keys::email_verify_attempts(&email);
        if email_verify_enabled {
            let code = req
                .email_code
                .as_deref()
                .map(str::trim)
                .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| AppError::validation("Email verification code cannot be empty"))?;

            let attempts = self
                .store
                .cache_get(&attempts_key)
                .await?
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            if attempts >= MAX_EMAIL_CODE_ATTEMPTS {
                let _ = self.store.cache_del(&verify_key).await;
                return Err(AppError::TooManyRequests(
                    "Too many incorrect email verification attempts, please request a new code"
                        .to_string(),
                ));
            }

            let cached_code = self.store.cache_get(&verify_key).await?;
            match cached_code {
                Some(ref expected) if constant_time_eq_str(expected, code) => {}
                _ => {
                    let next_attempts = self
                        .store
                        .cache_incr_with_ttl(&attempts_key, 300)
                        .await
                        .unwrap_or(attempts + 1);
                    if next_attempts >= MAX_EMAIL_CODE_ATTEMPTS {
                        let _ = self.store.cache_del(&verify_key).await;
                    }
                    return Err(AppError::business(
                        400,
                        400001,
                        "Incorrect email verification code",
                    ));
                }
            }
        }

        // Branch 8: Pre-check duplicate email
        if self.store.user_exists_by_email(&email).await? {
            return Err(AppError::business(400, 400201, "Email already exists"));
        }

        // Atomically consume the one-time email verification code right before user creation (`M13`)
        if email_verify_enabled {
            let code = req.email_code.as_deref().map(str::trim).unwrap_or_default();
            let taken = self.store.cache_take(&verify_key).await?;
            if !taken
                .as_deref()
                .is_some_and(|expected| constant_time_eq_str(expected, code))
            {
                return Err(AppError::business(
                    400,
                    400001,
                    "Incorrect email verification code",
                ));
            }
            let _ = self.store.cache_del(&attempts_key).await;
        }

        // Resolve trial / registration gift plan (`UserService::setTryOutPlan`)
        let try_out_plan_id = self.settings.get_i64("try_out_plan_id", 0).await?;
        let (plan_id, group_id, transfer_enable, speed_limit, device_limit, expired_at) =
            if try_out_plan_id > 0 {
                match self.store.find_plan_by_id(try_out_plan_id).await? {
                    Some(plan) => {
                        let try_out_hours = self.settings.get_i64("try_out_hour", 1).await?.max(0);
                        let exp =
                            Utc::now() + Duration::seconds(try_out_hours.saturating_mul(3600));
                        (
                            Some(plan.id),
                            plan.group_id,
                            plan_transfer_to_bytes(plan.transfer_enable),
                            plan.speed_limit,
                            plan.device_limit,
                            Some(exp),
                        )
                    }
                    None => (None, None, 0, None, None, None),
                }
            } else {
                (None, None, 0, None, None, None)
            };

        let remind_expire = self
            .settings
            .get_bool("default_remind_expire", true)
            .await?;
        let remind_traffic = self
            .settings
            .get_bool("default_remind_traffic", true)
            .await?;
        let invite_never_expire = self.settings.get_bool("invite_never_expire", false).await?;
        let password_hash = hash_password_argon2_async(&req.password).await?;

        // Branch 1 (enforced here): per-IP registration rate limit
        // (INT1-M1). Atomic increment-first, then reject when the
        // returned count exceeds the cap — the production store
        // implements `cache_incr_with_ttl` as a single atomic
        // operation, so concurrent bursts each draw a distinct count
        // and at most `max_count` of them pass. The boundary matches
        // the old check (`current >= max` rejects): increment-then-
        // `new > max` admits exactly `max_count` registrations. A
        // failure after this point (e.g. a duplicate-email race at
        // creation) consumes one slot — fail-closed, same posture as
        // the mail-code quotas.
        if ip_limit_enabled && let Some(ref key) = ip_key {
            let expire_mins = self
                .settings
                .get_i64("register_limit_expire", 60)
                .await?
                .max(1);
            let ttl = u64::try_from(expire_mins.saturating_mul(60)).unwrap_or(3600);
            let max_count = self.settings.get_i64("register_limit_count", 3).await?;
            let new_count = self.store.cache_incr_with_ttl(key, ttl).await?;
            if new_count > max_count {
                let minutes = self.settings.get_i64("register_limit_expire", 60).await?;
                return Err(AppError::TooManyRequests(format!(
                    "Register frequently, please try again after {minutes} minute"
                )));
            }
        }

        let created_user = self
            .store
            .create_user_transactional(CreateUserSpec {
                email: email.clone(),
                password_hash,
                invite_code: clean_invite,
                invite_force,
                invite_never_expire,
                uuid: Uuid::new_v4(),
                subscription_token: random_hex_32(),
                remind_expire,
                remind_traffic,
                plan_id,
                group_id,
                transfer_enable,
                speed_limit,
                device_limit,
                expired_at,
                last_login_ip: client_ip.map(str::to_string),
            })
            .await?;

        self.issue_auth_data(&created_user, client_ip, user_agent)
            .await
    }

    /// Best-effort login-attempt log (`v2_user_login_log`): a failed INSERT
    /// must never break login, so the result is swallowed here on purpose.
    async fn log_login_attempt(&self, attempt: NewLoginAttempt) {
        let _ = self.store.record_login_attempt(&attempt).await;
    }

    /// IP-ban accounting for one failed email/password login
    /// (unknown email, wrong password, failed admin captcha).
    /// Best-effort: cache failures never change the login outcome.
    /// Coexists with the per-account `password_limit_*` lock and the
    /// per-IP login rate limit; this layer additionally bans the IP
    /// panel-wide once `ip_ban_login_threshold` failures land inside
    /// the counting window (enforced by the API middleware).
    async fn record_login_failure_for_ip_ban(&self, client_ip: Option<&str>) {
        let Some(ip) = client_ip.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let cfg = IpBanConfig::load(&self.settings).await;
        if !cfg.enabled || ip_ban::is_exempt_ip(ip, &cfg.whitelist) {
            return;
        }
        if let Ok(count) = self
            .store
            .cache_incr_with_ttl(&ip_ban::login_fail_count_key(ip), cfg.window_ttl_secs())
            .await
            && count >= cfg.login_threshold
        {
            let rec =
                ip_ban::BanRecord::new(ip_ban::BAN_REASON_LOGIN, count, cfg.window_minutes, "");
            let _ = self
                .store
                .cache_set(&ip_ban::ban_key(ip), &rec.encode(), cfg.ban_ttl_secs())
                .await;
            tracing::warn!(ip = %ip, count, ban_minutes = cfg.ban_minutes, "IP banned: login failure threshold reached");
        }
    }

    /// 4. `POST /passport/auth/login` (`AuthController@login` + `LoginService::login`).
    pub async fn login(
        &self,
        req: &LoginRequest,
        client_ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<LoginOutcome> {
        let email = Self::validate_email_input(&req.email)?;
        validate_login_password(&req.password)?;

        // Per-IP key for the failure rate limit below (also used to count
        // unknown-email attempts).
        let ip_err_key = client_ip
            .filter(|s| !s.trim().is_empty())
            .map(cache_keys::login_ip_error_limit);

        // Human captcha verification (anti-abuse), uniform for every
        // login: the user switch gates all logins first, so the error is
        // identical for admin, regular, and unknown emails and no
        // pre-auth lookup can leak account class. (The previous
        // account-aware gate was an admin-enumeration oracle: a token-less
        // probe returned the captcha error for non-admins but sailed past
        // it for admins whenever the two switches differed, and it ran
        // before the rate limits so probing was unlimited.)
        // The admin switch is an additional layer, not a way to weaken
        // the user gate — it only applies when the user gate is off (see
        // below). The admin page renders its widget whenever either
        // switch requires a token (`is_admin_captcha` in guest config),
        // so admin login is never left without a widget to solve.
        let captcha_payload = CaptchaPayload {
            turnstile_token: req.turnstile_token.clone(),
            recaptcha_data: req.recaptcha_data.clone(),
            recaptcha_v3_token: req.recaptcha_v3_token.clone(),
            remote_ip: client_ip.map(str::to_string),
        };
        let user_captcha = self.settings.get_bool("captcha_enable", false).await?;
        self.captcha
            .verify_if_enabled(user_captcha, &captcha_payload)
            .await?;

        // Per-IP login failure rate limit (`H1`)
        let mut ip_errors: i64 = 0;
        if let Some(ref ikey) = ip_err_key {
            ip_errors = self
                .store
                .cache_get(ikey)
                .await?
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            if ip_errors >= MAX_LOGIN_ERRORS_PER_IP {
                self.log_login_attempt(NewLoginAttempt {
                    user_id: None,
                    email: email.clone(),
                    ip: client_ip.map(str::to_string),
                    user_agent: user_agent.map(str::to_string),
                    success: false,
                    failure_reason: Some("登录尝试过于频繁".to_string()),
                })
                .await;
                return Err(AppError::TooManyRequests(
                    "Too many failed login attempts from your IP, please try again later."
                        .to_string(),
                ));
            }
        }

        let pwd_limit_enabled = self
            .settings
            .get_bool("password_limit_enable", true)
            .await?;
        let err_key = cache_keys::password_error_limit(&email);
        let mut current_errors: i64 = 0;

        if pwd_limit_enabled {
            current_errors = self
                .store
                .cache_get(&err_key)
                .await?
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let max_errors = self.settings.get_i64("password_limit_count", 5).await?;
            if current_errors >= max_errors {
                let minutes = self.settings.get_i64("password_limit_expire", 60).await?;
                self.log_login_attempt(NewLoginAttempt {
                    user_id: None,
                    email: email.clone(),
                    ip: client_ip.map(str::to_string),
                    user_agent: user_agent.map(str::to_string),
                    success: false,
                    failure_reason: Some("登录尝试过于频繁".to_string()),
                })
                .await;
                return Err(AppError::TooManyRequests(format!(
                    "密码错误次数过多，请 {minutes} 分钟后再试。"
                )));
            }
        }

        // Account lookup happens only after the uniform user gate and
        // both rate limits, so unauthenticated bots cannot force a DB
        // lookup or probe account class without a valid token (when the
        // user gate is on) or within the per-IP budget (when it is off).
        let user_opt = self.store.find_user_by_email(&email).await?;

        // Admin-only captcha layer: applies only when the user gate did
        // not already require a token. Admin accounts need a token when
        // the effective admin switch is on (it defaults to following the
        // user switch when never explicitly saved). A failed admin-gate
        // captcha counts toward the per-IP failure budget, so probing
        // admin status through this gate is bounded by the same cap as
        // password guessing.
        if !user_captcha
            && let Some(user) = &user_opt
            && user.is_admin
        {
            let admin_captcha = self.settings.admin_captcha_enabled().await?;
            if let Err(e) = self
                .captcha
                .verify_if_enabled(admin_captcha, &captcha_payload)
                .await
            {
                if let Some(ref ikey) = ip_err_key {
                    let _ = self.store.cache_incr_with_ttl(ikey, 900).await;
                }
                self.record_login_failure_for_ip_ban(client_ip).await;
                return Err(e);
            }
        }

        let Some(user) = user_opt else {
            // L14: Run dummy Argon2id verification so non-existent email takes identical CPU time!
            dummy_verify_password_async(&req.password).await;
            if let Some(ref ikey) = ip_err_key {
                let _ = self.store.cache_incr_with_ttl(ikey, 900).await;
            }
            self.record_login_failure_for_ip_ban(client_ip).await;
            self.log_login_attempt(NewLoginAttempt {
                user_id: None,
                email: email.clone(),
                ip: client_ip.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                success: false,
                failure_reason: Some("邮箱或密码错误".to_string()),
            })
            .await;
            return Err(AppError::business(
                400,
                400001,
                "Incorrect email or password",
            ));
        };

        // F-18 kill-switch: when `legacy_password_verify_enabled` is false (default
        // true), accounts still on a legacy md5/sha256 hash can no longer log in with
        // a password — they must use the email reset flow, which re-hashes to Argon2id.
        // The dummy Argon2 verify keeps the timing identical to an unknown email
        // (L-4) and the failure flows through the normal invalid-password branch below.
        let legacy_verify_enabled = self
            .settings
            .get_bool("legacy_password_verify_enabled", true)
            .await
            .unwrap_or(true);
        let verify_outcome =
            if !legacy_verify_enabled && is_legacy_password_algo(user.password_algo.as_deref()) {
                dummy_verify_password_async(&req.password).await;
                PasswordVerifyOutcome {
                    valid: false,
                    needs_rehash: false,
                }
            } else {
                verify_password_async(
                    &req.password,
                    &user.password,
                    user.password_algo.as_deref(),
                    user.password_salt.as_deref(),
                )
                .await?
            };

        if !verify_outcome.valid {
            if pwd_limit_enabled {
                let expire_mins = self
                    .settings
                    .get_i64("password_limit_expire", 60)
                    .await?
                    .max(1);
                let ttl = u64::try_from(expire_mins.saturating_mul(60)).unwrap_or(3600);
                let _ = self.store.cache_incr_with_ttl(&err_key, ttl).await;
            }
            if let Some(ref ikey) = ip_err_key {
                let _ = self.store.cache_incr_with_ttl(ikey, 900).await;
            }
            self.record_login_failure_for_ip_ban(client_ip).await;
            self.log_login_attempt(NewLoginAttempt {
                user_id: Some(user.id),
                email: email.clone(),
                ip: client_ip.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                success: false,
                failure_reason: Some("邮箱或密码错误".to_string()),
            })
            .await;
            return Err(AppError::business(
                400,
                400001,
                "Incorrect email or password",
            ));
        }

        if user.banned {
            self.log_login_attempt(NewLoginAttempt {
                user_id: Some(user.id),
                email: email.clone(),
                ip: client_ip.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                success: false,
                failure_reason: Some("账号已被停用".to_string()),
            })
            .await;
            return Err(AppError::business(
                400,
                400001,
                "Your account has been suspended",
            ));
        }

        // Transparently rehash legacy MD5 / SHA256 passwords to Argon2id on successful login
        let upgraded_hash = if verify_outcome.needs_rehash {
            Some(hash_password_argon2_async(&req.password).await?)
        } else {
            None
        };

        // Admin 2FA: the password is verified — if this admin has 2FA
        // enabled (and the global switch is on), issue a short-lived
        // challenge instead of a session. No successful login is recorded
        // yet; the session is only issued by `verify_two_factor_login`.
        // AJ-L1: a legacy-hash rehash is applied HERE, at challenge-issue
        // time — the plaintext password is present now but is not
        // available later at verify time, and nothing later ever applied
        // it. Only the password hash is updated; `last_login_at` /
        // `last_login_ip` still wait for the completed 2FA.
        if user.is_admin
            && let Some(two_factor) = self.two_factor.as_ref()
            && two_factor.login_requires_code(user.id).await?
        {
            if let Some(hash) = upgraded_hash.as_deref() {
                self.store.update_password_hash(user.id, hash).await?;
            }
            let challenge_token = random_hex_32();
            self.store
                .cache_set(
                    &cache_keys::two_factor_challenge(&challenge_token),
                    &user.id.to_string(),
                    TWO_FACTOR_CHALLENGE_TTL_SECONDS,
                )
                .await?;
            return Ok(LoginOutcome::RequiresTwoFactor { challenge_token });
        }

        self.store
            .record_login(user.id, upgraded_hash.as_deref(), client_ip)
            .await?;

        if pwd_limit_enabled && current_errors > 0 {
            let _ = self.store.cache_del(&err_key).await;
        }
        if let Some(ref ikey) = ip_err_key
            && ip_errors > 0
        {
            let _ = self.store.cache_del(ikey).await;
        }
        // Successful login clears the IP-ban failure counter so a
        // legitimate user who finally typed it right starts fresh.
        if let Some(ip) = client_ip.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = self
                .store
                .cache_del(&ip_ban::login_fail_count_key(ip))
                .await;
        }

        let auth_data = self.issue_auth_data(&user, client_ip, user_agent).await?;
        self.log_login_attempt(NewLoginAttempt {
            user_id: Some(user.id),
            email: email.clone(),
            ip: client_ip.map(str::to_string),
            user_agent: user_agent.map(str::to_string),
            success: true,
            failure_reason: None,
        })
        .await;
        Ok(LoginOutcome::Authenticated(auth_data))
    }

    /// Completes a password login challenged for a second factor
    /// (`POST /passport/auth/loginTwoFactor`).
    ///
    /// The challenge token is single-purpose (5 minutes, max 5 guesses);
    /// a correct TOTP code (anti-replay guarded) or an unused recovery
    /// code completes the login and issues the session.
    pub async fn verify_two_factor_login(
        &self,
        req: &TwoFactorLoginRequest,
        client_ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<AuthDataResponse> {
        let token = req.two_factor_token.trim();
        let challenge_key = cache_keys::two_factor_challenge(token);
        let attempts_key = cache_keys::two_factor_challenge_attempts(token);
        let Some(user_id_str) = self.store.cache_get(&challenge_key).await? else {
            return Err(AppError::business(
                400,
                400004,
                "双因素认证已过期，请重新登录",
            ));
        };
        let user_id: i64 = user_id_str
            .parse()
            .map_err(|_| AppError::business(400, 400004, "双因素认证已过期，请重新登录"))?;

        let attempts = self
            .store
            .cache_incr_with_ttl(&attempts_key, TWO_FACTOR_CHALLENGE_TTL_SECONDS)
            .await?;
        if attempts > MAX_TWO_FACTOR_ATTEMPTS {
            let _ = self.store.cache_del(&challenge_key).await;
            let _ = self.store.cache_del(&attempts_key).await;
            return Err(AppError::TooManyRequests(
                "验证尝试过于频繁，请重新登录".to_string(),
            ));
        }

        let Some(two_factor) = self.two_factor.as_ref() else {
            return Err(AppError::Internal(anyhow::anyhow!(
                "two-factor service is not configured"
            )));
        };
        let ok = two_factor.verify_login_code(user_id, &req.code).await?;
        let user = self.store.find_user_by_id(user_id).await?;
        if !ok {
            self.record_login_failure_for_ip_ban(client_ip).await;
            self.log_login_attempt(NewLoginAttempt {
                user_id: Some(user_id),
                email: user.as_ref().map(|u| u.email.clone()).unwrap_or_default(),
                ip: client_ip.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                success: false,
                failure_reason: Some("双因素验证码错误".to_string()),
            })
            .await;
            return Err(AppError::business(400, 400003, "验证码错误"));
        }
        let Some(user) = user else {
            let _ = self.store.cache_del(&challenge_key).await;
            return Err(AppError::business(
                400,
                400004,
                "双因素认证已过期，请重新登录",
            ));
        };
        if user.banned {
            self.log_login_attempt(NewLoginAttempt {
                user_id: Some(user.id),
                email: user.email.clone(),
                ip: client_ip.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                success: false,
                failure_reason: Some("账号已被停用".to_string()),
            })
            .await;
            return Err(AppError::business(
                400,
                400001,
                "Your account has been suspended",
            ));
        }

        let _ = self.store.cache_del(&challenge_key).await;
        let _ = self.store.cache_del(&attempts_key).await;
        self.store.record_login(user.id, None, client_ip).await?;
        let auth_data = self.issue_auth_data(&user, client_ip, user_agent).await?;
        self.log_login_attempt(NewLoginAttempt {
            user_id: Some(user.id),
            email: user.email.clone(),
            ip: client_ip.map(str::to_string),
            user_agent: user_agent.map(str::to_string),
            success: true,
            failure_reason: None,
        })
        .await;
        Ok(auth_data)
    }

    /// 5. `POST /passport/auth/forget` (`AuthController@forget` + `LoginService::resetPassword`).
    pub async fn reset_password(&self, req: &ForgetPasswordRequest) -> AppResult<bool> {
        let email = Self::validate_email_input(&req.email)?;
        validate_new_password(&req.password)?;

        let code = req.email_code.trim();
        if code.is_empty() {
            return Err(AppError::validation(
                "Email verification code cannot be empty",
            ));
        }
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AppError::validation("Incorrect email verification code"));
        }

        let forget_key = cache_keys::forget_request_limit(&email);
        let attempts = self
            .store
            .cache_get(&forget_key)
            .await?
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        if attempts >= 3 {
            let _ = self
                .store
                .cache_del(&cache_keys::email_verify_code(&email))
                .await;
            return Err(AppError::TooManyRequests(
                "Reset failed, Please try again later".to_string(),
            ));
        }

        let verify_key = cache_keys::email_verify_code(&email);
        let cached_code = self.store.cache_get(&verify_key).await?;
        match cached_code {
            Some(ref expected) if constant_time_eq_str(expected, code) => {}
            _ => {
                let next_attempts = self
                    .store
                    .cache_incr_with_ttl(&forget_key, 300)
                    .await
                    .unwrap_or(attempts + 1);
                if next_attempts >= 3 {
                    let _ = self.store.cache_del(&verify_key).await;
                }
                return Err(AppError::business(
                    400,
                    400001,
                    "Incorrect email verification code",
                ));
            }
        }

        // L-6: do not oracle account existence here. The code was already verified
        // above, so this branch is only reachable if the account was deleted between
        // the code being sent and this reset — but the reply must stay identical to
        // the wrong-code error either way.
        let Some(user) = self.store.find_user_by_email(&email).await? else {
            return Err(AppError::business(
                400,
                400001,
                "Incorrect email verification code",
            ));
        };

        // Atomically consume verification code (`M13`)
        let taken = self.store.cache_take(&verify_key).await?;
        if !taken
            .as_deref()
            .is_some_and(|expected| constant_time_eq_str(expected, code))
        {
            return Err(AppError::business(
                400,
                400001,
                "Incorrect email verification code",
            ));
        }

        let new_hash = hash_password_argon2_async(&req.password).await?;
        self.store.reset_user_password(user.id, &new_hash).await?;
        self.auth.invalidate_user(user.id).await;
        let _ = self.store.cache_del(&forget_key).await;

        Ok(true)
    }

    /// Resolves trusted base frontend URL from `admin_setting('app_url')` ONLY (F-08).
    ///
    /// FAILS CLOSED when `app_url` is unset: magic-link / quick-login URLs are never
    /// built from request `Origin`/`Referer`/`Host` headers — a validated public URL
    /// cannot distinguish the operator's real domain from an attacker's own public
    /// https domain, so any header fallback lets an attacker mail the victim a login
    /// link pointing at the attacker's host and harvest the one-time `verify` code.
    /// Operators must configure `app_url` before enabling mail-link / quick login.
    async fn resolve_base_url(&self) -> AppResult<String> {
        let configured = self.settings.get_string("app_url", "").await?;
        if !configured.trim().is_empty() {
            return Ok(configured.trim().trim_end_matches('/').to_string());
        }
        Err(AppError::business(
            400,
            400,
            "System app_url is not configured",
        ))
    }

    /// 6. `POST /passport/auth/loginWithMailLink` (`MailLinkService::handleMailLink`).
    ///
    /// R-L7 / R2-M1 / R2-L5: same abuse controls as `send_email_verify`,
    /// but on their own budget — a per-IP send limit
    /// (`MAX_SEND_EMAIL_PER_IP` per 10 minutes, on the dedicated
    /// `MAIL_LINK_IP_LIMIT_*` counter, not the shared registration-code
    /// budget: a code burst must not block magic-link login or vice
    /// versa), captcha verification, and the per-email 60 s cooldown.
    /// Order matters: captcha is verified BEFORE the IP counter is
    /// touched (R2-M1) — otherwise a forged client IP could have its
    /// quota burned with no challenge solved at all. The counter is an
    /// atomic INCR and the cooldown an atomic `SET NX EX 60` (R2-L5),
    /// so concurrent requests cannot slip past either check. Without
    /// these this endpoint was an unauthenticated mail sender.
    pub async fn send_login_mail_link(
        &self,
        req: &MailLinkRequest,
        client_ip: Option<&str>,
    ) -> AppResult<bool> {
        let email = Self::validate_email_input(&req.email)?;

        if !self
            .settings
            .get_bool("login_with_mail_link_enable", false)
            .await?
        {
            return Err(AppError::NotFound("Not Found".to_string()));
        }

        // Human captcha verification FIRST (no-op while captcha is
        // disabled): no quota is consumed before the challenge passes.
        self.captcha
            .verify(&CaptchaPayload {
                turnstile_token: req.turnstile_token.clone(),
                recaptcha_data: req.recaptcha_data.clone(),
                recaptcha_v3_token: req.recaptcha_v3_token.clone(),
                remote_ip: client_ip.map(str::to_string),
            })
            .await?;

        // Per-IP send rate limit, on the magic-link's own counter (H1).
        if let Some(ip) = client_ip.filter(|s| !s.trim().is_empty()) {
            let ip_key = cache_keys::mail_link_ip_limit(ip);
            let sent = self.store.cache_incr_with_ttl(&ip_key, 600).await?;
            if sent > MAX_SEND_EMAIL_PER_IP {
                return Err(AppError::TooManyRequests(
                    "Email verification code has been sent too frequently, please try again later"
                        .to_string(),
                ));
            }
        }

        // Per-email 60 s cooldown, atomically claimed (`SET NX EX 60`)
        // like `send_email_verify`: two concurrent requests cannot both
        // pass the check and send two mails.
        let cooldown_key = cache_keys::last_send_login_with_mail_link(&email);
        let acquired = self
            .store
            .cache_set_nx(&cooldown_key, &Utc::now().timestamp().to_string(), 60)
            .await?;
        if !acquired {
            return Err(AppError::TooManyRequests(
                "Sending frequently, please try again later".to_string(),
            ));
        }

        // Privacy protection: silently return `true` if the email does not belong to an existing user
        let Some(user) = self.store.find_user_by_email(&email).await? else {
            return Ok(true);
        };

        let base_url = self.resolve_base_url().await?;
        let code = random_hex_32();
        self.store
            .cache_set(&cache_keys::temp_token(&code), &user.id.to_string(), 300)
            .await?;

        let target_redirect = sanitize_relative_redirect(req.redirect.as_deref());
        let encoded_redirect: String =
            url::form_urlencoded::byte_serialize(target_redirect.as_bytes()).collect();
        let route = format!("login?verify={code}&redirect={encoded_redirect}");
        let link = frontend_page_url(&base_url, &route, &route);

        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let mut vars = HashMap::with_capacity(3);
        vars.insert("name".to_string(), app_name.clone());
        vars.insert("link".to_string(), link);
        vars.insert("url".to_string(), base_url);

        // Same as `send_email_verify`: `Ok(Some(msg))` means the SMTP transport
        // failed — only `Ok(None)` is a real send. Returning `Ok(true)` on a
        // failed send used to show "magic link sent" while nothing arrived.
        match self
            .mail
            .send_email(SendMailRequest {
                email: user.email,
                subject: format!("Login to {app_name}"),
                template_name: "mailLogin".to_string(),
                template_vars: vars,
            })
            .await
        {
            Ok(None) => {}
            Ok(Some(msg)) => {
                // The cooldown was claimed up front: release it so a mail
                // failure does not block the next attempt for 60 s (same
                // posture as `send_email_verify`).
                let _ = self.store.cache_del(&cooldown_key).await;
                return Err(AppError::business(500, 500, format!("发送失败: {msg}")));
            }
            Err(err) => {
                // The cooldown was claimed up front: release it so a mail
                // failure does not block the next attempt for 60 s (same
                // posture as `send_email_verify`).
                let _ = self.store.cache_del(&cooldown_key).await;
                return Err(err);
            }
        }

        Ok(true)
    }

    /// 7. `GET /passport/auth/token2Login` (`AuthController@token2Login`).
    pub async fn token_to_login(
        &self,
        query: &Token2LoginQuery,
        client_ip: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<Token2LoginOutcome> {
        if let Some(ref tok) = query.token {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                // H5: Verify `token` exists in Redis BEFORE redirecting to block open-redirect abuse!
                if !trimmed.bytes().all(|b| b.is_ascii_hexdigit())
                    || self
                        .store
                        .cache_get(&cache_keys::temp_token(trimmed))
                        .await?
                        .is_none()
                {
                    return Err(AppError::business(400, 400001, "Token error"));
                }
                let target_redirect = sanitize_relative_redirect(query.redirect.as_deref());
                let encoded_token: String =
                    url::form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
                let encoded_redirect: String =
                    url::form_urlencoded::byte_serialize(target_redirect.as_bytes()).collect();
                let base_url = self.resolve_base_url().await?;
                let route = format!("login?verify={encoded_token}&redirect={encoded_redirect}");
                let target = frontend_page_url(&base_url, &route, &route);
                return Ok(Token2LoginOutcome::Redirect(target));
            }
        }

        if let Some(ref verify_code) = query.verify {
            let trimmed = verify_code.trim();
            if !trimmed.is_empty() {
                let temp_key = cache_keys::temp_token(trimmed);
                // M13: Atomically consume one-time `TEMP_TOKEN_*` so concurrent requests cannot replay it!
                let Some(uid_str) = self.store.cache_take(&temp_key).await? else {
                    return Err(AppError::business(400, 400001, "Token error"));
                };
                let Ok(user_id) = uid_str.parse::<i64>() else {
                    return Err(AppError::business(400, 400001, "Token error"));
                };

                let Some(user) = self.store.find_user_by_id(user_id).await? else {
                    return Err(AppError::business(400, 400001, "User not found"));
                };
                if user.banned {
                    return Err(AppError::business(400, 400001, "User not found"));
                }

                let auth_data = self.issue_auth_data(&user, client_ip, user_agent).await?;
                return Ok(Token2LoginOutcome::Authenticated(auth_data));
            }
        }

        Err(AppError::business(400, 400001, "Invalid request"))
    }

    /// 8. `POST /passport/auth/getQuickLoginUrl` (`AuthController@getQuickLoginUrl`).
    pub async fn get_quick_login_url(
        &self,
        raw_authorization: Option<&str>,
        redirect: Option<&str>,
    ) -> AppResult<String> {
        let raw_auth = raw_authorization
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Unauthorized("授权失败，请先登录".to_string()))?;

        let principal = self
            .auth
            .verify_user_bearer(raw_auth)
            .await
            .map_err(|_| AppError::Unauthorized("账号信息已过期，请重新登录".to_string()))?;

        let code = random_hex_32();
        self.store
            .cache_set(
                &cache_keys::temp_token(&code),
                &principal.id.to_string(),
                60,
            )
            .await?;

        let target_redirect = sanitize_relative_redirect(redirect);
        let encoded_redirect: String =
            url::form_urlencoded::byte_serialize(target_redirect.as_bytes()).collect();
        let base_url = self.resolve_base_url().await?;

        let route = format!("login?verify={code}&redirect={encoded_redirect}");
        Ok(frontend_page_url(&base_url, &route, &route))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::auth::{AuthRepository, AuthenticatedUser, JwtManager};
    use crate::models::{Server, ServerMachine, ServerType};
    use crate::services::captcha::{CaptchaProvider, CaptchaRemoteResult, CaptchaService};
    use crate::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
    use crate::services::two_factor::{
        GLOBAL_SWITCH_KEY, PasswordHashParts, TwoFactorRecord, TwoFactorStore,
    };
    use crate::settings::{SettingService, SettingStore};

    struct FakeSettingStore {
        rows: Mutex<HashMap<String, Option<String>>>,
    }

    impl SettingStore for FakeSettingStore {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            Box::pin(async { Ok(None) })
        }

        fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            let rows = self.rows.lock().unwrap().clone();
            Box::pin(async move { Ok(rows) })
        }

        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            let mut rows = self.rows.lock().unwrap();
            for (k, v) in entries {
                rows.insert(k.clone(), v.clone());
            }
            Box::pin(async { Ok(()) })
        }

        fn delete_entry(&self, _name: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct FakePassportStore {
        cache: Mutex<HashMap<String, String>>,
        user: Mutex<Option<User>>,
        attempts: Arc<Mutex<Vec<NewLoginAttempt>>>,
        /// When true, `user_exists_by_email` consults `registered`
        /// and `create_user_transactional` succeeds, so a register
        /// call can actually complete (INT1-M1 tests). Default false
        /// keeps the old behaviour (every email "exists", creation
        /// errors) that the other register tests rely on.
        registerable: bool,
        registered: Mutex<HashSet<String>>,
    }

    impl PassportStore for FakePassportStore {
        fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
            let found = self.cache.lock().unwrap().get(key).cloned();
            Box::pin(async move { Ok(found) })
        }

        fn cache_set(&self, key: &str, value: &str, _ttl: u64) -> BoxFuture<'_, AppResult<()>> {
            self.cache
                .lock()
                .unwrap()
                .insert(key.to_string(), value.to_string());
            Box::pin(async { Ok(()) })
        }

        fn cache_del(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
            self.cache.lock().unwrap().remove(key);
            Box::pin(async { Ok(()) })
        }

        fn cache_take(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
            let taken = self.cache.lock().unwrap().remove(key);
            Box::pin(async move { Ok(taken) })
        }

        fn user_exists_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<bool>> {
            if self.registerable {
                let exists = self.registered.lock().unwrap().contains(email);
                Box::pin(async move { Ok(exists) })
            } else {
                Box::pin(async { Ok(true) })
            }
        }

        fn find_user_by_email(&self, _email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
            let user = self.user.lock().unwrap().clone();
            Box::pin(async move { Ok(user) })
        }

        fn find_user_by_id(&self, _user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
            Box::pin(async { Ok(None) })
        }

        fn increment_invite_pv(&self, _code: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn create_user_transactional(
            &self,
            spec: CreateUserSpec,
        ) -> BoxFuture<'_, AppResult<User>> {
            if self.registerable {
                let email = spec.email.clone();
                self.registered.lock().unwrap().insert(email.clone());
                let user = User {
                    id: 42,
                    email,
                    ..Default::default()
                };
                Box::pin(async move { Ok(user) })
            } else {
                Box::pin(async { Err(AppError::Internal(anyhow::anyhow!("unused in test"))) })
            }
        }

        fn record_login<'a>(
            &'a self,
            _user_id: i64,
            _upgraded_hash: Option<&'a str>,
            _client_ip: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        /// AJ-L1: faithful to the PG impl — swaps the stored hash and
        /// clears the legacy algo/salt, without touching login metadata.
        fn update_password_hash<'a>(
            &'a self,
            _user_id: i64,
            new_argon2_hash: &'a str,
        ) -> BoxFuture<'a, AppResult<()>> {
            let new_argon2_hash = new_argon2_hash.to_string();
            Box::pin(async move {
                let mut user = self.user.lock().unwrap();
                if let Some(user) = user.as_mut() {
                    user.password = new_argon2_hash;
                    user.password_algo = None;
                    user.password_salt = None;
                }
                Ok(())
            })
        }

        fn record_login_attempt<'a>(
            &'a self,
            attempt: &'a NewLoginAttempt,
        ) -> BoxFuture<'a, AppResult<()>> {
            let attempt = attempt.clone();
            Box::pin(async move {
                self.attempts.lock().unwrap().push(attempt);
                Ok(())
            })
        }

        fn reset_user_password<'a>(
            &'a self,
            _user_id: i64,
            _new_argon2_hash: &'a str,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn create_session_token<'a>(
            &'a self,
            _user_id: i64,
            _device_name: &'a str,
            _token_sha256_hex: &'a str,
            _expires_at: DateTime<Utc>,
            _ip_address: Option<&'a str>,
            _user_agent: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<i64>> {
            Box::pin(async { Ok(1) })
        }
    }

    struct FakeMailStore;

    impl MailStore for FakeMailStore {
        fn get_custom_template(
            &self,
            _template_name: &str,
        ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
            Box::pin(async { Ok(None) })
        }

        fn record_mail_log<'a>(
            &'a self,
            _email: &'a str,
            _subject: &'a str,
            _template_name: &'a str,
            _error: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct CapturingTransport {
        sent: Arc<Mutex<Vec<(String, String, String)>>>,
    }

    impl MailTransport for CapturingTransport {
        fn send_html<'a>(
            &'a self,
            to_email: &'a str,
            subject: &'a str,
            html_body: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            self.sent.lock().unwrap().push((
                to_email.to_string(),
                subject.to_string(),
                html_body.to_string(),
            ));
            Box::pin(async { Ok(()) })
        }
    }

    struct FakeCaptcha;

    impl CaptchaProvider for FakeCaptcha {
        fn verify_turnstile<'a>(
            &'a self,
            _secret: &'a str,
            _token: &'a str,
            _remote_ip: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
            Box::pin(async {
                Ok(CaptchaRemoteResult {
                    success: true,
                    score_bps: None,
                })
            })
        }

        fn verify_recaptcha<'a>(
            &'a self,
            _secret: &'a str,
            _token: &'a str,
            _remote_ip: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
            Box::pin(async {
                Ok(CaptchaRemoteResult {
                    success: true,
                    score_bps: None,
                })
            })
        }
    }

    /// Captcha provider whose verdict flips with a shared flag, so a
    /// test can fail the challenge N times and then pass it against
    /// the SAME store (proving failed attempts consumed no quota).
    struct FlippingCaptcha {
        reject: Arc<std::sync::atomic::AtomicBool>,
    }

    impl CaptchaProvider for FlippingCaptcha {
        fn verify_turnstile<'a>(
            &'a self,
            _secret: &'a str,
            _token: &'a str,
            _remote_ip: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
            let success = !self.reject.load(std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                Ok(CaptchaRemoteResult {
                    success,
                    score_bps: None,
                })
            })
        }

        fn verify_recaptcha<'a>(
            &'a self,
            _secret: &'a str,
            _token: &'a str,
            _remote_ip: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
            let success = !self.reject.load(std::sync::atomic::Ordering::Relaxed);
            Box::pin(async move {
                Ok(CaptchaRemoteResult {
                    success,
                    score_bps: None,
                })
            })
        }
    }

    struct FakeAuthRepo;

    impl AuthRepository for FakeAuthRepo {
        fn find_user_by_id(
            &self,
            _user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_user_by_sanctum_hash(
            &self,
            _token_sha256_hex: &str,
        ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
            Box::pin(async { Ok(None) })
        }

        fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_server(
            &self,
            _node_id_or_code: &str,
            _node_type: Option<ServerType>,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_machine(
            &self,
            _machine_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_machine_node(
            &self,
            _machine_id: i64,
            _node_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            Box::pin(async { Ok(None) })
        }

        fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn test_user() -> User {
        User {
            id: 7,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "victim@example.com".to_string(),
            password: "x".to_string(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_auto_check: false,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Uuid::new_v4(),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: 0,
            last_online_at: None,
            remind_expire: false,
            remind_traffic: false,
            token: "0123456789abcdef0123456789abcdef".to_string(),
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[allow(clippy::type_complexity)] // test helper returning the service + captured mail
    /// Minimal `TwoFactorStore` stub for the AJ-L1 challenge test: only
    /// `get_record` matters (`login_requires_code` reads the enabled
    /// binding); every other method is an inert stub.
    struct FakeTwoFactorStore {
        enabled_admin_id: i64,
    }

    impl TwoFactorStore for FakeTwoFactorStore {
        fn get_record(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<TwoFactorRecord>>> {
            let record = if user_id == self.enabled_admin_id {
                Some(TwoFactorRecord {
                    user_id,
                    enabled: true,
                    last_used_step: 0,
                    has_pending: false,
                })
            } else {
                None
            };
            Box::pin(async move { Ok(record) })
        }

        fn any_enabled_binding_exists(&self) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(true) })
        }

        fn get_secret_ciphertext(&self, _user_id: i64) -> BoxFuture<'_, AppResult<Option<String>>> {
            Box::pin(async { Ok(None) })
        }

        fn get_pending_ciphertext(
            &self,
            _user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<String>>> {
            Box::pin(async { Ok(None) })
        }

        fn upsert_pending(
            &self,
            _user_id: i64,
            _pending_ciphertext: &str,
        ) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn confirm_enable(
            &self,
            _user_id: i64,
            _used_step: i64,
            _recovery_code_hashes: &[String],
            _expected_pending: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn confirm_enable_keep_codes(
            &self,
            _user_id: i64,
            _used_step: i64,
            _expected_pending: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn reenable(&self, _user_id: i64, _used_step: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn claim_step(&self, _user_id: i64, _step: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn soft_disable(&self, _user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn delete_binding(&self, _user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn consume_recovery_code(
            &self,
            _user_id: i64,
            _normalized_code: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn count_unused_recovery_codes(&self, _user_id: i64) -> BoxFuture<'_, AppResult<i64>> {
            Box::pin(async { Ok(0) })
        }

        fn get_user_password(
            &self,
            _user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<PasswordHashParts>>> {
            Box::pin(async { Ok(None) })
        }

        fn incr_attempts(&self, _key: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<i64>> {
            Box::pin(async { Ok(1) })
        }

        fn clear_attempts(&self, _key: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[allow(clippy::type_complexity)] // same 3-tuple as the sibling builders below
    fn build_service(
        app_url: Option<&str>,
    ) -> (
        PassportService,
        Arc<Mutex<Vec<(String, String, String)>>>,
        Arc<Mutex<Vec<NewLoginAttempt>>>,
    ) {
        build_service_with_user(app_url, Some(test_user()))
    }

    #[allow(clippy::type_complexity)] // test helper with a custom stored user
    fn build_service_with_user(
        app_url: Option<&str>,
        user: Option<User>,
    ) -> (
        PassportService,
        Arc<Mutex<Vec<(String, String, String)>>>,
        Arc<Mutex<Vec<NewLoginAttempt>>>,
    ) {
        build_service_with_settings(app_url, user, &[])
    }

    /// Test helper with extra settings rows (e.g. `captcha_enable`,
    /// `captcha_type`, `email_verify`) on top of the defaults.
    #[allow(clippy::type_complexity)]
    fn build_service_with_settings(
        app_url: Option<&str>,
        user: Option<User>,
        extra_rows: &[(&str, &str)],
    ) -> (
        PassportService,
        Arc<Mutex<Vec<(String, String, String)>>>,
        Arc<Mutex<Vec<NewLoginAttempt>>>,
    ) {
        build_service_with_provider(app_url, user, extra_rows, Arc::new(FakeCaptcha), false)
    }

    /// Test helper for register flows that must actually complete
    /// (INT1-M1): the fake store reports an email as taken only
    /// after a successful creation, and creation succeeds.
    #[allow(clippy::type_complexity)]
    fn build_service_for_register(
        extra_rows: &[(&str, &str)],
    ) -> (
        PassportService,
        Arc<Mutex<Vec<(String, String, String)>>>,
        Arc<Mutex<Vec<NewLoginAttempt>>>,
    ) {
        build_service_with_provider(None, None, extra_rows, Arc::new(FakeCaptcha), true)
    }

    /// Test helper with an injectable captcha provider (see
    /// `FlippingCaptcha`).
    #[allow(clippy::type_complexity)]
    fn build_service_with_provider(
        app_url: Option<&str>,
        user: Option<User>,
        extra_rows: &[(&str, &str)],
        provider: Arc<dyn CaptchaProvider>,
        registerable: bool,
    ) -> (
        PassportService,
        Arc<Mutex<Vec<(String, String, String)>>>,
        Arc<Mutex<Vec<NewLoginAttempt>>>,
    ) {
        let mut rows = HashMap::new();
        rows.insert(
            "login_with_mail_link_enable".to_string(),
            Some("true".to_string()),
        );
        rows.insert("app_name".to_string(), Some("XBoard".to_string()));
        if let Some(url) = app_url {
            rows.insert("app_url".to_string(), Some(url.to_string()));
        }
        for (key, value) in extra_rows {
            rows.insert((*key).to_string(), Some((*value).to_string()));
        }
        let settings = SettingService::with_store(
            Arc::new(FakeSettingStore {
                rows: Mutex::new(rows),
            }),
            Duration::from_secs(60),
        );
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mail = MailService::new(
            Arc::new(FakeMailStore),
            Arc::new(CapturingTransport {
                sent: Arc::clone(&sent),
            }),
        );
        let captcha = CaptchaService::new(settings.clone(), provider);
        let jwt = JwtManager::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            3600,
        )
        .unwrap();
        let auth = AuthService::new(Arc::new(FakeAuthRepo), jwt);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let store = Arc::new(FakePassportStore {
            cache: Mutex::new(HashMap::new()),
            user: Mutex::new(user),
            attempts: Arc::clone(&attempts),
            registerable,
            registered: Mutex::new(HashSet::new()),
        });
        (
            PassportService::new(settings, captcha, mail, auth, store, None),
            sent,
            attempts,
        )
    }

    /// F-08: with `app_url` unset, a magic-link request fails closed and NO email is
    /// sent — the old code would have built the link from the request `Origin`, so a
    /// foreign `Origin: https://evil-panel.example` would have put an attacker host
    /// into the victim's login email. The `Origin` parameter no longer exists.
    #[tokio::test]
    async fn magic_link_fails_closed_when_app_url_unset() {
        let (svc, sent, _) = build_service(None);
        let err = svc
            .send_login_mail_link(
                &MailLinkRequest {
                    email: "victim@example.com".to_string(),
                    redirect: None,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect_err("magic link must fail closed when app_url is unset");
        assert!(err.to_string().contains("app_url is not configured"));
        assert!(
            sent.lock().unwrap().is_empty(),
            "no magic-link email may be sent when app_url is unset"
        );
    }

    /// F-08: with `app_url` configured, the mailed link is built from `app_url`
    /// regardless of any request origin — the foreign host never appears in the email.
    #[tokio::test]
    async fn magic_link_uses_configured_app_url() {
        let (svc, sent, _) = build_service(Some("https://panel.example.com"));
        let ok = svc
            .send_login_mail_link(
                &MailLinkRequest {
                    email: "victim@example.com".to_string(),
                    redirect: None,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("magic link must send when app_url is configured");
        assert!(ok);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let html = &sent[0].2;
        assert!(
            html.contains("https://panel.example.com/login?verify="),
            "mailed link must use the configured app_url, got: {html}"
        );
        assert!(
            !html.contains("evil-panel.example"),
            "mailed link must never follow a foreign origin"
        );
    }

    /// R-L7 / R2-L5: the magic-link endpoint has its OWN per-IP send
    /// limit — 15 sends per 10 minutes from one IP, then 429. Distinct
    /// ghost emails dodge the per-email cooldown, so the refusal below
    /// is the IP limit, not the cooldown. The counter is separate from
    /// `send_email_verify`'s budget (R2-L5), so a registration-code
    /// burst cannot block magic-link login.
    #[tokio::test]
    async fn magic_link_per_ip_send_limit() {
        let (svc, _sent, _) = build_service(Some("https://panel.example.com"));
        for i in 0..MAX_SEND_EMAIL_PER_IP {
            let ok = svc
                .send_login_mail_link(
                    &MailLinkRequest {
                        email: format!("ghost-{i}@example.com"),
                        redirect: None,
                        ..Default::default()
                    },
                    Some("203.0.113.99"),
                )
                .await;
            assert!(ok.is_ok(), "send {i} must succeed: {ok:?}");
        }
        let err = svc
            .send_login_mail_link(
                &MailLinkRequest {
                    email: "ghost-16@example.com".to_string(),
                    redirect: None,
                    ..Default::default()
                },
                Some("203.0.113.99"),
            )
            .await
            .expect_err("16th send from one IP must be refused");
        assert!(
            matches!(err, AppError::TooManyRequests(_)),
            "expected TooManyRequests, got {err:?}"
        );
        // A different IP still has its own budget.
        let ok = svc
            .send_login_mail_link(
                &MailLinkRequest {
                    email: "ghost-16@example.com".to_string(),
                    redirect: None,
                    ..Default::default()
                },
                Some("203.0.113.100"),
            )
            .await;
        assert!(ok.is_ok(), "other IP must still send: {ok:?}");
    }

    /// R2-M1: captcha is verified BEFORE the IP counter is touched, so
    /// a failed challenge consumes no quota — 16 failed attempts must
    /// still leave the full 15-send budget for the same IP once the
    /// challenge passes. (Before the fix, every failed attempt burned
    /// one count, so a forged IP's quota could be drained with no
    /// challenge solved at all.)
    #[tokio::test]
    async fn magic_link_failed_captcha_consumes_no_ip_quota() {
        let reject = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (svc, _sent, _) = build_service_with_provider(
            Some("https://panel.example.com"),
            Some(test_user()),
            &[
                ("captcha_enable", "true"),
                ("captcha_type", "turnstile"),
                ("turnstile_secret_key", "test-secret"),
            ],
            Arc::new(FlippingCaptcha {
                reject: Arc::clone(&reject),
            }),
            false,
        );
        for i in 0..16 {
            let err = svc
                .send_login_mail_link(
                    &MailLinkRequest {
                        email: format!("ghost-{i}@example.com"),
                        turnstile_token: Some("token".to_string()),
                        ..Default::default()
                    },
                    Some("203.0.113.99"),
                )
                .await
                .expect_err("failed captcha must refuse the send");
            assert!(
                !matches!(err, AppError::TooManyRequests(_)),
                "send {i}: a captcha failure must not surface as rate limiting, got {err:?}"
            );
        }
        // The challenge now passes: the full 15-send budget is intact.
        reject.store(false, std::sync::atomic::Ordering::Relaxed);
        for i in 0..MAX_SEND_EMAIL_PER_IP {
            let ok = svc
                .send_login_mail_link(
                    &MailLinkRequest {
                        email: format!("ghost-ok-{i}@example.com"),
                        turnstile_token: Some("token".to_string()),
                        ..Default::default()
                    },
                    Some("203.0.113.99"),
                )
                .await;
            assert!(
                ok.is_ok(),
                "send {i} after captcha passes must succeed: {ok:?}"
            );
        }
        let err = svc
            .send_login_mail_link(
                &MailLinkRequest {
                    email: "ghost-ok-16@example.com".to_string(),
                    turnstile_token: Some("token".to_string()),
                    ..Default::default()
                },
                Some("203.0.113.99"),
            )
            .await
            .expect_err("16th passing send must hit the IP limit");
        assert!(
            matches!(err, AppError::TooManyRequests(_)),
            "expected TooManyRequests, got {err:?}"
        );
    }

    /// R3-L4: same captcha-before-count order for the registration-code
    /// path (`send_email_verify`) as for the magic link — 16 failed
    /// challenges must still leave the full 15-send budget for the same
    /// IP once the challenge passes. (Before the fix only the magic-link
    /// side had been reordered; this side still counted first, so 15
    /// captcha failures burned the whole IP budget.)
    #[tokio::test]
    async fn email_verify_failed_captcha_consumes_no_ip_quota() {
        let reject = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (svc, _sent, _) = build_service_with_provider(
            Some("https://panel.example.com"),
            Some(test_user()),
            &[
                ("captcha_enable", "true"),
                ("captcha_type", "turnstile"),
                ("turnstile_secret_key", "test-secret"),
            ],
            Arc::new(FlippingCaptcha {
                reject: Arc::clone(&reject),
            }),
            false,
        );
        for i in 0..16 {
            let err = svc
                .send_email_verify(
                    &SendEmailVerifyRequest {
                        email: format!("ghost-{i}@example.com"),
                        turnstile_token: Some("token".to_string()),
                        ..Default::default()
                    },
                    Some("203.0.113.99"),
                )
                .await
                .expect_err("failed captcha must refuse the send");
            assert!(
                !matches!(err, AppError::TooManyRequests(_)),
                "send {i}: a captcha failure must not surface as rate limiting, got {err:?}"
            );
        }
        // The challenge now passes: the full 15-send budget is intact.
        reject.store(false, std::sync::atomic::Ordering::Relaxed);
        for i in 0..MAX_SEND_EMAIL_PER_IP {
            let ok = svc
                .send_email_verify(
                    &SendEmailVerifyRequest {
                        email: format!("ghost-ok-{i}@example.com"),
                        turnstile_token: Some("token".to_string()),
                        ..Default::default()
                    },
                    Some("203.0.113.99"),
                )
                .await;
            assert!(
                ok.is_ok(),
                "send {i} after captcha passes must succeed: {ok:?}"
            );
        }
        let err = svc
            .send_email_verify(
                &SendEmailVerifyRequest {
                    email: "ghost-ok-16@example.com".to_string(),
                    turnstile_token: Some("token".to_string()),
                    ..Default::default()
                },
                Some("203.0.113.99"),
            )
            .await
            .expect_err("16th passing send must hit the IP limit");
        assert!(
            matches!(err, AppError::TooManyRequests(_)),
            "expected TooManyRequests, got {err:?}"
        );
    }

    const LOGIN_IP: &str = "203.0.113.9";
    const LOGIN_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1";

    async fn user_with_password(password: &str) -> User {
        let hash = hash_password_argon2_async(password)
            .await
            .expect("hash test password");
        let mut user = test_user();
        user.password = hash;
        user.password_algo = None;
        user
    }

    /// Admin variant of `user_with_password` (same email, `is_admin` set).
    async fn admin_with_password(password: &str) -> User {
        let mut user = user_with_password(password).await;
        user.is_admin = true;
        user
    }

    /// Admin variant on a legacy MD5 hash (AJ-L1): the stored hash is the
    /// MD5 hex of the password, `password_algo = "md5"`, so a successful
    /// password check yields `needs_rehash = true`.
    fn admin_with_md5_password(password: &str) -> User {
        use md5::Digest as _;
        let mut user = test_user();
        user.is_admin = true;
        user.password = hex::encode(md5::Md5::digest(password.as_bytes()));
        user.password_algo = Some("md5".to_string());
        user.password_salt = None;
        user
    }

    /// Successful logins record one attempt with IP + User-Agent, never the password.
    #[tokio::test]
    async fn login_success_records_attempt() {
        let (svc, _, attempts) =
            build_service_with_user(None, Some(user_with_password("correct-password-1").await));
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("login must succeed");
        let LoginOutcome::Authenticated(auth) = outcome else {
            panic!("non-admin login must not be challenged for 2FA");
        };
        assert!(!auth.auth_data.is_empty());
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1);
        let a = &attempts[0];
        assert_eq!(a.user_id, Some(7));
        assert_eq!(a.email, "victim@example.com");
        assert_eq!(a.ip.as_deref(), Some(LOGIN_IP));
        assert!(a.user_agent.as_deref().unwrap().contains("iPhone"));
        assert!(a.success);
        assert!(a.failure_reason.is_none());
    }

    /// AJ-L1: a legacy-MD5 admin who logs in and gets a 2FA challenge
    /// must have the password rehash applied at challenge-issue time —
    /// the old code dropped `upgraded_hash` with the `RequiresTwoFactor`
    /// return, so the hash never upgraded and a later F-18 switch-off
    /// would lock the admin out of password login.
    #[tokio::test]
    async fn login_two_factor_challenge_upgrades_legacy_hash() {
        let user = admin_with_md5_password("correct-password-1");
        let (mut svc, _, _) = build_service_with_user(None, Some(user));
        // Wire a 2FA service with an enabled binding for this admin.
        let mut rows = HashMap::new();
        rows.insert(GLOBAL_SWITCH_KEY.to_string(), Some("true".to_string()));
        let two_factor_settings = SettingService::with_store(
            Arc::new(FakeSettingStore {
                rows: Mutex::new(rows),
            }),
            Duration::from_secs(60),
        );
        svc.two_factor = Some(Arc::new(TwoFactorService::new(
            Arc::new(FakeTwoFactorStore {
                enabled_admin_id: 7,
            }),
            two_factor_settings,
            None,
        )));

        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("login must succeed");
        let LoginOutcome::RequiresTwoFactor { challenge_token } = outcome else {
            panic!("legacy admin with 2FA must be challenged");
        };
        assert!(!challenge_token.is_empty());

        // The hash was upgraded in place (Argon2id now, legacy algo
        // cleared) even though no successful login was recorded:
        // `last_login_at` / `last_login_ip` are still untouched.
        let stored = svc
            .store
            .find_user_by_email("victim@example.com")
            .await
            .unwrap()
            .expect("user must still exist");
        assert!(stored.password.starts_with("$argon2id$"));
        assert!(stored.password_algo.is_none());
        assert!(stored.password_salt.is_none());
        assert!(stored.last_login_at.is_none());
        assert!(stored.last_login_ip.is_none());
    }

    /// Wrong passwords record a failed attempt (same generic reason as the
    /// user-facing error, so the log cannot tell an attacker which half was wrong).
    #[tokio::test]
    async fn login_wrong_password_records_failure() {
        let (svc, _, attempts) =
            build_service_with_user(None, Some(user_with_password("correct-password-1").await));
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "wrong-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("wrong password must fail");
        assert!(err.to_string().contains("Incorrect email or password"));
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1);
        let a = &attempts[0];
        assert_eq!(a.user_id, Some(7));
        assert_eq!(a.email, "victim@example.com");
        assert!(!a.success);
        assert_eq!(a.failure_reason.as_deref(), Some("邮箱或密码错误"));
    }

    /// Unknown emails record a failed attempt with no user id.
    #[tokio::test]
    async fn login_unknown_email_records_failure() {
        let (svc, _, attempts) = build_service_with_user(None, None);
        let err = svc
            .login(
                &LoginRequest {
                    email: "ghost@example.com".to_string(),
                    password: "whatever-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("unknown email must fail");
        assert!(err.to_string().contains("Incorrect email or password"));
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1);
        let a = &attempts[0];
        assert_eq!(a.user_id, None);
        assert_eq!(a.email, "ghost@example.com");
        assert!(!a.success);
        assert_eq!(a.failure_reason.as_deref(), Some("邮箱或密码错误"));
    }

    /// Suspended accounts record a failed attempt with the suspension reason.
    #[tokio::test]
    async fn login_banned_account_records_failure() {
        let mut user = user_with_password("correct-password-1").await;
        user.banned = true;
        let (svc, _, attempts) = build_service_with_user(None, Some(user));
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("banned account must fail");
        assert!(err.to_string().contains("suspended"));
        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.len(), 1);
        let a = &attempts[0];
        assert_eq!(a.user_id, Some(7));
        assert!(!a.success);
        assert_eq!(a.failure_reason.as_deref(), Some("账号已被停用"));
    }

    /// Captcha placement rule (register): with `email_verify` ON, registration
    /// is challenged exactly once — at the send-code step — so `register`
    /// must NOT demand a captcha token. Proof: a token-less register call
    /// gets past Branch 2 and fails at the Branch 7 email-code check instead
    /// of with the captcha error.
    #[tokio::test]
    async fn register_skips_captcha_when_email_verify_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            None,
            &[
                ("captcha_enable", "true"),
                ("captcha_type", "turnstile"),
                ("email_verify", "true"),
            ],
        );
        let err = svc
            .register(
                &RegisterRequest {
                    email: "newuser@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("register without an email code must fail at Branch 7");
        assert!(
            err.to_string()
                .contains("Email verification code cannot be empty"),
            "captcha must be skipped when email_verify is on, got: {err}"
        );
        assert!(
            !err.to_string().contains("Invalid code is incorrect"),
            "must not fail with the captcha error, got: {err}"
        );
    }

    /// Captcha placement rule (register): with `email_verify` OFF there is no
    /// send-code step, so registration itself must carry the challenge — a
    /// token-less register call fails at Branch 2.
    #[tokio::test]
    async fn register_requires_captcha_when_email_verify_off() {
        let (svc, _, _) = build_service_with_settings(
            None,
            None,
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let err = svc
            .register(
                &RegisterRequest {
                    email: "newuser@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("register without a captcha token must fail");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// Same branch as above, but with a valid token: the request passes
    /// Branch 2 and reaches the Branch 8 duplicate-email check (the fake
    /// store reports every email as already registered).
    #[tokio::test]
    async fn register_accepts_valid_captcha_when_email_verify_off() {
        let (svc, _, _) = build_service_with_settings(
            None,
            None,
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let err = svc
            .register(
                &RegisterRequest {
                    email: "newuser@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    turnstile_token: Some("valid-token".to_string()),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("duplicate email must fail at Branch 8");
        assert!(
            err.to_string().contains("Email already exists"),
            "valid token must pass Branch 2, got: {err}"
        );
    }

    /// Per-IP registration limit (INT1-M1): the increment runs just
    /// before user creation and the cap admits exactly `max_count`
    /// registrations from one IP; the next one is rejected with the
    /// rate-limit error, and a different IP is unaffected. (The old
    /// check-then-increment shape let a concurrent burst read the
    /// same pre-burst count and sail past the cap.)
    #[tokio::test]
    async fn register_ip_limit_admits_exactly_max_count() {
        let (svc, _, _) = build_service_for_register(&[
            ("register_limit_by_ip_enable", "true"),
            ("register_limit_count", "2"),
            ("register_limit_expire", "60"),
        ]);
        let req = |email: &str| RegisterRequest {
            email: email.to_string(),
            password: "correct-password-1".to_string(),
            ..Default::default()
        };
        for email in ["a@example.com", "b@example.com"] {
            svc.register(&req(email), Some(LOGIN_IP), Some(LOGIN_UA))
                .await
                .unwrap_or_else(|e| panic!("{email} must register: {e}"));
        }
        let err = svc
            .register(&req("c@example.com"), Some(LOGIN_IP), Some(LOGIN_UA))
            .await
            .expect_err("third registration from the same IP must hit the cap");
        assert!(
            err.to_string().contains("Register frequently"),
            "expected the IP rate-limit error, got: {err}"
        );
        svc.register(&req("d@example.com"), Some("203.0.113.99"), Some(LOGIN_UA))
            .await
            .expect("another IP must still register");
    }

    /// Same limit, but a duplicate-email failure happens at Branch 8
    /// — before the increment — so it must NOT consume a slot: with
    /// `max_count` 2, one successful registration plus a duplicate
    /// attempt still leaves room for a second fresh registration.
    #[tokio::test]
    async fn register_ip_limit_duplicate_email_consumes_no_slot() {
        let (svc, _, _) = build_service_for_register(&[
            ("register_limit_by_ip_enable", "true"),
            ("register_limit_count", "2"),
            ("register_limit_expire", "60"),
        ]);
        let req = |email: &str| RegisterRequest {
            email: email.to_string(),
            password: "correct-password-1".to_string(),
            ..Default::default()
        };
        svc.register(&req("a@example.com"), Some(LOGIN_IP), Some(LOGIN_UA))
            .await
            .expect("first registration must succeed");
        let err = svc
            .register(&req("a@example.com"), Some(LOGIN_IP), Some(LOGIN_UA))
            .await
            .expect_err("re-registering the same email must fail");
        assert!(
            err.to_string().contains("Email already exists"),
            "expected the duplicate-email error, got: {err}"
        );
        svc.register(&req("b@example.com"), Some(LOGIN_IP), Some(LOGIN_UA))
            .await
            .expect("duplicate failure must not consume a slot");
    }

    /// Captcha placement rule (login): with captcha enabled, a token-less
    /// login fails with the captcha error even with the correct password —
    /// the check runs before any credential verification.
    #[tokio::test]
    async fn login_requires_captcha_when_enabled() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(user_with_password("correct-password-1").await),
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("login without a captcha token must fail");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// Same branch as above, but with a valid token: login proceeds to
    /// credential verification and succeeds.
    #[tokio::test]
    async fn login_accepts_valid_captcha_when_enabled() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(user_with_password("correct-password-1").await),
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    turnstile_token: Some("valid-token".to_string()),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("login with a valid captcha token must succeed");
        assert!(
            matches!(outcome, LoginOutcome::Authenticated(_)),
            "valid token must let login proceed"
        );
    }

    /// The user captcha gate is uniform: when only the USER captcha is
    /// on (admin switch never saved), an admin login without a token
    /// fails with the captcha error — the admin switch defaults to
    /// following the user switch, so there is no silently captcha-free
    /// admin login. (The old account-aware gate let this succeed, which
    /// was both the default-insecure footgun and the admin-enumeration
    /// oracle: a token-less probe distinguished admin emails.)
    #[tokio::test]
    async fn admin_login_requires_token_when_only_user_captcha_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("admin login without a captcha token must fail when user captcha is on");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// Same setup, but with a valid token the admin login succeeds —
    /// the admin page renders its widget whenever the user gate is on.
    #[tokio::test]
    async fn admin_login_accepts_valid_token_when_only_user_captcha_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    turnstile_token: Some("valid-token".to_string()),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("admin login with a valid captcha token must succeed");
        assert!(
            matches!(outcome, LoginOutcome::Authenticated(_)),
            "valid token must let admin login proceed, got: {outcome:?}"
        );
    }

    /// The admin switch cannot weaken the user gate: with the user
    /// captcha on and the admin switch explicitly OFF, an admin login
    /// without a token still fails with the captcha error.
    #[tokio::test]
    async fn admin_login_requires_token_when_user_on_even_if_admin_explicitly_off() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[
                ("captcha_enable", "true"),
                ("admin_captcha_enable", "false"),
                ("captcha_type", "turnstile"),
            ],
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("admin login without a token must fail when user captcha is on");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// With both switches off (admin switch never saved, user captcha
    /// off), an admin login needs no token.
    #[tokio::test]
    async fn admin_login_no_token_when_both_captcha_switches_off() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[("captcha_enable", "false"), ("captcha_type", "turnstile")],
        );
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("admin login without a token must succeed when both captcha switches are off");
        assert!(
            matches!(outcome, LoginOutcome::Authenticated(_)),
            "admin login must succeed, got: {outcome:?}"
        );
    }

    /// N1: the uniform user gate covers unknown emails too — with user
    /// captcha on, a token-less probe of an address that does not exist
    /// fails with the same captcha error as an admin or regular address,
    /// before any account lookup.
    #[tokio::test]
    async fn unknown_email_requires_captcha_when_user_captcha_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            None,
            &[("captcha_enable", "true"), ("captcha_type", "turnstile")],
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "nobody@example.com".to_string(),
                    password: "whatever-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("unknown-email login without a captcha token must fail");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// M1 round-trip (re-audit of 05046f9): a Settings save that omits
    /// `admin_captcha_enable` — the fixed admin UI only sends the key
    /// when the operator touches the toggle — must never materialize an
    /// explicit row, so the admin switch keeps following the user switch
    /// across saves. (Before the fix the UI echoed the displayed
    /// effective value back on every Safe-tab save, silently pinning the
    /// admin switch and re-creating the default-insecure N2 state.)
    #[tokio::test]
    async fn admin_captcha_follow_survives_save_that_omits_the_key() {
        let rows = HashMap::from([("captcha_enable".to_string(), Some("true".to_string()))]);
        let settings = SettingService::with_store(
            Arc::new(FakeSettingStore {
                rows: Mutex::new(rows),
            }),
            Duration::from_secs(60),
        );
        // No explicit row yet: the admin switch follows the user switch (on).
        assert!(settings.admin_captcha_enabled().await.unwrap());
        assert!(!settings.admin_captcha_explicit().await.unwrap());
        // Simulate the fixed UI's Safe-tab save: the user switch plus the
        // other safe keys, but NOT admin_captcha_enable.
        let mut payload = HashMap::new();
        payload.insert("captcha_enable".to_string(), serde_json::json!(true));
        settings.save_batch(&payload).await.unwrap();
        assert!(
            settings
                .get("admin_captcha_enable")
                .await
                .unwrap()
                .is_none(),
            "an omit-key save must not materialize an admin row"
        );
        assert!(settings.admin_captcha_enabled().await.unwrap());
        // Flip the user switch off through the same omit-key save: the
        // admin switch follows it off.
        let mut payload = HashMap::new();
        payload.insert("captcha_enable".to_string(), serde_json::json!(false));
        settings.save_batch(&payload).await.unwrap();
        assert!(!settings.admin_captcha_enabled().await.unwrap());
        assert!(!settings.admin_captcha_explicit().await.unwrap());
        // An explicit save DOES persist and then wins over follow.
        let mut payload = HashMap::new();
        payload.insert("admin_captcha_enable".to_string(), serde_json::json!(true));
        settings.save_batch(&payload).await.unwrap();
        assert!(settings.admin_captcha_explicit().await.unwrap());
        assert!(settings.admin_captcha_enabled().await.unwrap());
        // With the user switch off again, the explicit-on value still wins.
        let mut payload = HashMap::new();
        payload.insert("captcha_enable".to_string(), serde_json::json!(false));
        settings.save_batch(&payload).await.unwrap();
        assert!(
            settings.admin_captcha_enabled().await.unwrap(),
            "explicit-on must win over follow even when the user switch turns off"
        );
    }

    /// Admin captcha gate: with `admin_captcha_enable` on, an admin
    /// login without a token fails with the captcha error even with the
    /// correct password — the check runs before any credential check.
    #[tokio::test]
    async fn admin_login_requires_captcha_when_admin_captcha_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[
                ("captcha_enable", "false"),
                ("admin_captcha_enable", "true"),
                ("captcha_type", "turnstile"),
            ],
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("admin login without a captcha token must fail");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// Same gate, but the provider rejects the token: still the captcha
    /// error, and no session is issued.
    #[tokio::test]
    async fn admin_login_rejects_invalid_captcha_when_admin_captcha_on() {
        let reject = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (svc, _, _) = build_service_with_provider(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[
                ("captcha_enable", "false"),
                ("admin_captcha_enable", "true"),
                ("captcha_type", "turnstile"),
            ],
            Arc::new(FlippingCaptcha {
                reject: Arc::clone(&reject),
            }),
            false,
        );
        let err = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    turnstile_token: Some("x".to_string()),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect_err("admin login with a rejected captcha token must fail");
        assert!(
            err.to_string().contains("Invalid code is incorrect"),
            "must fail with the captcha error, got: {err}"
        );
    }

    /// Admin gate with a valid token: login proceeds and succeeds.
    #[tokio::test]
    async fn admin_login_accepts_valid_captcha_when_admin_captcha_on() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(admin_with_password("correct-password-1").await),
            &[
                ("captcha_enable", "false"),
                ("admin_captcha_enable", "true"),
                ("captcha_type", "turnstile"),
            ],
        );
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    turnstile_token: Some("x".to_string()),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("admin login with a valid captcha token must succeed");
        assert!(
            matches!(outcome, LoginOutcome::Authenticated(_)),
            "valid token must let admin login proceed"
        );
    }

    /// The admin switch must not leak into the user flow: a non-admin
    /// login needs no token when only `admin_captcha_enable` is on.
    #[tokio::test]
    async fn non_admin_login_unaffected_by_admin_captcha_switch() {
        let (svc, _, _) = build_service_with_settings(
            None,
            Some(user_with_password("correct-password-1").await),
            &[
                ("captcha_enable", "false"),
                ("admin_captcha_enable", "true"),
                ("captcha_type", "turnstile"),
            ],
        );
        let outcome = svc
            .login(
                &LoginRequest {
                    email: "victim@example.com".to_string(),
                    password: "correct-password-1".to_string(),
                    ..Default::default()
                },
                Some(LOGIN_IP),
                Some(LOGIN_UA),
            )
            .await
            .expect("non-admin login must succeed when only admin captcha is on");
        assert!(
            matches!(outcome, LoginOutcome::Authenticated(_)),
            "non-admin login must succeed, got: {outcome:?}"
        );
    }
}
