use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use md5::{Digest, Md5};
use moka::future::Cache;
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value, json};
use sqlx::PgPool;
use sqlx::types::Json;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::geo::lookup_geo;
use crate::models::{Plan, Server, SubscribeTemplate, User};
use crate::security::{IpCidr, frontend_url};
use crate::services::plan::user_is_subscription_available;
use crate::services::random_hex_32;
use crate::services::risk::{
    RiskDecideInputs, RiskDecisionKind, RiskEvaluation, RiskEvaluationInput, SubscribeRiskConfig,
    burn_arm_after_success, burn_cancel, burn_rotate_if_expired, decide_subscribe_risk,
    finalize_risk_event, load_subscribe_risk_config, sha256_hex, truncate_ua,
};
use crate::services::telegram_suite::service::CST;
use crate::services::traffic_reset::calculate_reset_day;
use crate::services::user::build_subscribe_url;
use crate::settings::SettingService;
use crate::subscribe_client::describe_subscribe_client;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// Pure Validation & Helper Functions
// =============================================================================

/// Validates a 32-character hexadecimal subscription token (`Helper::validateSubscriptionToken`).
/// L33: returns the lower-cased token — stored tokens are lowercase hex,
/// so an upper-case presentation of the same token must match instead of
/// passing validation and then failing the exact DB lookup.
pub fn validate_subscription_token(raw: &str) -> Option<String> {
    if raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(raw.to_ascii_lowercase())
    } else {
        None
    }
}

/// Normalizes a presented token for exact-match lookup: 32-hex tokens
/// fold to lowercase (L33); anything else passes through unchanged so
/// failure logging / unknown-token handling keep their shape.
pub fn normalize_token_for_lookup(raw: &str) -> String {
    validate_subscription_token(raw).unwrap_or_else(|| raw.to_string())
}

/// C01: first 8 *chars* of a presented token for the fetch log. The old
/// byte slice `t[..8]` panicked (panic=abort: whole process) when byte 8
/// fell inside a multi-byte UTF-8 character of an unauthenticated token.
pub fn token_log_prefix(raw: &str) -> Option<String> {
    let prefix: String = raw.chars().take(8).collect();
    if prefix.chars().count() >= 8 {
        Some(prefix)
    } else {
        None
    }
}

/// Resolves static or dynamic port-hopping strings (`"443"` or `"20000-30000"`).
/// Aligns with `ServerService::getAvailableServers` & `Helper::randomPort`.
pub fn resolve_server_port(raw_port: &str) -> (u16, Option<String>) {
    let trimmed = raw_port.trim();
    if let Some((min_str, max_str)) = trimmed.split_once('-') {
        let a = min_str.trim().parse::<u32>().unwrap_or(443).clamp(1, 65535);
        let b = max_str.trim().parse::<u32>().unwrap_or(a).clamp(1, 65535);
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let picked = rand::rng().random_range(lo..=hi) as u16;
        (picked, Some(trimmed.to_string()))
    } else {
        let p = trimmed.parse::<u32>().unwrap_or(443).clamp(1, 65535) as u16;
        (p, None)
    }
}

/// Extracts bare hostname without `:port` from an HTTP `Host` header.
pub fn extract_host_without_port(raw_host: &str) -> Option<String> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((ipv6, _)) = rest.split_once(']')
    {
        return if ipv6.is_empty() {
            None
        } else {
            Some(ipv6.to_ascii_lowercase())
        };
    }
    let host_only = match trimmed.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => trimmed,
    };
    let clean = host_only.trim();
    if clean.is_empty() {
        None
    } else {
        Some(clean.to_ascii_lowercase())
    }
}

fn json_decimal_literal(raw: Option<&str>, fallback: &str) -> Value {
    let candidate = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback);
    Number::from_str(candidate)
        .or_else(|_| Number::from_str(fallback))
        .map(Value::Number)
        .unwrap_or_else(|_| Value::from(0))
}

fn json_array_setting(raw: Option<&str>, fallback: Value) -> Value {
    let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return fallback;
    };
    if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(s) {
        return Value::Array(arr);
    }
    let parts: Vec<Value> = s
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| Value::String(v.to_string()))
        .collect();
    if parts.is_empty() {
        fallback
    } else {
        Value::Array(parts)
    }
}

// =============================================================================
// DTOs & Domain Structs
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ClientSubscribeQuery {
    /// Subscription token (`32` hex characters) when using `/api/v1/client/subscribe?token=...`.
    pub token: Option<String>,
    /// Client protocol selector override (e.g. `clash`, `meta`, `sing-box`, `surge`, `shadowrocket`, `quantumultx`, `loon`, `stash`, `surfboard`, `shadowsocks`).
    pub flag: Option<String>,
    /// Optional pipe/comma separated node protocol filter (e.g. `vless|hysteria`).
    pub types: Option<String>,
    /// Optional keyword filter (`<= 20` chars, e.g. `HK|SG`).
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ClientTokenQuery {
    /// Subscription token (`32` hex characters).
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LegacyAppVersionDto {
    pub version: Option<String>,
    pub download_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ModernAppVersionDto {
    pub windows_version: Option<String>,
    pub windows_download_url: Option<String>,
    pub macos_version: Option<String>,
    pub macos_download_url: Option<String>,
    pub android_version: Option<String>,
    pub android_download_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum ClientAppVersionResponse {
    Modern(ModernAppVersionDto),
    Legacy(LegacyAppVersionDto),
}

/// Resolved server node ready for pure protocol rendering in `xboard-protocols`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedClientNode {
    pub id: i64,
    pub name: String,
    pub node_type: String,
    pub host: String,
    pub port: u16,
    pub ports: Option<String>,
    /// Server (or parent server) creation Unix timestamp in seconds for SS2022 serverKey derivation.
    pub created_at: i64,
    pub tags: Vec<String>,
    pub protocol_settings: Value,
}

/// Complete resolved subscription bundle for an active user.
#[derive(Debug, Clone)]
pub struct ClientSubscriptionContext {
    pub user_id: i64,
    pub uuid: String,
    pub token: String,
    pub upload_bytes: i64,
    pub download_bytes: i64,
    pub total_bytes: i64,
    pub expired_at: Option<i64>,
    pub reset_day: Option<i32>,
    pub app_name: String,
    pub app_url: Option<String>,
    pub subscribe_url: String,
    pub subscribe_domain: Option<String>,
    pub show_info_to_server: bool,
    pub show_protocol_to_server: bool,
    pub custom_templates: BTreeMap<String, String>,
    pub nodes: Vec<ResolvedClientNode>,
}

// =============================================================================
// SubscriptionGuard — subscription anti-sharing (port of the original Xboard
// SubscriptionGuard plugin; admin "订阅防共享" page).
// =============================================================================

/// Settings keys for the guard. Values are read through `SettingService`
/// with the defaults from the original plugin's `config.json` below.
pub const SUBSCRIBE_GUARD_SETTING_KEYS: [&str; 10] = [
    "subscribe_guard_max_unique_ips",
    "subscribe_guard_time_window_hours",
    "subscribe_guard_action_mode",
    "subscribe_guard_enable_subnet_grouping",
    "subscribe_guard_ip_whitelist",
    "subscribe_guard_enable_telegram_notify",
    "subscribe_guard_rate_limit_seconds",
    "subscribe_guard_log_retention_days",
    "subscribe_guard_exclude_admin",
    "subscribe_guard_ban_reason",
];

/// Guard configuration. Defaults are copied verbatim from the original
/// plugin's `config.json` (`~/workspace/subscription-guard-ref/`).
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeGuardConfig {
    /// Independent IPs within the window that trigger abuse (default 5).
    pub max_unique_ips: i64,
    /// Detection window in hours (default 24).
    pub time_window_hours: i64,
    /// `auto_ban` | `reset_only` | `alert_only` (default `alert_only`).
    pub action_mode: String,
    /// Group the same /24 as one IP (default false).
    pub enable_subnet_grouping: bool,
    /// One IP or CIDR per line; whitelisted IPs are never logged or counted.
    pub ip_whitelist: Vec<String>,
    /// Send a Telegram alert to admins on detection (default true).
    pub enable_telegram_notify: bool,
    /// Same user+IP repeats within this many seconds are not re-logged
    /// (default 60). No Redis is assumed — this is a DB lookup.
    pub rate_limit_seconds: i64,
    /// Log retention in days; the daily 03:00 job deletes older rows
    /// (default 30).
    pub log_retention_days: i64,
    /// Exclude admin/staff accounts from logging and detection (default true).
    pub exclude_admin: bool,
    /// Reason line appended to `remarks` on a ban (default below).
    pub ban_reason: String,
}

impl Default for SubscribeGuardConfig {
    fn default() -> Self {
        Self {
            max_unique_ips: 5,
            time_window_hours: 24,
            // Default `alert_only` (standing decision 2026-12-08:
            // anti-sharing alerts, never auto-bans; the admin can
            // still select `auto_ban` explicitly in the setting).
            action_mode: "alert_only".to_string(),
            enable_subnet_grouping: false,
            ip_whitelist: Vec::new(),
            enable_telegram_notify: true,
            rate_limit_seconds: 60,
            log_retention_days: 30,
            exclude_admin: true,
            ban_reason: "订阅共享滥用 - 检测到多IP拉取".to_string(),
        }
    }
}

/// Loads the guard config from settings. Never fails: any read error falls
/// back to the plugin defaults, so a settings outage can never break
/// subscription fetches.
pub async fn load_subscribe_guard_config(settings: &SettingService) -> SubscribeGuardConfig {
    let defaults = SubscribeGuardConfig::default();
    let mut cfg = defaults.clone();
    if let Ok(v) = settings
        .get_i64("subscribe_guard_max_unique_ips", defaults.max_unique_ips)
        .await
    {
        cfg.max_unique_ips = v.clamp(1, 1_000);
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_guard_time_window_hours",
            defaults.time_window_hours,
        )
        .await
    {
        cfg.time_window_hours = v.clamp(1, 720);
    }
    if let Ok(v) = settings
        .get_string("subscribe_guard_action_mode", &defaults.action_mode)
        .await
    {
        let mode = v.trim().to_ascii_lowercase();
        if matches!(mode.as_str(), "auto_ban" | "reset_only" | "alert_only") {
            cfg.action_mode = mode;
        }
    }
    if let Ok(v) = settings
        .get_bool(
            "subscribe_guard_enable_subnet_grouping",
            defaults.enable_subnet_grouping,
        )
        .await
    {
        cfg.enable_subnet_grouping = v;
    }
    if let Ok(v) = settings
        .get_opt_string("subscribe_guard_ip_whitelist")
        .await
    {
        // L34: invalid whitelist entries are dropped loudly (admin log),
        // never silently — a typo'd whitelist must be visible, and the
        // entry cap keeps a pathological setting from bloating checks.
        let mut whitelist = Vec::new();
        for entry in v.unwrap_or_default().lines().map(str::trim) {
            if entry.is_empty() {
                continue;
            }
            if IpCidr::parse(entry).is_some() {
                if whitelist.len() < 1_000 {
                    whitelist.push(entry.to_string());
                }
            } else {
                tracing::warn!(
                    entry,
                    "subscribe guard whitelist entry is not a valid IP/CIDR; ignoring"
                );
            }
        }
        cfg.ip_whitelist = whitelist;
    }
    if let Ok(v) = settings
        .get_bool(
            "subscribe_guard_enable_telegram_notify",
            defaults.enable_telegram_notify,
        )
        .await
    {
        cfg.enable_telegram_notify = v;
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_guard_rate_limit_seconds",
            defaults.rate_limit_seconds,
        )
        .await
    {
        cfg.rate_limit_seconds = v.clamp(0, 86_400);
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_guard_log_retention_days",
            defaults.log_retention_days,
        )
        .await
    {
        cfg.log_retention_days = v.clamp(0, 3_650);
    }
    if let Ok(v) = settings
        .get_bool("subscribe_guard_exclude_admin", defaults.exclude_admin)
        .await
    {
        cfg.exclude_admin = v;
    }
    if let Ok(v) = settings
        .get_string("subscribe_guard_ban_reason", &defaults.ban_reason)
        .await
    {
        let reason = v.trim().to_string();
        if !reason.is_empty() {
            cfg.ban_reason = reason;
        }
    }
    cfg
}

// =============================================================================
// Subscription Risk Control lives in `super::risk` (faithful port of the
// original subscription_risk_control v1.0.1 plugin); this module only
// wires its evaluation + burn hooks into the subscription fetch path.
// =============================================================================

/// Whether `ip` matches any whitelist entry (bare IP or CIDR, one per line).
pub fn subscribe_ip_is_whitelisted(ip: &str, whitelist: &[String]) -> bool {
    let Ok(addr) = ip.parse::<std::net::IpAddr>() else {
        return false;
    };
    whitelist
        .iter()
        .filter_map(|entry| IpCidr::parse(entry))
        .any(|cidr| cidr.contains(addr))
}

/// Per-IP fetch statistics in a window, as returned by the store.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeIpStat {
    pub ip: String,
    pub region: Option<String>,
    pub pull_count: i64,
    pub last_pull: DateTime<Utc>,
}

/// M37: grouping key for one fetch IP. IPv6 always folds to its /64
/// (privacy-address rotation inside one subscriber prefix is one
/// household, not many sharers — the old code never grouped IPv6 and
/// false-triggered multi-IP abuse); IPv4-mapped IPv6 folds to IPv4;
/// IPv4 folds to /24 only when subnet grouping is enabled.
pub fn subscribe_ip_group_key(ip: &str, subnet_grouping: bool) -> String {
    use std::net::IpAddr;
    match ip.trim().parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => subscribe_ip_group_key(&v4.to_string(), subnet_grouping),
            None => {
                let masked = u128::from(v6) & (!0u128 << 64);
                format!("{}/64", std::net::Ipv6Addr::from(masked))
            }
        },
        Ok(IpAddr::V4(v4)) => {
            if subnet_grouping {
                let o = v4.octets();
                format!("{}.{}.{}.0/24", o[0], o[1], o[2])
            } else {
                v4.to_string()
            }
        }
        Err(_) => ip.trim().to_string(),
    }
}

/// Groups per-IP stats into the "independent IP" list used for detection:
/// whitelisted IPs are dropped; IPv6 collapses per /64 always (M37);
/// with subnet grouping, IPv4 addresses in the same /24 also collapse
/// (representative = first-seen IP of the group, counts summed, latest
/// pull kept).
pub fn group_subscribe_ips(
    stats: &[SubscribeIpStat],
    subnet_grouping: bool,
    whitelist: &[String],
) -> Vec<SubscribeIpStat> {
    // R6 E-M4: parse the whitelist ONCE. The old per-stat filter
    // re-parsed up to 1,000 CIDRs for every IP row.
    let parsed_whitelist: Vec<IpCidr> = whitelist.iter().filter_map(|e| IpCidr::parse(e)).collect();
    let is_whitelisted = |ip: &str| {
        ip.parse::<std::net::IpAddr>()
            .is_ok_and(|addr| parsed_whitelist.iter().any(|cidr| cidr.contains(addr)))
    };
    let mut grouped: Vec<SubscribeIpStat> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for stat in stats.iter().filter(|s| !is_whitelisted(&s.ip)) {
        let key = subscribe_ip_group_key(&stat.ip, subnet_grouping);
        if let Some(&idx) = index.get(&key) {
            let existing = &mut grouped[idx];
            existing.pull_count += stat.pull_count;
            if stat.last_pull > existing.last_pull {
                existing.last_pull = stat.last_pull;
                existing.region = stat.region.clone();
            }
        } else {
            index.insert(key, grouped.len());
            grouped.push(stat.clone());
        }
    }
    grouped.sort_by(|a, b| {
        b.pull_count
            .cmp(&a.pull_count)
            .then(b.last_pull.cmp(&a.last_pull))
    });
    grouped
}

/// One row for `v2_subscribe_log`.
#[derive(Debug, Clone)]
pub struct NewSubscribeFetch {
    pub user_id: Option<i64>,
    pub ip: Option<String>,
    pub ip_region: Option<String>,
    pub user_agent: Option<String>,
    pub client: Option<String>,
    /// First 8 chars of the token only — never the full credential.
    pub token_prefix: Option<String>,
    pub success: bool,
    pub failure_reason: Option<String>,
}

