use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::crypto::{constant_time_eq_str, sha256_hex};
use crate::error::{AppError, AppResult};
use crate::models::{Server, ServerMachine, ServerType, User};
use crate::redis_pool::RuntimeRedisCache;
use crate::settings::SettingService;

const AUTH_INVALIDATE_CHANNEL: &str = "xboard:auth:invalidate";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type MachineWithNode = (ServerMachine, Option<Server>);

/// Authenticated user principal injected by `AuthUser` / `AdminUser` extractors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthenticatedUser {
    pub id: i64,
    pub email: String,
    pub uuid: Uuid,
    pub group_id: Option<i64>,
    pub plan_id: Option<i64>,
    pub is_admin: bool,
    pub is_staff: bool,
    pub banned: bool,
    pub session_id: Option<i64>,
}

impl From<&User> for AuthenticatedUser {
    fn from(u: &User) -> Self {
        Self {
            id: u.id,
            email: u.email.clone(),
            uuid: u.uuid,
            group_id: u.group_id,
            plan_id: u.plan_id,
            is_admin: u.is_admin,
            is_staff: u.is_staff,
            banned: u.banned,
            session_id: None,
        }
    }
}

/// Verified administrator principal (guarantees `is_admin == true && !banned`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminPrincipal(pub AuthenticatedUser);

impl AdminPrincipal {
    pub fn user(&self) -> &AuthenticatedUser {
        &self.0
    }
}

/// Node authentication mode (V1/V2 global token, or V1/V2 managed machine token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeAuthMode {
    ServerTokenV1,
    /// V1 request authenticated by the machine token of the machine that owns the node (F-05).
    MachineTokenV1,
    ServerTokenV2,
    MachineTokenV2,
}

/// Verified proxy node context injected by `NodeAuthV1` / `NodeAuthV2` extractors.
#[derive(Debug, Clone)]
pub struct AuthenticatedNode {
    pub auth_mode: NodeAuthMode,
    /// `Some(Server)` on all endpoints except optional `node_id`-less V2 `/server/handshake`.
    pub node: Option<Server>,
    /// Populated when authenticated via `machine_id` + `machine_token`.
    pub machine: Option<ServerMachine>,
}

impl AuthenticatedNode {
    pub fn require_node(&self) -> AppResult<&Server> {
        self.node
            .as_ref()
            .ok_or_else(|| AppError::validation("node_id is required"))
    }
}

pub const JWT_ISSUER: &str = "xboard-rust";
pub const JWT_AUDIENCE: &str = "xboard-client";

/// HS256 JWT claims issued by `JwtManager` (`C1` / `L19`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JwtClaims {
    pub iss: String,
    pub aud: String,
    /// Subject (`user.id`)
    pub sub: i64,
    pub email: String,
    pub is_admin: bool,
    pub is_staff: bool,
    /// Reference to `personal_access_tokens.id` for revocable database-backed sessions
    pub sid: Option<i64>,
    pub nbf: i64,
    pub iat: i64,
    pub exp: i64,
}

/// Signs and verifies HS256 JWT tokens.
#[derive(Clone)]
pub struct JwtManager {
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    ttl_seconds: u64,
}

impl JwtManager {
    pub fn new(secret: &str, ttl_seconds: u64) -> AppResult<Self> {
        if secret.len() < 32 {
            return Err(AppError::Internal(anyhow::anyhow!(
                "JWT secret must be at least 32 bytes long"
            )));
        }
        let encoding_key = EncodingKey::from_secret(secret.as_bytes()).map_err(|err| {
            AppError::Internal(anyhow::anyhow!("Invalid JWT encoding secret: {err}"))
        })?;
        let decoding_key = DecodingKey::from_secret(secret.as_bytes()).map_err(|err| {
            AppError::Internal(anyhow::anyhow!("Invalid JWT decoding secret: {err}"))
        })?;
        Ok(Self {
            encoding_key,
            decoding_key,
            ttl_seconds,
        })
    }

    pub fn sign_user(&self, user: &AuthenticatedUser) -> AppResult<String> {
        let now = Utc::now().timestamp();
        let exp = now.saturating_add(i64::try_from(self.ttl_seconds).unwrap_or(604_800));
        let claims = JwtClaims {
            iss: JWT_ISSUER.to_string(),
            aud: JWT_AUDIENCE.to_string(),
            sub: user.id,
            email: user.email.clone(),
            is_admin: user.is_admin,
            is_staff: user.is_staff,
            sid: user.session_id,
            nbf: now,
            iat: now,
            exp,
        };
        jsonwebtoken::encode(&Header::new(Algorithm::HS256), &claims, &self.encoding_key)
            .map_err(|err| AppError::Internal(anyhow::anyhow!("Failed to sign JWT: {err}")))
    }

    pub fn verify(&self, token: &str) -> AppResult<JwtClaims> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        validation.leeway = 30;
        validation.set_issuer(&[JWT_ISSUER]);
        validation.set_audience(&[JWT_AUDIENCE]);
        jsonwebtoken::decode::<JwtClaims>(token, &self.decoding_key, &validation)
            .map(|data| data.claims)
            .map_err(|_| AppError::Unauthorized("未登录或登陆已过期".to_string()))
    }
}

