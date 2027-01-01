use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use md5::{Digest, Md5};
use moka::future::Cache;
use rand::RngExt;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha1::Sha1;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::AuthService;
use crate::crypto::password::{
    hash_password_argon2_async, is_legacy_password_algo, validate_login_password,
    validate_new_password, verify_password_async,
};
use crate::db::{pg_kv_get, pg_kv_set};
use crate::error::{AppError, AppResult};
use crate::models::{
    CommissionLog, InviteCode, Knowledge, Notice, PersonalAccessToken, Plan, Server, StatUser, User,
};
use crate::redis_pool::RuntimeRedisCache;
use crate::security::{
    ensure_safe_outbound_url, escape_like_pattern, frontend_page_url, origin_url,
    pinned_http_client, reject_forbidden_peer_addr, resolve_pinned_outbound_url,
    sanitize_relative_redirect,
};
use crate::services::admin_ops::commission_levels;
use crate::services::cache_keys;
use crate::services::guest::{PublicPlanDto, format_public_plan};
use crate::services::passport::PassportService;
use crate::services::plan::user_is_subscription_available;
use crate::services::random_hex_32;
use crate::services::server::resolve_effective_rate_bps;
use crate::services::statistical::start_of_month_cst;
use crate::services::ticket::get_withdraw_methods;
use crate::services::traffic_reset::calculate_reset_day;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

static ACCESS_BLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)<!--access start-->(.*?)<!--access end-->").expect("valid access regex")
});
static RANGE_PATTERN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[(\d+)-(\d+)\]").expect("valid range regex"));

// =============================================================================
// Flexible Deserializers (`0`/`1`/bool, string/int IDs) for Legacy Client Compat
// =============================================================================

fn deserialize_opt_bool_flexible<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Value>::deserialize(deserializer)?;
    match opt {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            _ => Err(serde::de::Error::custom("expected 0, 1, or boolean")),
        },
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Ok(Some(false)),
            "1" | "true" => Ok(Some(true)),
            _ => Err(serde::de::Error::custom("expected 0, 1, or boolean")),
        },
        _ => Err(serde::de::Error::custom("expected 0, 1, or boolean")),
    }
}

fn deserialize_string_or_i64<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Value::deserialize(deserializer)?;
    match v {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(serde::de::Error::custom("expected string or integer")),
    }
}