/// One row for `v2_subscribe_abuse` (upsert by `user_id`).
#[derive(Debug, Clone, Serialize)]
pub struct NewSubscribeAbuse {
    pub user_id: i64,
    pub unique_ip_count: i64,
    /// JSON array of `{ip, region, count}`.
    pub ip_list: Value,
    /// `auto_ban` | `reset_only` | `alert_only`.
    pub action_taken: String,
    pub details: Option<Value>,
}

/// What the guard decided for this fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscribeGuardDecision {
    /// Proceed with the subscription as normal.
    Allow,
    /// Reject the request immediately with an empty 403 (abuse punished).
    Block,
}

/// Result of recording one fetch, including the abuse event (if any) for
/// the API layer to notify over Telegram.
#[derive(Debug, Clone)]
pub struct SubscribeGuardOutcome {
    pub decision: SubscribeGuardDecision,
    pub abuse_event: Option<SubscribeAbuseEvent>,
}

/// An abuse detection, for the Telegram alert (mirrors the original
/// plugin's `notifyAdmin` message) and the admin abuse list.
#[derive(Debug, Clone, Serialize)]
pub struct SubscribeAbuseEvent {
    pub user_id: i64,
    pub email: String,
    pub unique_ip_count: i64,
    pub window_hours: i64,
    /// Display label, e.g. `已封禁并重置订阅`.
    pub action: String,
    pub ip_details: Vec<SubscribeIpStat>,
    pub notify_telegram: bool,
}

/// Raw inputs for one subscription fetch, as resolved by the API layer.
#[derive(Debug, Clone, Default)]
pub struct SubscribeFetchMeta {
    /// The subscription token from the route or `?token=<redacted>
    pub token: Option<String>,
    /// Real client IP (CF-Connecting-IP > XFF > peer), if resolved.
    pub ip: Option<String>,
    /// Raw `User-Agent` header, if present.
    pub user_agent: Option<String>,
}

// =============================================================================
// Store Trait & PostgreSQL Implementation
// =============================================================================

pub trait ClientStore: Send + Sync {
    fn find_user_by_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, AppResult<Option<User>>>;
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;
    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>>;
    fn find_servers_created_at(
        &self,
        server_ids: Vec<i64>,
    ) -> BoxFuture<'_, AppResult<HashMap<i64, i64>>>;
    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<BTreeMap<String, String>>>;

    // --- SubscriptionGuard (v2_subscribe_log / v2_subscribe_abuse) ---
    // Default no-op implementations keep test doubles compiling; the
    // production Pg impl below is the real one.
    fn record_subscribe_fetch(&self, entry: &NewSubscribeFetch) -> BoxFuture<'_, AppResult<()>> {
        let _ = entry;
        Box::pin(async { Ok(()) })
    }
    /// R6 E-M4: dedup is split by outcome — a recent FAILURE row must
    /// not suppress recording (and detecting) the next SUCCESS, and
    /// vice versa. `ip: None` matches NULL-ip rows, not ''.
    fn has_recent_subscribe_fetch(
        &self,
        user_id: Option<i64>,
        ip: Option<&str>,
        success: bool,
        within_secs: i64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (user_id, ip, success, within_secs);
        Box::pin(async { Ok(false) })
    }
    fn list_subscribe_ip_stats(
        &self,
        user_id: i64,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<SubscribeIpStat>>> {
        let _ = (user_id, since);
        Box::pin(async { Ok(Vec::new()) })
    }
    fn has_recent_subscribe_abuse(
        &self,
        user_id: i64,
        within_secs: i64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (user_id, within_secs);
        Box::pin(async { Ok(false) })
    }
    fn upsert_subscribe_abuse(&self, row: &NewSubscribeAbuse) -> BoxFuture<'_, AppResult<()>> {
        let _ = row;
        Box::pin(async { Ok(()) })
    }
    fn ban_and_reset_subscribe(
        &self,
        user_id: i64,
        new_token: &str,
        remarks_line: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (user_id, new_token, remarks_line);
        Box::pin(async { Ok(false) })
    }
    fn reset_subscribe_token(
        &self,
        user_id: i64,
        new_token: &str,
        remarks_line: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (user_id, new_token, remarks_line);
        Box::pin(async { Ok(false) })
    }
    /// R6 E-M3: punishment + abuse record as ONE unit. The PG impl
    /// runs both writes in a single transaction, so a failure can
    /// never leave a banned/reset user with no abuse record (or an
    /// abuse record suppressing punishment for an hour with no
    /// punishment applied). `action` is already normalised to
    /// `auto_ban` | `reset_only` | `alert_only` by the caller.
    /// Default (test doubles): sequential, same observable order.
    fn punish_and_record_abuse<'a>(
        &'a self,
        action: &'a str,
        user_id: i64,
        new_token: &'a str,
        remarks_line: &'a str,
        abuse: &'a NewSubscribeAbuse,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            match action {
                "auto_ban" => {
                    self.ban_and_reset_subscribe(user_id, new_token, remarks_line)
                        .await?;
                }
                "reset_only" => {
                    self.reset_subscribe_token(user_id, new_token, remarks_line)
                        .await?;
                }
                _ => {}
            }
            self.upsert_subscribe_abuse(abuse).await
        })
    }

    // --- Subscription Risk Control (`v2_subscription_risk_events`,
    // `v2_subscription_risk_blocks`, `v2_subscription_risk_burns`) ---
    // Default no-op implementations keep test doubles compiling; the
    // production Pg impl below is the real one. The evaluation runs in a
    // single transaction (user-row lock + decide + event insert + optional
    // block upsert), mirroring `RiskEvaluator::evaluate`.
    fn evaluate_subscribe_risk(
        &self,
        input: &RiskEvaluationInput,
    ) -> BoxFuture<'_, AppResult<RiskEvaluation>> {
        let _ = input;
        Box::pin(async {
            Err(AppError::Internal(anyhow::anyhow!(
                "risk evaluation not implemented for this store"
            )))
        })
    }
    /// Stores with a metadata-only check can return None for an allowed
    /// HEAD. Older stores retain their normal decision and event handling.
    fn check_subscribe_request(
        &self,
        input: &RiskEvaluationInput,
        _metadata_only: bool,
    ) -> BoxFuture<'_, AppResult<Option<RiskEvaluation>>> {
        let result = self.evaluate_subscribe_risk(input);
        Box::pin(async move { result.await.map(Some) })
    }
    /// Finalises one allow event after the subscription response is
    /// known (original `BurnResponseMiddleware::finalizeEvent`).
    fn finalize_subscribe_risk_event(
        &self,
        event_id: i64,
        successful: bool,
        response_status: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        let _ = (event_id, successful, response_status);
        Box::pin(async { Ok(()) })
    }
    /// Burn-after-reading expiry check on pull (original
    /// `BurnService::rotateIfExpired`); `true` means the request must
    /// 403 with "订阅链接已失效，请重新获取".
    fn rotate_subscribe_risk_if_expired(
        &self,
        user_id: i64,
        expected_token_hash: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (user_id, expected_token_hash);
        Box::pin(async { Ok(false) })
    }
    /// Arms the burn countdown after a successful pull (original
    /// `BurnService::armAfterSuccess`).
    fn arm_subscribe_risk_after_success(
        &self,
        user_id: i64,
        expected_token_hash: &str,
        delay_seconds: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        let _ = (user_id, expected_token_hash, delay_seconds);
        Box::pin(async { Ok(()) })
    }
    /// Cancels a pending burn countdown without changing the token
    /// (original `BurnService::cancel`); `false` when nothing is pending.
    fn cancel_subscribe_risk_burn(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let _ = user_id;
        Box::pin(async { Ok(false) })
    }
    /// M37: serialises one token's guard evaluation (dedup check +
    /// success insert + abuse check + punishment) so concurrent pulls
    /// cannot double-record, double-punish, or double-notify. The PG
    /// impl holds a session advisory lock on a dedicated connection
    /// for the whole future; test doubles run it directly.
    fn with_subscribe_guard_lock<'a>(
        &'a self,
        _lock_key: i64,
        fut: BoxFuture<'a, AppResult<SubscribeGuardOutcome>>,
    ) -> BoxFuture<'a, AppResult<SubscribeGuardOutcome>> {
        fut
    }
}

#[derive(Clone)]
pub struct PgClientStore {
    db: PgPool,
    /// R6 P1-6 (B-M5/E-H2): hard cap on concurrent guard
    /// evaluations, derived from the pool size. Each evaluation
    /// holds ONE dedicated connection for the advisory lock while
    /// its inner queries transiently take a second connection from
    /// the same pool, so capping concurrency at pool/4 bounds
    /// guard connection use to pool/2 no matter how large
    /// `HEAVY_QUERY_MAX_CONCURRENCY` is configured (its clamp is
    /// decoupled from the pool) — the guard can never starve the
    /// pool it depends on.
    guard_semaphore: Arc<tokio::sync::Semaphore>,
}

impl PgClientStore {
    pub fn new(db: PgPool) -> Self {
        let pool_size = db.options().get_max_connections() as usize;
        let guard_cap = (pool_size / 4).max(1);
        Self {
            db,
            guard_semaphore: Arc::new(tokio::sync::Semaphore::new(guard_cap)),
        }
    }
}

impl ClientStore for PgClientStore {
    fn find_user_by_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE token = $1")
                .bind(token)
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

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let gid_str = json!([group_id.to_string()]);
            let gid_num = json!([group_id]);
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