/// Repository abstraction for authentication lookups so both production PostgreSQL
/// and deterministic unit/HTTP tests share identical verification rules.
pub trait AuthRepository: Send + Sync {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>>;
    fn find_user_by_sanctum_hash(
        &self,
        token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>>;
    /// Verifies that a JWT's session (`sid`) is active and unrevoked (`C1` / `L4`).
    /// Production `PgAuthRepository` strictly requires `sid` to match an active `personal_access_tokens` row.
    fn verify_jwt_session(
        &self,
        _user_id: i64,
        _session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }
    /// Evicts cached principal state after privilege, ban, or password mutations (`L2`).
    fn invalidate_user(&self, _user_id: i64) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>>;
    /// Kill-switch for legacy global-`server_token` node auth (F-05): when `true`, V1 and
    /// V2-global requests are rejected unless the node is bound to a machine and the
    /// request presents that machine's token. Defaults to `false` (legacy compat).
    fn node_auth_require_machine_token(&self) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    fn find_server(
        &self,
        node_id_or_code: &str,
        node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>>;
    fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>>;
    /// Round-9 B9-P2-3: like find_server but including disabled
    /// nodes, ONLY to distinguish "correct credential, node
    /// disabled" (not wrong-key guessing) after the enabled lookup
    /// missed. Default: unknown (legacy behaviour).
    fn find_server_including_disabled(
        &self,
        _node_id_or_code: &str,
        _node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }
    fn find_machine_node(
        &self,
        machine_id: i64,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>>;
    /// Combined lookup fetching a managed machine and its optional bound node in a single query.
    fn find_machine_with_node(
        &self,
        machine_id: i64,
        node_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<Option<MachineWithNode>>> {
        Box::pin(async move {
            let Some(machine) = self.find_machine(machine_id).await? else {
                return Ok(None);
            };
            let node = match node_id {
                Some(nid) if nid > 0 => self.find_machine_node(machine_id, nid).await?,
                _ => None,
            };
            Ok(Some((machine, node)))
        })
    }
    fn touch_machine_seen(&self, machine_id: i64) -> BoxFuture<'_, AppResult<()>>;
}

/// Production PostgreSQL + `SettingService` implementation of `AuthRepository`,
/// with optional Redis Pub/Sub cross-instance L1 cache eviction (`Extra #13`).
pub struct PgAuthRepository {
    db: PgPool,
    settings: SettingService,
    user_cache: Cache<i64, AuthenticatedUser>,
    /// Throttles `v2_server_machine.last_seen_at` writes to at most once per 30s per machine.
    machine_seen_cache: Cache<i64, ()>,
    redis: RuntimeRedisCache,
}

impl PgAuthRepository {
    pub fn new(db: PgPool, settings: SettingService) -> Self {
        let user_cache = Cache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(10))
            .build();
        let machine_seen_cache = Cache::builder()
            .max_capacity(4_096)
            .time_to_live(Duration::from_secs(30))
            .build();
        Self {
            db,
            settings,
            user_cache,
            machine_seen_cache,
            redis: RuntimeRedisCache::disabled(),
        }
    }

    /// Enables live-toggleable cross-instance L1 cache invalidation via Redis Pub/Sub
    /// (`xboard:auth:invalidate`). When Redis caching is disabled, the background listener stays
    /// dormant with zero network connections and activates automatically if enabled later.
    pub fn with_redis(db: PgPool, settings: SettingService, redis: RuntimeRedisCache) -> Self {
        let mut repo = Self::new(db, settings);
        let cache_clone = repo.user_cache.clone();
        let redis_clone = redis.clone();
        tokio::spawn(async move {
            use futures_util::StreamExt;
            loop {
                let Some(pool) = redis_clone.pubsub_pool() else {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                };
                match tokio::time::timeout(Duration::from_secs(3), pool.get_async_pubsub()).await {
                    Ok(Ok(mut pubsub)) => {
                        let channel = pool.channel(AUTH_INVALIDATE_CHANNEL);
                        match tokio::time::timeout(
                            Duration::from_secs(3),
                            pubsub.subscribe(channel),
                        )
                        .await
                        {
                            Ok(Ok(())) => {
                                cache_clone.invalidate_all();
                                let mut stream = pubsub.on_message();
                                let mut check_tick = tokio::time::interval(Duration::from_secs(5));
                                check_tick.tick().await;
                                loop {
                                    tokio::select! {
                                        maybe_msg = stream.next() => {
                                            let Some(msg) = maybe_msg else { break; };
                                            if let Ok(payload) = msg.get_payload::<String>()
                                                && let Ok(uid) = payload.trim().parse::<i64>()
                                            {
                                                cache_clone.invalidate(&uid).await;
                                            }
                                        }
                                        _ = check_tick.tick() => {
                                            if !redis_clone.is_enabled() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            Ok(Err(err)) => {
                                let error = crate::redis_pool::redact_redis_error(&err.to_string());
                                tracing::warn!(error = %error, "Redis Pub/Sub subscribe failed; retrying independently");
                            }
                            Err(_) => {
                                tracing::warn!(
                                    "Redis Pub/Sub subscribe timed out; retrying independently"
                                );
                            }
                        }
                    }
                    Ok(Err(err)) => {
                        let error = crate::redis_pool::redact_redis_error(&err.to_string());
                        tracing::warn!(error = %error, "Redis Pub/Sub connect failed; retrying independently");
                    }
                    Err(_) => {
                        tracing::warn!("Redis Pub/Sub connect timed out; retrying independently");
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        repo.redis = redis;
        repo
    }

    /// M07: admin idle timeout (`admin_session_idle_minutes`,
    /// default 120, clamped 5..=1440). `last_activity` is the
    /// session's `last_used_at` (or creation time before first use).
    async fn admin_idle_exceeded(
        &self,
        is_admin: bool,
        last_activity: Option<chrono::DateTime<Utc>>,
    ) -> bool {
        if !is_admin {
            return false;
        }
        // E7-P2-18: no activity timestamp = fail closed for admins.
        let Some(last) = last_activity else {
            return true;
        };
        let idle_minutes = self
            .settings
            .get_i64("admin_session_idle_minutes", 120)
            .await
            .unwrap_or(120)
            .clamp(5, 1440);
        Utc::now() - last > chrono::Duration::minutes(idle_minutes)
    }

    pub async fn invalidate_user_cache(&self, user_id: i64) {
        self.user_cache.invalidate(&user_id).await;
        if let Some(pool) = self.redis.pubsub_pool() {
            let mut conn = pool.connection();
            let res = tokio::time::timeout(
                Duration::from_millis(800),
                redis::cmd("PUBLISH")
                    .arg(pool.channel(AUTH_INVALIDATE_CHANNEL))
                    .arg(user_id)
                    .query_async::<i64>(&mut conn),
            )
            .await;
            match res {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    let error = crate::redis_pool::redact_redis_error(&err.to_string());
                    tracing::warn!(error = %error, "Redis Pub/Sub publish failed; other replicas will reset their local cache on reconnect");
                }
                Err(_) => {
                    tracing::warn!(
                        "Redis Pub/Sub publish timed out; other replicas will reset their local cache on reconnect"
                    );
                }
            }
        }
    }
}

impl AuthRepository for PgAuthRepository {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async move {
            if let Some(mut cached) = self.user_cache.get(&user_id).await {
                // L13: sensitive fields (admin/staff/banned) are never
                // served from cache — a ban/demotion takes effect on
                // the next request, not after the 10s TTL. Only the
                // identity fields ride the cache.
                let sensitive: Option<(bool, bool, bool)> =
                    sqlx::query_as("SELECT is_admin, is_staff, banned FROM v2_user WHERE id = $1")
                        .bind(user_id)
                        .fetch_optional(&self.db)
                        .await?;
                let Some((is_admin, is_staff, banned)) = sensitive else {
                    self.user_cache.invalidate(&user_id).await;
                    return Ok(None);
                };
                cached.is_admin = is_admin;
                cached.is_staff = is_staff;
                cached.banned = banned;
                return Ok(Some(cached));
            }

            #[allow(clippy::type_complexity)]
            let row: Option<(i64, String, Uuid, Option<i64>, Option<i64>, bool, bool, bool)> =
                sqlx::query_as(
                    "SELECT id, email, uuid, group_id, plan_id, is_admin, is_staff, banned FROM v2_user WHERE id = $1",
                )
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;

            if let Some((id, email, uuid, group_id, plan_id, is_admin, is_staff, banned)) = row {
                let principal = AuthenticatedUser {
                    id,
                    email,
                    uuid,
                    group_id,
                    plan_id,
                    is_admin,
                    is_staff,
                    banned,
                    session_id: None,
                };
                self.user_cache.insert(user_id, principal.clone()).await;
                return Ok(Some(principal));
            }
            Ok(None)
        })
    }

    fn find_user_by_sanctum_hash(
        &self,
        token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        let hash = token_sha256_hex.to_string();
        Box::pin(async move {
            // Read-first lookup to avoid hot-row write locks & WAL churn on every API request.
            type PatRow = (
                i64,
                i64,
                Option<chrono::DateTime<Utc>>,
                Option<chrono::DateTime<Utc>>,
            );
            let pat_row: Option<PatRow> = sqlx::query_as(
                r#"
                SELECT id, tokenable_id, last_used_at, created_at
                FROM personal_access_tokens
                WHERE token = $1
                  AND tokenable_type = 'App\Models\User'
                  AND abilities @> '["*"]'::jsonb
                  AND (expires_at > NOW() OR (expires_at IS NULL AND created_at > NOW() - INTERVAL '7 days'))
                "#,
            )
            .bind(&hash)
            .fetch_optional(&self.db)
            .await?;

            let Some((session_id, user_id, last_used_at, created_at)) = pat_row else {
                return Ok(None);
            };

            // Throttle `last_used_at` / `updated_at` writes to at most once every 60 seconds per token.
            let should_touch =
                last_used_at.is_none_or(|ts| (Utc::now() - ts) >= chrono::Duration::seconds(60));
            if should_touch {
                let _ = sqlx::query(
                    r#"
                    UPDATE personal_access_tokens
                    SET last_used_at = NOW(), updated_at = NOW()
                    WHERE id = $1
                      AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '60 seconds')
                    "#,
                )
                .bind(session_id)
                .execute(&self.db)
                .await;
            }

            let Some(mut principal) = self.find_user_by_id(user_id).await? else {
                return Ok(None);
            };
            if self
                .admin_idle_exceeded(principal.is_admin, last_used_at.or(created_at))
                .await
            {
                // Idle admin session: revoke the row so it stays dead.
                let _ = sqlx::query("DELETE FROM personal_access_tokens WHERE id = $1")
                    .bind(session_id)
                    .execute(&self.db)
                    .await;
                return Ok(None);
            }
            principal.session_id = Some(session_id);
            Ok(Some(principal))
        })
    }

    fn verify_jwt_session(
        &self,
        user_id: i64,
        session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let Some(sid) = session_id else {
                return Ok(false);
            };
            type JwtSessionRow = (
                Option<chrono::DateTime<Utc>>,
                Option<chrono::DateTime<Utc>>,
                bool,
            );
            let row: Option<JwtSessionRow> = sqlx::query_as(
                r#"
                SELECT pat.last_used_at, pat.created_at, u.is_admin
                FROM personal_access_tokens pat
                JOIN v2_user u ON u.id = pat.tokenable_id
                WHERE pat.id = $1
                  AND pat.tokenable_id = $2
                  AND pat.tokenable_type = 'App\Models\User'
                  AND pat.abilities @> '["*"]'::jsonb
                  AND (pat.expires_at > NOW() OR (pat.expires_at IS NULL AND pat.created_at > NOW() - INTERVAL '7 days'))
                "#,
            )
            .bind(sid)
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?;
            let Some((last_used_at, created_at, is_admin)) = row else {
                return Ok(false);
            };
            if self
                .admin_idle_exceeded(is_admin, last_used_at.or(created_at))
                .await
            {
                let _ = sqlx::query("DELETE FROM personal_access_tokens WHERE id = $1")
                    .bind(sid)
                    .execute(&self.db)
                    .await;
                return Ok(false);
            }
            // Keep last_used_at fresh (throttled) so idle is measured
            // from real activity on the JWT path too.
            if last_used_at.is_none_or(|ts| (Utc::now() - ts) >= chrono::Duration::seconds(60)) {
                let _ = sqlx::query(
                    "UPDATE personal_access_tokens SET last_used_at = NOW(), updated_at = NOW()                      WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < NOW() - INTERVAL '60 seconds')",
                )
                .bind(sid)
                .execute(&self.db)
                .await;
            }
            Ok(true)
        })
    }

    fn invalidate_user(&self, user_id: i64) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.invalidate_user_cache(user_id).await;
        })
    }

    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async move { self.settings.get_opt_string("server_token").await })
    }

    fn node_auth_require_machine_token(&self) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            self.settings
                .get_bool("node_auth_require_machine_token", false)
                .await
        })
    }

    fn find_server(
        &self,
        node_id_or_code: &str,
        node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let identifier = node_id_or_code.trim().to_string();
        let parsed_id = identifier.parse::<i64>().ok();
        // Round-14 D14-P2-2: consumption recognizes legacy
        // alias rows (hysteria2/v2ray stored before importer
        // canonicalization) until an admin re-saves them.
        let canonical_type: Option<String> = node_type.map(|t| t.as_str().to_string());
        let type_aliases: Option<Vec<String>> = node_type.map(|t| {
            t.alias_storage_types_round14()
                .iter()
                .map(|s| s.to_string())
                .collect()
        });

        Box::pin(async move {
            // Mirrors `ServerService::getServer`: prioritize matching `code` first, then `id`.
            let server: Option<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE ($1::text[] IS NULL OR lower(btrim("type", E' \t\n\r\f\x0B' || chr(133) || chr(160) || chr(5760) || chr(8192) || chr(8193) || chr(8194) || chr(8195) || chr(8196) || chr(8197) || chr(8198) || chr(8199) || chr(8200) || chr(8201) || chr(8202) || chr(8232) || chr(8233) || chr(8239) || chr(8287) || chr(12288))) = ANY($1))
                  AND COALESCE(enabled, TRUE) = TRUE
                  AND (code = $2 OR ($3::bigint IS NOT NULL AND id = $3))
                -- D15-P2-1 (`round15_alias_deterministic_order`):
                -- same-code canonical+alias pair: canonical row
                -- first, then id -- never unordered LIMIT 1.
                ORDER BY CASE WHEN code = $2 THEN 0 ELSE 1 END ASC,
                         CASE WHEN $4::text IS NOT NULL
                                   AND lower(btrim("type", E' \t\n\r\f\x0B' || chr(133) || chr(160) || chr(5760) || chr(8192) || chr(8193) || chr(8194) || chr(8195) || chr(8196) || chr(8197) || chr(8198) || chr(8199) || chr(8200) || chr(8201) || chr(8202) || chr(8232) || chr(8233) || chr(8239) || chr(8287) || chr(12288))) = $4
                              THEN 0 ELSE 1 END ASC,
                         id ASC
                LIMIT 1
                "#,
            )
            .bind(type_aliases.as_deref())
            .bind(&identifier)
            .bind(parsed_id)
            .bind(canonical_type.as_deref())
            .fetch_optional(&self.db)
            .await?;

            Ok(server)
        })
    }

    fn find_server_including_disabled(
        &self,
        node_id_or_code: &str,
        node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let identifier = node_id_or_code.trim().to_string();
        let parsed_id = identifier.parse::<i64>().ok();
        // Round-14 D14-P2-2: consumption recognizes legacy
        // alias rows (hysteria2/v2ray stored before importer
        // canonicalization) until an admin re-saves them.
        let canonical_type: Option<String> = node_type.map(|t| t.as_str().to_string());
        let type_aliases: Option<Vec<String>> = node_type.map(|t| {
            t.alias_storage_types_round14()
                .iter()
                .map(|s| s.to_string())
                .collect()
        });
        Box::pin(async move {
            let server: Option<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE ($1::text[] IS NULL OR lower(btrim("type", E' \t\n\r\f\x0B' || chr(133) || chr(160) || chr(5760) || chr(8192) || chr(8193) || chr(8194) || chr(8195) || chr(8196) || chr(8197) || chr(8198) || chr(8199) || chr(8200) || chr(8201) || chr(8202) || chr(8232) || chr(8233) || chr(8239) || chr(8287) || chr(12288))) = ANY($1))
                  AND (code = $2 OR ($3::bigint IS NOT NULL AND id = $3))
                ORDER BY CASE WHEN code = $2 THEN 0 ELSE 1 END ASC,
                         CASE WHEN $4::text IS NOT NULL
                                   AND lower(btrim("type", E' \t\n\r\f\x0B' || chr(133) || chr(160) || chr(5760) || chr(8192) || chr(8193) || chr(8194) || chr(8195) || chr(8196) || chr(8197) || chr(8198) || chr(8199) || chr(8200) || chr(8201) || chr(8202) || chr(8232) || chr(8233) || chr(8239) || chr(8287) || chr(12288))) = $4
                              THEN 0 ELSE 1 END ASC,
                         id ASC
                LIMIT 1
                "#,
            )
            .bind(type_aliases.as_deref())
            .bind(&identifier)
            .bind(parsed_id)
            .bind(canonical_type.as_deref())
            .fetch_optional(&self.db)
            .await?;
            Ok(server)
        })
    }

    fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async move {
            let machine: Option<ServerMachine> =
                sqlx::query_as("SELECT * FROM v2_server_machine WHERE id = $1")
                    .bind(machine_id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(machine)
        })
    }

    fn find_machine_node(
        &self,
        machine_id: i64,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async move {
            let server: Option<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE id = $1
                  AND machine_id = $2
                  AND COALESCE(enabled, TRUE) = TRUE
                "#,
            )
            .bind(node_id)
            .bind(machine_id)
            .fetch_optional(&self.db)
            .await?;
            Ok(server)
        })
    }

    fn find_machine_with_node(
        &self,
        machine_id: i64,
        node_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<Option<MachineWithNode>>> {
        let target_node_id = node_id.filter(|&id| id > 0);
        Box::pin(async move {
            let row: Option<(
                sqlx::types::Json<serde_json::Value>,
                Option<sqlx::types::Json<serde_json::Value>>,
            )> = sqlx::query_as(
                r#"
                    SELECT
                        to_jsonb(m) AS machine_json,
                        CASE WHEN s.id IS NOT NULL THEN to_jsonb(s) ELSE NULL END AS server_json
                    FROM v2_server_machine m
                    LEFT JOIN v2_server s
                      ON $2::bigint IS NOT NULL
                     AND s.id = $2
                     AND s.machine_id = m.id
                     AND COALESCE(s.enabled, TRUE) = TRUE
                    WHERE m.id = $1
                    "#,
            )
            .bind(machine_id)
            .bind(target_node_id)
            .fetch_optional(&self.db)
            .await?;

            let Some((machine_json, server_json_opt)) = row else {
                return Ok(None);
            };
            let machine: ServerMachine = serde_json::from_value(machine_json.0).map_err(|err| {
                AppError::Internal(anyhow::anyhow!("Failed to decode machine row: {err}"))
            })?;
            let server = match server_json_opt {
                Some(sj) => {
                    let srv: Server = serde_json::from_value(sj.0).map_err(|err| {
                        AppError::Internal(anyhow::anyhow!("Failed to decode server row: {err}"))
                    })?;
                    Some(srv)
                }
                None => None,
            };
            Ok(Some((machine, server)))
        })
    }

    fn touch_machine_seen(&self, machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            if self.machine_seen_cache.get(&machine_id).await.is_some() {
                return Ok(());
            }
            sqlx::query(
                r#"
                UPDATE v2_server_machine
                SET last_seen_at = NOW()
                WHERE id = $1
                  AND (last_seen_at IS NULL OR last_seen_at < NOW() - INTERVAL '30 seconds')
                "#,
            )
            .bind(machine_id)
            .execute(&self.db)
            .await?;
            self.machine_seen_cache.insert(machine_id, ()).await;
            Ok(())
        })
    }
}