// =============================================================================
// Request & Response DTOs (with utoipa OpenAPI schemas)
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserInfoDto {
    pub email: String,
    pub transfer_enable: i64,
    pub last_login_at: Option<i64>,
    pub created_at: i64,
    pub banned: bool,
    pub remind_expire: bool,
    pub remind_traffic: bool,
    pub expired_at: Option<i64>,
    pub balance: i64,
    pub commission_balance: i64,
    pub plan_id: Option<i64>,
    pub discount: Option<i32>,
    pub commission_rate: Option<i32>,
    pub telegram_id: Option<i64>,
    pub uuid: Uuid,
    pub avatar_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserSubscribeDto {
    pub plan_id: Option<i64>,
    pub token: String,
    pub expired_at: Option<i64>,
    pub u: i64,
    pub d: i64,
    pub transfer_enable: i64,
    pub email: String,
    pub uuid: Uuid,
    pub device_limit: Option<i32>,
    pub speed_limit: Option<i32>,
    pub next_reset_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Box<PublicPlanDto>>,
    pub subscribe_url: String,
    pub reset_day: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CheckLoginResponse {
    pub is_login: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_admin: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ChangePasswordRequest {
    pub old_password: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UserUpdateRequest {
    #[serde(default, deserialize_with = "deserialize_opt_bool_flexible")]
    pub remind_expire: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_opt_bool_flexible")]
    pub remind_traffic: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UserTransferRequest {
    pub transfer_amount: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct UserQuickLoginRequest {
    pub redirect: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct RemoveSessionRequest {
    #[serde(deserialize_with = "deserialize_string_or_i64")]
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ActiveSessionDto {
    pub id: i64,
    pub name: String,
    pub abilities: Vec<String>,
    /// Client IP the session was created from; `未知 IP` when not recorded
    /// (sessions created before the device/IP feature shipped).
    pub ip: String,
    /// Human-readable device label parsed from the login User-Agent
    /// (e.g. `iPhone · Safari`); `未知设备` when not recorded.
    pub device: String,
    pub last_used_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<&PersonalAccessToken> for ActiveSessionDto {
    fn from(t: &PersonalAccessToken) -> Self {
        Self {
            id: t.id,
            name: t.name.clone(),
            abilities: t.abilities.0.clone(),
            ip: t
                .ip_address
                .clone()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "未知 IP".to_string()),
            device: crate::user_agent::describe_user_agent(t.user_agent.as_deref()),
            last_used_at: t.last_used_at.map(|d| d.timestamp()),
            expires_at: t.expires_at.map(|d| d.timestamp()),
            created_at: t.created_at.timestamp(),
            updated_at: t.updated_at.timestamp(),
        }
    }
}

/// Node status item returned by `GET /api/v1/user/server/fetch` (`NodeResource`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserNodeDto {
    pub id: i64,
    #[serde(rename = "type")]
    pub server_type: String,
    pub version: Option<String>,
    pub name: String,
    pub rate: Value,
    pub tags: Vec<String>,
    pub is_online: u8,
    pub cache_key: String,
    pub last_check_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserServerFetchResponse {
    pub data: Vec<UserNodeDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InviteCodeDto {
    pub user_id: i64,
    pub code: String,
    pub pv: i32,
    pub status: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<&InviteCode> for InviteCodeDto {
    fn from(c: &InviteCode) -> Self {
        Self {
            user_id: c.user_id,
            code: c.code.clone(),
            pv: c.pv,
            status: c.status,
            created_at: c.created_at.timestamp(),
            updated_at: c.updated_at.timestamp(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InviteFetchResponse {
    pub codes: Vec<InviteCodeDto>,
    /// `[registered_count, valid_commission, pending_commission, commission_rate, available_commission]`
    pub stat: [i64; 5],
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct InviteDetailsQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CommissionLogDto {
    pub id: i64,
    pub order_amount: i64,
    pub trade_no: String,
    pub get_amount: i64,
    pub created_at: i64,
}

impl From<&CommissionLog> for CommissionLogDto {
    fn from(c: &CommissionLog) -> Self {
        Self {
            id: c.id,
            order_amount: c.order_amount,
            trade_no: c.trade_no.clone(),
            get_amount: c.get_amount,
            created_at: c.created_at.timestamp(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct InviteDetailsResponse {
    pub data: Vec<CommissionLogDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct NoticeFetchQuery {
    pub current: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NoticeDto {
    pub id: i64,
    pub sort: Option<i32>,
    pub title: String,
    pub content: String,
    pub show: bool,
    pub img_url: Option<String>,
    pub tags: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<&Notice> for NoticeDto {
    fn from(n: &Notice) -> Self {
        Self {
            id: n.id,
            sort: n.sort,
            title: n.title.clone(),
            content: n.content.clone(),
            show: n.show,
            img_url: n.img_url.clone(),
            tags: n.tags.0.clone(),
            created_at: n.created_at.timestamp(),
            updated_at: n.updated_at.timestamp(),
        }
    }
}

/// Pick the login-popup notice from visible notices (already in
/// display order): `0` = none, `>0` = that id with first-visible
/// fallback, anything else = first visible.
pub fn pick_popup_notice(rows: &[Notice], selected: i64) -> Option<&Notice> {
    if selected == 0 {
        return None;
    }
    if selected > 0
        && let Some(found) = rows.iter().find(|n| n.id == selected)
    {
        return Some(found);
    }
    rows.first()
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NoticeFetchResponse {
    pub data: Vec<NoticeDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct KnowledgeFetchQuery {
    pub id: Option<i64>,
    pub language: Option<String>,
    pub keyword: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct KnowledgeDto {
    pub id: i64,
    pub category: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum KnowledgeFetchResponse {
    Single(Box<KnowledgeDto>),
    Grouped(BTreeMap<String, Vec<KnowledgeDto>>),
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficLogDto {
    pub user_id: i64,
    pub u: i64,
    pub d: i64,
    pub record_at: i64,
    pub server_rate: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserCommConfigDto {
    pub is_telegram: u8,
    pub telegram_discuss_link: Option<String>,
    pub stripe_pk: Option<String>,
    pub withdraw_methods: Vec<String>,
    pub withdraw_close: u8,
    pub currency: String,
    pub currency_symbol: String,
    pub commission_distribution_enable: u8,
    pub commission_distribution_l1: Option<Value>,
    pub commission_distribution_l2: Option<Value>,
    pub commission_distribution_l3: Option<Value>,
    /// Global `ticket_image_upload_enable` switch (default true). The
    /// user frontend hides the ticket image upload entry when false.
    pub ticket_image_upload_enable: bool,
    /// Site name from the admin "站点基础" `app_name` setting (default
    /// "XBoard"). The logged-in sidebar brand reads this.
    pub app_name: String,
    /// Site logo URL from the admin "站点基础" `logo` setting (an
    /// http(s) image link from the admin's own image host). Empty/absent
    /// means no logo — the logged-in sidebar brand shows the site name
    /// only, with no placeholder icon.
    pub logo: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct StripePublicKeyRequest {
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramBotInfoDto {
    pub username: String,
}

// =============================================================================
// Pure Formatting & Business Helpers
// =============================================================================

/// Formats basis points (`10000` = `1.0`) cleanly as JSON number (`1`, `1.5`, `0.25`).
pub fn format_rate_bps_json(rate_bps: i64) -> Value {
    let whole = rate_bps / 10_000;
    let frac = (rate_bps % 10_000).abs();
    if frac == 0 {
        Value::from(whole)
    } else {
        let s = format!("{whole}.{frac:04}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| Value::from(whole))
    }
}

/// Replaces dynamic domain patterns `[min-max]` and `[uuid]` (`Helper::replaceByPattern`).
pub fn replace_subscribe_url_pattern(input: &str) -> String {
    let replaced = RANGE_PATTERN_RE.replace_all(input, |caps: &regex::Captures<'_>| {
        let a = caps[1].parse::<i64>().unwrap_or(0);
        let b = caps[2].parse::<i64>().unwrap_or(a);
        let (min_v, max_v) = if a <= b { (a, b) } else { (b, a) };
        let picked: i64 = rand::rng().random_range(min_v..=max_v);
        picked.to_string()
    });
    replaced.replace("[uuid]", &Uuid::new_v4().to_string())
}

fn subscription_path(configured: &str, token: &str) -> String {
    match configured.trim().trim_matches('/') {
        "" | "api/v1/client/subscribe" => format!("/api/v1/client/subscribe?token={token}"),
        path => format!("/{path}/{token}"),
    }
}

/// Admin and Telegram keep the first configured address. An empty string
/// indicates that no base is configured, so callers can report that separately.
pub fn build_subscribe_url_from_parts(
    subscribe_url: &str,
    app_url: &str,
    subscribe_path: &str,
    token: &str,
) -> String {
    let base = subscribe_url
        .split(',')
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(replace_subscribe_url_pattern)
        .unwrap_or_else(|| origin_url(app_url));
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    format!("{base}{}", subscription_path(subscribe_path, token))
}

pub(crate) async fn configured_subscribe_url(settings: &SettingService, token: &str) -> String {
    let sub = settings
        .get_string("subscribe_url", "")
        .await
        .unwrap_or_default();
    let app = settings.get_string("app_url", "").await.unwrap_or_default();
    let path = settings
        .get_string("subscribe_path", "s")
        .await
        .unwrap_or_else(|_| "s".into());
    build_subscribe_url_from_parts(&sub, &app, &path, token)
}

/// Builds user subscription URL aligned with `Helper::getSubscribeUrl`.
///
/// R-L13: FAILS CLOSED when no base is available — if `subscribe_url`,
/// `app_url` and `request_origin` are all empty there is no honest base to
/// build from, so this returns an error instead of minting a
/// `http://127.0.0.1:7001` link (the old fallback). This mirrors the magic-link
/// path (`passport.rs::resolve_base_url`, F-08), which already fails closed;
/// the subscribe-URL path was the remaining inconsistent one. Operators must
/// configure `subscribe_url` or `app_url` before subscriptions can be served.
pub fn build_subscribe_url(
    token: &str,
    subscribe_url_setting: Option<&str>,
    subscribe_path_setting: Option<&str>,
    app_url_setting: Option<&str>,
    request_origin: Option<&str>,
) -> AppResult<String> {
    let path = subscription_path(subscribe_path_setting.unwrap_or_default(), token);
    if let Some(raw_list) = subscribe_url_setting
        && !raw_list.trim().is_empty()
    {
        let candidates: Vec<&str> = raw_list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !candidates.is_empty() {
            let idx = rand::rng().random_range(0..candidates.len());
            let selected = replace_subscribe_url_pattern(candidates[idx]);
            return Ok(format!("{}{path}", selected.trim_end_matches('/')));
        }
    }

    // Machine URL: app_url contributes its origin only (an entry
    // path must not leak into subscription links).
    let app_origin = app_url_setting
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(origin_url);
    let Some(base) = app_origin
        .as_deref()
        .or_else(|| request_origin.map(str::trim).filter(|s| !s.is_empty()))
    else {
        return Err(AppError::business(
            400,
            400,
            "No subscribe URL base is configured (subscribe_url or app_url)",
        ));
    };
    Ok(format!("{}{path}", base.trim_end_matches('/')))
}

/// Generates an 8-character alphanumeric invitation code (`Helper::randomChar(8)`).
pub fn random_alnum_code(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

/// Processes Knowledge article body (`KnowledgeController::processKnowledgeContent`):
/// - Redacts `<!--access start-->...<!--access end-->` blocks for users without an active subscription
/// - Replaces `{{siteName}}`, `{{subscribeUrl}}`, `{{urlEncodeSubscribeUrl}}`, `{{safeBase64SubscribeUrl}}`.
pub fn render_knowledge_body(
    raw_body: &str,
    user_available: bool,
    app_name: &str,
    subscribe_url: &str,
) -> String {
    let mut body = if !user_available {
        // M11 fail-closed: closed blocks redact; an UNCLOSED
        // `<!--access start-->` redacts to end-of-document (previously the
        // whole paid tail leaked); stray end markers are dropped. Plain
        // text only (no literal div in the markdown), localized client-side.
        let mut redacted = ACCESS_BLOCK_RE
            .replace_all(
                raw_body,
                "You must have a valid subscription to view content in this area",
            )
            .into_owned();
        if let Some(idx) = redacted.find("<!--access start-->") {
            redacted.truncate(idx);
            redacted.push_str("You must have a valid subscription to view content in this area");
        }
        redacted.replace("<!--access end-->", "")
    } else {
        raw_body
            .replace("<!--access start-->", "")
            .replace("<!--access end-->", "")
    };

    let url_encoded: String =
        url::form_urlencoded::byte_serialize(subscribe_url.as_bytes()).collect();
    let safe_b64 = URL_SAFE_NO_PAD.encode(subscribe_url.as_bytes());

    body = body
        .replace("{{siteName}}", app_name)
        .replace("{{subscribeUrl}}", subscribe_url)
        .replace("{{urlEncodeSubscribeUrl}}", &url_encoded)
        .replace("{{safeBase64SubscribeUrl}}", &safe_b64);
    body
}

/// Computes SHA-1 ETag over node `cache_key` array (`ServerController@fetch`).
pub fn compute_nodes_etag(nodes: &[UserNodeDto]) -> String {
    let keys: Vec<&str> = nodes.iter().map(|n| n.cache_key.as_str()).collect();
    let serialized = serde_json::to_string(&keys).unwrap_or_else(|_| "[]".to_string());
    hex::encode(Sha1::digest(serialized.as_bytes()))
}

// =============================================================================
// Store Trait & PostgreSQL + Redis Implementation
// =============================================================================

pub struct UserInviteStatsRaw {
    pub codes: Vec<InviteCode>,
    pub registered_count: i64,
    pub valid_commission: i64,
    pub uncheck_commission: i64,
}

fn missing_user() -> AppError {
    AppError::business(400, 400, "The user does not exist")
}

pub trait UserCenterStore: Send + Sync {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;

    fn update_user_security(
        &self,
        user_id: i64,
        new_uuid: Uuid,
        new_token: String,
    ) -> BoxFuture<'_, AppResult<()>>;

    /// Concurrent stores should override this to return the replaced row's identity atomically.
    fn rotate_user_security(
        &self,
        user_id: i64,
        new_uuid: Uuid,
        new_token: String,
    ) -> BoxFuture<'_, AppResult<(Uuid, Option<i64>)>> {
        Box::pin(async move {
            let user = self
                .find_user_by_id(user_id)
                .await?
                .ok_or_else(missing_user)?;
            self.update_user_security(user_id, new_uuid, new_token)
                .await?;
            Ok((user.uuid, user.group_id))
        })
    }

    fn change_user_password_tx(
        &self,
        user_id: i64,
        new_hash: String,
        keep_session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>>;

    fn update_user_preferences(
        &self,
        user_id: i64,
        remind_expire: Option<bool>,
        remind_traffic: Option<bool>,
    ) -> BoxFuture<'_, AppResult<()>>;

    fn get_user_dashboard_stat(&self, user_id: i64) -> BoxFuture<'_, AppResult<[i64; 3]>>;

    /// Atomically moves `amount` cents from `commission_balance` to `balance` with `SELECT ... FOR UPDATE`.
    fn transfer_commission_tx(&self, user_id: i64, amount: i64) -> BoxFuture<'_, AppResult<()>>;

    fn list_active_sessions(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<PersonalAccessToken>>>;
    fn remove_active_session(&self, user_id: i64, session_id: i64) -> BoxFuture<'_, AppResult<()>>;

    fn cache_set(&self, key: &str, value: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<()>>;
    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>>;
    fn cache_mget<'a>(
        &'a self,
        keys: &'a [String],
    ) -> BoxFuture<'a, AppResult<Vec<Option<String>>>> {
        Box::pin(async move {
            let mut out = Vec::with_capacity(keys.len());
            for k in keys {
                out.push(self.cache_get(k).await?);
            }
            Ok(out)
        })
    }

    /// Batch-loads `last_check_at` unix timestamps for `(target_server_id, server_type)` pairs.
    /// Defaults to reading legacy `SERVER_{TYPE}_LAST_CHECK_AT_{ID}` keys via `cache_mget` for tests.
    fn load_servers_last_check_at(
        &self,
        servers: &[(i64, String)],
    ) -> BoxFuture<'_, AppResult<Vec<Option<i64>>>> {
        let keys: Vec<String> = servers
            .iter()
            .map(|(target_id, server_type)| {
                format!(
                    "SERVER_{}_LAST_CHECK_AT_{target_id}",
                    server_type.to_ascii_uppercase()
                )
            })
            .collect();
        Box::pin(async move {
            let raw = self
                .cache_mget(&keys)
                .await
                .unwrap_or_else(|_| vec![None; keys.len()]);
            Ok(raw
                .into_iter()
                .map(|opt| opt.and_then(|s| s.trim().parse::<i64>().ok()))
                .collect())
        })
    }

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>>;

    fn create_invite_code_tx(
        &self,
        user_id: i64,
        gen_limit: i64,
        code: String,
    ) -> BoxFuture<'_, AppResult<()>>;

    fn get_invite_stats(&self, user_id: i64) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>>;

    /// None requests raw totals. Stores that only expose aggregates retain aggregate rounding.
    fn get_invite_stats_with_share(
        &self,
        user_id: i64,
        share: Option<i64>,
    ) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>> {
        Box::pin(async move {
            let mut raw = self.get_invite_stats(user_id).await?;
            if let Some(pct) = share {
                raw.uncheck_commission = (i128::from(raw.uncheck_commission)
                    * i128::from(pct.clamp(0, 100))
                    / 100) as i64;
            }
            Ok(raw)
        })
    }

    fn list_commission_logs(
        &self,
        user_id: i64,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<CommissionLog>, i64)>>;

    fn list_notices(
        &self,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<Notice>, i64)>>;

    /// One visible notice by id (login-popup selection may point past
    /// the first list page). Default: not found (test doubles).
    fn find_visible_notice(&self, _id: i64) -> BoxFuture<'_, AppResult<Option<Notice>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_visible_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>>;
    fn list_visible_knowledge(
        &self,
        language: Option<&str>,
        keyword: Option<&str>,
    ) -> BoxFuture<'_, AppResult<Vec<Knowledge>>>;
    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>>;

    fn list_user_traffic_logs(
        &self,
        user_id: i64,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<StatUser>>>;
}

/// Production PostgreSQL + L1 memory + optional Redis read-cache implementation of `UserCenterStore`.
pub struct PgRedisUserCenterStore {
    db: PgPool,
    redis: RuntimeRedisCache,
    node_check_cache: Cache<i64, Option<i64>>,
}

impl PgRedisUserCenterStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        let node_check_cache = Cache::builder()
            .max_capacity(4_096)
            .time_to_live(Duration::from_secs(5))
            .build();
        Self {
            db,
            redis,
            node_check_cache,
        }
    }
}

impl UserCenterStore for PgRedisUserCenterStore {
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

    fn update_user_security(
        &self,
        user_id: i64,
        new_uuid: Uuid,
        new_token: String,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.rotate_user_security(user_id, new_uuid, new_token)
                .await?;
            Ok(())
        })
    }

    fn rotate_user_security(
        &self,
        user_id: i64,
        new_uuid: Uuid,
        new_token: String,
    ) -> BoxFuture<'_, AppResult<(Uuid, Option<i64>)>> {
        Box::pin(async move {
            crate::services::rotate_user_credentials(&self.db, user_id, new_uuid, &new_token)
                .await?
                .ok_or_else(missing_user)
        })
    }

    fn change_user_password_tx(
        &self,
        user_id: i64,
        new_hash: String,
        keep_session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            sqlx::query(
                r#"
                UPDATE v2_user
                SET password = $1, password_algo = NULL, password_salt = NULL, updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(&new_hash)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;

            if let Some(sid) = keep_session_id {
                sqlx::query(
                    "DELETE FROM personal_access_tokens WHERE tokenable_id = $1 AND id != $2",
                )
                .bind(user_id)
                .bind(sid)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1")
                    .bind(user_id)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    fn update_user_preferences(
        &self,
        user_id: i64,
        remind_expire: Option<bool>,
        remind_traffic: Option<bool>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            sqlx::query(
                r#"
                UPDATE v2_user
                SET remind_expire = COALESCE($1, remind_expire),
                    remind_traffic = COALESCE($2, remind_traffic),
                    updated_at = NOW()
                WHERE id = $3
                "#,
            )
            .bind(remind_expire)
            .bind(remind_traffic)
            .bind(user_id)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn get_user_dashboard_stat(&self, user_id: i64) -> BoxFuture<'_, AppResult<[i64; 3]>> {
        Box::pin(async move {
            let (pending_orders, open_tickets, invited_users): (i64, i64, i64) = sqlx::query_as(
                r#"
                SELECT
                    (SELECT COUNT(*)::bigint FROM v2_order WHERE user_id = $1 AND status = 0),
                    (SELECT COUNT(*)::bigint FROM v2_ticket WHERE user_id = $1 AND status = 0),
                    (SELECT COUNT(*)::bigint FROM v2_user WHERE invite_user_id = $1)
                "#,
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            Ok([pending_orders, open_tickets, invited_users])
        })
    }

    fn transfer_commission_tx(&self, user_id: i64, amount: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(missing_user)?;

            if amount > user.commission_balance {
                return Err(AppError::business(
                    400,
                    400,
                    "Insufficient commission balance",
                ));
            }

            // R2/P1-1: transferred commission first repays
            // commission_debt, then balance_debt; only the remainder
            // becomes spendable balance (pure form:
            // order::credit_commission_to_balance_math).
            let updated = sqlx::query(
                r#"
                UPDATE v2_user
                SET commission_balance = commission_balance - $1,
                    balance = balance
                        + GREATEST($1 - commission_debt - balance_debt, 0),
                    balance_debt = GREATEST(
                        balance_debt - GREATEST($1 - commission_debt, 0), 0),
                    commission_debt = GREATEST(commission_debt - $1, 0),
                    updated_at = NOW()
                WHERE id = $2 AND commission_balance >= $1
                "#,
            )
            .bind(amount)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;

            if updated.rows_affected() != 1 {
                return Err(AppError::business(
                    400,
                    400,
                    "Insufficient commission balance",
                ));
            }
            tx.commit().await?;
            Ok(())
        })
    }

    fn list_active_sessions(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<PersonalAccessToken>>> {
        Box::pin(async move {
            let rows: Vec<PersonalAccessToken> = sqlx::query_as(
                r#"
                SELECT * FROM personal_access_tokens
                WHERE tokenable_id = $1
                  AND (expires_at > NOW() OR (expires_at IS NULL AND created_at > NOW() - INTERVAL '7 days'))
                ORDER BY id DESC
                "#,
            )
            .bind(user_id)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn remove_active_session(&self, user_id: i64, session_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1 AND id = $2")
                .bind(user_id)
                .bind(session_id)
                .execute(&self.db)
                .await?;
            Ok(())
        })
    }

    fn cache_set(&self, key: &str, value: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move { pg_kv_set(&self.db, &k, &v, ttl_secs).await })
    }

    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { pg_kv_get(&self.db, &k).await })
    }

    fn load_servers_last_check_at(
        &self,
        servers: &[(i64, String)],
    ) -> BoxFuture<'_, AppResult<Vec<Option<i64>>>> {
        let items = servers.to_vec();
        Box::pin(async move {
            if items.is_empty() {
                return Ok(Vec::new());
            }
            let keys: Vec<String> = items
                .iter()
                .map(|(target_id, server_type)| {
                    format!(
                        "SERVER_{}_LAST_CHECK_AT_{target_id}",
                        server_type.to_ascii_uppercase()
                    )
                })
                .collect();

            // 1. Try optional shared Redis cache first when enabled & healthy
            if let Some(redis_vals) = self.redis.mget_strings(&keys).await {
                let mut results: Vec<Option<i64>> = redis_vals
                    .into_iter()
                    .map(|opt| opt.and_then(|s| s.trim().parse::<i64>().ok()))
                    .collect();
                let mut missing_ids: Vec<i64> = Vec::new();
                for ((tid, _), ts) in items.iter().zip(results.iter()) {
                    if ts.is_none() {
                        missing_ids.push(*tid);
                    }
                }
                if !missing_ids.is_empty() {
                    missing_ids.sort_unstable();
                    missing_ids.dedup();
                    let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
                        "SELECT server_id, last_check_at FROM v2_server_runtime_state WHERE server_id = ANY($1)",
                    )
                    .bind(&missing_ids)
                    .fetch_all(&self.db)
                    .await?;
                    let db_map: std::collections::HashMap<i64, Option<i64>> =
                        rows.into_iter().collect();
                    let mut backfill = Vec::new();
                    for (idx, (tid, _)) in items.iter().enumerate() {
                        if results[idx].is_none()
                            && let Some(Some(ts)) = db_map.get(tid)
                        {
                            results[idx] = Some(*ts);
                            backfill.push((keys[idx].clone(), ts.to_string(), 3600_u64));
                        }
                    }
                    if !backfill.is_empty() {
                        self.redis.set_strings_ex_batch(&backfill).await;
                    }
                }
                return Ok(results);
            }

            // 2. PostgreSQL + short 5s process-local cache when Redis is disabled or in fallback
            let mut results: Vec<Option<i64>> = vec![None; items.len()];
            let mut miss_indices = Vec::new();
            let mut miss_ids = Vec::new();
            for (idx, (tid, _)) in items.iter().enumerate() {
                if let Some(cached) = self.node_check_cache.get(tid).await {
                    results[idx] = cached;
                } else {
                    miss_indices.push(idx);
                    miss_ids.push(*tid);
                }
            }
            if !miss_ids.is_empty() {
                miss_ids.sort_unstable();
                miss_ids.dedup();
                let rows: Vec<(i64, Option<i64>)> = sqlx::query_as(
                    "SELECT server_id, last_check_at FROM v2_server_runtime_state WHERE server_id = ANY($1)",
                )
                .bind(&miss_ids)
                .fetch_all(&self.db)
                .await?;
                let db_map: std::collections::HashMap<i64, Option<i64>> =
                    rows.into_iter().collect();
                for &tid in &miss_ids {
                    let ts = db_map.get(&tid).copied().flatten();
                    self.node_check_cache.insert(tid, ts).await;
                }
                for idx in miss_indices {
                    let tid = items[idx].0;
                    results[idx] = db_map.get(&tid).copied().flatten();
                }
            }
            Ok(results)
        })
    }

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let gid_str = serde_json::json!([group_id.to_string()]);
            let gid_num = serde_json::json!([group_id]);
            let rows: Vec<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE show = TRUE
                  AND COALESCE(enabled, TRUE) = TRUE
                  AND (group_ids @> $1::jsonb OR group_ids @> $2::jsonb)
                  AND (transfer_enable IS NULL OR transfer_enable = 0 OR (u::numeric + d::numeric) < transfer_enable::numeric)
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .bind(sqlx::types::Json(gid_str))
            .bind(sqlx::types::Json(gid_num))
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn create_invite_code_tx(
        &self,
        user_id: i64,
        gen_limit: i64,
        code: String,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let _uid: i64 = sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await?;

            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_invite_code WHERE user_id = $1 AND status = FALSE",
            )
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;

            if count >= gen_limit {
                return Err(AppError::business(
                    400,
                    400,
                    "The maximum number of creations has been reached",
                ));
            }

            sqlx::query(
                r#"
                INSERT INTO v2_invite_code (user_id, code, status, pv, created_at, updated_at)
                VALUES ($1, $2, FALSE, 0, NOW(), NOW())
                "#,
            )
            .bind(user_id)
            .bind(&code)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(())
        })
    }

    fn get_invite_stats(&self, user_id: i64) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>> {
        self.get_invite_stats_with_share(user_id, None)
    }

    fn get_invite_stats_with_share(
        &self,
        user_id: i64,
        share: Option<i64>,
    ) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>> {
        Box::pin(async move {
            let codes: Vec<InviteCode> = sqlx::query_as(
                "SELECT * FROM v2_invite_code WHERE user_id = $1 AND status = FALSE ORDER BY id DESC",
            )
            .bind(user_id)
            .fetch_all(&self.db)
            .await?;

            let registered_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_user WHERE invite_user_id = $1",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let valid_commission: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(get_amount), 0)::bigint FROM v2_commission_log WHERE invite_user_id = $1",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let uncheck_commission: i64 = sqlx::query_scalar(
                r#"
                SELECT COALESCE(SUM(CASE WHEN $2::bigint IS NULL THEN commission_balance
                    ELSE div(commission_balance::numeric * $2, 100) END), 0)::bigint
                FROM v2_order
                WHERE status IN (3, 4) AND commission_status = 0 AND invite_user_id = $1
                  AND ($2 IS NULL OR (commission_balance > 0 AND NOT EXISTS (
                      SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id
                  )))
                "#,
            )
            .bind(user_id)
            .bind(share.map(|pct| pct.clamp(0, 100)))
            .fetch_one(&self.db)
            .await?;

            Ok(UserInviteStatsRaw {
                codes,
                registered_count,
                valid_commission,
                uncheck_commission,
            })
        })
    }

    fn list_commission_logs(
        &self,
        user_id: i64,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<CommissionLog>, i64)>> {
        Box::pin(async move {
            let total: i64 = sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::bigint FROM v2_commission_log
                WHERE invite_user_id = $1 AND get_amount > 0
                "#,
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let safe_size = page_size.clamp(1, 100);
            let offset = current.max(1).saturating_sub(1).saturating_mul(safe_size);
            let rows: Vec<CommissionLog> = sqlx::query_as(
                r#"
                SELECT * FROM v2_commission_log
                WHERE invite_user_id = $1 AND get_amount > 0
                ORDER BY created_at DESC, id DESC
                LIMIT $2 OFFSET $3
                "#,
            )
            .bind(user_id)
            .bind(safe_size)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;

            Ok((rows, total))
        })
    }

    fn list_notices(
        &self,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<Notice>, i64)>> {
        Box::pin(async move {
            let total: i64 =
                sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_notice WHERE show = TRUE")
                    .fetch_one(&self.db)
                    .await?;

            let safe_size = page_size.clamp(1, 100);
            let offset = current.max(1).saturating_sub(1).saturating_mul(safe_size);
            let rows: Vec<Notice> = sqlx::query_as(
                r#"
                SELECT * FROM v2_notice
                WHERE show = TRUE
                ORDER BY sort ASC NULLS LAST, id DESC
                LIMIT $1 OFFSET $2
                "#,
            )
            .bind(safe_size)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;

            Ok((rows, total))
        })
    }

    fn find_visible_notice(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Notice>>> {
        Box::pin(async move {
            let row: Option<Notice> =
                sqlx::query_as("SELECT * FROM v2_notice WHERE show = TRUE AND id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn find_visible_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>> {
        Box::pin(async move {
            let row: Option<Knowledge> =
                sqlx::query_as("SELECT * FROM v2_knowledge WHERE show = TRUE AND id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn list_visible_knowledge(
        &self,
        language: Option<&str>,
        keyword: Option<&str>,
    ) -> BoxFuture<'_, AppResult<Vec<Knowledge>>> {
        let lang = language.map(str::to_string);
        let kw = keyword.map(|k| format!("%{}%", escape_like_pattern(k)));
        Box::pin(async move {
            let rows: Vec<Knowledge> = sqlx::query_as(
                r#"
                SELECT * FROM v2_knowledge
                WHERE show = TRUE
                  AND ($1::varchar IS NULL OR language = $1)
                  AND ($2::varchar IS NULL OR title ILIKE $2 ESCAPE '\' OR body ILIKE $2 ESCAPE '\')
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .bind(lang.as_deref())
            .bind(kw.as_deref())
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            let cats: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT category FROM v2_knowledge ORDER BY category ASC",
            )
            .fetch_all(&self.db)
            .await?;
            Ok(cats)
        })
    }

    fn list_user_traffic_logs(
        &self,
        user_id: i64,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<StatUser>>> {
        Box::pin(async move {
            let rows: Vec<StatUser> = sqlx::query_as(
                r#"
                SELECT * FROM v2_stat_user
                WHERE user_id = $1 AND record_at >= $2
                ORDER BY record_at DESC, id DESC
                LIMIT 500
                "#,
            )
            .bind(user_id)
            .bind(since)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }
}

// =============================================================================
// UserCenterService
// =============================================================================

#[derive(Clone)]
pub struct UserCenterService {
    settings: SettingService,
    store: Arc<dyn UserCenterStore>,
    http: reqwest::Client,
    auth: Option<AuthService>,
    /// Round-9 B9-P1-3: node push for reset_security (old-uuid
    /// removal + resync). Optional so unit harnesses stay DB-free.
    node_registry: Option<crate::services::node_registry::NodeRegistry>,
    db: Option<PgPool>,
}

impl UserCenterService {
    pub fn new(
        settings: SettingService,
        store: Arc<dyn UserCenterStore>,
        http: reqwest::Client,
    ) -> Self {
        Self {
            settings,
            store,
            http,
            auth: None,
            node_registry: None,
            db: None,
        }
    }

    pub fn with_auth(mut self, auth: AuthService) -> Self {
        self.auth = Some(auth);
        self
    }

    pub fn with_node_push(
        mut self,
        registry: crate::services::node_registry::NodeRegistry,
        db: PgPool,
    ) -> Self {
        self.node_registry = Some(registry);
        self.db = Some(db);
        self
    }

    pub fn with_default_http(
        settings: SettingService,
        store: Arc<dyn UserCenterStore>,
    ) -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                AppError::Internal(anyhow::anyhow!("Failed to build HTTP client: {err}"))
            })?;
        Ok(Self::new(settings, store, http))
    }

    pub fn from_pg_redis(
        db: PgPool,
        redis: RuntimeRedisCache,
        settings: SettingService,
    ) -> AppResult<Self> {
        Self::with_default_http(settings, Arc::new(PgRedisUserCenterStore::new(db, redis)))
    }

    async fn require_user(&self, user_id: i64) -> AppResult<User> {
        self.store
            .find_user_by_id(user_id)
            .await?
            .ok_or_else(missing_user)
    }

    // Both subscription details and a completed reset remain valid without a URL.
    async fn optional_subscribe_url(&self, token: &str, request_origin: Option<&str>) -> String {
        self.resolve_subscribe_url(token, request_origin).await.unwrap_or_else(|err| {
            tracing::warn!(error = %err, "Subscription URL unavailable, returning an empty URL");
            String::new()
        })
    }

    async fn resolve_subscribe_url(
        &self,
        token: &str,
        request_origin: Option<&str>,
    ) -> AppResult<String> {
        let sub_url = self.settings.get_opt_string("subscribe_url").await?;
        let sub_path = self.settings.get_opt_string("subscribe_path").await?;
        let app_url = self.settings.get_opt_string("app_url").await?;
        build_subscribe_url(
            token,
            sub_url.as_deref(),
            sub_path.as_deref(),
            app_url.as_deref(),
            request_origin,
        )
    }

    /// `GET /api/v1/user/info` & `/api/v2/user/info`.
    pub async fn get_info(&self, user_id: i64) -> AppResult<UserInfoDto> {
        let user = self.require_user(user_id).await?;
        let email_md5 = hex::encode(Md5::digest(user.email.as_bytes()));
        Ok(UserInfoDto {
            email: user.email,
            transfer_enable: user.transfer_enable,
            last_login_at: user.last_login_at.map(|d| d.timestamp()),
            created_at: user.created_at.timestamp(),
            banned: user.banned,
            remind_expire: user.remind_expire,
            remind_traffic: user.remind_traffic,
            expired_at: user.expired_at.map(|d| d.timestamp()),
            balance: user.balance,
            commission_balance: user.commission_balance,
            plan_id: user.plan_id,
            discount: user.discount,
            commission_rate: user.commission_rate,
            telegram_id: user.telegram_id,
            uuid: user.uuid,
            avatar_url: format!("https://cdn.v2ex.com/gravatar/{email_md5}?s=64&d=identicon"),
        })
    }

    /// `GET /api/v1/user/resetSecurity` & `/api/v2/user/resetSecurity`.
    /// A successful rotation returns the new subscription URL or an empty string if unavailable.
    pub async fn reset_security(
        &self,
        user_id: i64,
        request_origin: Option<&str>,
    ) -> AppResult<String> {
        let new_uuid = Uuid::new_v4();
        let new_token = random_hex_32();
        let (old_uuid, group_id) = self
            .store
            .rotate_user_security(user_id, new_uuid, new_token.clone())
            .await?;
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(user_id).await;
        }
        if let (Some(registry), Some(db)) = (&self.node_registry, &self.db) {
            registry.bump_users_cache_epoch();
            if let Some(group_id) = group_id {
                let server_ids: Vec<i64> = sqlx::query_scalar(
                    "SELECT id FROM v2_server WHERE COALESCE(enabled, TRUE) \
                     AND (group_ids @> jsonb_build_array($1) \
                          OR group_ids @> jsonb_build_array($1::text))",
                )
                .bind(group_id)
                .fetch_all(db)
                .await
                .unwrap_or_else(|err| {
                    tracing::error!(user_id, group_id, error = %err, "Failed to look up nodes after security reset; scheduling connected nodes for full resync");
                    for node_id in registry.connected_node_ids() {
                        registry.mark_node_needs_resync(node_id);
                    }
                    Vec::new()
                });
                if !server_ids.is_empty() {
                    let cutoff = [crate::services::server::CutoffUser {
                        id: user_id,
                        uuid: old_uuid,
                        group_id,
                    }];
                    crate::services::server::push_user_removal_delta(
                        registry,
                        &server_ids,
                        &cutoff,
                    )
                    .await;
                    for sid in &server_ids {
                        registry.mark_node_needs_resync(*sid);
                    }
                }
            }
        }
        Ok(self
            .optional_subscribe_url(&new_token, request_origin)
            .await)
    }

    /// `POST /api/v1/user/changePassword`.
    pub async fn change_password(
        &self,
        user_id: i64,
        current_session_id: Option<i64>,
        req: &ChangePasswordRequest,
    ) -> AppResult<bool> {
        if req.old_password.is_empty() {
            return Err(AppError::validation("Old password cannot be empty"));
        }
        validate_login_password(&req.old_password)?;
        if req.new_password.is_empty() {
            return Err(AppError::validation("New password cannot be empty"));
        }
        validate_new_password(&req.new_password)?;

        let user = self.require_user(user_id).await?;

        // F-18 kill-switch: same as login — when legacy verification is disabled, a
        // legacy-hash account cannot prove its old password here either. This is an
        // authenticated endpoint, so a specific message is safe and tells the user how
        // to recover (email reset, which re-hashes to Argon2id).
        let legacy_verify_enabled = self
            .settings
            .get_bool("legacy_password_verify_enabled", true)
            .await
            .unwrap_or(true);
        if !legacy_verify_enabled && is_legacy_password_algo(user.password_algo.as_deref()) {
            return Err(AppError::business(
                400,
                400,
                "旧密码为旧版哈希格式，当前已停用，请使用邮箱重置密码",
            ));
        }

        let verified = verify_password_async(
            &req.old_password,
            &user.password,
            user.password_algo.as_deref(),
            user.password_salt.as_deref(),
        )
        .await?;
        if !verified.valid {
            return Err(AppError::business(400, 400, "The old password is wrong"));
        }

        let new_hash = hash_password_argon2_async(&req.new_password).await?;
        self.store
            .change_user_password_tx(user_id, new_hash, current_session_id)
            .await?;
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(user_id).await;
        }
        Ok(true)
    }

    /// `POST /api/v1/user/update`.
    pub async fn update_preferences(
        &self,
        user_id: i64,
        req: &UserUpdateRequest,
    ) -> AppResult<bool> {
        self.store
            .update_user_preferences(user_id, req.remind_expire, req.remind_traffic)
            .await?;
        Ok(true)
    }

    /// `GET /api/v1/user/getSubscribe`.
    pub async fn get_subscribe(
        &self,
        user_id: i64,
        request_origin: Option<&str>,
    ) -> AppResult<UserSubscribeDto> {
        let user = self.require_user(user_id).await?;

        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        let plan = if let Some(pid) = user.plan_id {
            let p =
                self.store.find_plan_by_id(pid).await?.ok_or_else(|| {
                    AppError::business(400, 400, "Subscription plan does not exist")
                })?;
            Some(p)
        } else {
            None
        };

        let subscribe_url = self
            .optional_subscribe_url(&user.token, request_origin)
            .await;
        let reset_day = calculate_reset_day(&user, plan.as_ref(), system_reset, Utc::now());

        Ok(UserSubscribeDto {
            plan_id: user.plan_id,
            token: user.token,
            expired_at: user.expired_at.map(|d| d.timestamp()),
            u: user.u,
            d: user.d,
            transfer_enable: user.transfer_enable,
            email: user.email,
            uuid: user.uuid,
            device_limit: user.device_limit,
            speed_limit: user.speed_limit,
            next_reset_at: user.next_reset_at.map(|d| d.timestamp()),
            plan: plan
                .as_ref()
                .map(|p| Box::new(format_public_plan(p, system_reset))),
            subscribe_url,
            reset_day,
        })
    }

    /// `GET /api/v1/user/getStat`.
    pub async fn get_stat(&self, user_id: i64) -> AppResult<[i64; 3]> {
        self.store.get_user_dashboard_stat(user_id).await
    }

    /// `POST /api/v1/user/transfer`.
    pub async fn transfer_commission(
        &self,
        user_id: i64,
        req: &UserTransferRequest,
    ) -> AppResult<bool> {
        if req.transfer_amount < 1 {
            return Err(AppError::validation(
                "The transfer amount parameter is wrong",
            ));
        }
        self.store
            .transfer_commission_tx(user_id, req.transfer_amount)
            .await?;
        Ok(true)
    }

    /// `POST /api/v1/user/getQuickLoginUrl`.
    ///
    /// F-08: fails closed when `app_url` is unset — the quick-login URL is never built
    /// from the request origin and never falls back to `http://127.0.0.1:7001`.
    pub async fn get_quick_login_url(
        &self,
        user_id: i64,
        session_id: Option<i64>,
        redirect: Option<&str>,
    ) -> AppResult<String> {
        // Round-14 E14-P2-2: bind the issuing session exactly
        // like the passport面; no session, no quick link
        // (logout/kick must void the 60s link).
        let bound_session = session_id
            .filter(|sid| *sid > 0)
            .ok_or_else(|| AppError::business(400, 400001, "请重新登录后再试"))?;
        // H01/L05: purpose-bound quick token carrying the password
        // fingerprint (a reset voids it), same shape as passport.
        let user = self
            .store
            .find_user_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::business(400, 400001, "User not found"))?;
        let code = random_hex_32();
        let cache_key = cache_keys::temp_token_purpose("quick", &code);
        self.store
            .cache_set(
                &cache_key,
                &format!(
                    "{}:{}:{}",
                    user.id,
                    PassportService::password_fingerprint(&user.password),
                    bound_session
                ),
                60,
            )
            .await?;

        let redirect_path = sanitize_relative_redirect(redirect);
        let encoded_redirect: String =
            url::form_urlencoded::byte_serialize(redirect_path.as_bytes()).collect();
        let base = self
            .settings
            .get_opt_string("app_url")
            .await?
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::business(400, 400, "System app_url is not configured"))?;
        let route = format!("login?verify={code}&redirect={encoded_redirect}");
        Ok(frontend_page_url(&base, &route, &route))
    }

    /// `GET /api/v1/user/getActiveSession`.
    pub async fn get_active_sessions(&self, user_id: i64) -> AppResult<Vec<ActiveSessionDto>> {
        let rows = self.store.list_active_sessions(user_id).await?;
        Ok(rows.iter().map(ActiveSessionDto::from).collect())
    }

    /// `POST /api/v1/user/removeActiveSession`.
    pub async fn remove_active_session(
        &self,
        user_id: i64,
        req: &RemoveSessionRequest,
    ) -> AppResult<bool> {
        let sid = req
            .session_id
            .trim()
            .parse::<i64>()
            .map_err(|_| AppError::validation("Invalid session_id"))?;
        self.store.remove_active_session(user_id, sid).await?;
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(user_id).await;
        }
        Ok(true)
    }

    /// `GET /api/v1/user/server/fetch` — returns user-visible nodes and computed SHA-1 ETag.
    /// Uses a single pipelined Redis `MGET` (`C1-perf`) instead of N sequential round-trips.
    pub async fn fetch_user_servers(&self, user_id: i64) -> AppResult<(Vec<UserNodeDto>, String)> {
        let user = self.require_user(user_id).await?;

        let now = Utc::now();
        let now_ts = now.timestamp();
        let mut nodes = Vec::new();

        if user_is_subscription_available(&user, now)
            && let Some(gid) = user.group_id
        {
            let servers = self.store.list_available_servers_for_group(gid).await?;
            let targets: Vec<(i64, String)> = servers
                .iter()
                .map(|srv| (srv.parent_id.unwrap_or(srv.id), srv.server_type.clone()))
                .collect();
            let cached_checks = self
                .store
                .load_servers_last_check_at(&targets)
                .await
                .unwrap_or_else(|_| vec![None; servers.len()]);

            for (idx, srv) in servers.into_iter().enumerate() {
                let last_check_at = cached_checks.get(idx).copied().flatten();

                let is_online = u8::from(last_check_at.is_some_and(|ts| now_ts - 300 <= ts));
                let rate_bps = resolve_effective_rate_bps(&srv, now);
                let cache_key = format!(
                    "{}-{}-v{}-{}-{rate_bps}-{is_online}",
                    srv.server_type,
                    srv.id,
                    srv.config_version.max(1),
                    srv.updated_at.timestamp()
                );

                nodes.push(UserNodeDto {
                    id: srv.id,
                    server_type: srv.server_type,
                    version: None,
                    name: srv.name,
                    rate: format_rate_bps_json(rate_bps),
                    tags: srv.tags.0,
                    is_online,
                    cache_key,
                    last_check_at,
                });
            }
        }

        let etag = compute_nodes_etag(&nodes);
        Ok((nodes, etag))
    }

    /// `GET /api/v1/user/invite/save`.
    pub async fn create_invite_code(&self, user_id: i64) -> AppResult<bool> {
        let gen_limit = self.settings.get_i64("invite_gen_limit", 5).await?;
        let code = random_alnum_code(8);
        self.store
            .create_invite_code_tx(user_id, gen_limit, code)
            .await?;
        Ok(true)
    }

    /// `GET /api/v1/user/invite/fetch`.
    pub async fn fetch_invite_info(&self, user_id: i64) -> AppResult<InviteFetchResponse> {
        let user = self.require_user(user_id).await?;

        let default_rate = self.settings.get_i64("invite_commission", 10).await?;
        let commission_rate = user
            .commission_rate
            .map(i64::from)
            .filter(|&r| r > 0)
            .unwrap_or(default_rate);

        let levels = commission_levels(&self.settings).await?;
        let raw = self
            .store
            .get_invite_stats_with_share(user_id, levels.first().copied())
            .await?;

        Ok(InviteFetchResponse {
            codes: raw.codes.iter().map(InviteCodeDto::from).collect(),
            stat: [
                raw.registered_count,
                raw.valid_commission,
                raw.uncheck_commission,
                commission_rate,
                user.commission_balance,
            ],
        })
    }

    /// `GET /api/v1/user/invite/details`.
    pub async fn fetch_invite_details(
        &self,
        user_id: i64,
        query: &InviteDetailsQuery,
    ) -> AppResult<InviteDetailsResponse> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 100);
        let (rows, total) = self
            .store
            .list_commission_logs(user_id, current, page_size)
            .await?;
        Ok(InviteDetailsResponse {
            data: rows.iter().map(CommissionLogDto::from).collect(),
            total,
        })
    }

    /// `GET /api/v1/user/notice/fetch`.
    pub async fn fetch_notices(&self, query: &NoticeFetchQuery) -> AppResult<NoticeFetchResponse> {
        let current = query.current.unwrap_or(1).max(1);
        let (rows, total) = self.store.list_notices(current, 5).await?;
        Ok(NoticeFetchResponse {
            data: rows.iter().map(NoticeDto::from).collect(),
            total,
        })
    }

    /// `GET /api/v1/user/notice/popup` — the announcement shown as a
    /// popup on every login. Admin setting `login_popup_notice_id`:
    /// `-1`/unset = first visible notice (default), `0` = no popup,
    /// `>0` = that notice (falls back to first visible when the chosen
    /// notice was hidden or deleted).
    pub async fn fetch_popup_notice(&self) -> AppResult<Option<NoticeDto>> {
        let selected = self.settings.get_i64("login_popup_notice_id", -1).await?;
        if selected == 0 {
            return Ok(None);
        }
        if selected > 0
            && let Some(found) = self.store.find_visible_notice(selected).await?
        {
            return Ok(Some(NoticeDto::from(&found)));
        }
        let (rows, _) = self.store.list_notices(1, 100).await?;
        Ok(pick_popup_notice(&rows, selected).map(NoticeDto::from))
    }

    /// `GET /api/v1/user/knowledge/fetch`.
    pub async fn fetch_knowledge(
        &self,
        user_id: i64,
        query: &KnowledgeFetchQuery,
        request_origin: Option<&str>,
    ) -> AppResult<KnowledgeFetchResponse> {
        let user = self.require_user(user_id).await?;

        let user_available = user_is_subscription_available(&user, Utc::now());
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let sub_url = self
            .resolve_subscribe_url(&user.token, request_origin)
            .await?;

        if let Some(id) = query.id {
            let article = self
                .store
                .find_visible_knowledge(id)
                .await?
                .ok_or_else(|| AppError::business(500, 500, "Article does not exist"))?;
            let rendered =
                render_knowledge_body(&article.body, user_available, &app_name, &sub_url);
            return Ok(KnowledgeFetchResponse::Single(Box::new(KnowledgeDto {
                id: article.id,
                category: article.category,
                title: article.title,
                body: Some(rendered),
                updated_at: article.updated_at.timestamp(),
            })));
        }

        let lang = query
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let keyword = query
            .keyword
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let articles = self.store.list_visible_knowledge(lang, keyword).await?;
        let mut grouped: BTreeMap<String, Vec<KnowledgeDto>> = BTreeMap::new();
        for article in articles {
            let rendered =
                render_knowledge_body(&article.body, user_available, &app_name, &sub_url);
            grouped
                .entry(article.category.clone())
                .or_default()
                .push(KnowledgeDto {
                    id: article.id,
                    category: article.category,
                    title: article.title,
                    body: Some(rendered),
                    updated_at: article.updated_at.timestamp(),
                });
        }
        Ok(KnowledgeFetchResponse::Grouped(grouped))
    }

    /// `GET /api/v1/user/knowledge/getCategory`.
    pub async fn get_knowledge_categories(&self) -> AppResult<Vec<String>> {
        self.store.list_knowledge_categories().await
    }

    /// `GET /api/v1/user/stat/getTrafficLog`.
    pub async fn get_traffic_log(&self, user_id: i64) -> AppResult<Vec<TrafficLogDto>> {
        let now = Utc::now();
        // "本月" is the Shanghai calendar month.
        let start_of_month = start_of_month_cst(now);
        let rows = self
            .store
            .list_user_traffic_logs(user_id, start_of_month)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| TrafficLogDto {
                user_id: r.user_id,
                u: r.u,
                d: r.d,
                record_at: r.record_at.timestamp(),
                server_rate: format_rate_bps_json(r.server_rate_bps),
            })
            .collect())
    }

    /// `GET /api/v1/user/comm/config`.
    pub async fn get_comm_config(&self) -> AppResult<UserCommConfigDto> {
        let is_telegram = u8::from(self.settings.get_bool("telegram_bot_enable", false).await?);
        let withdraw_close = u8::from(
            self.settings
                .get_bool("withdraw_close_enable", false)
                .await?,
        );
        let commission_dist = u8::from(
            self.settings
                .get_bool("commission_distribution_enable", false)
                .await?,
        );
        let withdraw_methods = get_withdraw_methods(&self.settings).await?;

        Ok(UserCommConfigDto {
            is_telegram,
            telegram_discuss_link: self
                .settings
                .get_opt_string("telegram_discuss_link")
                .await?,
            stripe_pk: self.settings.get_opt_string("stripe_pk_live").await?,
            withdraw_methods,
            withdraw_close,
            currency: self.settings.get_string("currency", "CNY").await?,
            currency_symbol: self.settings.get_string("currency_symbol", "¥").await?,
            commission_distribution_enable: commission_dist,
            commission_distribution_l1: self.settings.get("commission_distribution_l1").await?,
            commission_distribution_l2: self.settings.get("commission_distribution_l2").await?,
            commission_distribution_l3: self.settings.get("commission_distribution_l3").await?,
            ticket_image_upload_enable: self
                .settings
                .get_bool(
                    crate::services::ticket_image::TICKET_IMAGE_UPLOAD_ENABLE_KEY,
                    true,
                )
                .await?,
            app_name: self.settings.get_string("app_name", "XBoard").await?,
            logo: self.settings.get_opt_string("logo").await?,
        })
    }

    /// `GET /api/v1/user/telegram/getBotInfo`.
    ///
    /// F-27: SSRF enforcement is ON here (it was off) — an admin-set custom
    /// `telegram_api_base` pointing at an internal host can no longer be used by any
    /// logged-in user to make the panel fetch it with the bot token in the URL. The
    /// connected peer is re-checked after the request (`reject_forbidden_peer_addr`)
    /// to close the resolve-then-check / DNS-rebinding window. Upstream error text is
    /// no longer passed through verbatim (C-L4): the detail is logged server-side
    /// and the client gets a generic message.
    /// Explicit carve-out: setting `telegram_api_base_allow_private` (default false)
    /// disables both checks, for the operator who runs a self-hosted Bot API server
    /// on a private LAN. It must stay OFF unless that config is actually in use —
    /// turning it on re-opens the SSRF hole for any logged-in user.
    pub async fn get_telegram_bot_info(&self) -> AppResult<TelegramBotInfoDto> {
        let token = self
            .settings
            .get_opt_string("telegram_bot_token")
            .await?
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| AppError::business(400, 400, "Telegram Bot token is not configured"))?;

        let api_base = self
            .settings
            .get_opt_string("telegram_api_base")
            .await?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "https://api.telegram.org".to_string());
        let allow_private = self
            .settings
            .get_bool("telegram_api_base_allow_private", false)
            .await
            .unwrap_or(false);
        let url = format!("{}/bot{token}/getMe", api_base.trim_end_matches('/'));
        // M51: pin the connection to the validated addresses (no
        // re-resolution at connect time) unless the operator opted
        // into a private self-hosted Bot API base.
        let client = if allow_private {
            let _ = ensure_safe_outbound_url(&api_base, true, false).await?;
            self.http.clone()
        } else {
            let (_url, host, addrs) = resolve_pinned_outbound_url(&api_base, true).await?;
            pinned_http_client(&host, &addrs, std::time::Duration::from_secs(15))?
        };
        let resp = client
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|_| AppError::business(400, 400, "Telegram 服务请求失败"))?;
        // C-M5: verify where the request actually connected, not just where DNS
        // pointed at validation time (skipped together with validation when the
        // operator explicitly allowed a private API base).
        if !allow_private {
            reject_forbidden_peer_addr(resp.remote_addr())?;
        }

        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|_| AppError::business(400, 400, "Telegram 服务响应解析失败"))?;

        if !status.is_success() || !body.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let desc = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            tracing::warn!(description = %desc, "Telegram getMe returned an error");
            return Err(AppError::business(400, 400, "Telegram API 请求失败"));
        }

        let username = body
            .pointer("/result/username")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::business(400, 400, "无效的 Telegram API 响应"))?
            .to_string();

        Ok(TelegramBotInfoDto { username })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knowledge_paywall_fail_closed_on_unclosed_block() {
        let raw = "free<!--access start-->SECRET PAID TAIL";
        let out = render_knowledge_body(raw, false, "Site", "https://x/s");
        assert!(!out.contains("SECRET"), "{out}");
        assert!(out.starts_with("free"));
        let closed = render_knowledge_body(
            "a<!--access start-->SECRET<!--access end-->b",
            false,
            "S",
            "u",
        );
        assert!(!closed.contains("SECRET") && closed.ends_with('b'));
        let open = render_knowledge_body(raw, true, "S", "u");
        assert!(open.contains("SECRET") && !open.contains("access start"));
    }

    // --- R-L13: `build_subscribe_url` fails closed with no base --------------
    #[test]
    fn build_subscribe_url_fails_closed_when_every_base_is_unset() {
        let err = build_subscribe_url("tok123", None, None, None, None)
            .expect_err("must fail closed instead of minting a localhost URL");
        assert_eq!(err.http_status_code(), 400);
        assert!(
            err.client_message()
                .contains("No subscribe URL base is configured"),
            "unexpected message: {}",
            err.client_message()
        );
        // Empty/whitespace-only settings count as unset too.
        let err = build_subscribe_url("tok123", Some("  "), Some(""), Some(" "), Some("  "))
            .expect_err("blank bases must also fail closed");
        assert!(
            err.client_message()
                .contains("No subscribe URL base is configured"),
            "unexpected message: {}",
            err.client_message()
        );
    }

    #[test]
    fn slash_only_subscription_path_uses_api_form() {
        let link = build_subscribe_url(
            "tok123",
            None,
            Some(" / "),
            Some("https://panel.example.com/app/"),
            None,
        )
        .unwrap();
        assert_eq!(
            link,
            "https://panel.example.com/api/v1/client/subscribe?token=tok123"
        );
    }

    #[test]
    fn build_subscribe_url_prefers_subscribe_url_then_app_url_then_origin() {
        // Explicit `subscribe_url` wins over everything.
        assert_eq!(
            build_subscribe_url(
                "tok123",
                Some("https://sub.example.com"),
                None,
                Some("https://app.example.com"),
                Some("https://origin.example.com"),
            )
            .unwrap(),
            "https://sub.example.com/api/v1/client/subscribe?token=tok123"
        );
        // `app_url` is used when no `subscribe_url` is set.
        assert_eq!(
            build_subscribe_url("tok123", None, None, Some("https://app.example.com/"), None)
                .unwrap(),
            "https://app.example.com/api/v1/client/subscribe?token=tok123"
        );
        // A path-bearing app_url contributes its origin only.
        assert_eq!(
            build_subscribe_url(
                "tok123",
                None,
                None,
                Some("https://app.example.com/app/"),
                None
            )
            .unwrap(),
            "https://app.example.com/api/v1/client/subscribe?token=tok123"
        );
        // The validated request origin is the last resort before failing closed.
        assert_eq!(
            build_subscribe_url(
                "tok123",
                None,
                None,
                None,
                Some("https://origin.example.com")
            )
            .unwrap(),
            "https://origin.example.com/api/v1/client/subscribe?token=tok123"
        );
        // A custom `subscribe_path` uses the `/path/{token}` form.
        assert_eq!(
            build_subscribe_url(
                "tok123",
                Some("https://sub.example.com"),
                Some("s"),
                None,
                None,
            )
            .unwrap(),
            "https://sub.example.com/s/tok123"
        );
    }

    // --- Session device/IP: `ActiveSessionDto` renders device + IP --------
    fn session_token(ip: Option<&str>, ua: Option<&str>) -> PersonalAccessToken {
        let now = Utc::now();
        PersonalAccessToken {
            id: 1,
            tokenable_type: "App\\Models\\User".to_string(),
            tokenable_id: 7,
            name: "abcdef0123456789abcd".to_string(),
            token: "deadbeef".to_string(),
            abilities: sqlx::types::Json(vec!["*".to_string()]),
            last_used_at: Some(now),
            expires_at: Some(now),
            ip_address: ip.map(str::to_string),
            user_agent: ua.map(str::to_string),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn active_session_dto_shows_device_and_ip() {
        let dto = ActiveSessionDto::from(&session_token(
            Some("203.0.113.9"),
            Some(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1",
            ),
        ));
        assert_eq!(dto.ip, "203.0.113.9");
        assert_eq!(dto.device, "iPhone · Safari");
    }

    #[test]
    fn popup_notice_selection() {
        let mk = |id: i64| Notice {
            id,
            sort: None,
            title: format!("n{id}"),
            content: String::new(),
            show: true,
            img_url: None,
            tags: sqlx::types::Json(vec![]),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let rows = vec![mk(3), mk(2), mk(1)];
        assert_eq!(pick_popup_notice(&rows, -1).map(|n| n.id), Some(3));
        assert_eq!(pick_popup_notice(&rows, 0).map(|n| n.id), None);
        assert_eq!(pick_popup_notice(&rows, 1).map(|n| n.id), Some(1));
        // Chosen notice hidden/deleted: fall back to first visible.
        assert_eq!(pick_popup_notice(&rows, 99).map(|n| n.id), Some(3));
        assert_eq!(pick_popup_notice(&[], -1).map(|n| n.id), None);
    }

    #[test]
    fn active_session_dto_falls_back_to_unknown_for_legacy_sessions() {
        // Sessions created before the device/IP migration have NULL columns.
        let dto = ActiveSessionDto::from(&session_token(None, None));
        assert_eq!(dto.ip, "未知 IP");
        assert_eq!(dto.device, "未知设备");
    }
}