    fn find_servers_created_at(
        &self,
        server_ids: Vec<i64>,
    ) -> BoxFuture<'_, AppResult<HashMap<i64, i64>>> {
        Box::pin(async move {
            if server_ids.is_empty() {
                return Ok(HashMap::new());
            }
            let rows: Vec<(i64, DateTime<Utc>)> =
                sqlx::query_as("SELECT id, created_at FROM v2_server WHERE id = ANY($1)")
                    .bind(&server_ids)
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows
                .into_iter()
                .map(|(id, dt)| (id, dt.timestamp()))
                .collect())
        })
    }

    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<BTreeMap<String, String>>> {
        Box::pin(async move {
            let rows: Vec<SubscribeTemplate> =
                sqlx::query_as("SELECT * FROM v2_subscribe_templates")
                    .fetch_all(&self.db)
                    .await?;
            let mut map = BTreeMap::new();
            for row in rows {
                if let Some(content) = row.content
                    && !content.trim().is_empty()
                {
                    map.insert(row.name.trim().to_ascii_lowercase(), content);
                }
            }
            Ok(map)
        })
    }

    // --- SubscriptionGuard ---
    fn record_subscribe_fetch(&self, entry: &NewSubscribeFetch) -> BoxFuture<'_, AppResult<()>> {
        let entry = entry.clone();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_subscribe_log
                    (user_id, ip, ip_region, user_agent, client, token_prefix, success, failure_reason)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                "#,
            )
            .bind(entry.user_id)
            .bind(entry.ip)
            .bind(entry.ip_region)
            .bind(entry.user_agent)
            .bind(entry.client)
            .bind(entry.token_prefix)
            .bind(entry.success)
            .bind(entry.failure_reason)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn has_recent_subscribe_fetch(
        &self,
        user_id: Option<i64>,
        ip: Option<&str>,
        success: bool,
        within_secs: i64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let ip = ip.map(str::to_string);
        Box::pin(async move {
            // 60s same user+IP+outcome dedup (original: cache; here a
            // DB lookup — no Redis exists on staging and this
            // survives restarts). R6 E-M4: `IS NOT DISTINCT FROM`
            // matches NULL-ip rows when the client IP is unknown
            // (the old `ip = ''` never matched the NULL it wrote).
            let (exists,): (bool,) = match user_id {
                Some(uid) => {
                    sqlx::query_as(
                        "SELECT EXISTS(SELECT 1 FROM v2_subscribe_log \
                         WHERE user_id = $1 AND ip IS NOT DISTINCT FROM $2 \
                           AND success = $3 \
                           AND created_at >= NOW() - make_interval(secs => $4))",
                    )
                    .bind(uid)
                    .bind(ip)
                    .bind(success)
                    .bind(within_secs as f64)
                    .fetch_one(&self.db)
                    .await?
                }
                None => {
                    sqlx::query_as(
                        "SELECT EXISTS(SELECT 1 FROM v2_subscribe_log \
                         WHERE user_id IS NULL AND ip IS NOT DISTINCT FROM $1 \
                           AND success = $2 \
                           AND created_at >= NOW() - make_interval(secs => $3))",
                    )
                    .bind(ip)
                    .bind(success)
                    .bind(within_secs as f64)
                    .fetch_one(&self.db)
                    .await?
                }
            };
            Ok(exists)
        })
    }

    fn list_subscribe_ip_stats(
        &self,
        user_id: i64,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<SubscribeIpStat>>> {
        Box::pin(async move {
            let rows: Vec<(String, Option<String>, i64, DateTime<Utc>)> = sqlx::query_as(
                r#"
                SELECT ip, MAX(ip_region), COUNT(*)::bigint, MAX(created_at)
                FROM v2_subscribe_log
                WHERE user_id = $1 AND success = TRUE AND ip IS NOT NULL AND created_at >= $2
                GROUP BY ip
                ORDER BY COUNT(*) DESC, MAX(created_at) DESC
                "#,
            )
            .bind(user_id)
            .bind(since)
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|(ip, region, pull_count, last_pull)| SubscribeIpStat {
                    ip,
                    region,
                    pull_count,
                    last_pull,
                })
                .collect())
        })
    }

    fn has_recent_subscribe_abuse(
        &self,
        user_id: i64,
        within_secs: i64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            // 1-hour no-repeat-punishment marker (original: cache).
            let (exists,): (bool,) = sqlx::query_as(
                "SELECT EXISTS(SELECT 1 FROM v2_subscribe_abuse \
                 WHERE user_id = $1 \
                   AND created_at >= NOW() - make_interval(secs => $2))",
            )
            .bind(user_id)
            .bind(within_secs as f64)
            .fetch_one(&self.db)
            .await?;
            Ok(exists)
        })
    }

    fn upsert_subscribe_abuse(&self, row: &NewSubscribeAbuse) -> BoxFuture<'_, AppResult<()>> {
        let row = row.clone();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_subscribe_abuse
                    (user_id, unique_ip_count, ip_list, action_taken, details, created_at)
                VALUES ($1, $2, $3, $4, $5, NOW())
                ON CONFLICT (user_id) DO UPDATE SET
                    unique_ip_count = EXCLUDED.unique_ip_count,
                    ip_list = EXCLUDED.ip_list,
                    action_taken = EXCLUDED.action_taken,
                    details = EXCLUDED.details,
                    created_at = NOW()
                "#,
            )
            .bind(row.user_id)
            .bind(row.unique_ip_count)
            .bind(Json(row.ip_list))
            .bind(row.action_taken)
            .bind(row.details.map(Json))
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn ban_and_reset_subscribe(
        &self,
        user_id: i64,
        new_token: &str,
        remarks_line: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let new_token = new_token.to_string();
        let remarks_line = remarks_line.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                r#"
                UPDATE v2_user SET banned = TRUE, token = $2,
                    remarks = CASE WHEN remarks IS NULL OR remarks = ''
                        THEN $3 ELSE remarks || E'\n' || $3 END
                WHERE id = $1
                "#,
            )
            .bind(user_id)
            .bind(new_token)
            .bind(remarks_line)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn reset_subscribe_token(
        &self,
        user_id: i64,
        new_token: &str,
        remarks_line: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let new_token = new_token.to_string();
        let remarks_line = remarks_line.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                r#"
                UPDATE v2_user SET token = $2,
                    remarks = CASE WHEN remarks IS NULL OR remarks = ''
                        THEN $3 ELSE remarks || E'\n' || $3 END
                WHERE id = $1
                "#,
            )
            .bind(user_id)
            .bind(new_token)
            .bind(remarks_line)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn punish_and_record_abuse<'a>(
        &'a self,
        action: &'a str,
        user_id: i64,
        new_token: &'a str,
        remarks_line: &'a str,
        abuse: &'a NewSubscribeAbuse,
    ) -> BoxFuture<'a, AppResult<()>> {
        let action = action.to_string();
        let new_token = new_token.to_string();
        let remarks_line = remarks_line.to_string();
        let abuse = abuse.clone();
        Box::pin(async move {
            // R6 E-M3: one transaction for punishment + abuse record.
            let mut tx = self.db.begin().await?;
            match action.as_str() {
                "auto_ban" => {
                    sqlx::query(
                        r#"
                        UPDATE v2_user SET banned = TRUE, token = $2,
                            remarks = CASE WHEN remarks IS NULL OR remarks = ''
                                THEN $3 ELSE remarks || E'\n' || $3 END
                        WHERE id = $1
                        "#,
                    )
                    .bind(user_id)
                    .bind(&new_token)
                    .bind(&remarks_line)
                    .execute(&mut *tx)
                    .await?;
                }
                "reset_only" => {
                    sqlx::query(
                        r#"
                        UPDATE v2_user SET token = $2,
                            remarks = CASE WHEN remarks IS NULL OR remarks = ''
                                THEN $3 ELSE remarks || E'\n' || $3 END
                        WHERE id = $1
                        "#,
                    )
                    .bind(user_id)
                    .bind(&new_token)
                    .bind(&remarks_line)
                    .execute(&mut *tx)
                    .await?;
                }
                _ => {}
            }
            sqlx::query(
                r#"
                INSERT INTO v2_subscribe_abuse
                    (user_id, unique_ip_count, ip_list, action_taken, details, created_at)
                VALUES ($1, $2, $3, $4, $5, NOW())
                ON CONFLICT (user_id) DO UPDATE SET
                    unique_ip_count = EXCLUDED.unique_ip_count,
                    ip_list = EXCLUDED.ip_list,
                    action_taken = EXCLUDED.action_taken,
                    details = EXCLUDED.details,
                    created_at = NOW()
                "#,
            )
            .bind(abuse.user_id)
            .bind(abuse.unique_ip_count)
            .bind(Json(abuse.ip_list))
            .bind(abuse.action_taken)
            .bind(abuse.details.map(Json))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    // --- Subscription Risk Control ---
    // One transaction: user-row lock (serialises concurrent pulls for
    // the same user) + decide + event insert + optional block upsert.
    // An error aborts the transaction and propagates to the caller.
    fn evaluate_subscribe_risk(
        &self,
        input: &RiskEvaluationInput,
    ) -> BoxFuture<'_, AppResult<RiskEvaluation>> {
        let result = self.check_subscribe_request(input, false);
        Box::pin(async move {
            result
                .await?
                .ok_or_else(|| AppError::Internal(anyhow::anyhow!("missing subscription decision")))
        })
    }

    fn check_subscribe_request(
        &self,
        input: &RiskEvaluationInput,
        metadata_only: bool,
    ) -> BoxFuture<'_, AppResult<Option<RiskEvaluation>>> {
        let input = input.clone();
        Box::pin(async move {
            let now_s = input.now.timestamp();
            let cfg = &input.config;
            let mut tx = self.db.begin().await?;
            let locked: Option<(i64,)> =
                sqlx::query_as("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                    .bind(input.user_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if locked.is_none() {
                tx.rollback().await?;
                return Err(AppError::Internal(anyhow::anyhow!(
                    "Subscription user no longer exists"
                )));
            }

            // Fixed blocks (deny mode + positive duration only).
            let ip_block_until: Option<i64> = if cfg.ip_limit_enabled
                && cfg.ip_action == "deny"
                && cfg.ip_block_seconds > 0
            {
                sqlx::query_scalar(
                    "SELECT blocked_until FROM v2_subscription_risk_blocks WHERE user_id = $1 AND rule = 'ip_limit'",
                )
                .bind(input.user_id)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };
            let rate_block_until: Option<i64> = if cfg.rate_enabled
                && cfg.rate_action == "deny"
                && cfg.rate_block_seconds > 0
            {
                sqlx::query_scalar(
                    "SELECT blocked_until FROM v2_subscription_risk_blocks WHERE user_id = $1 AND rule = 'rate_limit'",
                )
                .bind(input.user_id)
                .fetch_optional(&mut *tx)
                .await?
            } else {
                None
            };

            // Window starts: an expired fixed block restarts counting
            // from an empty window (start = max(start, blocked_until)).
            let ip_window = SubscribeRiskConfig::bounded(cfg.ip_window_seconds, 60, 604800);
            let mut ip_start = now_s - ip_window;
            if let Some(until) = ip_block_until {
                ip_start = ip_start.max(until);
            }
            let rate_window = SubscribeRiskConfig::bounded(cfg.rate_window_seconds, 60, 2592000);
            let mut rate_start = now_s - rate_window;
            if let Some(until) = rate_block_until {
                rate_start = rate_start.max(until);
            }

            // IP stats: distinct allow IPs (NULL excluded) + seen
            // check. R6 E-M1: group exactly like the guard — IPv6
            // folds to /64, IPv4-mapped folds to IPv4 — so privacy
            // rotation inside one household prefix is ONE ip for
            // both systems (the old COUNT(DISTINCT ip) false-denied
            // IPv6 users the guard had allowed).
            let (ip_distinct, ip_seen) = if input.ip.is_some() && cfg.ip_limit_enabled {
                let ips: Vec<String> = sqlx::query_scalar(
                    r#"
                    SELECT DISTINCT ip FROM v2_subscription_risk_events
                    WHERE user_id = $1 AND decision = 'allow' AND created_at >= $2
                      AND ip IS NOT NULL
                    "#,
                )
                .bind(input.user_id)
                .bind(ip_start)
                .fetch_all(&mut *tx)
                .await?;
                let current_key = input
                    .ip
                    .as_deref()
                    .map(|ip| subscribe_ip_group_key(ip, false));
                let mut keys = std::collections::HashSet::new();
                let mut seen = false;
                for ip in &ips {
                    let key = subscribe_ip_group_key(ip, false);
                    if Some(&key) == current_key.as_ref() {
                        seen = true;
                    }
                    keys.insert(key);
                }
                (keys.len() as i64, seen)
            } else {
                (0, false)
            };

            // Rate stats: allow count + oldest allow in the window.
            let (rate_count, rate_oldest): (i64, Option<i64>) = if cfg.rate_enabled {
                let row: (i64, Option<i64>) = sqlx::query_as(
                    r#"
                    SELECT COUNT(*)::bigint, MIN(created_at)
                    FROM v2_subscription_risk_events
                    WHERE user_id = $1 AND decision = 'allow' AND created_at >= $2
                    "#,
                )
                .bind(input.user_id)
                .bind(rate_start)
                .fetch_one(&mut *tx)
                .await?;
                row
            } else {
                (0, None)
            };

            let decision = decide_subscribe_risk(
                cfg,
                input.ip.as_deref(),
                &input.user_agent,
                now_s,
                &RiskDecideInputs {
                    ip_block_until,
                    rate_block_until,
                    ip_distinct,
                    ip_seen,
                    rate_count,
                    rate_oldest,
                    rate_window_seconds: rate_window,
                },
            );

            // HEAD observes the same limits but delivers no configuration.
            // Keep denial logging, without charging an allowed metadata probe.
            if metadata_only && decision.decision == RiskDecisionKind::Allow {
                tx.commit().await?;
                return Ok(None);
            }
            let response_status: Option<i32> = match decision.decision {
                RiskDecisionKind::Deny => Some(if decision.reason == "rate_limit" {
                    429
                } else {
                    403
                }),
                RiskDecisionKind::Allow => None,
            };
            let decision_str = match decision.decision {
                RiskDecisionKind::Deny => "deny",
                RiskDecisionKind::Allow => "allow",
            };
            let event_id: i64 = sqlx::query_scalar(
                r#"
                INSERT INTO v2_subscription_risk_events
                    (user_id, ip, user_agent, decision, reason, blocked_until, response_status, created_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                RETURNING id
                "#,
            )
            .bind(input.user_id)
            .bind(input.ip.as_deref())
            .bind(if input.user_agent.is_empty() {
                None
            } else {
                Some(truncate_ua(&input.user_agent, 512))
            })
            .bind(decision_str)
            .bind(decision.reason)
            .bind(decision.blocked_until)
            .bind(response_status)
            .bind(now_s)
            .fetch_one(&mut *tx)
            .await?;

            if let Some((rule, until)) = decision.save_block {
                sqlx::query(
                    r#"
                    INSERT INTO v2_subscription_risk_blocks
                        (user_id, rule, triggered_at, blocked_until)
                    VALUES ($1, $2, $3, $4)
                    ON CONFLICT (user_id, rule) DO UPDATE SET
                        triggered_at = EXCLUDED.triggered_at,
                        blocked_until = EXCLUDED.blocked_until
                    "#,
                )
                .bind(input.user_id)
                .bind(rule)
                .bind(now_s)
                .bind(until)
                .execute(&mut *tx)
                .await?;
            }

            tx.commit().await?;
            Ok(Some(RiskEvaluation {
                ip: input.ip,
                decision: decision.decision,
                reason: decision.reason,
                retry_after: decision.retry_after,
                blocked_until: decision.blocked_until,
                event_id,
            }))
        })
    }

    fn finalize_subscribe_risk_event(
        &self,
        event_id: i64,
        successful: bool,
        response_status: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            finalize_risk_event(&self.db, event_id, successful, response_status).await
        })
    }

    fn rotate_subscribe_risk_if_expired(
        &self,
        user_id: i64,
        expected_token_hash: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let expected_token_hash = expected_token_hash.to_string();
        Box::pin(async move {
            burn_rotate_if_expired(&self.db, user_id, &expected_token_hash, Utc::now()).await
        })
    }

    fn arm_subscribe_risk_after_success(
        &self,
        user_id: i64,
        expected_token_hash: &str,
        delay_seconds: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        let expected_token_hash = expected_token_hash.to_string();
        Box::pin(async move {
            burn_arm_after_success(
                &self.db,
                user_id,
                &expected_token_hash,
                delay_seconds,
                Utc::now(),
            )
            .await
        })
    }

    fn cancel_subscribe_risk_burn(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move { burn_cancel(&self.db, user_id, Utc::now()).await })
    }

    fn with_subscribe_guard_lock<'a>(
        &'a self,
        lock_key: i64,
        fut: BoxFuture<'a, AppResult<SubscribeGuardOutcome>>,
    ) -> BoxFuture<'a, AppResult<SubscribeGuardOutcome>> {
        let db = self.db.clone();
        let semaphore = Arc::clone(&self.guard_semaphore);
        Box::pin(async move {
            // R6 P1-6: bound guard concurrency to pool/4 BEFORE
            // taking the dedicated lock connection (see
            // `guard_semaphore`). Queueing is bounded too: a guard
            // that cannot start within 10s errors, and the route
            // layer's existing fail-closed / risk-off-degrade policy
            // decides the response — it must not queue unboundedly
            // behind a stalled pool.
            let _permit = tokio::time::timeout(Duration::from_secs(10), semaphore.acquire_owned())
                .await
                .map_err(|_| {
                    AppError::Internal(anyhow::anyhow!("subscribe guard concurrency limit reached"))
                })?
                .map_err(|_| {
                    AppError::Internal(anyhow::anyhow!("subscribe guard semaphore closed"))
                })?;
            // Dedicated connection: pg_advisory_lock is session-scoped,
            // and the guard's own writes go through the pool while the
            // lock is held, so the whole check-then-act sequence is
            // serialised across replicas for this token.
            // T5/P1-7: detach from pool BEFORE locking. If this
            // future is cancelled (30s timeout) while holding the
            // session advisory lock, dropping a detached connection
            // closes the socket and releases the lock — a pooled
            // connection would return still-locked and poison every
            // later guard for this token until pool recycling.
            let mut conn = db.acquire().await?.detach();
            // R3 P1-2 (E3-M5): bounded wait. pg_advisory_lock() has no
            // timeout, so a holder stuck on a dead connection would eat
            // guard permits one by one forever. Poll try-lock against a
            // deadline instead; on expiry the route's fail-closed /
            // risk-off-degrade policy decides the response.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                    .bind(lock_key)
                    .fetch_one(&mut conn)
                    .await?;
                if locked {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(AppError::Internal(anyhow::anyhow!(
                        "subscribe guard advisory lock wait timed out"
                    )));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let result = fut.await;
            // R3 P1-2 (E3-M5): an unlock failure must not return a
            // still-locked session to the pool — every later guard for
            // this token would block on a lock nobody owns. Close the
            // connection (session end releases the lock) and log it.
            use sqlx::Connection as _;
            match sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock($1)")
                .bind(lock_key)
                .fetch_one(&mut conn)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(
                        lock_key,
                        "subscribe guard advisory unlock reported not-held; closing connection"
                    );
                    let _ = conn.close().await;
                }
                Err(err) => {
                    tracing::warn!(lock_key, error = %err, "subscribe guard advisory unlock failed; closing connection");
                    let _ = conn.close().await;
                }
            }
            result
        })
    }
}

// =============================================================================
// ClientService
// =============================================================================

#[derive(Clone)]
pub struct ClientService {
    settings: SettingService,
    store: Arc<dyn ClientStore>,
    group_nodes_cache: Option<Cache<i64, Arc<Vec<ResolvedClientNode>>>>,
    templates_cache: Option<Cache<u8, Arc<BTreeMap<String, String>>>>,
}

/// Outcome of the pre-subscription risk hook.
#[derive(Debug, Clone)]
pub enum RiskPrecheckOutcome {
    /// No event to finalise (disabled, excluded, unavailable, or metadata only).
    /// An enabled check that fails returns an error instead.
    Skipped,
    /// The token is stale or its burn countdown expired: the request
    /// must 403 with "订阅链接已失效，请重新获取".
    Expired,
    /// The evaluator denied the pull.
    Deny {
        reason: &'static str,
        retry_after: Option<i64>,
        status: u16,
    },
    /// Allowed. `event_id` finalises the event row after the
    /// response; `burn` arms the countdown after a successful
    /// response: (user_id, token_hash, delay_seconds).
    Allow {
        event_id: i64,
        burn: Option<(i64, String, i64)>,
    },
}

impl ClientService {
    pub fn new(settings: SettingService, store: Arc<dyn ClientStore>) -> Self {
        Self {
            settings,
            store,
            group_nodes_cache: None,
            templates_cache: None,
        }
    }

    /// Enables Moka singleflight L1 caches for group node lists (5s) and custom templates (30s).
    pub fn with_caches(mut self) -> Self {
        self.group_nodes_cache = Some(
            Cache::builder()
                .max_capacity(256)
                .time_to_live(Duration::from_secs(5))
                .build(),
        );
        self.templates_cache = Some(
            Cache::builder()
                .max_capacity(4)
                .time_to_live(Duration::from_secs(30))
                .build(),
        );
        self
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        Self::new(settings, Arc::new(PgClientStore::new(db))).with_caches()
    }

    /// Authenticates `route_token` or `?token=...` aligned with `App\Http\Middleware\Client`.
    pub async fn authenticate_token(&self, raw_token: Option<&str>) -> AppResult<User> {
        let Some(non_empty) = raw_token.filter(|s| !s.is_empty()) else {
            return Err(AppError::business(403, 403, "token is null"));
        };
        let Some(valid_token) = validate_subscription_token(non_empty) else {
            return Err(AppError::business(403, 403, "token is error"));
        };
        self.store
            .find_user_by_token(&valid_token)
            .await?
            .ok_or_else(|| AppError::business(403, 403, "token is error"))
    }

    /// Records one subscription fetch in `v2_subscribe_log` and runs the
    /// SubscriptionGuard detection (port of the original plugin's
    /// `client.subscribe.before` hook).
    ///
    /// Flow (mirrors `Plugin::onSubscribeBefore` + `checkAbuse`):
    /// 1. Invalid/missing token -> failure row (`user_id` NULL), `Allow`
    ///    (the normal flow still 403s).
    /// 2. Admin/staff accounts (when `exclude_admin`) -> nothing recorded.
    /// 3. Banned / expired / quota-exhausted user -> failure row, `Allow`
    ///    (the normal flow still 403s); detection is skipped.
    /// 4. Whitelisted IP -> nothing recorded at all.
    /// 5. Same user+IP within `rate_limit_seconds` -> dedup, no new row.
    /// 6. Success row is inserted; distinct IPs in the window are counted
    ///    (optional /24 grouping, whitelist excluded).
    /// 7. Count >= `max_unique_ips` -> abuse row upserted + action:
    ///    `auto_ban` (ban + token reset + `Block`), `reset_only` (token
    ///    reset + `Block`), `alert_only` (`Allow`, notify only). A fresh
    ///    abuse row within 1 hour suppresses repeat punishment.
    ///
    /// Subscription Risk Control is a separate hook that runs BEFORE this
    /// method (see `precheck_subscribe_risk`); the two share only the
    /// resolved client IP and never write to each other's tables.
    ///
    /// This method never fails the request on its own: the API layer calls
    /// it best-effort and proceeds on error. It does not send Telegram
    /// notifications itself — a detected abuse is returned in
    /// `abuse_event` for the API layer (which owns the Telegram service)
    /// to notify, so a notification failure can never affect the response.
    pub async fn record_subscribe_fetch(
        &self,
        meta: SubscribeFetchMeta,
    ) -> AppResult<SubscribeGuardOutcome> {
        self.record_subscribe_fetch_mode(meta, false).await
    }