/// Query parameters used by V1/V2 node endpoints (`/api/v1/server/UniProxy/*`, `/api/v2/server/*`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct NodeAuthQuery {
    pub token: Option<String>,
    pub node_id: Option<String>,
    pub node_type: Option<String>,
    pub machine_id: Option<i64>,
}

/// Logs (once per process) that a machine-less node authenticated with the global
/// `server_token` (F-05 legacy fallback). Operators should bind nodes to machines and
/// switch them to machine tokens; the `node_auth_require_machine_token` setting
/// disables this fallback entirely.
fn log_unbound_node_global_token_once(node_id: i64) {
    static WARN_ONCE: std::sync::Once = std::sync::Once::new();
    WARN_ONCE.call_once(|| {
        tracing::warn!(
            node_id,
            "Node without a machine authenticated with the global server_token; \
             bind the node to a machine and use its machine token (F-05)"
        );
    });
}

/// Core authentication verifier powering all three extractor families:
/// 1. `verify_user_bearer`: Stateless HS256 JWT or Sanctum SHA-256 session token
/// 2. `verify_admin_bearer`: Enforces `is_admin == true`
/// 3. `verify_node_v1` / `verify_node_v2`: Constant-time `server_token` or `machine_id` + `machine.token`
#[derive(Clone)]
pub struct AuthService {
    repo: Arc<dyn AuthRepository>,
    jwt: JwtManager,
}