    /// R6 P1-7 (B-M6): record ONLY the failure side. The route calls
    /// this when prepare/render failed, so invalid-token guessing and
    /// banned/expired/quota pulls keep their audit row (the
    /// render-then-record flow made those branches unreachable). An
    /// available user whose render merely failed records NOTHING —
    /// never a success row for a body that was not delivered, and no
    /// detection/punishment runs here.
    pub async fn record_subscribe_fetch_failure(
        &self,
        meta: SubscribeFetchMeta,
    ) -> AppResult<SubscribeGuardOutcome> {
        self.record_subscribe_fetch_mode(meta, true).await
    }

    async fn record_subscribe_fetch_mode(
        &self,
        meta: SubscribeFetchMeta,
        failure_only: bool,
    ) -> AppResult<SubscribeGuardOutcome> {
        // M37: one advisory lock per presented token serialises the
        // dedup/insert/detect/punish sequence (see store trait).
        // R6 E-H2 note: key from the digest BYTES (first 16 hex
        // chars), not the first 8 ASCII hex characters.
        let lock_key = {
            let raw = meta.token.as_deref().unwrap_or("");
            let digest = sha256_hex(&normalize_token_for_lookup(raw));
            i64::from_str_radix(&digest[..16], 16).unwrap_or(0)
        };
        // R3 P1-2 (E3-M1): failure-only recording never runs
        // detection/punishment, so it needs neither the guard
        // semaphore nor the per-token advisory lock. Routing it
        // through them let unauthenticated invalid-token floods
        // occupy the same pool/4 quota as real guard evaluations
        // and hold the response open for the dedup query + insert.
        // The only race given up is dedup exactness: concurrent
        // identical failures may each write a row, which is
        // harmless audit noise. The route additionally bounds
        // in-flight failure recording with its own small quota.
        if failure_only {
            return self.record_subscribe_fetch_locked(meta, true).await;
        }
        let fut: BoxFuture<'_, AppResult<SubscribeGuardOutcome>> =
            Box::pin(self.record_subscribe_fetch_locked(meta, failure_only));
        self.store.with_subscribe_guard_lock(lock_key, fut).await
    }

    async fn record_subscribe_fetch_locked(
        &self,
        meta: SubscribeFetchMeta,
        failure_only: bool,
    ) -> AppResult<SubscribeGuardOutcome> {
        let cfg = load_subscribe_guard_config(&self.settings).await;
        let now = Utc::now();
        let ip = meta
            .ip
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let geo = ip.as_deref().map(lookup_geo);
        let client = describe_subscribe_client(meta.user_agent.as_deref());
        let token_prefix = meta.token.as_deref().and_then(token_log_prefix);
        let user_agent: Option<String> = meta
            .user_agent
            .as_deref()
            .map(|s| s.chars().take(500).collect());
        let allow = |decision: SubscribeGuardDecision| SubscribeGuardOutcome {
            decision,
            abuse_event: None,
        };
        let failure_row = |user_id: Option<i64>, reason: &str| NewSubscribeFetch {
            user_id,
            ip: ip.clone(),
            ip_region: geo.clone(),
            user_agent: user_agent.clone(),
            client: Some(client.clone()),
            token_prefix: token_prefix.clone(),
            success: false,
            failure_reason: Some(reason.to_string()),
        };

        // 1. Authenticate. Note: `find_user_by_token` matches the raw
        // token exactly, so an unvalidated 32-hex token simply finds no
        // user; that is the failure path.
        let Some(token) = meta.token.as_deref().filter(|t| !t.is_empty()) else {
            if !self
                .store
                .has_recent_subscribe_fetch(None, ip.as_deref(), false, cfg.rate_limit_seconds)
                .await?
            {
                self.store
                    .record_subscribe_fetch(&failure_row(None, "token 无效"))
                    .await?;
            }
            return Ok(allow(SubscribeGuardDecision::Allow));
        };
        let Some(user) = self
            .store
            .find_user_by_token(&normalize_token_for_lookup(token))
            .await?
        else {
            if !self
                .store
                .has_recent_subscribe_fetch(None, ip.as_deref(), false, cfg.rate_limit_seconds)
                .await?
            {
                self.store
                    .record_subscribe_fetch(&failure_row(None, "token 无效"))
                    .await?;
            }
            return Ok(allow(SubscribeGuardDecision::Allow));
        };

        // 2. Admin/staff exclusion: nothing is recorded at all.
        if cfg.exclude_admin && (user.is_admin || user.is_staff) {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 3. Banned / expired / quota-exhausted: failure row, no detection.
        if !user_is_subscription_available(&user, now) {
            let reason = if user.banned {
                "账号已封禁"
            } else if user.expired_at.is_some_and(|exp| exp <= now) {
                "订阅已过期"
            } else {
                "流量已用完"
            };
            if !self
                .store
                .has_recent_subscribe_fetch(
                    Some(user.id),
                    ip.as_deref(),
                    false,
                    cfg.rate_limit_seconds,
                )
                .await?
            {
                self.store
                    .record_subscribe_fetch(&failure_row(Some(user.id), reason))
                    .await?;
            }
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // R6 P1-7: failure-only recording stops here for an
        // available user — the pull failed downstream (render), it
        // is neither a success nor a guard failure.
        if failure_only {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 4. Whitelisted IPs are never logged or counted.
        if let Some(ip) = ip.as_deref()
            && subscribe_ip_is_whitelisted(ip, &cfg.ip_whitelist)
        {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 5. 60s same user+IP dedup.
        if self
            .store
            .has_recent_subscribe_fetch(Some(user.id), ip.as_deref(), true, cfg.rate_limit_seconds)
            .await?
        {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 6. Success row.
        self.store
            .record_subscribe_fetch(&NewSubscribeFetch {
                user_id: Some(user.id),
                ip: ip.clone(),
                ip_region: geo.clone(),
                user_agent: user_agent.clone(),
                client: Some(client.clone()),
                token_prefix: token_prefix.clone(),
                success: true,
                failure_reason: None,
            })
            .await?;

        // 7. Detection: distinct IPs in the window.
        let since = now - chrono::Duration::hours(cfg.time_window_hours);
        let stats = self.store.list_subscribe_ip_stats(user.id, since).await?;
        let ips = group_subscribe_ips(&stats, cfg.enable_subnet_grouping, &cfg.ip_whitelist);
        let unique = ips.len() as i64;
        if unique < cfg.max_unique_ips {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 8. 1-hour no-repeat-punishment (DB-backed, survives restarts).
        if self.store.has_recent_subscribe_abuse(user.id, 3600).await? {
            return Ok(allow(SubscribeGuardDecision::Allow));
        }

        // 9. Act per action_mode.
        // Timestamp in the stored ban line is Shanghai wall-clock time.
        let ts = now.with_timezone(&CST).format("%Y-%m-%d %H:%M");
        // R6 E-M3: normalise the action ONCE — an unknown configured
        // value behaves as alert_only AND is recorded as such (the
        // old code stored the raw typo in `action_taken`).
        let (action, action_label, decision, line) = match cfg.action_mode.as_str() {
            "auto_ban" => (
                "auto_ban",
                "已封禁并重置订阅",
                SubscribeGuardDecision::Block,
                format!("[{ts}] {} (IP数: {unique})", cfg.ban_reason),
            ),
            "reset_only" => (
                "reset_only",
                "已重置订阅",
                SubscribeGuardDecision::Block,
                format!("[{ts}] 订阅已重置 - 多IP拉取检测 (IP数: {unique})"),
            ),
            // `alert_only` — and any unknown value (fail-safe: a typo'd
            // config must never ban a user).
            _ => (
                "alert_only",
                "仅告警（未处罚）",
                SubscribeGuardDecision::Allow,
                String::new(),
            ),
        };
        let ip_list = json!(
            ips.iter()
                .map(|s| json!({"ip": s.ip, "region": s.region, "count": s.pull_count}))
                .collect::<Vec<_>>()
        );
        let details = json!({
            "window_hours": cfg.time_window_hours,
            "max_unique_ips": cfg.max_unique_ips,
            "unique_ip_count": unique,
        });
        // R6 E-M3: punishment + abuse record in one transaction.
        self.store
            .punish_and_record_abuse(
                action,
                user.id,
                &random_hex_32(),
                &line,
                &NewSubscribeAbuse {
                    user_id: user.id,
                    unique_ip_count: unique,
                    ip_list,
                    action_taken: action.to_string(),
                    details: Some(details),
                },
            )
            .await?;
        Ok(SubscribeGuardOutcome {
            decision,
            abuse_event: Some(SubscribeAbuseEvent {
                user_id: user.id,
                email: user.email.clone(),
                unique_ip_count: unique,
                window_hours: cfg.time_window_hours,
                action: action_label.to_string(),
                ip_details: ips,
                notify_telegram: cfg.enable_telegram_notify,
            }),
        })
    }

    // =====================================================================
    // Subscription Risk Control — pre-subscription hook (original
    // `Plugin::onSubscribeBefore`). Runs BEFORE `record_subscribe_fetch`
    // (the guard hook); the two share only the resolved client IP and
    // never write to each other's tables.
    // =====================================================================

    /// Runs the burn-expiry check, then the risk evaluation, for one
    /// authenticated subscription pull. Enabled checks propagate errors.
    pub async fn precheck_subscribe_risk(
        &self,
        token: &str,
        ip: Option<String>,
        user_agent: Option<String>,
    ) -> AppResult<RiskPrecheckOutcome> {
        self.precheck_subscribe_request(token, ip, user_agent, false)
            .await
    }

    /// Check the same expiry and denial rules for configuration HEAD requests.
    pub async fn precheck_subscribe_request(
        &self,
        token: &str,
        ip: Option<String>,
        user_agent: Option<String>,
        metadata_only: bool,
    ) -> AppResult<RiskPrecheckOutcome> {
        let cfg = load_subscribe_risk_config(&self.settings).await;
        let now = Utc::now();
        // Audit #14: when every risk sub-feature is off, the precheck is a
        // no-op — return Skipped WITHOUT touching the store, so a store
        // outage cannot be mistaken for "risk off". Any error below this
        // point means an enabled feature's infrastructure failed, so it
        // propagates (fail-closed) instead of failing open.
        if !cfg.ip_limit_enabled
            && !cfg.rate_enabled
            && !cfg.ua_blacklist_enabled
            && !cfg.burn_enabled
        {
            return Ok(RiskPrecheckOutcome::Skipped);
        }
        let Some(user) = self
            .store
            .find_user_by_token(&normalize_token_for_lookup(token))
            .await?
        else {
            return Ok(RiskPrecheckOutcome::Skipped);
        };
        // Admin/staff exclusion: the original hook returns early — no
        // event is written and no burn check runs.
        if cfg.exclude_admin && (user.is_admin || user.is_staff) {
            return Ok(RiskPrecheckOutcome::Skipped);
        }
        // R6 E-M2: banned/expired/quota-exhausted users get no risk
        // event, no burn rotation and consume no IP/rate budget —
        // the normal flow 403s them; risk state is for available
        // subscriptions only (same order as the guard).
        if !user_is_subscription_available(&user, now) {
            return Ok(RiskPrecheckOutcome::Skipped);
        }
        let token_hash = sha256_hex(&user.token);
        // Burn expiry check first (original order). Audit #14: an enabled
        // feature's infrastructure error propagates — failing open here
        // would silently hand out a burned link.
        if cfg.burn_enabled
            && self
                .store
                .rotate_subscribe_risk_if_expired(user.id, &token_hash)
                .await?
        {
            return Ok(RiskPrecheckOutcome::Expired);
        }
        // Evaluate. Audit #14: evaluation errors propagate (fail-closed)
        // instead of allowing the pull with no event row.
        let ua = user_agent.unwrap_or_default();
        let input = RiskEvaluationInput {
            user_id: user.id,
            ip,
            user_agent: truncate_ua(&ua, 2048),
            config: cfg.clone(),
            now,
        };
        let Some(outcome) = self
            .store
            .check_subscribe_request(&input, metadata_only)
            .await?
        else {
            return Ok(RiskPrecheckOutcome::Skipped);
        };
        match outcome.decision {
            RiskDecisionKind::Deny => {
                let status = if outcome.reason == "rate_limit" {
                    429
                } else {
                    403
                };
                Ok(RiskPrecheckOutcome::Deny {
                    reason: outcome.reason,
                    retry_after: outcome.retry_after,
                    status,
                })
            }
            RiskDecisionKind::Allow => {
                let burn = if cfg.burn_enabled {
                    Some((user.id, token_hash, cfg.burn_delay_seconds))
                } else {
                    None
                };
                Ok(RiskPrecheckOutcome::Allow {
                    event_id: outcome.event_id,
                    burn,
                })
            }
        }
    }

    /// R-M4: whether every subscribe-risk sub-feature is off. The route
    /// uses this as the escape hatch for the guard-record fail-closed
    /// 503: when risk is fully off, a guard recording failure degrades
    /// to serving the pull with no anti-sharing record instead of
    /// 503ing every subscription. (The precheck itself already
    /// short-circuits to `Skipped` in this case, so a precheck error
    /// always means an enabled feature's infrastructure failed.)
    pub async fn subscribe_risk_all_disabled(&self) -> AppResult<bool> {
        let cfg = load_subscribe_risk_config(&self.settings).await;
        Ok(!cfg.ip_limit_enabled
            && !cfg.rate_enabled
            && !cfg.ua_blacklist_enabled
            && !cfg.burn_enabled)
    }

    /// Finalises one allow event after the subscription response is known
    /// (original `BurnResponseMiddleware::finalizeEvent`). Best-effort:
    /// failures are only logged.
    pub async fn finalize_subscribe_risk(
        &self,
        event_id: i64,
        successful: bool,
        response_status: i64,
    ) {
        if let Err(err) = self
            .store
            .finalize_subscribe_risk_event(event_id, successful, response_status)
            .await
        {
            tracing::warn!(event_id, error = %err, detail = %err.log_detail(), "Risk event finalisation failed");
        }
    }

    /// Arms the burn countdown after a successful subscription response
    /// (original `BurnService::armAfterSuccess`). Best-effort: failures
    /// are only logged — the next pull can arm it again.
    pub async fn arm_subscribe_risk(&self, user_id: i64, token_hash: &str, delay_seconds: i64) {
        if let Err(err) = self
            .store
            .arm_subscribe_risk_after_success(user_id, token_hash, delay_seconds)
            .await
        {
            tracing::warn!(user_id, error = %err, detail = %err.log_detail(), "Risk burn arming failed");
        }
    }

    /// Resolves dynamic short subscription path segment (`subscribe_path`, default `"s"`).
    pub async fn resolve_subscribe_path(&self) -> AppResult<String> {
        let configured = self.settings.get_opt_string("subscribe_path").await?;
        let cleaned = configured
            .as_deref()
            .map(|s| s.trim().trim_matches('/'))
            .filter(|s| !s.is_empty() && *s != "api/v1/client/subscribe")
            .unwrap_or("s");
        Ok(cleaned.to_string())
    }

    /// Enforces `safe_mode_enable` domain binding on every user-portal HTML
    /// route (M09; originally only `GET /`). Fail-closed: safe_mode on but
    /// `app_url` missing/invalid denies and warns (admin must fix app_url).
    pub async fn is_root_host_allowed(&self, request_host: Option<&str>) -> AppResult<bool> {
        let safe_mode = self.settings.get_bool("safe_mode_enable", false).await?;
        if !safe_mode {
            return Ok(true);
        }
        let Some(app_url) = self
            .settings
            .get_opt_string("app_url")
            .await?
            .filter(|s| !s.trim().is_empty())
        else {
            tracing::warn!(
                "safe_mode_enable 已开启但 app_url 未配置：用户端 HTML 路由已拒绝访问，请在管理端补齐站点域名"
            );
            return Ok(false);
        };
        let Some(config_host) = url::Url::parse(app_url.trim())
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        else {
            tracing::warn!(
                "safe_mode_enable 已开启但 app_url 无效：用户端 HTML 路由已拒绝访问，请在管理端修正站点域名"
            );
            return Ok(false);
        };
        let req_host = request_host.and_then(extract_host_without_port);
        Ok(req_host.is_some_and(|h| h.eq_ignore_ascii_case(&config_host)))
    }

    async fn load_nodes_for_group_uncached(
        store: &dyn ClientStore,
        gid: i64,
    ) -> AppResult<Vec<ResolvedClientNode>> {
        let servers = store.list_available_servers_for_group(gid).await?;
        let mut parent_ids: Vec<i64> = servers.iter().filter_map(|s| s.parent_id).collect();
        parent_ids.sort_unstable();
        parent_ids.dedup();
        let parent_created_map = store.find_servers_created_at(parent_ids).await?;

        let mut out = Vec::with_capacity(servers.len());
        for srv in servers {
            let (port, ports) = resolve_server_port(&srv.port);
            let created_at = srv
                .parent_id
                .and_then(|pid| parent_created_map.get(&pid).copied())
                .unwrap_or_else(|| srv.created_at.timestamp());
            out.push(ResolvedClientNode {
                id: srv.id,
                name: srv.name,
                node_type: srv.server_type,
                host: srv.host,
                port,
                ports,
                created_at,
                tags: srv.tags.0,
                protocol_settings: srv.protocol_settings.0,
            });
        }
        Ok(out)
    }

    async fn resolve_nodes_for_group(
        &self,
        group_id: Option<i64>,
    ) -> AppResult<Vec<ResolvedClientNode>> {
        let Some(gid) = group_id else {
            return Ok(Vec::new());
        };
        if let Some(ref cache) = self.group_nodes_cache {
            let store = Arc::clone(&self.store);
            let cached = cache
                .try_get_with(gid, async move {
                    Self::load_nodes_for_group_uncached(store.as_ref(), gid)
                        .await
                        .map(Arc::new)
                })
                .await
                .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                    Ok(err) => err,
                    Err(shared) => AppError::Internal(anyhow::anyhow!("{shared}")),
                })?;
            // L39: re-roll ranged ports per request — the 5s group cache
            // must not pin every user to the same "random" port.
            let mut nodes = (*cached).clone();
            for node in &mut nodes {
                if let Some(range) = &node.ports {
                    node.port = resolve_server_port(range).0;
                }
            }
            return Ok(nodes);
        }
        Self::load_nodes_for_group_uncached(self.store.as_ref(), gid).await
    }

    async fn load_cached_subscribe_templates(&self) -> AppResult<BTreeMap<String, String>> {
        if let Some(ref cache) = self.templates_cache {
            let store = Arc::clone(&self.store);
            let cached = cache
                .try_get_with(0, async move {
                    store.load_subscribe_templates().await.map(Arc::new)
                })
                .await
                .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                    Ok(err) => err,
                    Err(shared) => AppError::Internal(anyhow::anyhow!("{shared}")),
                })?;
            return Ok((*cached).clone());
        }
        self.store.load_subscribe_templates().await
    }

    /// Lightweight metadata-only subscription context for `HEAD` requests: skips loading plan,
    /// custom templates, and node lists so clients polling `subscription-userinfo` headers do minimal work.
    pub async fn prepare_subscription_head(
        &self,
        raw_token: Option<&str>,
        request_host: Option<&str>,
        request_origin: Option<&str>,
    ) -> AppResult<Option<ClientSubscriptionContext>> {
        self.subscription_context(raw_token, request_host, request_origin, true)
            .await
    }

    /// Loads user subscription metadata & available nodes for `ClientController@subscribe`.
    /// Returns `Ok(None)` when user is banned, expired, or out of quota (`403` empty `text/plain`).
    pub async fn prepare_subscription(
        &self,
        raw_token: Option<&str>,
        request_host: Option<&str>,
        request_origin: Option<&str>,
    ) -> AppResult<Option<ClientSubscriptionContext>> {
        self.subscription_context(raw_token, request_host, request_origin, false)
            .await
    }

    async fn subscription_context(
        &self,
        raw_token: Option<&str>,
        request_host: Option<&str>,
        request_origin: Option<&str>,
        metadata_only: bool,
    ) -> AppResult<Option<ClientSubscriptionContext>> {
        let user = self.authenticate_token(raw_token).await?;
        let now = Utc::now();
        if !user_is_subscription_available(&user, now) {
            return Ok(None);
        }

        let reset_day = if metadata_only {
            None
        } else {
            let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
            let plan = match user.plan_id {
                Some(pid) => self.store.find_plan_by_id(pid).await?,
                None => None,
            };
            calculate_reset_day(&user, plan.as_ref(), system_reset, now)
                .and_then(|d| i32::try_from(d).ok())
        };

        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self
            .settings
            .get_opt_string("app_url")
            .await?
            .filter(|s| !s.trim().is_empty())
            .map(|s| frontend_url(&s));
        let sub_url_setting = self.settings.get_opt_string("subscribe_url").await?;
        let sub_path_setting = self.settings.get_opt_string("subscribe_path").await?;
        // R-L13: see `prepare_subscription_head` — fail closed, no localhost fallback.
        let subscribe_url = build_subscribe_url(
            &user.token,
            sub_url_setting.as_deref(),
            sub_path_setting.as_deref(),
            app_url.as_deref(),
            request_origin,
        )?;

        let subscribe_domain = request_host
            .and_then(extract_host_without_port)
            .or_else(|| {
                app_url
                    .as_deref()
                    .and_then(|u| url::Url::parse(u.trim()).ok())
                    .and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase))
            });

        let (show_info_to_server, show_protocol_to_server, custom_templates, nodes) =
            if metadata_only {
                (false, false, BTreeMap::new(), Vec::new())
            } else {
                let show_info_to_server = self
                    .settings
                    .get_bool("show_info_to_server_enable", false)
                    .await?;
                let show_protocol_to_server = self
                    .settings
                    .get_bool("show_protocol_to_server_enable", false)
                    .await?;

                let custom_templates = self.load_cached_subscribe_templates().await?;
                let nodes = self.resolve_nodes_for_group(user.group_id).await?;

                (
                    show_info_to_server,
                    show_protocol_to_server,
                    custom_templates,
                    nodes,
                )
            };

        Ok(Some(ClientSubscriptionContext {
            user_id: user.id,
            uuid: user.uuid.to_string(),
            token: user.token,
            upload_bytes: user.u,
            download_bytes: user.d,
            total_bytes: user.transfer_enable,
            expired_at: user.expired_at.map(|dt| dt.timestamp()),
            reset_day,
            app_name,
            app_url,
            subscribe_url,
            subscribe_domain,
            show_info_to_server,
            show_protocol_to_server,
            custom_templates,
            nodes,
        }))
    }