impl AuthService {
    pub fn new(repo: Arc<dyn AuthRepository>, jwt: JwtManager) -> Self {
        Self { repo, jwt }
    }

    pub fn jwt(&self) -> &JwtManager {
        &self.jwt
    }

    pub async fn invalidate_user(&self, user_id: i64) {
        self.repo.invalidate_user(user_id).await;
    }

    /// Strips optional `Bearer ` prefix from an `Authorization` header or `auth_data` parameter.
    pub fn extract_raw_token(header_or_param: &str) -> Option<&str> {
        let trimmed = header_or_param.trim();
        if trimmed.is_empty() {
            return None;
        }
        let raw = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
            .unwrap_or(trimmed)
            .trim();
        if raw.is_empty() { None } else { Some(raw) }
    }

    /// Verifies a user credential (supports both 3-part HS256 JWT and Sanctum `<id>|<plain>` / `<plain>` tokens).
    pub async fn verify_user_bearer(&self, raw_header: &str) -> AppResult<AuthenticatedUser> {
        let token = Self::extract_raw_token(raw_header)
            .ok_or_else(|| AppError::Forbidden("未登录或登陆已过期".to_string()))?;

        // Branch 1: 3-segment JWT (`header.payload.signature`)
        let user = if token.split('.').count() == 3 {
            let claims = self
                .jwt
                .verify(token)
                .map_err(|_| AppError::Forbidden("未登录或登陆已过期".to_string()))?;
            if !self.repo.verify_jwt_session(claims.sub, claims.sid).await? {
                return Err(AppError::Forbidden("未登录或登陆已过期".to_string()));
            }
            let mut found = self
                .repo
                .find_user_by_id(claims.sub)
                .await?
                .ok_or_else(|| AppError::Forbidden("未登录或登陆已过期".to_string()))?;
            found.session_id = claims.sid;
            found
        } else {
            // Branch 2: Laravel Sanctum personal access token (`<id>|<plain>` or `<plain>`)
            // Sanctum form is `<numeric id>|<plain>`; a non-numeric
            // prefix is not a Sanctum token, reject instead of
            // silently hashing whatever follows the bar.
            let (claimed_id, plain_part) = match token.split_once('|') {
                Some((id, right))
                    if !id.is_empty()
                        && id.bytes().all(|b| b.is_ascii_digit())
                        && !right.is_empty()
                        && !right.contains('|') =>
                {
                    (id.parse::<i64>().ok(), right)
                }
                Some(_) => {
                    return Err(AppError::Forbidden("未登录或登陆已过期".to_string()));
                }
                None => (None, token),
            };
            let digest = sha256_hex(plain_part);
            let found = self
                .repo
                .find_user_by_sanctum_hash(&digest)
                .await?
                .ok_or_else(|| AppError::Forbidden("未登录或登陆已过期".to_string()))?;
            // Round-5 U7: the `<id>|` prefix must match the token row.
            if let (Some(claimed), Some(actual)) = (claimed_id, found.session_id)
                && claimed != actual
            {
                return Err(AppError::Forbidden("未登录或登陆已过期".to_string()));
            }
            found
        };

        if user.banned {
            return Err(AppError::business(403, 403002, "账号已被封禁"));
        }

        Ok(user)
    }