    /// Loads `(user_uuid, nodes, custom_app_clash_template)` for `V1\Client\AppController@getConfig`.
    pub async fn prepare_v1_app_config(
        &self,
        raw_token: Option<&str>,
    ) -> AppResult<(String, Vec<ResolvedClientNode>, Option<String>)> {
        let user = self.authenticate_token(raw_token).await?;
        // Round-8 B8-P2-3: same availability gate as v2 -- an
        // unavailable user got 200 + empty nodes and risk/guard
        // finalized as a successful subscription fetch.
        if !user_is_subscription_available(&user, Utc::now()) {
            return Err(AppError::business(403, 403, "token is error"));
        }
        let nodes = self.resolve_nodes_for_group(user.group_id).await?;
        let templates = self.load_cached_subscribe_templates().await?;
        let custom_app_tpl = templates.get("app_clash").cloned();
        Ok((user.uuid.to_string(), nodes, custom_app_tpl))
    }

    /// Builds JSON payload for `V2\Client\AppController@getConfig`.
    /// H03: field-minimal — no payment/withdraw config, no captcha site
    /// keys or score thresholds, no fallback server names: any token
    /// holder could read them, and the app needs none of them here.
    pub async fn get_v2_app_config(&self, raw_token: Option<&str>) -> AppResult<Value> {
        let user = self.authenticate_token(raw_token).await?;
        // Round-7 B7-P2-3: same availability gate as getVersion.
        if !user_is_subscription_available(&user, Utc::now()) {
            return Err(AppError::business(403, 403, "token is error"));
        }

        let app_name = self.settings.get_string("app_name", "XB加速器").await?;
        let app_description = self
            .settings
            .get_string("app_description", "专业的网络加速服务")
            .await?;
        let app_url = frontend_url(
            &self
                .settings
                .get_string("app_url", "https://app.example.com")
                .await?,
        );
        let logo = self
            .settings
            .get_string("logo", "https://example.com/logo.png")
            .await?;
        let version = self.settings.get_string("app_version", "1.0.0").await?;

        let warn_threshold = json_decimal_literal(
            self.settings
                .get_opt_string("app_traffic_warning_threshold")
                .await?
                .as_deref(),
            "0.8",
        );
        let reminder_days = json_array_setting(
            self.settings
                .get_opt_string("app_subscription_reminder_days")
                .await?
                .as_deref(),
            json!([7, 3, 1]),
        );

        let mut cfg = Map::new();
        cfg.insert(
            "app_info".to_string(),
            json!({
                "app_name": app_name,
                "app_description": app_description,
                "app_url": app_url,
                "logo": logo,
                "version": version,
            }),
        );
        cfg.insert(
            "features".to_string(),
            json!({
                "enable_register": self.settings.get_bool("app_enable_register", true).await?,
                "enable_invite_system": self.settings.get_bool("app_enable_invite_system", true).await?,
                "enable_telegram_bot": self.settings.get_bool("telegram_bot_enable", false).await?,
                "enable_ticket_system": self.settings.get_bool("app_enable_ticket_system", true).await?,
                "ticket_must_wait_reply": self.settings.get_bool("ticket_must_wait_reply", false).await?,
                "enable_commission_system": self.settings.get_bool("app_enable_commission_system", true).await?,
                "enable_traffic_log": self.settings.get_bool("app_enable_traffic_log", true).await?,
                "enable_knowledge_base": self.settings.get_bool("app_enable_knowledge_base", true).await?,
                "enable_announcements": self.settings.get_bool("app_enable_announcements", true).await?,
                "enable_auto_renewal": self.settings.get_bool("app_enable_auto_renewal", false).await?,
                "enable_coupon_system": self.settings.get_bool("app_enable_coupon_system", true).await?,
                "enable_speed_test": self.settings.get_bool("app_enable_speed_test", true).await?,
                "enable_server_ping": self.settings.get_bool("app_enable_server_ping", true).await?,
            }),
        );
        cfg.insert(
            "ui_config".to_string(),
            json!({
                "theme": {
                    "primary_color": self.settings.get_string("app_primary_color", "#00C851").await?,
                    "secondary_color": self.settings.get_string("app_secondary_color", "#007E33").await?,
                    "accent_color": self.settings.get_string("app_accent_color", "#FF6B35").await?,
                    "background_color": self.settings.get_string("app_background_color", "#F5F5F5").await?,
                    "text_color": self.settings.get_string("app_text_color", "#333333").await?,
                },
                "home_screen": {
                    "show_speed_test": self.settings.get_bool("app_show_speed_test", true).await?,
                    "show_traffic_chart": self.settings.get_bool("app_show_traffic_chart", true).await?,
                    "show_server_ping": self.settings.get_bool("app_show_server_ping", true).await?,
                    "default_server_sort": self.settings.get_string("app_default_server_sort", "ping").await?,
                    "show_connection_status": self.settings.get_bool("app_show_connection_status", true).await?,
                },
                "server_list": {
                    "show_country_flags": self.settings.get_bool("app_show_country_flags", true).await?,
                    "show_ping_values": self.settings.get_bool("app_show_ping_values", true).await?,
                    "show_traffic_usage": self.settings.get_bool("app_show_traffic_usage", true).await?,
                    "group_by_country": self.settings.get_bool("app_group_by_country", false).await?,
                    "show_server_status": self.settings.get_bool("app_show_server_status", true).await?,
                },
            }),
        );
        cfg.insert(
            "business_rules".to_string(),
            json!({
                "min_password_length": self.settings.get_i64("app_min_password_length", 8).await?,
                "auto_disconnect_after_minutes": self.settings.get_i64("app_auto_disconnect_after_minutes", 60).await?,
                "max_concurrent_connections": self.settings.get_i64("app_max_concurrent_connections", 3).await?,
                "traffic_warning_threshold": warn_threshold,
                "subscription_reminder_days": reminder_days,
                "connection_timeout_seconds": self.settings.get_i64("app_connection_timeout_seconds", 10).await?,
                "health_check_interval_seconds": self.settings.get_i64("app_health_check_interval_seconds", 30).await?,
            }),
        );
        cfg.insert(
            "server_config".to_string(),
            json!({
                "default_kernel": self.settings.get_string("app_default_kernel", "clash").await?,
                "auto_select_fastest": self.settings.get_bool("app_auto_select_fastest", true).await?,
                "enable_auto_switch": self.settings.get_bool("app_enable_auto_switch", true).await?,
                "switch_threshold_ms": self.settings.get_i64("app_switch_threshold_ms", 1000).await?,
            }),
        );
        cfg.insert(
            "security_config".to_string(),
            json!({
                "tos_url": self.settings.get_string("tos_url", "https://example.com/tos").await?,
                "privacy_policy_url": self.settings.get_string("app_privacy_policy_url", "https://example.com/privacy").await?,
                "is_email_verify": i64::from(self.settings.get_bool("email_verify", true).await?),
                "is_invite_force": i64::from(self.settings.get_bool("invite_force", false).await?),
                "email_whitelist_suffix": i64::from(self.settings.get_bool("email_whitelist_suffix", false).await?),
                "is_captcha": i64::from(self.settings.get_bool("captcha_enable", true).await?),
                "captcha_type": self.settings.get_string("captcha_type", "recaptcha").await?,
            }),
        );
        cfg.insert(
            "notification_config".to_string(),
            json!({
                "enable_push_notifications": self.settings.get_bool("app_enable_push_notifications", true).await?,
                "enable_email_notifications": self.settings.get_bool("app_enable_email_notifications", true).await?,
                "enable_sms_notifications": self.settings.get_bool("app_enable_sms_notifications", false).await?,
                "notification_schedule": {
                    "traffic_warning": self.settings.get_bool("app_notification_traffic_warning", true).await?,
                    "subscription_expiry": self.settings.get_bool("app_notification_subscription_expiry", true).await?,
                    "server_maintenance": self.settings.get_bool("app_notification_server_maintenance", true).await?,
                    "promotional_offers": self.settings.get_bool("app_notification_promotional_offers", false).await?,
                },
            }),
        );
        cfg.insert(
            "cache_config".to_string(),
            json!({
                "config_cache_duration": self.settings.get_i64("app_config_cache_duration", 3600).await?,
                "server_list_cache_duration": self.settings.get_i64("app_server_list_cache_duration", 1800).await?,
                "user_info_cache_duration": self.settings.get_i64("app_user_info_cache_duration", 900).await?,
            }),
        );
        // B7-P2-3: hash over config content only -- last_updated
        // changes every call and made config_hash useless for
        // change detection.
        let partial = Value::Object(cfg.clone());
        let serialized = serde_json::to_vec(&partial).unwrap_or_default();
        let config_hash = hex::encode(Md5::digest(&serialized));
        cfg.insert("config_hash".to_string(), Value::String(config_hash));
        cfg.insert("last_updated".to_string(), json!(Utc::now().timestamp()));

        Ok(Value::Object(cfg))
    }