    /// Verifies an administrator credential (`App\Http\Middleware\Admin`).
    pub async fn verify_admin_bearer(&self, raw_header: &str) -> AppResult<AdminPrincipal> {
        let user = self
            .verify_user_bearer(raw_header)
            .await
            .map_err(|_| AppError::Forbidden("Unauthorized".to_string()))?;

        if !user.is_admin {
            return Err(AppError::Forbidden("Unauthorized".to_string()));
        }

        Ok(AdminPrincipal(user))
    }

    /// Round-9 B9-P2-3: enabled lookup missed. Distinguish correct
    /// credential against a disabled/missing node (403/403004 or
    /// 400 -- neither counts as wrong-key guessing) from a wrong
    /// token (422 Invalid token, counted). No oracle for callers
    /// without a valid credential.
    async fn missing_or_disabled_node_error(
        &self,
        provided_token: &str,
        identifier: &str,
        node_type: Option<ServerType>,
    ) -> AppError {
        if let Ok(Some(server)) = self
            .repo
            .find_server_including_disabled(identifier, node_type)
            .await
            && server.enabled == Some(false)
        {
            if let Some(machine_id) = server.machine_id {
                if let Ok(Some(machine)) = self.repo.find_machine(machine_id).await
                    && constant_time_eq_str(provided_token, &machine.token)
                {
                    return AppError::business(
                        403,
                        403004,
                        if machine.is_active {
                            "Node is disabled"
                        } else {
                            "Machine is disabled"
                        },
                    );
                }
            } else if self
                .verify_global_server_token(provided_token)
                .await
                .is_ok()
            {
                return AppError::business(403, 403004, "Node is disabled");
            }
        }
        match self.verify_global_server_token(provided_token).await {
            Ok(()) => AppError::business(400, 400202, "Server does not exist"),
            Err(err) => err,
        }
    }

    /// Verifies V1 node request (`App\Http\Middleware\Server`).
    ///
    /// F-05: the global `server_token` alone no longer authorizes *any* node. The node is
    /// resolved first; when it is bound to a machine (`v2_server.machine_id`), the presented
    /// token must equal that machine's token (same binding as the V2 machine-token path),
    /// so a token for node A cannot fetch node B's config/users when A and B live on
    /// different machines. Nodes without a machine still accept the global token for
    /// legacy compatibility, unless the `node_auth_require_machine_token` kill-switch is
    /// on. Same-machine impersonation remains possible by design (one machine token
    /// covers all nodes on that machine) — true per-node tokens would need a new
    /// `v2_server` credential column + migration + node re-provisioning.
    pub async fn verify_node_v1(
        &self,
        query: &NodeAuthQuery,
        route_default_type: Option<ServerType>,
    ) -> AppResult<AuthenticatedNode> {
        let provided_token = query
            .token
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::validation("token is required"))?;

        let node_id = query
            .node_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| AppError::validation("node_id is required"))?;

        let resolved_type = match query.node_type.as_deref() {
            Some(raw) => ServerType::parse_normalized(raw)?,
            None => route_default_type,
        };

        let server = match self.repo.find_server(node_id, resolved_type).await? {
            Some(server) => server,
            // Preserve the old observable behaviour: a missing node must not let an
            // unauthenticated caller probe node existence — a bad token still fails
            // as a token error, a good token as "Server does not exist".
            None => {
                return Err(self
                    .missing_or_disabled_node_error(provided_token, node_id, resolved_type)
                    .await);
            }
        };

        if let Some(machine_id) = server.machine_id {
            return self
                .verify_machine_bound_node(
                    provided_token,
                    machine_id,
                    server,
                    NodeAuthMode::MachineTokenV1,
                )
                .await;
        }

        if self.repo.node_auth_require_machine_token().await? {
            // Round-11 B11-P2-3: verify first -- a correct global
            // token is a policy rejection (403/403004 exempt),
            // a wrong one stays counted. No oracle either way.
            self.verify_global_server_token(provided_token).await?;
            return Err(AppError::business(
                403,
                403004,
                "Node is not bound to a machine; global server_token auth is disabled",
            ));
        }

        log_unbound_node_global_token_once(server.id);
        self.verify_global_server_token(provided_token).await?;

        Ok(AuthenticatedNode {
            auth_mode: NodeAuthMode::ServerTokenV1,
            node: Some(server),
            machine: None,
        })
    }

    /// Constant-time check of the presented token against the global `server_token`.
    async fn verify_global_server_token(&self, provided_token: &str) -> AppResult<()> {
        let expected_token = self
            .repo
            .get_server_token()
            .await?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::Unauthorized("Server token is not configured".to_string()))?;

        if !constant_time_eq_str(provided_token, &expected_token) {
            return Err(AppError::validation("Invalid token"));
        }
        Ok(())
    }

    /// Verifies a machine-bound node: the presented token must equal the owning
    /// machine's token and the machine must be active. Fails closed when the machine
    /// row is missing (fail closed, never fall back to the global token).
    async fn verify_machine_bound_node(
        &self,
        provided_token: &str,
        machine_id: i64,
        server: Server,
        mode: NodeAuthMode,
    ) -> AppResult<AuthenticatedNode> {
        let machine = self.repo.find_machine(machine_id).await?.ok_or_else(|| {
            AppError::Unauthorized("Machine not found or invalid token".to_string())
        })?;

        // Audit pass 1 L7: verify the machine token FIRST, then the machine's
        // active flag — the old order (disabled check first) let an
        // unauthenticated caller distinguish "machine disabled" (403) from
        // "machine missing / token wrong" (401/422). A wrong token now fails
        // identically whether the machine is disabled or not.
        if !constant_time_eq_str(provided_token, &machine.token) {
            // A valid global server_token presented for a machine-bound node is an
            // authorization failure (401): the credential is real, just not valid
            // for this node. Anything else is an invalid token (422, preserving the
            // old observable behaviour of `verify_global_server_token`).
            if self
                .verify_global_server_token(provided_token)
                .await
                .is_ok()
            {
                // Round-11 B11-P2-3: credential verified real,
                // just not applicable here -- policy rejection
                // (403/403004, ip_ban-exempt), not wrong-key 401.
                return Err(AppError::business(
                    403,
                    403004,
                    "global server_token is not accepted for machine-bound nodes; use the machine token",
                ));
            }
            return Err(AppError::validation("Invalid token"));
        }

        if !machine.is_active {
            return Err(AppError::business(403, 403004, "Machine is disabled"));
        }

        let _ = self.repo.touch_machine_seen(machine.id).await;

        Ok(AuthenticatedNode {
            auth_mode: mode,
            node: Some(server),
            machine: Some(machine),
        })
    }

    /// Verifies V2 node or managed machine request (`App\Http\Middleware\ServerV2`).
    pub async fn verify_node_v2(
        &self,
        query: &NodeAuthQuery,
        is_handshake: bool,
    ) -> AppResult<AuthenticatedNode> {
        if let Some(machine_id) = query.machine_id {
            let provided_token = query
                .token
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::validation("token is required"))?;

            let requested_node_id = match query
                .node_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw_id) => {
                    let parsed_id = raw_id
                        .parse::<i64>()
                        .map_err(|_| AppError::validation("node_id must be an integer"))?;
                    if parsed_id > 0 { Some(parsed_id) } else { None }
                }
                None if is_handshake => None,
                None => return Err(AppError::validation("node_id is required")),
            };

            let (machine, node) = self
                .repo
                .find_machine_with_node(machine_id, requested_node_id)
                .await?
                .ok_or_else(|| {
                    AppError::Unauthorized("Machine not found or invalid token".to_string())
                })?;

            if !constant_time_eq_str(provided_token, &machine.token) {
                return Err(AppError::Unauthorized(
                    "Machine not found or invalid token".to_string(),
                ));
            }

            if !machine.is_active {
                return Err(AppError::business(403, 403004, "Machine is disabled"));
            }

            if requested_node_id.is_some() && node.is_none() {
                return Err(AppError::business(
                    400,
                    400202,
                    "Node not found on this machine",
                ));
            }

            let _ = self.repo.touch_machine_seen(machine.id).await;

            return Ok(AuthenticatedNode {
                auth_mode: NodeAuthMode::MachineTokenV2,
                node,
                machine: Some(machine),
            });
        }

        // Standard V2 global `server_token` branch.
        // Same F-05 binding as V1: when the requested node is bound to a machine, the
        // global token is NOT accepted — the machine's token is required. The handshake
        // (no `node_id`) has no node to bind, so it keeps the global-token check.
        let provided_token = query
            .token
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::validation("token is required"))?;

        let node = match query
            .node_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(node_id) => {
                let srv = match self.repo.find_server(node_id, None).await? {
                    Some(server) => server,
                    // Same node-existence oracle guard as V1 (see above).
                    None => {
                        return Err(self
                            .missing_or_disabled_node_error(provided_token, node_id, None)
                            .await);
                    }
                };
                Some(srv)
            }
            None if is_handshake => None,
            None => return Err(AppError::validation("node_id is required")),
        };

        if let Some(server) = node {
            if let Some(machine_id) = server.machine_id {
                return self
                    .verify_machine_bound_node(
                        provided_token,
                        machine_id,
                        server,
                        NodeAuthMode::MachineTokenV2,
                    )
                    .await;
            }
            if self.repo.node_auth_require_machine_token().await? {
                self.verify_global_server_token(provided_token).await?;
                return Err(AppError::business(
                    403,
                    403004,
                    "Node is not bound to a machine; global server_token auth is disabled",
                ));
            }
            log_unbound_node_global_token_once(server.id);
            self.verify_global_server_token(provided_token).await?;
            return Ok(AuthenticatedNode {
                auth_mode: NodeAuthMode::ServerTokenV2,
                node: Some(server),
                machine: None,
            });
        }

        // Kill-switch applies to the node-less handshake too: with
        // machine tokens required, the global token authorizes
        // nothing, handshake included.
        if self.repo.node_auth_require_machine_token().await? {
            self.verify_global_server_token(provided_token).await?;
            return Err(AppError::business(
                403,
                403004,
                "global server_token auth is disabled; use a machine token",
            ));
        }
        self.verify_global_server_token(provided_token).await?;

        Ok(AuthenticatedNode {
            auth_mode: NodeAuthMode::ServerTokenV2,
            node: None,
            machine: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use chrono::Utc;
    use serde_json::json;

    use super::*;

    fn test_server(id: i64, machine_id: Option<i64>) -> Server {
        Server {
            id,
            server_type: "vless".to_string(),
            code: None,
            parent_id: None,
            machine_id,
            group_ids: sqlx::types::Json(vec![]),
            route_ids: sqlx::types::Json(vec![]),
            name: format!("node-{id}"),
            rate_bps: 0,
            rate_time_enable: false,
            rate_time_ranges: None,
            transfer_enable: None,
            u: 0,
            d: 0,
            tags: sqlx::types::Json(vec![]),
            excludes: None,
            ips: None,
            host: "127.0.0.1".to_string(),
            port: "443".to_string(),
            server_port: 443,
            protocol_settings: sqlx::types::Json(json!({})),
            custom_outbounds: None,
            custom_routes: None,
            cert_config: None,
            show: true,
            enabled: Some(true),
            sort: None,
            config_version: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn test_machine(id: i64, token: &str, is_active: bool) -> ServerMachine {
        ServerMachine {
            id,
            name: format!("machine-{id}"),
            token: token.to_string(),
            notes: None,
            is_active,
            last_seen_at: None,
            load_status: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// Fake repo with two machines (A: nodes 1; B: node 2) plus one machine-less node 3.
    struct FakeNodeRepo {
        servers: HashMap<String, Server>,
        machines: HashMap<i64, ServerMachine>,
        global_token: String,
        require_machine_token: bool,
    }

    impl FakeNodeRepo {
        fn new(require_machine_token: bool) -> Self {
            let mut servers = HashMap::new();
            servers.insert("1".to_string(), test_server(1, Some(10)));
            servers.insert("2".to_string(), test_server(2, Some(20)));
            servers.insert("3".to_string(), test_server(3, None));
            // Node 4 is bound to a DISABLED machine (audit pass 1 L7 test).
            servers.insert("4".to_string(), test_server(4, Some(30)));
            // Node 5 is disabled (H04): must not authenticate.
            let mut disabled = test_server(5, None);
            disabled.enabled = Some(false);
            servers.insert("5".to_string(), disabled);
            let mut machines = HashMap::new();
            machines.insert(10, test_machine(10, "machine-token-A", true));
            machines.insert(20, test_machine(20, "machine-token-B", true));
            machines.insert(30, test_machine(30, "machine-token-C", false));
            Self {
                servers,
                machines,
                global_token: "global-server-token".to_string(),
                require_machine_token,
            }
        }
    }

    impl AuthRepository for FakeNodeRepo {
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
            let token = self.global_token.clone();
            Box::pin(async move { Ok(Some(token)) })
        }

        fn node_auth_require_machine_token(&self) -> BoxFuture<'_, AppResult<bool>> {
            let required = self.require_machine_token;
            Box::pin(async move { Ok(required) })
        }

        fn find_server(
            &self,
            node_id_or_code: &str,
            _node_type: Option<ServerType>,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            // Mirror Pg find_server: disabled nodes are invisible (H04).
            let found = self
                .servers
                .get(node_id_or_code.trim())
                .filter(|srv| srv.enabled != Some(false))
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
            let found = self.machines.get(&machine_id).cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_machine_node(
            &self,
            machine_id: i64,
            node_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            let found = self
                .servers
                .values()
                .find(|s| s.id == node_id && s.machine_id == Some(machine_id))
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn test_auth_service(require_machine_token: bool) -> AuthService {
        let repo = Arc::new(FakeNodeRepo::new(require_machine_token));
        let jwt = JwtManager::new(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            3600,
        )
        .unwrap();
        AuthService::new(repo, jwt)
    }

    fn v1_query(token: &str, node_id: &str) -> NodeAuthQuery {
        NodeAuthQuery {
            token: Some(token.to_string()),
            node_id: Some(node_id.to_string()),
            node_type: None,
            machine_id: None,
        }
    }

    /// F-05: a machine-A token must NOT fetch node B (different machine).
    /// A token that matches neither the owning machine nor the global token is
    /// simply invalid (validation error, 422 at the HTTP layer — same as a wrong
    /// global token before this change).
    #[tokio::test]
    async fn v1_machine_token_cannot_impersonate_node_on_another_machine() {
        let auth = test_auth_service(false);
        let err = auth
            .verify_node_v1(&v1_query("machine-token-A", "2"), None)
            .await
            .expect_err("machine-A token must not authenticate node 2 on machine B");
        assert!(matches!(err, AppError::Validation { .. }));
    }

    /// F-05: a machine token authenticates its own machine's node.
    #[tokio::test]
    async fn v1_machine_token_authenticates_own_node() {
        let auth = test_auth_service(false);
        let node = auth
            .verify_node_v1(&v1_query("machine-token-A", "1"), None)
            .await
            .expect("machine-A token must authenticate node 1");
        assert_eq!(node.auth_mode, NodeAuthMode::MachineTokenV1);
        assert_eq!(node.require_node().unwrap().id, 1);
        assert_eq!(node.machine.as_ref().unwrap().id, 10);
    }

    /// F-05 + round-11 B11-P2-3: the global token is rejected
    /// for a machine-bound node -- as Forbidden (policy), not
    /// counted Unauthorized, since the token itself is correct.
    #[tokio::test]
    async fn v1_global_token_rejected_for_machine_bound_node() {
        let auth = test_auth_service(false);
        let err = auth
            .verify_node_v1(&v1_query("global-server-token", "1"), None)
            .await
            .expect_err("global token must not authenticate machine-bound node 1");
        assert!(
            matches!(
                err,
                AppError::Business {
                    http_status: 403,
                    code: 403004,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    /// F-05 legacy compat: the global token still works for a machine-less node,
    /// until the kill-switch is turned on.
    #[tokio::test]
    async fn v1_global_token_still_works_for_machine_less_node_until_kill_switch() {
        let auth = test_auth_service(false);
        let node = auth
            .verify_node_v1(&v1_query("global-server-token", "3"), None)
            .await
            .expect("global token must still authenticate machine-less node 3");
        assert_eq!(node.auth_mode, NodeAuthMode::ServerTokenV1);

        let strict = test_auth_service(true);
        let err = strict
            .verify_node_v1(&v1_query("global-server-token", "3"), None)
            .await
            .expect_err("kill-switch must reject global-token auth for machine-less node");
        // B11-P2-3: correct token, policy rejection -> Forbidden.
        assert!(
            matches!(
                err,
                AppError::Business {
                    http_status: 403,
                    code: 403004,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    /// Audit pass 1 L7: token is verified BEFORE the machine-disabled check,
    /// so a wrong token on a disabled machine fails as a token error — an
    /// unauthenticated caller can no longer tell a disabled machine apart
    /// from a missing machine / wrong token. The right token on a disabled
    /// machine is still refused (Forbidden).
    #[tokio::test]
    async fn v1_disabled_machine_token_checked_before_disabled_flag() {
        let auth = test_auth_service(false);
        let err = auth
            .verify_node_v1(&v1_query("wrong-token", "4"), None)
            .await
            .expect_err("wrong token on a disabled machine must fail");
        assert!(
            matches!(err, AppError::Validation { .. }),
            "wrong token must be a token error, not Forbidden: {err:?}"
        );
        let err = auth
            .verify_node_v1(&v1_query("machine-token-C", "4"), None)
            .await
            .expect_err("correct token on a disabled machine must still fail");
        assert_eq!(err.code(), 403004);
    }

    /// F-05: the same machine binding applies to the V2 global-token branch.
    #[tokio::test]
    async fn v2_global_branch_binds_machine_nodes_to_machine_tokens() {
        let auth = test_auth_service(false);
        let err = auth
            .verify_node_v2(&v1_query("machine-token-A", "2"), false)
            .await
            .expect_err("machine-A token must not authenticate node 2 via V2 global branch");
        assert!(matches!(err, AppError::Validation { .. }));

        let node = auth
            .verify_node_v2(&v1_query("machine-token-B", "2"), false)
            .await
            .expect("machine-B token must authenticate node 2");
        assert_eq!(node.auth_mode, NodeAuthMode::MachineTokenV2);
    }

    #[tokio::test]
    async fn disabled_node_cannot_authenticate() {
        let auth = test_auth_service(false);
        let err = auth
            .verify_node_v1(&v1_query("global-server-token", "5"), None)
            .await
            .expect_err("disabled node must not authenticate even with the global token");
        assert!(matches!(err, AppError::Business { .. }), "{err:?}");
    }

    #[test]
    fn machine_and_server_deserialize_from_pg_to_jsonb_shape() {
        let machine_val = json!({
            "id": 9,
            "name": "Tokyo-01",
            "token": "secret-machine-token",
            "notes": null,
            "is_active": true,
            "last_seen_at": "2026-12-01T12:00:00+00:00",
            "load_status": { "cpu": 12.5 },
            "created_at": "2026-12-01T00:00:00+00:00",
            "updated_at": "2026-12-01T00:00:00+00:00"
        });
        let machine: ServerMachine = serde_json::from_value(machine_val).unwrap();
        assert_eq!(machine.id, 9);
        assert_eq!(machine.token, "secret-machine-token");
        assert!(machine.is_active);

        let server_val = json!({
            "id": 42,
            "type": "vless",
            "code": "jp-01",
            "parent_id": null,
            "machine_id": 9,
            "group_ids": [1, "2"],
            "route_ids": [10],
            "name": "JP VLESS",
            "rate_bps": 10000,
            "rate_time_enable": false,
            "rate_time_ranges": null,
            "transfer_enable": null,
            "u": 0,
            "d": 0,
            "tags": ["JP"],
            "excludes": null,
            "ips": null,
            "host": "jp.example.com",
            "port": "443",
            "server_port": 443,
            "protocol_settings": { "tls": 2 },
            "custom_outbounds": null,
            "custom_routes": null,
            "cert_config": null,
            "show": true,
            "enabled": true,
            "sort": 1,
            "config_version": 7,
            "created_at": "2026-12-01T00:00:00+00:00",
            "updated_at": "2026-12-01T00:00:00+00:00"
        });
        let srv: Server = serde_json::from_value(server_val).unwrap();
        assert_eq!(srv.id, 42);
        assert_eq!(srv.server_type, "vless");
        assert_eq!(srv.config_version, 7);
    }
}