    /// Resolves version info for `V1` & `V2` `AppController@getVersion`.
    pub async fn get_app_version(
        &self,
        raw_token: Option<&str>,
        user_agent: Option<&str>,
    ) -> AppResult<ClientAppVersionResponse> {
        let user = self.authenticate_token(raw_token).await?;
        // R6 E-M7: same availability gate as subscribe/getConfig —
        // a banned/expired/quota-exhausted token must not keep
        // reading version/download metadata. Vague 403, same shape
        // as an invalid token.
        if !user_is_subscription_available(&user, Utc::now()) {
            return Err(AppError::business(403, 403, "token is error"));
        }
        let ua = user_agent.unwrap_or("");

        if ua.contains("tidalab/4.0.0") || ua.contains("tunnelab/4.0.0") {
            if ua.contains("Win64") {
                Ok(ClientAppVersionResponse::Legacy(LegacyAppVersionDto {
                    version: self.settings.get_opt_string("windows_version").await?,
                    download_url: self.settings.get_opt_string("windows_download_url").await?,
                }))
            } else {
                Ok(ClientAppVersionResponse::Legacy(LegacyAppVersionDto {
                    version: self.settings.get_opt_string("macos_version").await?,
                    download_url: self.settings.get_opt_string("macos_download_url").await?,
                }))
            }
        } else {
            Ok(ClientAppVersionResponse::Modern(ModernAppVersionDto {
                windows_version: self.settings.get_opt_string("windows_version").await?,
                windows_download_url: self.settings.get_opt_string("windows_download_url").await?,
                macos_version: self.settings.get_opt_string("macos_version").await?,
                macos_download_url: self.settings.get_opt_string("macos_download_url").await?,
                android_version: self.settings.get_opt_string("android_version").await?,
                android_download_url: self.settings.get_opt_string("android_download_url").await?,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    use crate::settings::SettingStore;
    #[test]
    fn subscription_token_validator_matches_32_hex_chars() {
        assert_eq!(
            validate_subscription_token("0123456789abcdef0123456789ABCDEF").as_deref(),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert!(validate_subscription_token("").is_none());
        assert!(validate_subscription_token("0123456789abcdef").is_none());
        assert!(validate_subscription_token("0123456789abcdef0123456789abcdeg").is_none());
    }

    #[test]
    fn token_log_prefix_never_panics_on_unicode() {
        // C01: byte 8 inside a multi-byte char used to panic (abort).
        assert_eq!(token_log_prefix("aéééééééé").as_deref(), Some("aééééééé"));
        assert_eq!(
            token_log_prefix("0123456789abcdef").as_deref(),
            Some("01234567")
        );
        assert_eq!(token_log_prefix("short"), None);
        assert_eq!(token_log_prefix(""), None);
    }

    #[test]
    fn subscribe_ips_group_ipv6_by_slash64() {
        // M37: privacy rotation inside one /64 is one independent IP.
        let now = Utc::now();
        let stat = |ip: &str| SubscribeIpStat {
            ip: ip.to_string(),
            region: None,
            pull_count: 1,
            last_pull: now,
        };
        let stats = vec![
            stat("2606:54c1:1:cd8::1"),
            stat("2606:54c1:1:cd8:ffff::2"),
            stat("2606:54c1:1:daa::1"),
            stat("203.0.113.7"),
            stat("::ffff:203.0.113.7"),
        ];
        let grouped = group_subscribe_ips(&stats, false, &[]);
        assert_eq!(grouped.len(), 3, "{grouped:?}");
    }

    #[test]
    fn server_port_resolver_handles_static_and_range_ports() {
        let (p_static, r_static) = resolve_server_port("8443");
        assert_eq!(p_static, 8443);
        assert!(r_static.is_none());

        for _ in 0..20 {
            let (picked, range) = resolve_server_port("20000-20010");
            assert!((20000..=20010).contains(&picked));
            assert_eq!(range.as_deref(), Some("20000-20010"));
        }
    }

    #[test]
    fn host_extractor_strips_ports_cleanly() {
        assert_eq!(
            extract_host_without_port("Panel.Example.com:7001").as_deref(),
            Some("panel.example.com")
        );
        assert_eq!(
            extract_host_without_port("[::1]:7001").as_deref(),
            Some("::1")
        );
        assert_eq!(
            extract_host_without_port("sub.example.com").as_deref(),
            Some("sub.example.com")
        );
    }

    #[tokio::test]
    async fn singleflight_try_get_with_coalesces_concurrent_loads_and_head_skips_nodes() {
        use crate::settings::SettingStore;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use uuid::Uuid;

        struct CountingClientStore {
            user: User,
            node_loads: AtomicUsize,
            template_loads: AtomicUsize,
        }

        impl ClientStore for CountingClientStore {
            fn find_user_by_token<'a>(
                &'a self,
                token: &'a str,
            ) -> BoxFuture<'a, AppResult<Option<User>>> {
                let u = (self.user.token == token).then(|| self.user.clone());
                Box::pin(async move { Ok(u) })
            }
            fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
                Box::pin(async { Ok(None) })
            }
            fn list_available_servers_for_group(
                &self,
                _group_id: i64,
            ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
                Box::pin(async move {
                    self.node_loads.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(Vec::new())
                })
            }
            fn find_servers_created_at(
                &self,
                _server_ids: Vec<i64>,
            ) -> BoxFuture<'_, AppResult<HashMap<i64, i64>>> {
                Box::pin(async { Ok(HashMap::new()) })
            }
            fn load_subscribe_templates(
                &self,
            ) -> BoxFuture<'_, AppResult<BTreeMap<String, String>>> {
                Box::pin(async move {
                    self.template_loads.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(BTreeMap::new())
                })
            }
        }

        struct EmptySettings;
        impl SettingStore for EmptySettings {
            fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
                Box::pin(async { Ok(None) })
            }
            fn save_to_cache(
                &self,
                _raw: &HashMap<String, String>,
            ) -> BoxFuture<'_, AppResult<()>> {
                Box::pin(async { Ok(()) })
            }
            fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
                Box::pin(async { Ok(()) })
            }
            fn load_all_from_db(
                &self,
            ) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
                Box::pin(async { Ok(HashMap::new()) })
            }
            fn upsert_entries(
                &self,
                _entries: &[(String, Option<String>)],
            ) -> BoxFuture<'_, AppResult<()>> {
                Box::pin(async { Ok(()) })
            }
            fn delete_entry(&self, _name: &str) -> BoxFuture<'_, AppResult<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let now = Utc::now();
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let user = User {
            id: 1,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "sub@example.com".to_string(),
            password: "hash".to_string(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_auto_check: false,
            commission_balance: 0,
            commission_debt: 0,
            balance_debt: 0,
            t: None,
            u: 100,
            d: 200,
            transfer_enable: 10_000,
            banned: false,
            is_admin: false,
            last_login_at: None,
            is_staff: false,
            last_login_ip: None,
            uuid: Uuid::new_v4(),
            group_id: Some(7),
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            remind_expire: false,
            remind_traffic: false,
            token: token.clone(),
            expired_at: None,
            remarks: None,
            online_count: 0,
            last_online_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            created_at: now,
            updated_at: now,
        };
        let store = Arc::new(CountingClientStore {
            user,
            node_loads: AtomicUsize::new(0),
            template_loads: AtomicUsize::new(0),
        });
        let settings = SettingService::with_store(Arc::new(EmptySettings), Duration::from_secs(60));
        let svc = ClientService::new(settings, store.clone()).with_caches();

        // R-L13: `build_subscribe_url` fails closed when no base is
        // configured, and `EmptySettings` provides none — so the test must
        // supply the request origin, exactly as the route layer does
        // (`resolve_request_origin` derives it from the same Host header).
        // The host/origin pair below is what a real request to this host
        // would carry; `None` here is a combination production never
        // produces for a valid Host.
        let origin = Some("http://sub.example.com");

        // 1. HEAD skips node & template loads completely
        let head_ctx = svc
            .prepare_subscription_head(Some(&token), Some("sub.example.com"), origin)
            .await
            .unwrap()
            .expect("head context");
        assert_eq!(head_ctx.upload_bytes, 100);
        assert_eq!(store.node_loads.load(Ordering::SeqCst), 0);
        assert_eq!(store.template_loads.load(Ordering::SeqCst), 0);

        // 2. 16 concurrent full subscription requests coalesce into 1 node load + 1 template load
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let s = svc.clone();
            let t = token.clone();
            tasks.push(tokio::spawn(async move {
                s.prepare_subscription(Some(&t), Some("sub.example.com"), origin)
                    .await
                    .unwrap()
                    .unwrap()
            }));
        }
        for h in tasks {
            let _ = h.await.unwrap();
        }
        assert_eq!(store.node_loads.load(Ordering::SeqCst), 1);
        assert_eq!(store.template_loads.load(Ordering::SeqCst), 1);
    }

    // --- SubscriptionGuard tests ---

    struct MapSettings {
        map: HashMap<String, String>,
    }

    impl SettingStore for MapSettings {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            let m = self.map.clone();
            Box::pin(async move { Ok(Some(m)) })
        }
        fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            let m = self
                .map
                .iter()
                .map(|(k, v)| (k.clone(), Some(v.clone())))
                .collect();
            Box::pin(async move { Ok(m) })
        }
        fn upsert_entries(
            &self,
            _entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn delete_entry(&self, _name: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// One `v2_subscription_risk_events` row in the fake.
    #[derive(Debug, Clone)]
    #[allow(dead_code)]
    struct FakeRiskEvent {
        id: i64,
        user_id: i64,
        ip: Option<String>,
        decision: String,
        reason: String,
        blocked_until: Option<i64>,
        response_status: Option<i64>,
        created_at: i64,
    }

    /// One `v2_subscription_risk_burns` row in the fake.
    #[derive(Debug, Clone)]
    #[allow(dead_code)]
    struct FakeRiskBurn {
        token_hash: String,
        first_success_at: i64,
        expires_at: i64,
        rotated_at: Option<i64>,
        cancelled_at: Option<i64>,
    }

    struct GuardTestStore {
        user: std::sync::Mutex<User>,
        logs: std::sync::Mutex<Vec<NewSubscribeFetch>>,
        abuse: std::sync::Mutex<Option<NewSubscribeAbuse>>,
        risk_events: std::sync::Mutex<Vec<FakeRiskEvent>>,
        risk_blocks: std::sync::Mutex<HashMap<(i64, String), i64>>,
        risk_burns: std::sync::Mutex<HashMap<i64, FakeRiskBurn>>,
        risk_next_event_id: std::sync::Mutex<i64>,
        /// Audit #14 test hooks: when set, the corresponding store call
        /// fails with an infrastructure error.
        fail_user_lookup: std::sync::Mutex<bool>,
        fail_risk_evaluation: std::sync::Mutex<bool>,
    }

    impl GuardTestStore {
        fn new(user: User) -> Self {
            Self {
                user: std::sync::Mutex::new(user),
                logs: std::sync::Mutex::new(Vec::new()),
                abuse: std::sync::Mutex::new(None),
                risk_events: std::sync::Mutex::new(Vec::new()),
                risk_blocks: std::sync::Mutex::new(HashMap::new()),
                risk_burns: std::sync::Mutex::new(HashMap::new()),
                risk_next_event_id: std::sync::Mutex::new(0),
                fail_user_lookup: std::sync::Mutex::new(false),
                fail_risk_evaluation: std::sync::Mutex::new(false),
            }
        }
        fn log_count(&self) -> usize {
            self.logs.lock().unwrap().len()
        }
        fn success_count(&self) -> usize {
            self.logs
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.success)
                .count()
        }
        fn current_token(&self) -> String {
            self.user.lock().unwrap().token.clone()
        }
        fn is_banned(&self) -> bool {
            self.user.lock().unwrap().banned
        }
        fn remarks(&self) -> Option<String> {
            self.user.lock().unwrap().remarks.clone()
        }
        fn abuse_row(&self) -> Option<NewSubscribeAbuse> {
            self.abuse.lock().unwrap().clone()
        }
        fn risk_events(&self) -> Vec<FakeRiskEvent> {
            self.risk_events.lock().unwrap().clone()
        }
        fn risk_burn(&self, user_id: i64) -> Option<FakeRiskBurn> {
            self.risk_burns.lock().unwrap().get(&user_id).cloned()
        }
        /// Test-only: force a burn row's expiry (simulates time passing).
        fn set_burn_expires_at(&self, user_id: i64, expires_at: i64) {
            if let Some(b) = self.risk_burns.lock().unwrap().get_mut(&user_id) {
                b.expires_at = expires_at;
            }
        }
    }

    impl ClientStore for GuardTestStore {
        fn find_user_by_token<'a>(
            &'a self,
            token: &'a str,
        ) -> BoxFuture<'a, AppResult<Option<User>>> {
            if *self.fail_user_lookup.lock().unwrap() {
                return Box::pin(async { Err(AppError::Internal(anyhow::anyhow!("db down"))) });
            }
            let u = self.user.lock().unwrap().clone();
            let found = (u.token == token).then_some(u);
            Box::pin(async move { Ok(found) })
        }
        fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
            Box::pin(async { Ok(None) })
        }
        fn list_available_servers_for_group(
            &self,
            _group_id: i64,
        ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn find_servers_created_at(
            &self,
            _server_ids: Vec<i64>,
        ) -> BoxFuture<'_, AppResult<HashMap<i64, i64>>> {
            Box::pin(async { Ok(HashMap::new()) })
        }
        fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<BTreeMap<String, String>>> {
            Box::pin(async { Ok(BTreeMap::new()) })
        }
        fn record_subscribe_fetch(
            &self,
            entry: &NewSubscribeFetch,
        ) -> BoxFuture<'_, AppResult<()>> {
            self.logs.lock().unwrap().push(entry.clone());
            Box::pin(async { Ok(()) })
        }
        fn has_recent_subscribe_fetch(
            &self,
            user_id: Option<i64>,
            ip: Option<&str>,
            success: bool,
            _within_secs: i64,
        ) -> BoxFuture<'_, AppResult<bool>> {
            // In-memory logs carry no timestamps; any matching row counts
            // as recent (tests run within seconds of the insert).
            let found = self
                .logs
                .lock()
                .unwrap()
                .iter()
                .any(|l| l.user_id == user_id && l.ip.as_deref() == ip && l.success == success);
            Box::pin(async move { Ok(found) })
        }
        fn list_subscribe_ip_stats(
            &self,
            user_id: i64,
            _since: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<Vec<SubscribeIpStat>>> {
            let now = Utc::now();
            let mut by_ip: HashMap<String, (Option<String>, i64)> = HashMap::new();
            for l in self
                .logs
                .lock()
                .unwrap()
                .iter()
                .filter(|l| l.user_id == Some(user_id) && l.success)
            {
                // R6: NULL-ip success rows never enter IP stats.
                let Some(ip) = l.ip.clone() else { continue };
                let entry = by_ip.entry(ip).or_insert((l.ip_region.clone(), 0));
                entry.1 += 1;
            }
            let mut stats: Vec<SubscribeIpStat> = by_ip
                .into_iter()
                .map(|(ip, (region, pull_count))| SubscribeIpStat {
                    ip,
                    region,
                    pull_count,
                    last_pull: now,
                })
                .collect();
            stats.sort_by_key(|a| std::cmp::Reverse(a.pull_count));
            Box::pin(async move { Ok(stats) })
        }
        fn has_recent_subscribe_abuse(
            &self,
            user_id: i64,
            _within_secs: i64,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let found = self
                .abuse
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|a| a.user_id == user_id);
            Box::pin(async move { Ok(found) })
        }
        fn upsert_subscribe_abuse(&self, row: &NewSubscribeAbuse) -> BoxFuture<'_, AppResult<()>> {
            *self.abuse.lock().unwrap() = Some(row.clone());
            Box::pin(async { Ok(()) })
        }
        fn ban_and_reset_subscribe(
            &self,
            user_id: i64,
            new_token: &str,
            remarks_line: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let mut u = self.user.lock().unwrap();
            if u.id != user_id {
                return Box::pin(async { Ok(false) });
            }
            u.banned = true;
            u.token = new_token.to_string();
            u.remarks = Some(match &u.remarks {
                Some(r) if !r.is_empty() => format!("{r}\n{remarks_line}"),
                _ => remarks_line.to_string(),
            });
            Box::pin(async { Ok(true) })
        }
        fn reset_subscribe_token(
            &self,
            user_id: i64,
            new_token: &str,
            remarks_line: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let mut u = self.user.lock().unwrap();
            if u.id != user_id {
                return Box::pin(async { Ok(false) });
            }
            u.token = new_token.to_string();
            u.remarks = Some(match &u.remarks {
                Some(r) if !r.is_empty() => format!("{r}\n{remarks_line}"),
                _ => remarks_line.to_string(),
            });
            Box::pin(async { Ok(true) })
        }
        fn evaluate_subscribe_risk(
            &self,
            input: &RiskEvaluationInput,
        ) -> BoxFuture<'_, AppResult<RiskEvaluation>> {
            if *self.fail_risk_evaluation.lock().unwrap() {
                return Box::pin(async { Err(AppError::Internal(anyhow::anyhow!("db down"))) });
            }
            let input = input.clone();
            Box::pin(async move {
                if self.user.lock().unwrap().id != input.user_id {
                    return Err(AppError::Internal(anyhow::anyhow!(
                        "Subscription user no longer exists"
                    )));
                }
                let now_s = input.now.timestamp();
                let cfg = &input.config;
                let ip_block_until = if cfg.ip_limit_enabled
                    && cfg.ip_action == "deny"
                    && cfg.ip_block_seconds > 0
                {
                    self.risk_blocks
                        .lock()
                        .unwrap()
                        .get(&(input.user_id, "ip_limit".to_string()))
                        .copied()
                } else {
                    None
                };
                let rate_block_until = if cfg.rate_enabled
                    && cfg.rate_action == "deny"
                    && cfg.rate_block_seconds > 0
                {
                    self.risk_blocks
                        .lock()
                        .unwrap()
                        .get(&(input.user_id, "rate_limit".to_string()))
                        .copied()
                } else {
                    None
                };
                let ip_window = SubscribeRiskConfig::bounded(cfg.ip_window_seconds, 60, 604800);
                let mut ip_start = now_s - ip_window;
                if let Some(until) = ip_block_until {
                    ip_start = ip_start.max(until);
                }
                let rate_window =
                    SubscribeRiskConfig::bounded(cfg.rate_window_seconds, 60, 2592000);
                let mut rate_start = now_s - rate_window;
                if let Some(until) = rate_block_until {
                    rate_start = rate_start.max(until);
                }
                let events = self.risk_events.lock().unwrap();
                let (ip_distinct, ip_seen) = if input.ip.is_some() && cfg.ip_limit_enabled {
                    // R6 E-M1: same /64 grouping as production.
                    let mut ips = std::collections::HashSet::new();
                    let mut seen = false;
                    let current_key = input
                        .ip
                        .as_deref()
                        .map(|ip| subscribe_ip_group_key(ip, false));
                    for e in events.iter().filter(|e| {
                        e.user_id == input.user_id
                            && e.decision == "allow"
                            && e.created_at >= ip_start
                    }) {
                        if let Some(ip) = e.ip.as_deref() {
                            let key = subscribe_ip_group_key(ip, false);
                            if Some(&key) == current_key.as_ref() {
                                seen = true;
                            }
                            ips.insert(key);
                        }
                    }
                    (ips.len() as i64, seen)
                } else {
                    (0, false)
                };
                let (rate_count, rate_oldest) = if cfg.rate_enabled {
                    let mut count = 0_i64;
                    let mut oldest: Option<i64> = None;
                    for e in events.iter().filter(|e| {
                        e.user_id == input.user_id
                            && e.decision == "allow"
                            && e.created_at >= rate_start
                    }) {
                        count += 1;
                        oldest = Some(oldest.map_or(e.created_at, |o| o.min(e.created_at)));
                    }
                    (count, oldest)
                } else {
                    (0, None)
                };
                drop(events);
                let decision = decide_subscribe_risk(
                    cfg,
                    input.ip.as_deref(),
                    &input.user_agent,
                    now_s,
                    &RiskDecideInputs {
                        ip_block_until,
                        rate_block_until,
                        ip_distinct,
                        ip_seen,
                        rate_count,
                        rate_oldest,
                        rate_window_seconds: rate_window,
                    },
                );
                let mut next_id = self.risk_next_event_id.lock().unwrap();
                *next_id += 1;
                let event_id = *next_id;
                drop(next_id);
                self.risk_events.lock().unwrap().push(FakeRiskEvent {
                    id: event_id,
                    user_id: input.user_id,
                    ip: input.ip.clone(),
                    decision: match decision.decision {
                        RiskDecisionKind::Deny => "deny".to_string(),
                        RiskDecisionKind::Allow => "allow".to_string(),
                    },
                    reason: decision.reason.to_string(),
                    blocked_until: decision.blocked_until,
                    response_status: match decision.decision {
                        RiskDecisionKind::Deny => Some(if decision.reason == "rate_limit" {
                            429
                        } else {
                            403
                        }),
                        RiskDecisionKind::Allow => None,
                    },
                    created_at: now_s,
                });
                if let Some((rule, until)) = decision.save_block {
                    self.risk_blocks
                        .lock()
                        .unwrap()
                        .insert((input.user_id, rule.to_string()), until);
                }
                Ok(RiskEvaluation {
                    ip: input.ip,
                    decision: decision.decision,
                    reason: decision.reason,
                    retry_after: decision.retry_after,
                    blocked_until: decision.blocked_until,
                    event_id,
                })
            })
        }
        fn finalize_subscribe_risk_event(
            &self,
            event_id: i64,
            successful: bool,
            response_status: i64,
        ) -> BoxFuture<'_, AppResult<()>> {
            if let Some(e) = self
                .risk_events
                .lock()
                .unwrap()
                .iter_mut()
                .find(|e| e.id == event_id)
            {
                if successful {
                    e.response_status = Some(response_status);
                } else {
                    e.decision = "failed".to_string();
                    e.reason = "subscription_failed".to_string();
                    e.response_status = Some(response_status);
                }
            }
            Box::pin(async { Ok(()) })
        }
        fn rotate_subscribe_risk_if_expired(
            &self,
            user_id: i64,
            expected_token_hash: &str,
        ) -> BoxFuture<'_, AppResult<bool>> {
            let expected = expected_token_hash.to_string();
            Box::pin(async move {
                let now_s = Utc::now().timestamp();
                let mut user = self.user.lock().unwrap();
                if user.id != user_id {
                    return Ok(true);
                }
                if sha256_hex(&user.token) != expected {
                    let mut burns = self.risk_burns.lock().unwrap();
                    if let Some(b) = burns.get_mut(&user_id)
                        && b.rotated_at.is_none()
                        && b.cancelled_at.is_none()
                        && b.token_hash == expected
                    {
                        b.cancelled_at = Some(now_s);
                    }
                    return Ok(true);
                }
                let mut burns = self.risk_burns.lock().unwrap();
                let Some(burn) = burns.get_mut(&user_id) else {
                    return Ok(false);
                };
                if burn.rotated_at.is_some() || burn.cancelled_at.is_some() {
                    return Ok(false);
                }
                if burn.token_hash != expected {
                    burn.cancelled_at = Some(now_s);
                    return Ok(false);
                }
                if burn.expires_at > now_s {
                    return Ok(false);
                }
                user.token = random_hex_32();
                burn.rotated_at = Some(now_s);
                Ok(true)
            })
        }
        fn arm_subscribe_risk_after_success(
            &self,
            user_id: i64,
            expected_token_hash: &str,
            delay_seconds: i64,
        ) -> BoxFuture<'_, AppResult<()>> {
            let expected = expected_token_hash.to_string();
            Box::pin(async move {
                let now_s = Utc::now().timestamp();
                let user = self.user.lock().unwrap();
                if user.id != user_id || sha256_hex(&user.token) != expected {
                    return Ok(());
                }
                let mut burns = self.risk_burns.lock().unwrap();
                if burns.get(&user_id).map(|b| b.token_hash.as_str()) == Some(expected.as_str()) {
                    return Ok(());
                }
                burns.insert(
                    user_id,
                    FakeRiskBurn {
                        token_hash: expected,
                        first_success_at: now_s,
                        expires_at: now_s + delay_seconds.clamp(1, 2592000),
                        rotated_at: None,
                        cancelled_at: None,
                    },
                );
                Ok(())
            })
        }
        fn cancel_subscribe_risk_burn(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async move {
                let now_s = Utc::now().timestamp();
                let mut burns = self.risk_burns.lock().unwrap();
                let Some(b) = burns.get_mut(&user_id) else {
                    return Ok(false);
                };
                if b.rotated_at.is_some() || b.cancelled_at.is_some() {
                    return Ok(false);
                }
                b.cancelled_at = Some(now_s);
                Ok(true)
            })
        }
    }

    fn guard_test_user() -> User {
        let now = Utc::now();
        User {
            id: 1,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "guard@example.com".to_string(),
            password: "hash".to_string(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_auto_check: false,
            commission_balance: 0,
            commission_debt: 0,
            balance_debt: 0,
            t: None,
            u: 100,
            d: 200,
            transfer_enable: 10_000,
            banned: false,
            is_admin: false,
            last_login_at: None,
            is_staff: false,
            last_login_ip: None,
            uuid: Uuid::new_v4(),
            group_id: Some(7),
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            remind_expire: false,
            remind_traffic: false,
            token: "0123456789abcdef0123456789abcdef".to_string(),
            expired_at: None,
            remarks: None,
            online_count: 0,
            last_online_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            created_at: now,
            updated_at: now,
        }
    }

    fn guard_service(
        store: Arc<GuardTestStore>,
        settings: HashMap<String, String>,
    ) -> ClientService {
        let svc_settings = SettingService::with_store(
            Arc::new(MapSettings { map: settings }),
            Duration::from_secs(60),
        );
        ClientService::new(svc_settings, store)
    }

    fn fetch_meta(token: &str, ip: &str) -> SubscribeFetchMeta {
        SubscribeFetchMeta {
            token: Some(token.to_string()),
            ip: Some(ip.to_string()),
            user_agent: Some("ClashMeta/1.18.0".to_string()),
        }
    }

    #[tokio::test]
    async fn subscribe_guard_config_defaults() {
        let settings = SettingService::with_store(
            Arc::new(MapSettings {
                map: HashMap::new(),
            }),
            Duration::from_secs(60),
        );
        let cfg = load_subscribe_guard_config(&settings).await;
        assert_eq!(cfg, SubscribeGuardConfig::default());
        assert_eq!(cfg.max_unique_ips, 5);
        assert_eq!(cfg.time_window_hours, 24);
        // Fork default deliberately deviates from the original
        // plugin's `auto_ban`: standing decision 2026-12-08 is
        // alert-only; an admin must opt into `auto_ban` explicitly.
        assert_eq!(cfg.action_mode, "alert_only");
        assert!(!cfg.enable_subnet_grouping);
        assert!(cfg.ip_whitelist.is_empty());
        assert!(cfg.enable_telegram_notify);
        assert_eq!(cfg.rate_limit_seconds, 60);
        assert_eq!(cfg.log_retention_days, 30);
        assert!(cfg.exclude_admin);
    }

    #[test]
    fn subscribe_guard_subnet_grouping_and_whitelist() {
        let stats = vec![
            SubscribeIpStat {
                ip: "203.0.113.1".to_string(),
                region: Some("中国 广东省 深圳市".to_string()),
                pull_count: 2,
                last_pull: Utc::now(),
            },
            SubscribeIpStat {
                ip: "203.0.113.2".to_string(),
                region: Some("中国 广东省 深圳市".to_string()),
                pull_count: 1,
                last_pull: Utc::now(),
            },
            SubscribeIpStat {
                ip: "198.51.100.9".to_string(),
                region: None,
                pull_count: 1,
                last_pull: Utc::now(),
            },
        ];
        // No grouping, no whitelist: 3 independent IPs.
        assert_eq!(group_subscribe_ips(&stats, false, &[]).len(), 3);
        // /24 grouping: 203.0.113.1 + .2 collapse into one.
        let grouped = group_subscribe_ips(&stats, true, &[]);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].pull_count, 3);
        // Whitelist removes the /24 entirely.
        let whitelisted = group_subscribe_ips(&stats, false, &["203.0.113.0/24".to_string()]);
        assert_eq!(whitelisted.len(), 1);
        assert_eq!(whitelisted[0].ip, "198.51.100.9");
        assert!(subscribe_ip_is_whitelisted(
            "203.0.113.200",
            &["203.0.113.0/24".to_string()]
        ));
        assert!(!subscribe_ip_is_whitelisted(
            "198.51.100.9",
            &["203.0.113.0/24".to_string()]
        ));
        assert!(subscribe_ip_is_whitelisted(
            "198.51.100.9",
            &["198.51.100.9".to_string()]
        ));
    }

    #[tokio::test]
    async fn subscribe_guard_threshold_five_ips_triggers_block_four_does_not() {
        // Explicit `auto_ban`: this test exercises the auto-ban path;
        // the fork default is `alert_only` (see the defaults test).
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "auto_ban".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        for i in 1..=4 {
            let out = svc
                .record_subscribe_fetch(fetch_meta(&token, &format!("203.0.113.{i}")))
                .await
                .unwrap();
            assert_eq!(out.decision, SubscribeGuardDecision::Allow);
            assert!(out.abuse_event.is_none());
        }
        assert_eq!(store.success_count(), 4);
        assert!(store.abuse_row().is_none());

        let out = svc
            .record_subscribe_fetch(fetch_meta(&token, "203.0.113.5"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Block);
        let event = out.abuse_event.expect("abuse event");
        assert_eq!(event.unique_ip_count, 5);
        assert_eq!(event.user_id, 1);
        assert_eq!(event.email, "guard@example.com");
        assert_eq!(event.ip_details.len(), 5);
        assert!(store.is_banned());
        assert_ne!(store.current_token(), token);
        let remarks = store.remarks().expect("remarks");
        assert!(remarks.contains("订阅共享滥用"));
        assert!(remarks.contains("IP数: 5"));
        let abuse = store.abuse_row().expect("abuse row");
        assert_eq!(abuse.unique_ip_count, 5);
        assert_eq!(abuse.action_taken, "auto_ban");
    }

    #[tokio::test]
    async fn subscribe_guard_sixty_second_dedup() {
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), HashMap::new());
        let token = store.current_token();
        for _ in 0..3 {
            let out = svc
                .record_subscribe_fetch(fetch_meta(&token, "203.0.113.9"))
                .await
                .unwrap();
            assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        }
        assert_eq!(store.success_count(), 1);
    }

    #[tokio::test]
    async fn subscribe_guard_invalid_token_logs_failure() {
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), HashMap::new());
        let out = svc
            .record_subscribe_fetch(fetch_meta(
                "deadbeefdeadbeefdeadbeefdeadbeef",
                "203.0.113.9",
            ))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        assert_eq!(store.log_count(), 1);
        assert_eq!(store.success_count(), 0);
        let row = store.logs.lock().unwrap().first().unwrap().clone();
        assert!(row.user_id.is_none());
        assert_eq!(row.failure_reason.as_deref(), Some("token 无效"));
        assert_eq!(row.client.as_deref(), Some("Clash Meta 1.18.0"));
        assert_eq!(row.token_prefix.as_deref(), Some("deadbeef"));
    }

    #[tokio::test]
    async fn subscribe_guard_banned_user_fetch_is_rejected() {
        // Explicit `auto_ban`: the ban + token rotation below is the
        // auto-ban path; the fork default is `alert_only`.
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "auto_ban".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let old_token = store.current_token();
        for i in 1..=5 {
            svc.record_subscribe_fetch(fetch_meta(&old_token, &format!("203.0.113.{i}")))
                .await
                .unwrap();
        }
        assert!(store.is_banned());
        let new_token = store.current_token();
        // Old token no longer authenticates (prepare errors 403 — the API
        // layer turns that into a 403 response); the new token belongs to a
        // banned user, so prepare returns None (also a 403 in the API layer).
        let origin = Some("http://sub.example.com");
        let old_res = svc
            .prepare_subscription(Some(&old_token), Some("sub.example.com"), origin)
            .await;
        assert!(old_res.is_err(), "old token must be rejected");
        assert!(
            svc.prepare_subscription(Some(&new_token), Some("sub.example.com"), origin)
                .await
                .unwrap()
                .is_none(),
            "banned user must get no subscription"
        );
        // And the guard records the banned fetch as a failure, not a success.
        let out = svc
            .record_subscribe_fetch(fetch_meta(&new_token, "203.0.113.9"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        let row = store.logs.lock().unwrap().last().unwrap().clone();
        assert!(!row.success);
        assert_eq!(row.failure_reason.as_deref(), Some("账号已封禁"));
    }

    #[tokio::test]
    async fn subscribe_guard_alert_only_never_bans_and_no_repeat_punishment() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "alert_only".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let mut events = 0;
        for i in 1..=6 {
            let out = svc
                .record_subscribe_fetch(fetch_meta(&token, &format!("203.0.113.{i}")))
                .await
                .unwrap();
            // alert_only never blocks, and never bans.
            assert_eq!(out.decision, SubscribeGuardDecision::Allow);
            if out.abuse_event.is_some() {
                events += 1;
            }
        }
        assert_eq!(events, 1, "only the first trigger raises an event");
        assert!(!store.is_banned());
        assert_eq!(store.current_token(), token);
        // The abuse row keeps the first trigger's count (no re-punishment
        // within the hour).
        assert_eq!(store.abuse_row().unwrap().unique_ip_count, 5);
    }

    #[tokio::test]
    async fn subscribe_guard_reset_only_resets_token_and_blocks() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "reset_only".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        for i in 1..=4 {
            svc.record_subscribe_fetch(fetch_meta(&token, &format!("203.0.113.{i}")))
                .await
                .unwrap();
        }
        let out = svc
            .record_subscribe_fetch(fetch_meta(&token, "203.0.113.5"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Block);
        assert!(!store.is_banned());
        assert_ne!(store.current_token(), token);
        assert!(store.remarks().unwrap().contains("订阅已重置"));
    }

    #[tokio::test]
    async fn subscribe_guard_whitelist_is_never_logged_or_counted() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "auto_ban".to_string(),
        );
        settings.insert(
            "subscribe_guard_ip_whitelist".to_string(),
            "203.0.113.9".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        // Whitelisted IP: nothing recorded at all.
        svc.record_subscribe_fetch(fetch_meta(&token, "203.0.113.9"))
            .await
            .unwrap();
        assert_eq!(store.log_count(), 0);
        for i in 1..=4 {
            svc.record_subscribe_fetch(fetch_meta(&token, &format!("198.51.100.{i}")))
                .await
                .unwrap();
        }
        assert_eq!(store.success_count(), 4);
        assert!(store.abuse_row().is_none());
        let out = svc
            .record_subscribe_fetch(fetch_meta(&token, "198.51.100.5"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Block);
        assert_eq!(store.success_count(), 5);
    }

    #[tokio::test]
    async fn subscribe_guard_admin_accounts_are_excluded() {
        let mut user = guard_test_user();
        user.is_admin = true;
        let store = Arc::new(GuardTestStore::new(user));
        let svc = guard_service(store.clone(), HashMap::new());
        let token = store.current_token();
        let out = svc
            .record_subscribe_fetch(fetch_meta(&token, "203.0.113.9"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        assert_eq!(store.log_count(), 0);
    }

    #[tokio::test]
    async fn subscribe_guard_subnet_grouping_counts_slash24_as_one() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_guard_action_mode".to_string(),
            "auto_ban".to_string(),
        );
        settings.insert(
            "subscribe_guard_enable_subnet_grouping".to_string(),
            "true".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        // Five IPs in one /24 count as a single independent IP.
        for i in 1..=5 {
            let out = svc
                .record_subscribe_fetch(fetch_meta(&token, &format!("203.0.113.{i}")))
                .await
                .unwrap();
            assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        }
        assert!(store.abuse_row().is_none());
        // Three more /24s make four groups; one more makes five -> trigger.
        for i in 1..=3 {
            let out = svc
                .record_subscribe_fetch(fetch_meta(&token, &format!("198.51.10{i}.9")))
                .await
                .unwrap();
            assert_eq!(out.decision, SubscribeGuardDecision::Allow);
        }
        let out = svc
            .record_subscribe_fetch(fetch_meta(&token, "192.0.2.9"))
            .await
            .unwrap();
        assert_eq!(out.decision, SubscribeGuardDecision::Block);
        assert_eq!(out.abuse_event.unwrap().unique_ip_count, 5);
    }

    // --- Subscription Risk Control (original plugin defaults) ---

    fn risk_precheck<'a>(
        svc: &'a ClientService,
        token: &'a str,
        ip: &'a str,
        ua: &'a str,
    ) -> impl std::future::Future<Output = AppResult<RiskPrecheckOutcome>> + 'a {
        svc.precheck_subscribe_risk(token, Some(ip.to_string()), Some(ua.to_string()))
    }

    #[tokio::test]
    async fn subscribe_risk_config_defaults_are_alert_only() {
        let svc_settings = SettingService::with_store(
            Arc::new(MapSettings {
                map: HashMap::new(),
            }),
            Duration::from_secs(60),
        );
        let cfg = load_subscribe_risk_config(&svc_settings).await;
        assert!(cfg.ip_limit_enabled);
        assert_eq!(cfg.max_unique_ips, 3);
        assert_eq!(cfg.ip_window_seconds, 600);
        assert_eq!(cfg.ip_block_seconds, 0);
        assert_eq!(cfg.ip_action, "alert_only");
        assert!(!cfg.rate_enabled);
        assert_eq!(cfg.max_pulls, 10);
        assert_eq!(cfg.rate_window_seconds, 86400);
        assert_eq!(cfg.rate_block_seconds, 0);
        assert_eq!(cfg.rate_action, "alert_only");
        assert!(!cfg.ua_blacklist_enabled);
        assert!(cfg.ua_blacklist.is_empty());
        assert_eq!(cfg.ua_action, "alert_only");
        assert!(!cfg.burn_enabled);
        assert_eq!(cfg.burn_delay_seconds, 3600);
        assert!(cfg.exclude_admin);
    }

    #[tokio::test]
    async fn subscribe_risk_ip_limit_blocks_fourth_new_ip_when_deny_selected() {
        // M36: deny is explicit opt-in; the default is alert_only.
        let mut settings = HashMap::new();
        settings.insert("subscribe_risk_ip_action".to_string(), "deny".to_string());
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        // Three distinct IPs in the 600s window: all allowed.
        for i in 1..=3 {
            let out = risk_precheck(&svc, &token, &format!("203.0.113.{i}"), "ClashMeta/1.18.0")
                .await
                .unwrap();
            assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }), "{out:?}");
        }
        // The 4th NEW IP is denied with 403.
        let out = risk_precheck(&svc, &token, "203.0.113.4", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(
            matches!(
                out,
                RiskPrecheckOutcome::Deny {
                    reason: "ip_limit",
                    status: 403,
                    ..
                }
            ),
            "{out:?}"
        );
        // Every evaluated pull writes an event (3 allow + 1 deny).
        assert_eq!(store.risk_events().len(), 4);
        assert_eq!(
            store
                .risk_events()
                .iter()
                .filter(|e| e.decision == "deny")
                .count(),
            1
        );
        // A repeat pull from an already-seen IP is still allowed.
        let out = risk_precheck(&svc, &token, "203.0.113.2", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }), "{out:?}");
    }

    #[tokio::test]
    async fn subscribe_risk_ua_blacklist_deny_and_alert_only() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            "true".to_string(),
        );
        settings.insert(
            "subscribe_risk_ua_blacklist".to_string(),
            "# comment
badbot
python-requests"
                .to_string(),
        );
        settings.insert("subscribe_risk_ua_action".to_string(), "deny".to_string());
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.9", "BadBot/1.0")
            .await
            .unwrap();
        assert!(
            matches!(
                out,
                RiskPrecheckOutcome::Deny {
                    reason: "ua_blacklist",
                    status: 403,
                    ..
                }
            ),
            "{out:?}"
        );
        assert_eq!(store.risk_events()[0].reason, "ua_blacklist");

        // alert_only: allowed, but the event carries the alert reason.
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            "true".to_string(),
        );
        settings.insert(
            "subscribe_risk_ua_blacklist".to_string(),
            "badbot".to_string(),
        );
        settings.insert(
            "subscribe_risk_ua_action".to_string(),
            "alert_only".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.9", "BadBot/1.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }), "{out:?}");
        assert_eq!(store.risk_events()[0].reason, "ua_blacklist");
    }

    #[tokio::test]
    async fn subscribe_risk_rate_limit_denies_429_with_retry_after() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_rate_enabled".to_string(),
            "true".to_string(),
        );
        settings.insert("subscribe_risk_max_pulls".to_string(), "3".to_string());
        settings.insert("subscribe_risk_rate_action".to_string(), "deny".to_string());
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        for _ in 0..3 {
            let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
                .await
                .unwrap();
            assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }), "{out:?}");
        }
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        match out {
            RiskPrecheckOutcome::Deny {
                reason,
                retry_after,
                status,
            } => {
                assert_eq!(reason, "rate_limit");
                assert_eq!(status, 429);
                // Sliding window: oldest + 86400 - now ≈ 86400 (all pulls
                // just happened, so retry_after is close to the window).
                let retry_after = retry_after.unwrap();
                assert!(retry_after > 86000 && retry_after <= 86400, "{retry_after}");
            }
            other => panic!("expected rate_limit deny, got {other:?}"),
        }
    }

    // --- Audit #14: "not enabled" vs "infrastructure error" ---

    #[tokio::test]
    async fn subscribe_risk_precheck_skips_store_when_all_features_off() {
        // Every sub-feature off: the precheck is a no-op that never touches
        // the store — even a store that would fail every call yields Skipped.
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_ip_limit_enabled".to_string(),
            "false".to_string(),
        );
        settings.insert(
            "subscribe_risk_rate_enabled".to_string(),
            "false".to_string(),
        );
        settings.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            "false".to_string(),
        );
        settings.insert(
            "subscribe_risk_burn_enabled".to_string(),
            "false".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        *store.fail_user_lookup.lock().unwrap() = true;
        *store.fail_risk_evaluation.lock().unwrap() = true;
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0").await;
        assert!(matches!(out, Ok(RiskPrecheckOutcome::Skipped)), "{out:?}");
    }

    #[tokio::test]
    async fn subscribe_risk_all_disabled_reports_feature_state() {
        // R-M4: the route's escape hatch reads exactly the same four
        // flags the precheck short-circuits on.
        let mut off = HashMap::new();
        off.insert(
            "subscribe_risk_ip_limit_enabled".to_string(),
            "false".to_string(),
        );
        off.insert(
            "subscribe_risk_rate_enabled".to_string(),
            "false".to_string(),
        );
        off.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            "false".to_string(),
        );
        off.insert(
            "subscribe_risk_burn_enabled".to_string(),
            "false".to_string(),
        );
        let svc_off = guard_service(Arc::new(GuardTestStore::new(guard_test_user())), off);
        assert!(svc_off.subscribe_risk_all_disabled().await.unwrap());
        // Default config has the IP limit on.
        let svc_default = guard_service(
            Arc::new(GuardTestStore::new(guard_test_user())),
            HashMap::new(),
        );
        assert!(!svc_default.subscribe_risk_all_disabled().await.unwrap());
        // One feature on is enough.
        let mut rate_on = HashMap::new();
        rate_on.insert(
            "subscribe_risk_ip_limit_enabled".to_string(),
            "false".to_string(),
        );
        rate_on.insert(
            "subscribe_risk_rate_enabled".to_string(),
            "true".to_string(),
        );
        rate_on.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            "false".to_string(),
        );
        rate_on.insert(
            "subscribe_risk_burn_enabled".to_string(),
            "false".to_string(),
        );
        let svc_rate = guard_service(Arc::new(GuardTestStore::new(guard_test_user())), rate_on);
        assert!(!svc_rate.subscribe_risk_all_disabled().await.unwrap());
    }

    #[tokio::test]
    async fn subscribe_risk_precheck_fails_closed_on_evaluation_error() {
        // ip_limit is on by default: an evaluation infrastructure error
        // propagates instead of silently allowing the pull.
        let settings = HashMap::new();
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        *store.fail_risk_evaluation.lock().unwrap() = true;
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0").await;
        assert!(out.is_err(), "expected fail-closed error, got {out:?}");
    }

    #[tokio::test]
    async fn subscribe_risk_burn_arms_once_expires_and_rotates_token() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_burn_enabled".to_string(),
            "true".to_string(),
        );
        settings.insert(
            "subscribe_risk_burn_delay_seconds".to_string(),
            "3600".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let uuid_before = store.user.lock().unwrap().uuid;

        // First successful pull arms the countdown.
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        let (event_id, burn) = match out {
            RiskPrecheckOutcome::Allow { event_id, burn } => (event_id, burn),
            other => panic!("expected allow, got {other:?}"),
        };
        let (user_id, token_hash, delay) = burn.expect("burn arm info");
        assert_eq!(delay, 3600);
        svc.arm_subscribe_risk(user_id, &token_hash, delay).await;
        let burn_row = store.risk_burn(1).expect("burn row armed");
        assert_eq!(burn_row.token_hash, sha256_hex(&token));
        assert!(burn_row.rotated_at.is_none());
        let first_expires = burn_row.expires_at;

        // A second successful pull does NOT extend the countdown.
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }));
        svc.arm_subscribe_risk(user_id, &token_hash, delay).await;
        assert_eq!(store.risk_burn(1).unwrap().expires_at, first_expires);

        // Successful response finalises the event with its HTTP status.
        svc.finalize_subscribe_risk(event_id, true, 200).await;
        assert_eq!(
            store
                .risk_events()
                .iter()
                .find(|e| e.id == event_id)
                .unwrap()
                .response_status,
            Some(200)
        );

        // Force expiry, then the next pull 403s and rotates the token.
        store.set_burn_expires_at(1, Utc::now().timestamp() - 1);
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Expired), "{out:?}");
        let new_token = store.current_token();
        assert_ne!(new_token, token);
        assert_eq!(new_token.len(), 32);
        assert_eq!(store.user.lock().unwrap().uuid, uuid_before);
        assert!(store.risk_burn(1).unwrap().rotated_at.is_some());

        // The old token no longer authenticates; the new token arms fresh.
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Skipped), "{out:?}");
        let out = risk_precheck(&svc, &new_token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        let burn = match out {
            RiskPrecheckOutcome::Allow { burn, .. } => burn,
            other => panic!("expected allow, got {other:?}"),
        };
        let (user_id, new_hash, delay) = burn.expect("burn arm info");
        svc.arm_subscribe_risk(user_id, &new_hash, delay).await;
        let burn_row = store.risk_burn(1).unwrap();
        assert_eq!(burn_row.token_hash, sha256_hex(&new_token));
        assert!(burn_row.rotated_at.is_none());
    }

    #[tokio::test]
    async fn subscribe_risk_burn_cancel_stops_rotation() {
        let mut settings = HashMap::new();
        settings.insert(
            "subscribe_risk_burn_enabled".to_string(),
            "true".to_string(),
        );
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), settings);
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        let burn = match out {
            RiskPrecheckOutcome::Allow { burn, .. } => burn,
            other => panic!("expected allow, got {other:?}"),
        };
        let (user_id, token_hash, delay) = burn.expect("burn arm info");
        svc.arm_subscribe_risk(user_id, &token_hash, delay).await;
        assert!(store.risk_burn(1).is_some());
        assert!(store.cancel_subscribe_risk_burn(1).await.unwrap());
        assert!(!store.cancel_subscribe_risk_burn(1).await.unwrap());
        // Even after expiry, a cancelled countdown never rotates.
        store.set_burn_expires_at(1, Utc::now().timestamp() - 1);
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Allow { .. }), "{out:?}");
        assert_eq!(store.current_token(), token);
    }

    #[tokio::test]
    async fn subscribe_risk_admin_accounts_are_excluded() {
        let mut user = guard_test_user();
        user.is_admin = true;
        let store = Arc::new(GuardTestStore::new(user));
        let svc = guard_service(store.clone(), HashMap::new());
        let token = store.current_token();
        // Even a blacklisted UA is ignored for excluded admins, and no
        // event is written.
        let out = risk_precheck(&svc, &token, "203.0.113.9", "BadBot/1.0")
            .await
            .unwrap();
        assert!(matches!(out, RiskPrecheckOutcome::Skipped), "{out:?}");
        assert!(store.risk_events().is_empty());
    }

    #[tokio::test]
    async fn subscribe_risk_failed_response_finalises_event() {
        let store = Arc::new(GuardTestStore::new(guard_test_user()));
        let svc = guard_service(store.clone(), HashMap::new());
        let token = store.current_token();
        let out = risk_precheck(&svc, &token, "203.0.113.1", "ClashMeta/1.18.0")
            .await
            .unwrap();
        let event_id = match out {
            RiskPrecheckOutcome::Allow { event_id, .. } => event_id,
            other => panic!("expected allow, got {other:?}"),
        };
        svc.finalize_subscribe_risk(event_id, false, 403).await;
        let event = store
            .risk_events()
            .into_iter()
            .find(|e| e.id == event_id)
            .unwrap();
        assert_eq!(event.decision, "failed");
        assert_eq!(event.reason, "subscription_failed");
        assert_eq!(event.response_status, Some(403));
    }

    #[test]
    fn r6_risk_group_key_ipv6_slash64() {
        // Same /64 (privacy rotation) = one group; different /64 differs.
        assert_eq!(
            subscribe_ip_group_key("2606:54c1:1:cd8::1", false),
            subscribe_ip_group_key("2606:54c1:1:cd8:ffff::2", false)
        );
        assert_ne!(
            subscribe_ip_group_key("2606:54c1:1:cd8::1", false),
            subscribe_ip_group_key("2606:54c1:1:daa::1", false)
        );
        assert_eq!(
            subscribe_ip_group_key("::ffff:203.0.113.7", false),
            subscribe_ip_group_key("203.0.113.7", false)
        );
    }
}
