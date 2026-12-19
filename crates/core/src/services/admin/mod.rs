pub mod cert_config;
pub mod dto;
pub mod payment_registry;
pub mod pg_store;
pub mod store;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::AuthService;
use crate::crypto::ech::{EchKeyPair, generate_ech_key_pair};
use crate::crypto::password::{
    hash_password_argon2_async, validate_new_password, verify_password_async,
};
use crate::error::{AppError, AppResult};
use crate::models::{
    Coupon, GiftCardCode, GiftCardTemplate, Knowledge, Notice, Order, Payment, PlanPeriod, Server,
    ServerRoute, ServerType,
};
use crate::plugins::forms::canonical_payment_method;
use crate::plugins::info::{
    PluginUpgradeDecision, build_unknown_plugin_info, effective_plugin_config, merge_plugin_config,
    plugin_upgrade_decision,
};
use crate::plugins::{PluginRegistry, can_uninstall_plugin, validate_plugin_config};
use crate::redis_pool::{RedisCacheStatusDto, RuntimeRedisCache};
use crate::security::{
    csv_escape_safe, frontend_page_url, frontend_url, origin_url, validate_app_url,
    validate_browser_url, validate_node_host, validate_public_http_url,
};
use crate::services::admin::dto::*;
use crate::services::admin::payment_registry::{
    build_plugin_info, find_builtin_plugin, list_payment_method_names, mask_payment_config,
    payment_driver_form, payment_secret_keys, plugin_types, restore_masked_payment_config,
};
use crate::services::admin::pg_store::{
    PgRedisAdminStore, gift_card_status_name, gift_card_type_name,
};
use crate::services::admin::store::{
    AdminStore, GeneratedUserSpec, NewCouponSpec, NewGiftCardCodeSpec, NoopSystemMetricsProvider,
    NormalizedPaymentSave, PluginUpsert, ServerRuntimeState, SystemMetricsProvider,
    UserWithRelations,
};
use crate::services::admin_ops::{AdminOpsService, AdminOrderAssignRequest, to_legacy_period};
use crate::services::client::load_subscribe_guard_config;
use crate::services::gift_card::{
    validate_gift_card_conditions, validate_gift_card_limits, validate_gift_card_rewards,
    validate_gift_card_special_config,
};
use crate::services::mail::{MailService, SendMailRequest, render_placeholders};
use crate::services::node_registry::NodeRegistry;
use crate::services::risk::load_subscribe_risk_config;
use crate::services::statistical::{
    ServerRankItemDto, StatDashboardResponse, StatOrderQuery, StatOrderResponse,
    StatOverrideResponse, StatRankingQuery, StatRecordQuery, StatTrafficRankQuery,
    StatUserPageResponse, StatUserQuery, StatisticalService, TrafficRankResponse,
};
use crate::services::telegram::{SetTelegramWebhookResult, TelegramService};
use crate::services::telegram_suite::service::CST;
use crate::services::traffic_reset_admin::{
    ManualTrafficResetRequest, ManualTrafficResetResult, TrafficResetLogFilter,
    TrafficResetLogsResponse, TrafficResetService, TrafficResetStatsDto,
    UserTrafficResetHistoryResponse, format_traffic_bytes,
};
use crate::services::{
    DEFAULT_EMAIL_WHITELIST_SUFFIXES, DEFAULT_WITHDRAW_METHODS, parse_decimal_str_scaled,
    parse_yuan_value_to_cents, random_alphanum, random_hex_32, random_upper_alphanum,
    validate_and_normalize_email,
};
use crate::settings::SettingService;

const GIB: i64 = 1_073_741_824;

/// Supported mail template metadata (`App\Models\MailTemplate::TEMPLATES`).
struct MailTemplateMeta {
    name: &'static str,
    label: &'static str,
    required_vars: &'static [&'static str],
    optional_vars: &'static [&'static str],
}

const MAIL_TEMPLATES_META: &[MailTemplateMeta] = &[
    MailTemplateMeta {
        name: "verify",
        label: "邮箱验证码",
        required_vars: &["code"],
        optional_vars: &["name", "url"],
    },
    MailTemplateMeta {
        name: "notify",
        label: "站点通知",
        required_vars: &["content"],
        optional_vars: &["name", "url"],
    },
    MailTemplateMeta {
        name: "remindExpire",
        label: "到期提醒",
        required_vars: &[],
        optional_vars: &["name", "url"],
    },
    MailTemplateMeta {
        name: "remindTraffic",
        label: "流量提醒",
        required_vars: &[],
        optional_vars: &["name", "url"],
    },
    MailTemplateMeta {
        name: "mailLogin",
        label: "邮件登录",
        required_vars: &["link"],
        optional_vars: &["name", "url"],
    },
];

fn find_mail_template_meta(name: &str) -> Option<&'static MailTemplateMeta> {
    MAIL_TEMPLATES_META.iter().find(|m| m.name == name)
}

fn default_mail_subject(app_name: &str, name: &str) -> String {
    match name {
        "verify" => format!("{app_name} - 邮箱验证码"),
        "notify" => format!("{app_name} - 站点通知"),
        "remindExpire" => format!("{app_name} - 服务即将到期"),
        "remindTraffic" => format!("{app_name} - 流量使用提醒"),
        "mailLogin" => format!("{app_name} - 邮件登录"),
        _ => app_name.to_string(),
    }
}

fn default_mail_content(name: &str) -> String {
    let (title, body) = match name {
        "verify" => (
            "邮箱验证码",
            "您的验证码是：{{code}}，请在 5 分钟内进行验证。如果该验证码不为您本人申请，请无视。",
        ),
        "notify" => ("网站通知", "{{content}}"),
        "remindExpire" => (
            "服务到期提醒",
            "您的服务即将在24小时内到期，如需继续使用请及时续费。",
        ),
        "remindTraffic" => (
            "流量使用提醒",
            "您的流量使用已达到80%，请注意流量使用情况。",
        ),
        "mailLogin" => (
            "登入到{{name}}",
            "您正在登入到{{name}}, 请在 5 分钟内点击下方链接进行登入。如果您未授权该登入请求，请无视。<a href=\"{{link}}\">{{link}}</a>",
        ),
        _ => ("通知", "{{content}}"),
    };
    format!(
        r#"<div style="background:#eee"><table width="600" border="0" align="center" cellpadding="0" cellspacing="0"><tbody><tr><td><div style="background:#fff"><table width="100%" border="0" cellspacing="0" cellpadding="0"><thead><tr><td style="background-color:#415A94;color:#fff;padding:20px 40px;font-size:21px;">{{{{name}}}}</td></tr></thead><tbody><tr><td style="font-size:24px;color:#000;padding:32px 40px 0 40px">{title}</td></tr><tr><td style="font-size:14px;color:#333;padding:20px 40px 32px 40px">尊敬的用户您好！<br /><br />{body}</td></tr></tbody></table></div><div style="padding:20px 40px;font-size:12px;color:#999;background:#f7f7f7"><a href="{{{{url}}}}" style="font-size:14px;color:#929292">返回{{{{name}}}}</a></div></td></tr></tbody></table></div>"#
    )
}

fn value_to_bool(val: &Value) -> bool {
    match val {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64().is_some_and(|i| i != 0),
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
        _ => false,
    }
}

fn mask_email(email: &str) -> String {
    let prefix: String = email.chars().take(3).collect();
    format!("{prefix}***@***")
}

fn csv_escape(field: &str) -> String {
    csv_escape_safe(field)
}

/// Appends one timestamped line to a user's `remarks` (SubscriptionGuard
/// ban/unban notes), preserving existing content.
fn append_remarks_line(existing: Option<&str>, line: &str) -> String {
    match existing.map(str::trim).filter(|s| !s.is_empty()) {
        Some(prev) => format!("{prev}\n{line}"),
        None => line.to_string(),
    }
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Resolves audit action string (`api/v2/{secure_path}/server/manage/sort` -> `server_manage.sort`).
pub fn resolve_audit_action(path: &str) -> String {
    let trimmed = path.trim_start_matches('/');
    let stripped = if let Some(rest) = trimmed
        .strip_prefix("api/v2/")
        .or_else(|| trimmed.strip_prefix("api/v1/"))
    {
        match rest.split_once('/') {
            Some((_, after_secure)) => after_secure,
            None => rest,
        }
    } else {
        trimmed
    };
    let normalized = stripped.replace('-', "_");
    let mut parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return "admin.unknown".to_string();
    }
    let method = parts.pop().unwrap_or("unknown");
    if parts.is_empty() {
        format!("admin.{method}")
    } else {
        format!("{}.{method}", parts.join("_"))
    }
}

/// Strips sensitive keys (`password`, `token`, `secret`, `key`, `api_key`, and `*_{password,token,secret,key}`)
/// from admin audit log payloads.
pub fn sanitize_audit_payload(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                let lower = k.to_ascii_lowercase();
                let is_sensitive = lower == "key"
                    || lower.ends_with("_key")
                    || lower.contains("password")
                    || lower.contains("token")
                    || lower.contains("secret")
                    || lower.contains("api_key");
                if is_sensitive {
                    continue;
                }
                out.insert(k.clone(), sanitize_audit_payload(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_audit_payload).collect()),
        other => other.clone(),
    }
}

/// Placeholder returned in place of a configured secret in admin read responses
/// (F-25 / M10 short-term fix). A stored secret is never returned in full; the admin
/// UI sends this value back unchanged, and `save_config` / `save_payment` treat it as
/// "keep the stored value" instead of persisting the mask as the secret.
/// NOTE: masking removes the admin's ability to *view/copy* the current `server_token`
/// (needed when provisioning a node) from `fetch_config` alone — use the dedicated
/// `reveal_server_token` / `rotate_server_token` endpoints for that instead.
pub const MASKED_SECRET: &str = "••••••••";

/// Settings keys whose values are secrets (returned masked by `fetch_config`).
pub fn is_secret_setting_key(key: &str) -> bool {
    matches!(
        key,
        "server_token"
            | "email_password"
            | "telegram_bot_token"
            | "telegram_webhook_secret"
            | "recaptcha_key"
            | "recaptcha_v3_secret_key"
            | "turnstile_secret_key"
    )
}

/// Settings keys `save_config` must never accept (R-L5): security
/// kill-switches and the `update.*` namespace, which is owned by the
/// self-update engine. These keys are read by the services that own them
/// and written only by their dedicated flows — none of them is ever sent
/// by the admin UI (see `SettingsPage.tsx`, which sends only the
/// section keys `fetch_config` exposes) or by any in-repo caller, so
/// rejecting them cannot break a legitimate save. A compromised admin
/// session / XSS in the admin SPA could otherwise flip kill-switches
/// (legacy-password verification, machine-token requirement, the Telegram
/// private-API carve-out) or forge update-engine state through the
/// generic config endpoint. (`node_auth_require_machine_token` has its
/// own endpoint, `POST .../config/nodeAuthRequireMachineToken`,
/// requiring the admin's password.)
pub fn is_protected_config_key(key: &str) -> bool {
    matches!(
        key,
        "legacy_password_verify_enabled"
            | "node_auth_require_machine_token"
            | "telegram_api_base_allow_private"
            // Audit pass 1 M2: the 2FA master switch must never be flippable
            // through the generic config endpoint (a stolen admin session
            // could silently turn every admin's second factor off). It has
            // its own endpoint (`POST .../twoFactor/global`) requiring the
            // password, plus a current code to turn it OFF.
            | "admin_two_factor_enabled"
            // P3-L6: display-only flag (whether the admin-captcha value
            // was explicitly saved); the UI never sends it back, and
            // persisting a forged value would corrupt the follow-mode
            // display. It is emitted by config/fetch only.
            | "admin_captcha_enable_explicit"
    ) || key.starts_with("update.")
}

/// Canonical allowlist for the generic `save_config` endpoint (G-L7).
///
/// `save_config` rejects any key not in this list with a clear validation
/// error naming the unknown key(s), instead of silently persisting it as
/// an unread junk row in the settings store (the old open fallback).
///
/// Coverage (195 keys, verified against the code at HEAD `a08664d`):
/// - every key `fetch_config` exposes (all admin Settings sections),
/// - every key the admin UI sends (`SettingsPage.tsx` save payloads,
///   including `admin_captcha_enable`),
/// - every key the in-repo `save_config` callers pass
///   (`subscribe_guard_*` / `subscribe_risk_*`),
/// - every other key the backend reads from the global settings store
///   (`app_*` client-config keys, `frontend_admin_path`,
///   `stripe_pk_live`, `telegram_api_base`, `telegram_webhook_secret`).
///
/// NOT in this list (deliberately):
/// - protected keys (`is_protected_config_key`: kill-switches, the 2FA
///   master switch, `admin_captcha_enable_explicit`, `update.*`) — they
///   are rejected earlier with their own error, never by this list;
/// - keys owned by other save paths: Telegram Suite settings
///   (`telegram_suite_*`, own `save_config`), payment channel config
///   (`save_payment`), theme config (`theme_color`, `custom_html`,
///   `save_theme_config` — which already filters unknown keys),
///   protocol settings (`finalmask`, `utls` — node `network_settings`,
///   not the global settings store).
///
/// MAINTENANCE: when a new setting is added, add its key here in
/// alphabetical order (the list MUST stay sorted — `binary_search`
/// below and the `config_allowlist_is_sorted` test enforce it).
/// A key missing here breaks its admin-UI save with a clear error,
/// which is intentional: it surfaces the omission immediately.
const KNOWN_CONFIG_KEYS: &[&str] = &[
    // --- a ---
    "admin_captcha_enable",
    "android_download_url",
    "android_version",
    "app_accent_color",
    "app_auto_disconnect_after_minutes",
    "app_auto_select_fastest",
    "app_background_color",
    "app_config_cache_duration",
    "app_connection_timeout_seconds",
    "app_default_kernel",
    "app_default_server_sort",
    "app_description",
    "app_enable_announcements",
    "app_enable_auto_renewal",
    "app_enable_auto_switch",
    "app_enable_commission_system",
    "app_enable_coupon_system",
    "app_enable_email_notifications",
    "app_enable_invite_system",
    "app_enable_knowledge_base",
    "app_enable_push_notifications",
    "app_enable_register",
    "app_enable_server_ping",
    "app_enable_sms_notifications",
    "app_enable_speed_test",
    "app_enable_ticket_system",
    "app_enable_traffic_log",
    "app_fallback_servers",
    "app_group_by_country",
    "app_health_check_interval_seconds",
    "app_max_concurrent_connections",
    "app_max_login_attempts",
    "app_min_password_length",
    "app_min_withdraw_amount",
    "app_name",
    "app_notification_promotional_offers",
    "app_notification_server_maintenance",
    "app_notification_subscription_expiry",
    "app_notification_traffic_warning",
    "app_primary_color",
    "app_privacy_policy_url",
    "app_secondary_color",
    "app_server_list_cache_duration",
    "app_session_timeout_minutes",
    "app_show_connection_status",
    "app_show_country_flags",
    "app_show_ping_values",
    "app_show_server_ping",
    "app_show_server_status",
    "app_show_speed_test",
    "app_show_traffic_chart",
    "app_show_traffic_usage",
    "app_subscription_reminder_days",
    "app_switch_threshold_ms",
    "app_text_color",
    "app_traffic_warning_threshold",
    "app_url",
    "app_user_info_cache_duration",
    "app_version",
    "app_withdraw_fee_rate",
    "app_withdraw_methods",
    // --- c ---
    "captcha_enable",
    "captcha_type",
    "change_order_event_id",
    "commission_auto_check_enable",
    "commission_distribution_enable",
    "commission_distribution_l1",
    "commission_distribution_l2",
    "commission_distribution_l3",
    "commission_first_time_enable",
    "commission_withdraw_limit",
    "commission_withdraw_method",
    "currency",
    "currency_symbol",
    // --- d ---
    "default_remind_expire",
    "default_remind_traffic",
    "device_limit_mode",
    // --- e ---
    "email_encryption",
    "email_from_address",
    "email_gmail_limit_enable",
    "email_host",
    "email_password",
    "email_port",
    "email_username",
    "email_verify",
    "email_whitelist_enable",
    "email_whitelist_suffix",
    // --- f ---
    "fast_cutoff_enable",
    "force_https",
    "frontend_admin_path",
    "frontend_background_url",
    "frontend_background_url_mobile",
    "frontend_theme",
    "frontend_theme_color",
    "frontend_theme_header",
    "frontend_theme_sidebar",
    // --- i ---
    "invite_commission",
    "invite_force",
    "invite_gen_limit",
    "invite_never_expire",
    "ip_ban_enable",
    "ip_ban_login_threshold",
    "ip_ban_minutes",
    "ip_ban_node_key_threshold",
    "ip_ban_probe_threshold",
    "ip_ban_whitelist",
    "ip_ban_window_minutes",
    // --- l ---
    "login_popup_notice_id",
    "login_with_mail_link_enable",
    "logo",
    // --- m ---
    "macos_download_url",
    "macos_version",
    // --- n ---
    "new_order_event_id",
    // --- p ---
    "password_limit_count",
    "password_limit_enable",
    "password_limit_expire",
    "plan_change_enable",
    // --- r ---
    "real_ip_resolve_enable",
    "recaptcha_enable",
    "recaptcha_key",
    "recaptcha_site_key",
    "recaptcha_v3_score_threshold",
    "recaptcha_v3_secret_key",
    "recaptcha_v3_site_key",
    "redis_cache_enable",
    "redis_cluster_enable",
    "register_limit_by_ip_enable",
    "register_limit_count",
    "register_limit_expire",
    "remind_mail_enable",
    "renew_order_event_id",
    "reset_traffic_method",
    // --- s ---
    "safe_mode_enable",
    "secure_path",
    "server_pull_interval",
    "server_push_interval",
    "server_token",
    "server_ws_enable",
    "server_ws_url",
    "show_info_to_server_enable",
    "show_protocol_to_server_enable",
    "stop_register",
    "stripe_pk_live",
    "subscribe_guard_action_mode",
    "subscribe_guard_ban_reason",
    "subscribe_guard_enable_subnet_grouping",
    "subscribe_guard_enable_telegram_notify",
    "subscribe_guard_exclude_admin",
    "subscribe_guard_ip_whitelist",
    "subscribe_guard_log_retention_days",
    "subscribe_guard_max_unique_ips",
    "subscribe_guard_rate_limit_seconds",
    "subscribe_guard_time_window_hours",
    "subscribe_path",
    "subscribe_risk_burn_delay_seconds",
    "subscribe_risk_burn_enabled",
    "subscribe_risk_exclude_admin",
    "subscribe_risk_ip_action",
    "subscribe_risk_ip_block_seconds",
    "subscribe_risk_ip_limit_enabled",
    "subscribe_risk_ip_window_seconds",
    "subscribe_risk_max_pulls",
    "subscribe_risk_max_unique_ips",
    "subscribe_risk_rate_action",
    "subscribe_risk_rate_block_seconds",
    "subscribe_risk_rate_enabled",
    "subscribe_risk_rate_window_seconds",
    "subscribe_risk_ua_action",
    "subscribe_risk_ua_blacklist",
    "subscribe_risk_ua_blacklist_enabled",
    "subscribe_template_clash",
    "subscribe_template_clashmeta",
    "subscribe_template_singbox",
    "subscribe_template_stash",
    "subscribe_template_surfboard",
    "subscribe_template_surge",
    "subscribe_url",
    "surplus_enable",
    // --- t ---
    "telegram_api_base",
    "telegram_bot_enable",
    "telegram_bot_token",
    "telegram_discuss_link",
    "telegram_webhook_secret",
    "telegram_webhook_url",
    "ticket_image_retention_days",
    "ticket_image_upload_enable",
    "ticket_must_wait_reply",
    "tos_url",
    "try_out_hour",
    "try_out_plan_id",
    "turnstile_secret_key",
    "turnstile_site_key",
    // --- w ---
    "windows_download_url",
    "windows_version",
    "withdraw_close_enable",
];

/// Whether `key` is a known setting for the generic `save_config`
/// endpoint. Unknown keys are rejected (G-L7); protected keys are
/// handled separately by `is_protected_config_key` and return `false`
/// here (they are known-but-unwritable, not unknown).
pub fn is_known_config_key(key: &str) -> bool {
    KNOWN_CONFIG_KEYS.binary_search(&key).is_ok()
}

/// Validates one URL-valued setting the way `save_config` does (G-M2).
/// Browser-only values — loaded or followed by the visitor's browser,
/// never fetched server-side — get syntax-only `validate_browser_url`
/// (http(s) + host, path allowed, private/LAN hosts OK). The two
/// server-side values stay under the strict SSRF validator
/// (`validate_public_http_url(…, false)`: HTTPS-only, public hosts):
/// `telegram_webhook_url` is Telegram's callback into this panel and
/// `telegram_api_base` is fetched server-side. Empty means "unset" and
/// is always allowed; anything else is not a URL setting. Extracted
/// so the key→validator mapping is unit-testable without a service.
fn validate_config_url_value(key: &str, value: &str) -> AppResult<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    match key {
        // G-M2 (extends P3-M1's background URLs): `tos_url` is a
        // guest-config link, `logo` renders as a browser `<img>`,
        // `telegram_discuss_link` is a `t.me` link, and the three
        // download URLs are browser download links.
        "frontend_background_url"
        | "frontend_background_url_mobile"
        | "tos_url"
        | "logo"
        | "telegram_discuss_link"
        | "windows_download_url"
        | "macos_download_url"
        | "android_download_url" => validate_browser_url(trimmed),
        "telegram_webhook_url" | "telegram_api_base" => {
            validate_public_http_url(trimmed, false).map(|_| ())
        }
        _ => Ok(()),
    }
}

/// Recursively replaces non-empty string values under secret settings keys with
/// `MASKED_SECRET` (F-25). `null`/empty values stay as-is so the UI can tell
/// "unset" apart from "configured but hidden".
pub fn mask_secret_settings(value: &mut Value) {
    if let Value::Object(map) = value {
        for (k, v) in map.iter_mut() {
            if is_secret_setting_key(k) {
                if let Value::String(s) = v
                    && !s.trim().is_empty()
                {
                    *s = MASKED_SECRET.to_string();
                }
            } else {
                mask_secret_settings(v);
            }
        }
    }
}

/// Unified V2 Admin domain service orchestrating all management operations.
#[derive(Clone)]
pub struct AdminService {
    store: Arc<dyn AdminStore>,
    settings: SettingService,
    mail: MailService,
    ops: AdminOpsService,
    telegram: TelegramService,
    stats: StatisticalService,
    traffic_reset: TrafficResetService,
    node_registry: NodeRegistry,
    metrics: Arc<dyn SystemMetricsProvider>,
    auth: Option<AuthService>,
    redis: RuntimeRedisCache,
    /// On-disk root for uploaded themes (`THEMES_DIR`, default
    /// `./data/themes`). Theme logic lives in `crate::services::theme`.
    themes_root: PathBuf,
}

/// Node availability exactly like the original panel (`Server::getAvailableStatusAttribute`,
/// `CHECK_INTERVAL = 300`): `0` 未运行 when the node never checked in or the
/// last check is stale, `1` 无人使用或异常 when it checks in but never pushes
/// (or the push is stale), `2` 运行正常 otherwise.
pub fn node_available_status(
    last_check_at: Option<i64>,
    last_push_at: Option<i64>,
    now: i64,
) -> i32 {
    const CHECK_INTERVAL: i64 = 300;
    match last_check_at {
        None => 0,
        Some(check) if now - check >= CHECK_INTERVAL => 0,
        Some(_) => match last_push_at {
            None => 1,
            Some(push) if now - push >= CHECK_INTERVAL => 1,
            Some(_) => 2,
        },
    }
}

impl AdminService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<dyn AdminStore>,
        settings: SettingService,
        mail: MailService,
        ops: AdminOpsService,
        telegram: TelegramService,
        stats: StatisticalService,
        traffic_reset: TrafficResetService,
        node_registry: NodeRegistry,
    ) -> Self {
        Self {
            store,
            settings,
            mail,
            ops,
            telegram,
            stats,
            traffic_reset,
            node_registry,
            metrics: Arc::new(NoopSystemMetricsProvider),
            auth: None,
            redis: RuntimeRedisCache::disabled(),
            themes_root: PathBuf::from("./data/themes"),
        }
    }

    pub fn with_auth(mut self, auth: AuthService) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Overrides the theme directory (production wires `THEMES_DIR` here;
    /// tests point it at a temp dir). Defaults to `./data/themes`.
    pub fn with_themes_dir(mut self, dir: PathBuf) -> Self {
        self.themes_root = dir;
        self
    }

    pub(crate) fn themes_root(&self) -> &Path {
        &self.themes_root
    }

    pub fn with_redis_cache(mut self, redis: RuntimeRedisCache) -> Self {
        self.redis = redis;
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_pg_redis(
        db: PgPool,
        redis: RuntimeRedisCache,
        settings: SettingService,
        mail: MailService,
        ops: AdminOpsService,
        telegram: TelegramService,
        stats: StatisticalService,
        traffic_reset: TrafficResetService,
        node_registry: NodeRegistry,
    ) -> Self {
        Self::new(
            Arc::new(PgRedisAdminStore::new(db, redis.clone())),
            settings,
            mail,
            ops,
            telegram,
            stats,
            traffic_reset,
            node_registry,
        )
        .with_redis_cache(redis)
    }

    pub fn with_metrics_provider(mut self, provider: Arc<dyn SystemMetricsProvider>) -> Self {
        self.metrics = provider;
        self
    }

    pub fn settings(&self) -> &SettingService {
        &self.settings
    }

    /// Resolves configured dynamic admin path (`secure_path` -> `frontend_admin_path` -> `"admin"`).
    pub async fn resolve_secure_path(&self) -> AppResult<String> {
        if let Some(sp) = self.settings.get_opt_string("secure_path").await?
            && !sp.trim().is_empty()
        {
            return Ok(sp.trim().trim_matches('/').to_string());
        }
        if let Some(fp) = self.settings.get_opt_string("frontend_admin_path").await?
            && !fp.trim().is_empty()
        {
            return Ok(fp.trim().trim_matches('/').to_string());
        }
        Ok("admin".to_string())
    }

    /// C-L5: generates and persists a random `secure_path` the first time the panel
    /// boots without one, so a fresh install no longer exposes the admin API under
    /// the guessable default `admin`. Only generates when NEITHER `secure_path` NOR
    /// `frontend_admin_path` is set, and never rotates an existing value. The
    /// generated path is logged (WARN) once so the operator can find it; it is also
    /// visible in the admin config afterwards. Best-effort: a persistence failure is
    /// logged and startup continues with the default.
    pub async fn ensure_secure_path_generated(&self) {
        let has_custom = match (
            self.settings.get_opt_string("secure_path").await,
            self.settings.get_opt_string("frontend_admin_path").await,
        ) {
            (Ok(sp), Ok(fp)) => {
                sp.is_some_and(|s| !s.trim().is_empty()) || fp.is_some_and(|s| !s.trim().is_empty())
            }
            _ => true, // settings unreadable: do not write blindly
        };
        if has_custom {
            return;
        }
        let generated = format!("admin-{}", crate::services::random_alphanum(16));
        match self
            .settings
            .set("secure_path", Value::String(generated.clone()))
            .await
        {
            Ok(()) => {
                tracing::warn!(
                    secure_path = %generated,
                    "no admin secure_path was configured — generated a random one and saved it; \
                     the admin API is now at /api/v2/{generated}/ (update your bookmarks)"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "could not persist a generated admin secure_path; continuing with the default 'admin'"
                );
            }
        }
    }

    pub async fn record_audit_log(&self, log: NewAuditLog) -> AppResult<()> {
        self.store.insert_audit_log(&log).await
    }

    // =========================================================================
    // 1. Config & Mail Templates & Theme & Plugin & System
    // =========================================================================

    pub async fn fetch_config(&self, key: Option<&str>) -> AppResult<Value> {
        let templates = self.store.load_subscribe_templates().await?;
        let secure_path = self.resolve_secure_path().await?;
        let withdraw_default: Vec<String> = DEFAULT_WITHDRAW_METHODS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let email_whitelist_default: Vec<String> = DEFAULT_EMAIL_WHITELIST_SUFFIXES
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        let mut mappings = json!({
            "invite": {
                "invite_force": self.settings.get_bool("invite_force", false).await?,
                "invite_commission": self.settings.get_i64("invite_commission", 10).await?,
                "invite_gen_limit": self.settings.get_i64("invite_gen_limit", 5).await?,
                "invite_never_expire": self.settings.get_bool("invite_never_expire", false).await?,
                "commission_first_time_enable": self.settings.get_bool("commission_first_time_enable", true).await?,
                "commission_auto_check_enable": self.settings.get_bool("commission_auto_check_enable", true).await?,
                "commission_withdraw_limit": self.settings.get_i64("commission_withdraw_limit", 100).await?,
                "commission_withdraw_method": self.settings.get("commission_withdraw_method").await?.unwrap_or_else(|| json!(withdraw_default)),
                "withdraw_close_enable": self.settings.get_bool("withdraw_close_enable", false).await?,
                "commission_distribution_enable": self.settings.get_bool("commission_distribution_enable", false).await?,
                "commission_distribution_l1": self.settings.get("commission_distribution_l1").await?,
                "commission_distribution_l2": self.settings.get("commission_distribution_l2").await?,
                "commission_distribution_l3": self.settings.get("commission_distribution_l3").await?,
            },
            "site": {
                "logo": self.settings.get_opt_string("logo").await?,
                "force_https": i64::from(self.settings.get_bool("force_https", false).await?),
                "stop_register": i64::from(self.settings.get_bool("stop_register", false).await?),
                "app_name": self.settings.get_string("app_name", "XBoard").await?,
                "app_description": self.settings.get_string("app_description", "XBoard is best!").await?,
                "app_url": self.settings.get_opt_string("app_url").await?,
                "subscribe_url": self.settings.get_opt_string("subscribe_url").await?,
                "try_out_plan_id": self.settings.get_i64("try_out_plan_id", 0).await?,
                "try_out_hour": self.settings.get_i64("try_out_hour", 1).await?,
                "tos_url": self.settings.get_opt_string("tos_url").await?,
                "currency": self.settings.get_string("currency", "CNY").await?,
                "currency_symbol": self.settings.get_string("currency_symbol", "¥").await?,
                "ticket_must_wait_reply": self.settings.get_bool("ticket_must_wait_reply", false).await?,
                // Login popup notice: -1 = latest visible (default), 0 = no popup, >0 = that notice id.
                "login_popup_notice_id": self.settings.get_i64("login_popup_notice_id", -1).await?,
                "ticket_image_upload_enable": self
                    .settings
                    .get_bool(
                        crate::services::ticket_image::TICKET_IMAGE_UPLOAD_ENABLE_KEY,
                        true,
                    )
                    .await?,
                "ticket_image_retention_days": self
                    .settings
                    .get_i64(
                        crate::services::ticket_image::TICKET_IMAGE_RETENTION_DAYS_KEY,
                        crate::services::ticket_image::DEFAULT_TICKET_IMAGE_RETENTION_DAYS,
                    )
                    .await?,
            },
            "subscribe": {
                "plan_change_enable": self.settings.get_bool("plan_change_enable", true).await?,
                "reset_traffic_method": self.settings.get_i64("reset_traffic_method", 0).await?,
                "surplus_enable": self.settings.get_bool("surplus_enable", true).await?,
                "new_order_event_id": self.settings.get_i64("new_order_event_id", 0).await?,
                "renew_order_event_id": self.settings.get_i64("renew_order_event_id", 0).await?,
                "change_order_event_id": self.settings.get_i64("change_order_event_id", 0).await?,
                "show_info_to_server_enable": self.settings.get_bool("show_info_to_server_enable", false).await?,
                "show_protocol_to_server_enable": self.settings.get_bool("show_protocol_to_server_enable", false).await?,
                "default_remind_expire": self.settings.get_bool("default_remind_expire", true).await?,
                "default_remind_traffic": self.settings.get_bool("default_remind_traffic", true).await?,
                "subscribe_path": self.settings.get_string("subscribe_path", "s").await?,
            },
            "frontend": {
                "frontend_theme": self.settings.get_string("frontend_theme", "Xboard").await?,
                "frontend_theme_sidebar": self.settings.get_string("frontend_theme_sidebar", "light").await?,
                "frontend_theme_header": self.settings.get_string("frontend_theme_header", "dark").await?,
                "frontend_theme_color": self.settings.get_string("frontend_theme_color", "default").await?,
                "frontend_background_url": self.settings.get_opt_string("frontend_background_url").await?,
                "frontend_background_url_mobile": self.settings.get_opt_string("frontend_background_url_mobile").await?,
            },
            "server": {
                "server_token": self.settings.get_opt_string("server_token").await?,
                "server_pull_interval": self.settings.get_i64("server_pull_interval", 60).await?,
                "server_push_interval": self.settings.get_i64("server_push_interval", 60).await?,
                "device_limit_mode": self.settings.get_i64("device_limit_mode", 0).await?,
                "server_ws_enable": self.settings.get_bool("server_ws_enable", true).await?,
                "fast_cutoff_enable": self.settings.get_bool(crate::services::server::FAST_CUTOFF_ENABLE_KEY, true).await?,
                "real_ip_resolve_enable": self.settings.get_bool(crate::security::REAL_IP_RESOLVE_ENABLE_KEY, true).await?,
                "server_ws_url": self.settings.get_string("server_ws_url", "").await?,
                // Audit #16 (read-only exposure for the Nodes page warning):
                // whether node auth requires a bound machine token. Writes
                // stay blocked — the key is in `is_protected_config_key`,
                // so flipping the global `server_token` default is impossible
                // from the generic config endpoint.
                "node_auth_require_machine_token": self.settings.get_bool("node_auth_require_machine_token", false).await?,
                "redis_cache_enable": self.settings.get_bool(crate::settings::REDIS_CACHE_ENABLE_KEY, false).await?,
                "redis_cluster_enable": self.settings.get_bool(crate::settings::REDIS_CLUSTER_ENABLE_KEY, self.redis.cluster_mode()).await?,
            },
            "email": {
                "email_host": self.settings.get_opt_string("email_host").await?,
                "email_port": self.settings.get("email_port").await?,
                "email_username": self.settings.get_opt_string("email_username").await?,
                "email_password": self.settings.get_opt_string("email_password").await?,
                "email_encryption": self.settings.get_opt_string("email_encryption").await?,
                "email_from_address": self.settings.get_opt_string("email_from_address").await?,
                "remind_mail_enable": self.settings.get_bool("remind_mail_enable", false).await?,
            },
            "telegram": {
                "telegram_bot_enable": self.settings.get_bool("telegram_bot_enable", false).await?,
                "telegram_bot_token": self.settings.get_opt_string("telegram_bot_token").await?,
                "telegram_webhook_url": self.settings.get_opt_string("telegram_webhook_url").await?,
                "telegram_discuss_link": self.settings.get_opt_string("telegram_discuss_link").await?,
            },
            "app": {
                "windows_version": self.settings.get_string("windows_version", "").await?,
                "windows_download_url": self.settings.get_string("windows_download_url", "").await?,
                "macos_version": self.settings.get_string("macos_version", "").await?,
                "macos_download_url": self.settings.get_string("macos_download_url", "").await?,
                "android_version": self.settings.get_string("android_version", "").await?,
                "android_download_url": self.settings.get_string("android_download_url", "").await?,
            },
            "safe": {
                "email_verify": self.settings.get_bool("email_verify", false).await?,
                "login_with_mail_link_enable": self.settings.get_bool("login_with_mail_link_enable", false).await?,
                "safe_mode_enable": self.settings.get_bool("safe_mode_enable", false).await?,
                "secure_path": secure_path,
                "email_whitelist_enable": self.settings.get_bool("email_whitelist_enable", false).await?,
                "email_whitelist_suffix": self.settings.get("email_whitelist_suffix").await?.unwrap_or_else(|| json!(email_whitelist_default)),
                "email_gmail_limit_enable": self.settings.get_bool("email_gmail_limit_enable", false).await?,
                "captcha_enable": self.settings.get_bool("captcha_enable", false).await?,
                // Effective admin switch: follows the user switch when
                // never explicitly saved, so the toggle shows the real
                // protection state instead of a silently captcha-free
                // admin login.
                "admin_captcha_enable": self.settings.admin_captcha_enabled().await?,
                // Whether the value above was explicitly saved (false =
                // it currently follows the user switch). Display-only:
                // the admin UI never sends this key back (audit M1).
                "admin_captcha_enable_explicit":
                    self.settings.admin_captcha_explicit().await?,
                "captcha_type": self.settings.get_string("captcha_type", "recaptcha").await?,
                "recaptcha_key": self.settings.get_string("recaptcha_key", "").await?,
                "recaptcha_site_key": self.settings.get_string("recaptcha_site_key", "").await?,
                "recaptcha_v3_secret_key": self.settings.get_string("recaptcha_v3_secret_key", "").await?,
                "recaptcha_v3_site_key": self.settings.get_string("recaptcha_v3_site_key", "").await?,
                "recaptcha_v3_score_threshold": self.settings.get_string("recaptcha_v3_score_threshold", "0.5").await?,
                "turnstile_secret_key": self.settings.get_string("turnstile_secret_key", "").await?,
                "turnstile_site_key": self.settings.get_string("turnstile_site_key", "").await?,
                "register_limit_by_ip_enable": self.settings.get_bool("register_limit_by_ip_enable", true).await?,
                "register_limit_count": self.settings.get_i64("register_limit_count", 3).await?,
                "register_limit_expire": self.settings.get_i64("register_limit_expire", 60).await?,
                "password_limit_enable": self.settings.get_bool("password_limit_enable", true).await?,
                "password_limit_count": self.settings.get_i64("password_limit_count", 5).await?,
                "password_limit_expire": self.settings.get_i64("password_limit_expire", 60).await?,
                "ip_ban_enable": self.settings.get_bool(crate::services::ip_ban::IP_BAN_ENABLE_KEY, false).await?,
                "ip_ban_probe_threshold": self.settings.get_i64(crate::services::ip_ban::IP_BAN_PROBE_THRESHOLD_KEY, crate::services::ip_ban::DEFAULT_PROBE_THRESHOLD).await?,
                "ip_ban_login_threshold": self.settings.get_i64(crate::services::ip_ban::IP_BAN_LOGIN_THRESHOLD_KEY, crate::services::ip_ban::DEFAULT_LOGIN_THRESHOLD).await?,
                "ip_ban_node_key_threshold": self.settings.get_i64(crate::services::ip_ban::IP_BAN_NODE_KEY_THRESHOLD_KEY, crate::services::ip_ban::DEFAULT_NODE_KEY_THRESHOLD).await?,
                "ip_ban_window_minutes": self.settings.get_i64(crate::services::ip_ban::IP_BAN_WINDOW_MINUTES_KEY, crate::services::ip_ban::DEFAULT_WINDOW_MINUTES).await?,
                "ip_ban_minutes": self.settings.get_i64(crate::services::ip_ban::IP_BAN_MINUTES_KEY, crate::services::ip_ban::DEFAULT_BAN_MINUTES).await?,
                "ip_ban_whitelist": self.settings.get_string(crate::services::ip_ban::IP_BAN_WHITELIST_KEY, "").await?,
                "recaptcha_enable": self.settings.get_bool("captcha_enable", false).await?,
            },
            "subscribe_template": {
                "subscribe_template_singbox": templates.get("singbox").cloned().unwrap_or_default(),
                "subscribe_template_clash": templates.get("clash").cloned().unwrap_or_default(),
                "subscribe_template_clashmeta": templates.get("clashmeta").cloned().unwrap_or_default(),
                "subscribe_template_stash": templates.get("stash").cloned().unwrap_or_default(),
                "subscribe_template_surge": templates.get("surge").cloned().unwrap_or_default(),
                "subscribe_template_surfboard": templates.get("surfboard").cloned().unwrap_or_default(),
            }
        });

        // F-25: never return a stored secret in full to any admin session.
        mask_secret_settings(&mut mappings);

        if let Some(k) = key.map(str::trim).filter(|s| !s.is_empty())
            && let Some(section) = mappings.get(k)
        {
            return Ok(json!({ k: section }));
        }
        Ok(mappings)
    }

    pub async fn save_config(&self, payload: HashMap<String, Value>) -> AppResult<bool> {
        // G-L7: reject unknown keys with a clear error naming them.
        // Collect every unknown key first so the admin sees all bad keys
        // at once (the payload iterates a HashMap, so reporting only the
        // first hit would be nondeterministic). Protected keys are
        // excluded here — the loop below still rejects them with their
        // own error. A key missing from the allowlist breaks its save
        // with this error, which is intentional: it surfaces the
        // omission immediately instead of persisting junk rows.
        let mut unknown: Vec<&str> = payload
            .keys()
            .filter(|k| !is_protected_config_key(k) && !is_known_config_key(k))
            .map(String::as_str)
            .collect();
        unknown.sort_unstable();
        if !unknown.is_empty() {
            return Err(AppError::validation(format!(
                "未知配置项：{}，请检查配置键名",
                unknown.join("、")
            )));
        }

        let mut settings_batch = HashMap::new();
        let mut templates_to_save: Vec<(&'static str, String)> = Vec::new();
        let mut redis_toggle_req: Option<bool> = None;
        let mut redis_cluster_req: Option<bool> = None;

        for (k, v) in payload {
            // F-25: a masked placeholder sent back by the admin UI means "keep the
            // stored secret" — never persist the mask itself as the secret value.
            if is_secret_setting_key(&k) && v.as_str().is_some_and(|s| s == MASKED_SECRET) {
                continue;
            }
            // R-L5: security kill-switches and the `update.*` namespace are
            // never writable through the generic config endpoint.
            if is_protected_config_key(&k) {
                return Err(AppError::validation(format!(
                    "配置项 {k} 不可通过通用配置接口修改"
                )));
            }
            match k.as_str() {
                "redis_cache_enable" | "redis_cluster_enable" => {
                    let parsed = match &v {
                        Value::Bool(b) => *b,
                        Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                        Value::String(s) => matches!(
                            s.trim().to_ascii_lowercase().as_str(),
                            "1" | "true" | "yes" | "on"
                        ),
                        _ => false,
                    };
                    if k == "redis_cache_enable" {
                        redis_toggle_req = Some(parsed);
                    } else {
                        redis_cluster_req = Some(parsed);
                    }
                }
                "subscribe_template_singbox" => {
                    templates_to_save.push(("singbox", value_as_template_str(&v)))
                }
                "subscribe_template_clash" => {
                    templates_to_save.push(("clash", value_as_template_str(&v)))
                }
                "subscribe_template_clashmeta" => {
                    templates_to_save.push(("clashmeta", value_as_template_str(&v)))
                }
                "subscribe_template_stash" => {
                    templates_to_save.push(("stash", value_as_template_str(&v)))
                }
                "subscribe_template_surge" => {
                    templates_to_save.push(("surge", value_as_template_str(&v)))
                }
                "subscribe_template_surfboard" => {
                    templates_to_save.push(("surfboard", value_as_template_str(&v)))
                }
                // WS3: saving `frontend_theme` is a theme switch (mirrors the
                // original `ConfigController` hook). Only an installed theme
                // (or the built-in `Xboard`) may be selected — a typo must not
                // silently point the portal at a missing theme.
                "frontend_theme" => {
                    let Some(s) = v.as_str().map(str::trim) else {
                        return Err(AppError::validation("frontend_theme 必须是字符串"));
                    };
                    if !self.theme_exists(s).await? {
                        return Err(AppError::validation(format!(
                            "主题 {s} 不存在，请先上传主题"
                        )));
                    }
                    let canonical = if s.eq_ignore_ascii_case("Xboard") {
                        "Xboard"
                    } else {
                        s
                    };
                    settings_batch.insert(k, json!(canonical));
                }
                "secure_path" => {
                    if let Some(s) = v.as_str()
                        && (s.len() < 8
                            || !s
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
                    {
                        return Err(AppError::validation(
                            "后台路径长度最小为8位，且只能包含字母、数字、下划线或中划线",
                        ));
                    }
                    settings_batch.insert(k, v);
                }
                "server_token" => {
                    if let Some(s) = v.as_str()
                        && !s.is_empty()
                        && s.len() < 16
                    {
                        return Err(AppError::validation("通讯密钥长度必须大于16位"));
                    }
                    settings_batch.insert(k, v);
                }
                "captcha_type" => {
                    if let Some(s) = v.as_str()
                        && !matches!(s, "recaptcha" | "turnstile" | "recaptcha-v3")
                    {
                        return Err(AppError::validation(
                            "人机验证类型只能选择 recaptcha、turnstile 或 recaptcha-v3",
                        ));
                    }
                    settings_batch.insert(k, v);
                }
                // R3-L9: `app_url` is a site base URL, not an outbound
                // fetch target — it is validated as a bare http(s)://host
                // (no path/query/fragment/credentials; empty = unset),
                // NOT by the SSRF validator: the old arm ran it through
                // `validate_public_http_url(…, false)`, which demanded
                // https and rejected private/LAN hosts, so a staging
                // `http://…` site URL could not be saved at all.
                "app_url" => {
                    // Canonical storage: no trailing slash, so raw
                    // consumers (mail `url` var, guest config,
                    // profile-web-page-url) can append `/...`
                    // without ever producing a double slash.
                    let stored = match v.as_str() {
                        Some(s) => {
                            validate_app_url(s)?;
                            Value::String(frontend_url(s))
                        }
                        None => v,
                    };
                    settings_batch.insert(k, stored);
                }
                // P3-M1 + G-M2: these URLs are loaded/followed by the
                // visitor's browser, not fetched by the server — see
                // `validate_config_url_value` for the key list and why
                // the webhook / api-base keys stay strict below it.
                "frontend_background_url"
                | "frontend_background_url_mobile"
                | "tos_url"
                | "logo"
                | "telegram_discuss_link"
                | "telegram_webhook_url"
                | "telegram_api_base"
                | "windows_download_url"
                | "macos_download_url"
                | "android_download_url" => {
                    if let Some(s) = v.as_str()
                        && !s.trim().is_empty()
                        && validate_config_url_value(k.as_str(), s.trim()).is_err()
                    {
                        return Err(AppError::validation(format!(
                            "{k} URL格式不正确，必须为合法 http(s):// 地址"
                        )));
                    }
                    settings_batch.insert(k, v);
                }
                "server_ws_url" => {
                    if let Some(s) = v.as_str()
                        && !s.trim().is_empty()
                    {
                        let parsed = url::Url::parse(s.trim())
                            .map_err(|_| AppError::validation("server_ws_url URL格式不正确"))?;
                        if !matches!(parsed.scheme(), "ws" | "wss" | "http" | "https") {
                            return Err(AppError::validation(
                                "server_ws_url 必须使用 ws(s):// 或 http(s):// 协议",
                            ));
                        }
                    }
                    settings_batch.insert(k, v);
                }
                // IP-ban numerics: an empty UI field must never persist
                // as 0 (load() would clamp to 1 = ban on first probe).
                "ip_ban_probe_threshold"
                | "ip_ban_login_threshold"
                | "ip_ban_node_key_threshold" => {
                    let n = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
                    match n {
                        Some(n) if (1..=10_000).contains(&n) => {
                            settings_batch.insert(k, json!(n));
                        }
                        _ => {
                            return Err(AppError::validation(format!("{k} 必须是 1-10000 的整数")));
                        }
                    }
                }
                "ip_ban_window_minutes" => {
                    let n = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
                    match n {
                        Some(n) if (1..=1_440).contains(&n) => {
                            settings_batch.insert(k, json!(n));
                        }
                        _ => {
                            return Err(AppError::validation(
                                "ip_ban_window_minutes 必须是 1-1440 的整数",
                            ));
                        }
                    }
                }
                "ip_ban_minutes" => {
                    let n = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
                    match n {
                        Some(n) if (1..=43_200).contains(&n) => {
                            settings_batch.insert(k, json!(n));
                        }
                        _ => {
                            return Err(AppError::validation(
                                "ip_ban_minutes 必须是 1-43200 的整数",
                            ));
                        }
                    }
                }
                "ip_ban_whitelist" => {
                    if let Some(s) = v.as_str() {
                        for entry in s
                            .split([',', '\n', ';'])
                            .map(str::trim)
                            .filter(|e| !e.is_empty())
                        {
                            if crate::security::IpCidr::parse(entry).is_none() {
                                return Err(AppError::validation(format!(
                                    "ip_ban_whitelist 条目不合法：{entry}"
                                )));
                            }
                        }
                    }
                    settings_batch.insert(k, v);
                }
                "login_popup_notice_id" => {
                    let n = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
                    match n {
                        Some(n) if n >= -1 => {
                            settings_batch.insert(k, json!(n));
                        }
                        _ => {
                            return Err(AppError::validation(
                                "login_popup_notice_id 必须是 -1、0 或公告 ID",
                            ));
                        }
                    }
                }
                _ => {
                    settings_batch.insert(k, v);
                }
            }
        }

        // Audit #15: three-level commission shares must each be >= 0 and sum
        // <= 100. The payload iterates a HashMap, so validate AFTER
        // collecting: a key present here overrides the stored value, an
        // absent key keeps it. Only checked when at least one level is being
        // saved (a pre-existing bad value must not block unrelated saves).
        {
            let keys = [
                "commission_distribution_l1",
                "commission_distribution_l2",
                "commission_distribution_l3",
            ];
            if keys.iter().any(|k| settings_batch.contains_key(*k)) {
                let mut levels = [
                    self.settings.get_i64(keys[0], 0).await?,
                    self.settings.get_i64(keys[1], 0).await?,
                    self.settings.get_i64(keys[2], 0).await?,
                ];
                for (i, key) in keys.iter().enumerate() {
                    if let Some(v) = settings_batch.get(*key) {
                        let parsed = match v {
                            Value::Number(n) => n.as_i64(),
                            Value::String(s) => s.trim().parse::<i64>().ok(),
                            Value::Bool(b) => Some(i64::from(*b)),
                            _ => None,
                        };
                        let Some(parsed) = parsed else {
                            return Err(AppError::validation(format!("{key} 必须是整数")));
                        };
                        levels[i] = parsed;
                    }
                }
                if levels.iter().any(|l| *l < 0) {
                    return Err(AppError::validation("三级佣金分成不能为负数"));
                }
                if levels.iter().sum::<i64>() > 100 {
                    return Err(AppError::validation("三级佣金分成之和不能超过 100"));
                }
            }
        }

        if let Some(enable_redis) = redis_toggle_req {
            self.set_redis_cache_enabled(enable_redis, redis_cluster_req)
                .await?;
        } else if let Some(cluster) = redis_cluster_req {
            if self.redis.is_enabled() {
                // Verify the new mode before persisting it while caching is live.
                self.set_redis_cache_enabled(true, Some(cluster)).await?;
            } else {
                let mut batch = HashMap::new();
                batch.insert(
                    crate::settings::REDIS_CLUSTER_ENABLE_KEY.to_string(),
                    Value::Bool(cluster),
                );
                self.settings.save_batch(&batch).await?;
                self.redis.set_cluster_mode(cluster);
            }
        }
        for (tpl_name, content) in templates_to_save {
            self.store
                .upsert_subscribe_template(tpl_name, &content)
                .await?;
        }
        if !settings_batch.is_empty() {
            self.settings.save_batch(&settings_batch).await?;
        }
        Ok(true)
    }

    /// Returns the stored `server_token` in full to an admin session.
    ///
    /// `fetch_config` deliberately masks it (F-25), so provisioning a node
    /// needs this dedicated reveal. The admin audit middleware only logs
    /// POSTs, so the reveal is recorded here explicitly; the value itself is
    /// never logged (no request data is attached).
    pub async fn reveal_server_token(&self, admin_id: i64) -> AppResult<Option<String>> {
        let token = self.settings.get_opt_string("server_token").await?;
        self.record_audit_log(NewAuditLog {
            admin_id,
            action: "config.reveal_server_token".to_string(),
            method: "GET".to_string(),
            uri: "config/serverToken/reveal".to_string(),
            request_data: None,
            ip: None,
        })
        .await?;
        Ok(token)
    }

    /// Generates a fresh random `server_token`, persists it, and returns it.
    ///
    /// The old value stops working immediately: node auth reads the setting
    /// live on every request, and `settings.set` flushes the L1/L2 caches.
    /// Same 32-hex format as first-install generation (`random_hex_32`),
    /// which also satisfies the `save_config` >= 16 chars rule. The rotation
    /// is recorded by the admin audit middleware (POST); the new value itself
    /// is never written to the audit log.
    pub async fn rotate_server_token(&self) -> AppResult<String> {
        let new_token = random_hex_32();
        self.settings
            .set("server_token", Value::String(new_token.clone()))
            .await?;
        Ok(new_token)
    }

    /// Flips `node_auth_require_machine_token` through its dedicated
    /// endpoint. The key stays protected from the generic config API;
    /// changing it here requires the admin's password (a stolen session
    /// alone must not be able to silently weaken node auth, nor break
    /// every unbound node by turning the requirement on). Node auth
    /// reads the setting live, so the change takes effect immediately.
    /// The password is stripped from the audit log by
    /// `sanitize_audit_payload`.
    pub async fn set_node_auth_require_machine_token(
        &self,
        admin_id: i64,
        enabled: bool,
        password: &str,
    ) -> AppResult<bool> {
        let admin = self
            .store
            .find_user_by_id(admin_id)
            .await?
            .map(|found| found.user)
            .filter(|user| user.is_admin);
        let password_ok = match admin {
            Some(user) => verify_password_async(
                password,
                &user.password,
                user.password_algo.as_deref(),
                user.password_salt.as_deref(),
            )
            .await
            .map(|outcome| outcome.valid)
            .unwrap_or(false),
            None => false,
        };
        if !password_ok {
            return Err(AppError::business(400, 400003, "管理员密码错误"));
        }
        self.settings
            .set("node_auth_require_machine_token", Value::Bool(enabled))
            .await?;
        Ok(enabled)
    }

    pub async fn test_send_mail(&self, admin_email: &str) -> AppResult<Value> {
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self.settings.get_string("app_url", "").await?;
        let mut vars = HashMap::new();
        vars.insert("name".to_string(), app_name.clone());
        vars.insert(
            "content".to_string(),
            format!("This is {app_name} test email"),
        );
        vars.insert("url".to_string(), frontend_url(&app_url));

        let error = self
            .mail
            .send_email(SendMailRequest {
                email: admin_email.to_string(),
                subject: format!("This is {app_name} test email"),
                template_name: "notify".to_string(),
                template_vars: vars,
            })
            .await?;

        Ok(json!({
            "email": admin_email,
            "subject": format!("This is {app_name} test email"),
            "template_name": "notify",
            "error": error,
        }))
    }

    pub async fn set_telegram_webhook(
        &self,
        override_token: Option<&str>,
    ) -> AppResult<SetTelegramWebhookResult> {
        self.telegram.set_webhook(override_token).await
    }

    // --- Mail Templates ---
    pub async fn list_mail_templates(&self) -> AppResult<Vec<MailTemplateListItem>> {
        let db_rows = self.store.list_mail_templates().await?;
        let by_name: HashMap<String, _> =
            db_rows.into_iter().map(|r| (r.name.clone(), r)).collect();

        Ok(MAIL_TEMPLATES_META
            .iter()
            .map(|meta| {
                let db = by_name.get(meta.name);
                MailTemplateListItem {
                    name: meta.name.to_string(),
                    label: meta.label.to_string(),
                    customized: db.is_some(),
                    subject: db.map(|d| d.subject.clone()),
                    updated_at: db.map(|d| d.updated_at),
                }
            })
            .collect())
    }

    pub async fn get_mail_template(&self, name: &str) -> AppResult<MailTemplateDetail> {
        let Some(meta) = find_mail_template_meta(name) else {
            return Err(AppError::NotFound("模板不存在".to_string()));
        };
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let db = self.store.get_mail_template(name).await?;

        Ok(MailTemplateDetail {
            name: meta.name.to_string(),
            label: meta.label.to_string(),
            required_vars: meta
                .required_vars
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            optional_vars: meta
                .optional_vars
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            customized: db.is_some(),
            subject: db
                .as_ref()
                .map(|d| d.subject.clone())
                .unwrap_or_else(|| default_mail_subject(&app_name, name)),
            content: db
                .map(|d| d.content)
                .unwrap_or_else(|| default_mail_content(name)),
        })
    }

    pub async fn save_mail_template(&self, req: &MailTemplateSaveRequest) -> AppResult<bool> {
        let Some(meta) = find_mail_template_meta(&req.name) else {
            return Err(AppError::NotFound("模板不存在".to_string()));
        };
        if req.subject.trim().is_empty() || req.subject.chars().count() > 255 {
            return Err(AppError::validation(
                "邮件主题不能为空且长度不能超过255字符",
            ));
        }
        if req.content.trim().is_empty() {
            return Err(AppError::validation("邮件内容不能为空"));
        }
        let mut missing = Vec::new();
        for req_var in meta.required_vars {
            let needle = format!("{{{{{req_var}}}}}");
            if !req.content.contains(&needle) {
                missing.push(format!("缺少必要占位符: {needle}"));
            }
        }
        if !missing.is_empty() {
            return Err(AppError::validation(missing.join("; ")));
        }

        self.store
            .upsert_mail_template(&req.name, req.subject.trim(), &req.content)
            .await?;
        self.mail.invalidate_template(&req.name).await;
        Ok(true)
    }

    pub async fn reset_mail_template(&self, name: &str) -> AppResult<bool> {
        if find_mail_template_meta(name).is_none() {
            return Err(AppError::NotFound("模板不存在".to_string()));
        }
        self.store.delete_mail_template(name).await?;
        self.mail.invalidate_template(name).await;
        Ok(true)
    }

    pub async fn test_mail_template(
        &self,
        req: &MailTemplateTestRequest,
        fallback_email: &str,
    ) -> AppResult<bool> {
        if find_mail_template_meta(&req.name).is_none() {
            return Err(AppError::NotFound("模板不存在".to_string()));
        }
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self
            .settings
            .get_string("app_url", "https://example.com")
            .await?;
        let target_email = req
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_email);

        let mut vars = HashMap::new();
        vars.insert("name".to_string(), app_name.clone());
        vars.insert("url".to_string(), frontend_url(&app_url));
        match req.name.as_str() {
            "verify" => {
                vars.insert("code".to_string(), "123456".to_string());
            }
            "notify" => {
                vars.insert("content".to_string(), "这是一封测试通知邮件。".to_string());
            }
            "mailLogin" => {
                vars.insert(
                    "link".to_string(),
                    frontend_page_url(&app_url, "login?token=test-token", "login?token=test-token"),
                );
            }
            _ => {}
        }

        let subject = match req.name.as_str() {
            "verify" => format!("{app_name} - 验证码测试"),
            "notify" => format!("{app_name} - 通知测试"),
            "remindExpire" => format!("{app_name} - 到期提醒测试"),
            "remindTraffic" => format!("{app_name} - 流量提醒测试"),
            "mailLogin" => format!("{app_name} - 登录链接测试"),
            _ => format!("{app_name} - 邮件测试"),
        };

        let err = self
            .mail
            .send_email(SendMailRequest {
                email: target_email.to_string(),
                subject,
                template_name: req.name.clone(),
                template_vars: vars,
            })
            .await?;

        if let Some(msg) = err {
            return Err(AppError::business(500, 500, format!("发送失败: {msg}")));
        }
        Ok(true)
    }

    // --- Theme methods live in `crate::services::theme` ---
    // (get_themes / upload_theme / switch_theme / delete_theme /
    // get_theme_config / save_theme_config / resolve_active_theme_for_serving)

    pub fn plugin_types(&self) -> Vec<PluginTypeDto> {
        plugin_types()
    }

    pub async fn list_plugins(&self, filter_type: Option<&str>) -> AppResult<Vec<PluginInfoDto>> {
        let installed_rows = self.store.list_plugins().await?;
        let by_code: HashMap<String, _> = installed_rows
            .iter()
            .map(|r| (r.code.to_ascii_lowercase(), r))
            .collect();

        let mut out: Vec<PluginInfoDto> = PluginRegistry::all()
            .iter()
            .map(|p| p.manifest())
            .filter(|spec| {
                filter_type
                    .map(|ft| ft.is_empty() || spec.plugin_type == ft)
                    .unwrap_or(true)
            })
            .map(|spec| build_plugin_info(spec, by_code.get(spec.code).copied()))
            .collect();

        // Phase 0: surface `v2_plugins` rows whose code matches no registered
        // builtin instead of silently dropping them (a row left behind by a
        // removed plugin, or a future plugin row on an older binary).
        let known: HashSet<&str> = PluginRegistry::all()
            .iter()
            .map(|p| p.manifest().code)
            .collect();
        for row in &installed_rows {
            if known.contains(row.code.as_str()) {
                continue;
            }
            if filter_type.is_some_and(|ft| !ft.is_empty() && row.plugin_type != ft) {
                continue;
            }
            out.push(build_unknown_plugin_info(row));
        }
        Ok(out)
    }

    pub async fn install_plugin(&self, code: &str) -> AppResult<bool> {
        let Some(plugin) = find_builtin_plugin(code) else {
            return Err(AppError::NotFound("插件不存在".to_string()));
        };
        let spec = plugin.manifest();
        self.store
            .upsert_plugin(PluginUpsert {
                code: spec.code,
                name: spec.name,
                plugin_type: spec.plugin_type,
                version: spec.version,
                description: spec.description,
                author: spec.author,
                is_protected: spec.is_protected,
                source: "builtin",
                config: (spec.default_config)(),
            })
            .await?;
        plugin.on_install();
        Ok(true)
    }

    /// Real upgrade for compile-time builtins (replaces the old no-op that
    /// always returned `upgraded: false`): when the stored row version is
    /// older than the manifest version (i.e. the binary was rebuilt with a
    /// bumped builtin), the row version + metadata are refreshed via
    /// `upsert_plugin` — which preserves the stored config and the
    /// `is_enabled` flag — and the plugin's `on_update` hook runs.
    /// Returns `false` when the row is already at the manifest version.
    /// R-M15: version ordering, not string equality — a stored version
    /// NEWER than the manifest (binary downgraded) is refused, never
    /// "upgraded" backwards with an `on_update` hook.
    pub async fn upgrade_plugin(&self, code: &str) -> AppResult<bool> {
        let Some(plugin) = find_builtin_plugin(code) else {
            return Err(AppError::NotFound("插件不存在".to_string()));
        };
        let spec = plugin.manifest();
        let Some(row) = self.store.find_plugin(spec.code).await? else {
            return Err(AppError::NotFound("插件尚未安装".to_string()));
        };
        match plugin_upgrade_decision(&row.version, spec.version) {
            PluginUpgradeDecision::UpToDate => return Ok(false),
            PluginUpgradeDecision::DowngradeRefused => {
                return Err(AppError::business(
                    400,
                    400,
                    format!(
                        "插件 {} 已安装版本 {} 高于当前内置版本 {}，拒绝降级",
                        spec.code, row.version, spec.version
                    ),
                ));
            }
            PluginUpgradeDecision::Upgrade => {}
        }
        let old_version = row.version.clone();
        self.store
            .upsert_plugin(PluginUpsert {
                code: spec.code,
                name: spec.name,
                plugin_type: spec.plugin_type,
                version: spec.version,
                description: spec.description,
                author: spec.author,
                is_protected: spec.is_protected,
                source: "builtin",
                config: row
                    .config
                    .map(|j| j.0)
                    .unwrap_or_else(|| (spec.default_config)()),
            })
            .await?;
        plugin.on_update(&old_version);
        Ok(true)
    }

    pub async fn uninstall_plugin(&self, code: &str) -> AppResult<bool> {
        // R-M8: protected builtins can never be uninstalled through the
        // API — the UI hides the button, but a direct API call must hit
        // the same rule, whether the protection comes from the manifest
        // or from the stored row.
        let row = self.store.find_plugin(code).await?;
        let manifest = find_builtin_plugin(code).map(|p| p.manifest());
        if !can_uninstall_plugin(manifest, row.as_ref()) {
            return Err(AppError::business(400, 400, "受保护的内置插件无法卸载"));
        }
        if let Some(existing) = row
            && existing.is_enabled
        {
            return Err(AppError::business(400, 400, "请先禁用插件后再卸载"));
        }
        if let Some(plugin) = find_builtin_plugin(code) {
            plugin.on_uninstall();
        }
        self.store.delete_plugin(code).await
    }

    pub async fn set_plugin_enabled(&self, code: &str, enabled: bool) -> AppResult<bool> {
        let Some(plugin) = find_builtin_plugin(code) else {
            return Err(AppError::NotFound("插件不存在".to_string()));
        };
        let spec = plugin.manifest();
        if self.store.find_plugin(spec.code).await?.is_none() {
            self.install_plugin(spec.code).await?;
        }
        let ok = self.store.set_plugin_enabled(spec.code, enabled).await?;
        if ok {
            if enabled {
                plugin.on_enable();
            } else {
                plugin.on_disable();
            }
        }
        Ok(ok)
    }

    pub async fn get_plugin_config(&self, code: &str) -> AppResult<Value> {
        let Some(plugin) = find_builtin_plugin(code) else {
            return Err(AppError::NotFound("插件不存在".to_string()));
        };
        let spec = plugin.manifest();
        let row = self.store.find_plugin(spec.code).await?;
        // Effective config = manifest defaults overlaid with the stored
        // row config, so a partial update never drops the other defaults.
        let cfg = effective_plugin_config(spec, row.as_ref());
        // F-25: gateway secrets are masked in admin read responses, never
        // returned in full; the UI sends the mask back and
        // `update_plugin_config` restores the stored secret.
        if let Some(method) = spec.payment_method {
            Ok(mask_payment_config(method, cfg))
        } else {
            Ok(cfg)
        }
    }

    pub async fn update_plugin_config(&self, code: &str, config: Value) -> AppResult<bool> {
        let Some(plugin) = find_builtin_plugin(code) else {
            return Err(AppError::NotFound("插件不存在".to_string()));
        };
        let spec = plugin.manifest();
        // Phase 0: config is validated against the manifest schema (unknown
        // keys and wrong-typed values are rejected) instead of accepting
        // arbitrary JSON.
        validate_plugin_config(spec, &config)?;
        let stored = self
            .store
            .find_plugin(spec.code)
            .await?
            .and_then(|r| r.config.map(|j| j.0));
        if stored.is_none() {
            self.install_plugin(spec.code).await?;
        }
        // R-L18: a partial save is a MERGE over the stored config — keys
        // absent from the submission are preserved, not dropped. (The old
        // code stored the submission as-is, so a one-field API save
        // silently wiped every other stored key.)
        let merged = merge_plugin_config(stored.as_ref(), &config);
        // F-25: a masked placeholder in the submission means "keep the
        // stored secret" — restore it before persisting.
        let config = match spec.payment_method {
            Some(method) => restore_masked_payment_config(method, merged, stored.as_ref()),
            None => merged,
        };
        self.store.update_plugin_config(spec.code, config).await
    }

    pub async fn get_system_status(&self) -> SystemStatusDto {
        self.metrics.system_status().await
    }

    /// Returns the live status of optional Redis caching (`GET /system/redisCache`).
    pub async fn get_redis_cache_status(&self) -> AppResult<RedisCacheStatusDto> {
        let db_enabled = self
            .settings
            .get_bool(crate::settings::REDIS_CACHE_ENABLE_KEY, false)
            .await
            .unwrap_or(false);
        let cluster = self
            .settings
            .get_bool(
                crate::settings::REDIS_CLUSTER_ENABLE_KEY,
                self.redis.cluster_mode(),
            )
            .await
            .unwrap_or_else(|_| self.redis.cluster_mode());
        if db_enabled != self.redis.is_enabled() || cluster != self.redis.cluster_mode() {
            self.redis.sync_from_flags(db_enabled, cluster).await;
        }
        Ok(self.redis.status())
    }

    /// Live-toggles optional Redis caching and standalone/Cluster mode without restarting.
    /// Enabling always verifies connectivity first; any failure restores the previous mode and
    /// leaves PostgreSQL-only mode untouched.
    pub async fn set_redis_cache_enabled(
        &self,
        enabled: bool,
        cluster: Option<bool>,
    ) -> AppResult<RedisCacheStatusDto> {
        let previous_cluster = self.redis.cluster_mode();
        let target_cluster = cluster.unwrap_or(previous_cluster);
        if enabled && target_cluster && !self.redis.cluster_configured() {
            return Err(AppError::validation(
                "已选择 Redis Cluster，但未配置环境变量 REDIS_NODES，请先在部署配置中设置集群节点",
            ));
        }
        if enabled && !target_cluster && !self.redis.standalone_configured() {
            return Err(AppError::validation(
                "已选择单节点模式，但未配置环境变量 REDIS_URL，请先在部署配置中设置单节点地址",
            ));
        }

        if enabled {
            self.redis.set_cluster_mode(target_cluster);
            match self.redis.test_and_enable().await {
                Ok(status) => {
                    let mut batch = HashMap::new();
                    batch.insert(
                        crate::settings::REDIS_CACHE_ENABLE_KEY.to_string(),
                        Value::Bool(true),
                    );
                    if cluster.is_some() {
                        batch.insert(
                            crate::settings::REDIS_CLUSTER_ENABLE_KEY.to_string(),
                            Value::Bool(target_cluster),
                        );
                    }
                    self.settings.save_batch(&batch).await?;
                    Ok(status)
                }
                Err(err) => {
                    // Roll back the mode switch and reconnect with the previous configuration.
                    self.redis.set_cluster_mode(previous_cluster);
                    let still_enabled = self.redis.is_enabled();
                    self.redis
                        .sync_from_flags(still_enabled, previous_cluster)
                        .await;
                    Err(err)
                }
            }
        } else {
            let mut batch = HashMap::new();
            batch.insert(
                crate::settings::REDIS_CACHE_ENABLE_KEY.to_string(),
                Value::Bool(false),
            );
            if cluster.is_some() {
                batch.insert(
                    crate::settings::REDIS_CLUSTER_ENABLE_KEY.to_string(),
                    Value::Bool(target_cluster),
                );
            }
            self.settings.save_batch(&batch).await?;
            self.redis.set_cluster_mode(target_cluster);
            Ok(self.redis.disable())
        }
    }

    pub async fn get_queue_stats(&self) -> QueueStatsDto {
        self.metrics.queue_stats().await
    }

    pub async fn get_queue_workload(&self) -> Vec<QueueWorkloadItemDto> {
        self.metrics.queue_workload().await
    }

    pub async fn get_queue_masters(&self) -> Value {
        self.metrics.queue_masters().await
    }

    pub async fn get_failed_jobs(&self, query: &FailedJobsQuery) -> FailedJobsPageDto {
        self.metrics.failed_jobs(query).await
    }

    pub async fn get_audit_log(&self, query: &AuditLogQuery) -> AppResult<AuditLogPageDto> {
        let (data, total) = self.store.query_audit_logs(query).await?;
        Ok(AuditLogPageDto { data, total })
    }

    /// Paginated user login attempts (admin "用户登录日志" page).
    pub async fn get_user_login_logs(
        &self,
        query: &UserLoginLogQuery,
    ) -> AppResult<UserLoginLogPageDto> {
        let (data, total) = self.store.query_user_login_logs(query).await?;
        Ok(UserLoginLogPageDto { data, total })
    }

    pub async fn get_job_run_logs(&self, query: &JobRunLogQuery) -> AppResult<JobRunLogPageDto> {
        let (data, total) = self.store.query_job_run_logs(query).await?;
        Ok(JobRunLogPageDto { data, total })
    }

    /// Paginated email deliveries (admin "邮件日志" page). Mail logs have
    /// no automatic pruning — the admin deletes them manually from this page.
    pub async fn get_mail_logs(&self, query: &MailLogQuery) -> AppResult<MailLogPageDto> {
        let (data, total) = self.store.query_mail_logs(query).await?;
        Ok(MailLogPageDto { data, total })
    }

    /// Manual log cleanup (admin "清理日志" button). `dry_run` only counts
    /// the matching rows (the preview shown in the confirm dialog) and
    /// deletes nothing; otherwise the rows are deleted in chunks.
    ///
    /// Audit trail: the admin POST middleware records the cleanup call
    /// itself (`system.cleanup*`) AFTER the handler returns, so even a
    /// "delete all" of the audit log leaves the cleanup's own record behind.
    /// No explicit audit insert is needed here — and adding one would
    /// double-record every cleanup.
    pub async fn cleanup_login_logs(
        &self,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        let cutoff = req.range.cutoff(Utc::now());
        let matched = self.store.count_login_logs_before(cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            self.store.delete_login_logs_before(cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }

    pub async fn cleanup_audit_logs(
        &self,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        let cutoff = req.range.cutoff(Utc::now());
        let matched = self.store.count_audit_logs_before(cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            self.store.delete_audit_logs_before(cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }

    pub async fn cleanup_job_run_logs(
        &self,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        let cutoff = req.range.cutoff(Utc::now());
        let matched = self.store.count_job_run_logs_before(cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            self.store.delete_job_run_logs_before(cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }

    /// Manual mail-log cleanup. `req.before`, when set (custom date in the
    /// dialog), overrides the range preset; otherwise the range preset
    /// decides the cutoff, same as the other log cleanups.
    ///
    /// Guard: a `before` in the future is rejected — same rule as the
    /// Telegram cleanup — since a future cutoff would silently match
    /// every row, which is what the "delete all" preset is for.
    pub async fn cleanup_mail_logs(
        &self,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        let now = Utc::now();
        if let Some(before) = req.before
            && before > now + chrono::Duration::minutes(5)
        {
            return Err(AppError::validation(
                "清理时间不能是未来时间：请选过去的时间，或用“全部删除”清空整张表",
            ));
        }
        let cutoff = req.before.or_else(|| req.range.cutoff(now));
        let matched = self.store.count_mail_logs_before(cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            self.store.delete_mail_logs_before(cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }

    pub async fn cleanup_traffic_reset_logs(
        &self,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        self.traffic_reset.cleanup_logs(req).await
    }

    // =========================================================================
    // SubscriptionGuard — subscription anti-sharing (admin "订阅防共享" page)
    // =========================================================================

    pub async fn get_subscribe_guard_dashboard(&self) -> AppResult<SubscribeGuardDashboardDto> {
        self.store.get_subscribe_guard_dashboard().await
    }

    pub async fn query_subscribe_logs(
        &self,
        query: &SubscribeLogQuery,
    ) -> AppResult<SubscribeLogPageDto> {
        let (data, total) = self.store.query_subscribe_logs(query).await?;
        Ok(SubscribeLogPageDto { data, total })
    }

    pub async fn query_subscribe_abuse(
        &self,
        query: &SubscribeAbuseQuery,
    ) -> AppResult<SubscribeAbusePageDto> {
        let (data, total) = self.store.query_subscribe_abuse(query).await?;
        Ok(SubscribeAbusePageDto { data, total })
    }

    pub async fn get_subscribe_user_stats(
        &self,
        query: &SubscribeUserStatsQuery,
    ) -> AppResult<SubscribeUserStatsPageDto> {
        let (data, total) = self.store.get_subscribe_user_stats(query).await?;
        Ok(SubscribeUserStatsPageDto { data, total })
    }

    pub async fn get_subscribe_user_ip_detail(
        &self,
        query: &SubscribeUserIpDetailQuery,
    ) -> AppResult<SubscribeUserIpDetailDto> {
        self.store
            .get_subscribe_user_ip_detail(query.user_id, query.hours.unwrap_or(24))
            .await
    }

    /// Manual ban from the anti-sharing page (mirrors the original plugin's
    /// `banUser`): sets `banned = true` + appends a timestamped remark via
    /// the existing `update_user` (which revokes the user's sessions and
    /// bumps the node users cache epoch), then rotates the subscription
    /// credentials via the existing `reset_user_secret`.
    ///
    /// Deviation from the original plugin: `reset_user_secret` rotates
    /// BOTH the token and the UUID (the original only reset the token).
    /// The abuse record is kept as evidence; only `unban` deletes it.
    /// The POST is recorded in `v2_admin_audit_log` automatically by the
    /// admin audit middleware — no separate audit call is made here.
    pub async fn ban_subscribe_user(&self, user_id: i64) -> AppResult<bool> {
        let existing = self
            .store
            .find_user_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "用户不存在"))?;
        let line = format!(
            "[{}] 管理员手动封禁 - 订阅共享",
            Utc::now().format("%Y-%m-%d %H:%M")
        );
        let remarks = append_remarks_line(existing.user.remarks.as_deref(), &line);
        self.update_user(&AdminUserUpdateRequest {
            id: user_id,
            banned: Some(true),
            remarks: Some(Some(remarks)),
            ..Default::default()
        })
        .await?;
        self.reset_user_secret(user_id).await?;
        Ok(true)
    }

    /// Manual unban (mirrors the original plugin's `unbanUser`): clears
    /// `banned`, appends a timestamped remark, and deletes the abuse
    /// record(s) — which also clears the 1-hour no-repeat-punishment
    /// marker (it is DB-backed on the abuse row's `created_at`).
    pub async fn unban_subscribe_user(&self, user_id: i64) -> AppResult<bool> {
        let existing = self
            .store
            .find_user_by_id(user_id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "用户不存在"))?;
        let line = format!("[{}] 管理员解封", Utc::now().format("%Y-%m-%d %H:%M"));
        let remarks = append_remarks_line(existing.user.remarks.as_deref(), &line);
        self.update_user(&AdminUserUpdateRequest {
            id: user_id,
            banned: Some(false),
            remarks: Some(Some(remarks)),
            ..Default::default()
        })
        .await?;
        self.store.delete_subscribe_abuse(user_id).await?;
        Ok(true)
    }

    /// Deletes subscription log rows older than `days` (default 30).
    pub async fn clean_subscribe_logs(&self, days: i64) -> AppResult<u64> {
        self.store.clean_subscribe_logs(days.max(0)).await
    }

    pub async fn get_subscribe_guard_config(&self) -> AppResult<SubscribeGuardConfigDto> {
        let cfg = load_subscribe_guard_config(&self.settings).await;
        Ok(SubscribeGuardConfigDto {
            max_unique_ips: cfg.max_unique_ips,
            time_window_hours: cfg.time_window_hours,
            action_mode: cfg.action_mode,
            enable_subnet_grouping: cfg.enable_subnet_grouping,
            ip_whitelist: cfg.ip_whitelist.join("\n"),
            enable_telegram_notify: cfg.enable_telegram_notify,
            rate_limit_seconds: cfg.rate_limit_seconds,
            log_retention_days: cfg.log_retention_days,
            exclude_admin: cfg.exclude_admin,
            ban_reason: cfg.ban_reason,
        })
    }

    pub async fn save_subscribe_guard_config(
        &self,
        req: &SubscribeGuardConfigDto,
    ) -> AppResult<bool> {
        let mut payload: HashMap<String, Value> = HashMap::new();
        payload.insert(
            "subscribe_guard_max_unique_ips".to_string(),
            json!(req.max_unique_ips.max(1)),
        );
        payload.insert(
            "subscribe_guard_time_window_hours".to_string(),
            json!(req.time_window_hours.max(1)),
        );
        let mode = req.action_mode.trim().to_ascii_lowercase();
        if !matches!(mode.as_str(), "auto_ban" | "reset_only" | "alert_only") {
            return Err(AppError::validation(
                "处罚动作只能是 auto_ban、reset_only 或 alert_only",
            ));
        }
        payload.insert("subscribe_guard_action_mode".to_string(), json!(mode));
        payload.insert(
            "subscribe_guard_enable_subnet_grouping".to_string(),
            json!(req.enable_subnet_grouping),
        );
        payload.insert(
            "subscribe_guard_ip_whitelist".to_string(),
            json!(req.ip_whitelist.clone()),
        );
        payload.insert(
            "subscribe_guard_enable_telegram_notify".to_string(),
            json!(req.enable_telegram_notify),
        );
        payload.insert(
            "subscribe_guard_rate_limit_seconds".to_string(),
            json!(req.rate_limit_seconds.max(0)),
        );
        payload.insert(
            "subscribe_guard_log_retention_days".to_string(),
            json!(req.log_retention_days.max(0)),
        );
        payload.insert(
            "subscribe_guard_exclude_admin".to_string(),
            json!(req.exclude_admin),
        );
        let reason = req.ban_reason.trim().to_string();
        if reason.is_empty() {
            return Err(AppError::validation("封禁原因不能为空"));
        }
        payload.insert("subscribe_guard_ban_reason".to_string(), json!(reason));
        self.save_config(payload).await
    }

    // =========================================================================
    // Subscription Risk Control — subscription_risk_control v1.0.1 port
    // (admin "订阅风控" page)
    // =========================================================================

    pub async fn get_subscribe_risk_dashboard(&self) -> AppResult<SubscribeRiskDashboardDto> {
        self.store.get_subscribe_risk_dashboard().await
    }

    pub async fn query_subscribe_risk_events(
        &self,
        query: &SubscribeRiskEventQuery,
    ) -> AppResult<SubscribeRiskEventPageDto> {
        let (data, total) = self.store.query_subscribe_risk_events(query).await?;
        Ok(SubscribeRiskEventPageDto { data, total })
    }

    pub async fn query_subscribe_risk_burns(
        &self,
        query: &SubscribeRiskBurnQuery,
    ) -> AppResult<SubscribeRiskBurnPageDto> {
        let (data, total) = self.store.query_subscribe_risk_burns(query).await?;
        Ok(SubscribeRiskBurnPageDto { data, total })
    }

    /// Cancels a pending burn countdown without changing the token
    /// (original `BurnService::cancel`); `false` when nothing is pending.
    pub async fn cancel_subscribe_risk_burn(&self, user_id: i64) -> AppResult<bool> {
        self.store.cancel_subscribe_risk_burn(user_id).await
    }

    /// Deletes risk-event rows inside `[start_at, end_at]` (unix seconds),
    /// batched 1000 per delete — original `RiskAdminController::cleanEvents`.
    pub async fn clean_subscribe_risk_events(&self, start_at: i64, end_at: i64) -> AppResult<u64> {
        if end_at < start_at {
            return Err(AppError::validation("结束时间不能早于开始时间"));
        }
        self.store
            .clean_subscribe_risk_events(start_at, end_at)
            .await
    }

    pub async fn get_subscribe_risk_config(&self) -> AppResult<SubscribeRiskConfigDto> {
        let cfg = load_subscribe_risk_config(&self.settings).await;
        Ok(SubscribeRiskConfigDto {
            ip_limit_enabled: cfg.ip_limit_enabled,
            max_unique_ips: cfg.max_unique_ips,
            ip_window_seconds: cfg.ip_window_seconds,
            ip_block_seconds: cfg.ip_block_seconds,
            ip_action: cfg.ip_action,
            rate_enabled: cfg.rate_enabled,
            max_pulls: cfg.max_pulls,
            rate_window_seconds: cfg.rate_window_seconds,
            rate_block_seconds: cfg.rate_block_seconds,
            rate_action: cfg.rate_action,
            ua_blacklist_enabled: cfg.ua_blacklist_enabled,
            ua_blacklist: cfg.ua_blacklist.clone(),
            ua_action: cfg.ua_action,
            burn_enabled: cfg.burn_enabled,
            burn_delay_seconds: cfg.burn_delay_seconds,
            exclude_admin: cfg.exclude_admin,
        })
    }

    /// Saves all 16 config keys (original `config.json`). Values are
    /// clamped to the original ranges and `deny`/`alert_only` actions are
    /// validated. The save goes through `save_config`, whose
    /// `save_batch` invalidates the setting cache, so the new values take
    /// effect on the very next subscription pull (L1 TTL is 10s).
    pub async fn save_subscribe_risk_config(
        &self,
        req: &SubscribeRiskConfigDto,
    ) -> AppResult<bool> {
        let action = |a: &str| -> AppResult<String> {
            match a {
                "deny" | "alert_only" => Ok(a.to_string()),
                other => Err(AppError::validation(format!(
                    "风控动作为 {other}，仅支持 deny / alert_only"
                ))),
            }
        };
        let ip_action = action(req.ip_action.trim())?;
        let rate_action = action(req.rate_action.trim())?;
        let ua_action = action(req.ua_action.trim())?;
        let clamp = |v: i64, lo: i64, hi: i64| v.clamp(lo, hi);
        let mut payload: HashMap<String, Value> = HashMap::new();
        payload.insert(
            "subscribe_risk_ip_limit_enabled".to_string(),
            json!(req.ip_limit_enabled),
        );
        payload.insert(
            "subscribe_risk_max_unique_ips".to_string(),
            json!(clamp(req.max_unique_ips, 1, 100)),
        );
        payload.insert(
            "subscribe_risk_ip_window_seconds".to_string(),
            json!(clamp(req.ip_window_seconds, 60, 604800)),
        );
        payload.insert(
            "subscribe_risk_ip_block_seconds".to_string(),
            json!(clamp(req.ip_block_seconds, 0, 2592000)),
        );
        payload.insert("subscribe_risk_ip_action".to_string(), json!(ip_action));
        payload.insert(
            "subscribe_risk_rate_enabled".to_string(),
            json!(req.rate_enabled),
        );
        payload.insert(
            "subscribe_risk_max_pulls".to_string(),
            json!(clamp(req.max_pulls, 1, 10000)),
        );
        payload.insert(
            "subscribe_risk_rate_window_seconds".to_string(),
            json!(clamp(req.rate_window_seconds, 60, 2592000)),
        );
        payload.insert(
            "subscribe_risk_rate_block_seconds".to_string(),
            json!(clamp(req.rate_block_seconds, 0, 2592000)),
        );
        payload.insert("subscribe_risk_rate_action".to_string(), json!(rate_action));
        payload.insert(
            "subscribe_risk_ua_blacklist_enabled".to_string(),
            json!(req.ua_blacklist_enabled),
        );
        // Normalise the blacklist: one entry per line, trimmed, deduped,
        // empty lines dropped. Matching is case-insensitive substring.
        let blacklist: Vec<String> = req
            .ua_blacklist
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        payload.insert(
            "subscribe_risk_ua_blacklist".to_string(),
            json!(blacklist.join("\n")),
        );
        payload.insert("subscribe_risk_ua_action".to_string(), json!(ua_action));
        payload.insert(
            "subscribe_risk_burn_enabled".to_string(),
            json!(req.burn_enabled),
        );
        payload.insert(
            "subscribe_risk_burn_delay_seconds".to_string(),
            json!(clamp(req.burn_delay_seconds, 1, 2592000)),
        );
        payload.insert(
            "subscribe_risk_exclude_admin".to_string(),
            json!(req.exclude_admin),
        );
        self.save_config(payload).await
    }

    // =========================================================================
    // 2. Server Groups, Routes, Nodes & Machines
    // =========================================================================

    pub async fn list_server_groups(&self) -> AppResult<Vec<ServerGroupDto>> {
        self.store.list_server_groups().await
    }

    pub async fn save_server_group(&self, req: &ServerGroupSaveRequest) -> AppResult<bool> {
        if req.name.trim().is_empty() {
            return Err(AppError::validation("组名不能为空"));
        }
        self.store.save_server_group(req).await
    }

    pub async fn drop_server_group(&self, id: i64) -> AppResult<bool> {
        self.store.drop_server_group(id).await
    }

    pub async fn list_server_routes(&self) -> AppResult<Vec<ServerRouteDto>> {
        let rows = self.store.list_server_routes().await?;
        Ok(rows
            .into_iter()
            .map(|r: ServerRoute| ServerRouteDto {
                id: r.id,
                remarks: r.remarks,
                matches: r.matches.0,
                action: r.action,
                action_value: r.action_value,
                created_at: r.created_at,
                updated_at: r.updated_at,
            })
            .collect())
    }

    pub async fn save_server_route(&self, req: &ServerRouteSaveRequest) -> AppResult<bool> {
        if req.remarks.trim().is_empty() {
            return Err(AppError::validation("备注不能为空"));
        }
        if req.matches.is_empty() {
            return Err(AppError::validation("匹配值不能为空"));
        }
        if !matches!(req.action.as_str(), "block" | "direct" | "dns" | "proxy") {
            return Err(AppError::validation("动作类型参数有误"));
        }
        let ok = self.store.save_server_route(req).await?;
        self.node_registry.bump_config_cache_epoch();
        Ok(ok)
    }

    pub async fn drop_server_route(&self, id: i64) -> AppResult<bool> {
        let ok = self.store.drop_server_route(id).await?;
        self.node_registry.bump_config_cache_epoch();
        Ok(ok)
    }

    /// Mirrors the original panel's `NodeSyncService::notifyMachineNodesChanged`:
    /// after a machine's node set changes (bind/unbind/create/drop), refresh
    /// the in-process WS registry and push a `sync.nodes` frame to the
    /// connected machine so xbnode rediscovers immediately instead of waiting
    /// for its next pull tick (default 60s). Best-effort: a disconnected
    /// machine simply gets nothing — its next connect/rediscover reads the
    /// fresh DB state, and the registry refresh is a no-op when offline.
    async fn notify_machine_nodes_changed(&self, machine_id: i64) {
        let nodes = match self.store.list_machine_nodes(machine_id).await {
            Ok(nodes) => nodes,
            Err(err) => {
                tracing::warn!(machine_id, error = %err, "failed to load machine nodes for sync.nodes push");
                return;
            }
        };
        let ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
        let briefs: Vec<Value> = nodes
            .iter()
            .map(|n| json!({"id": n.id, "type": n.server_type, "name": n.name}))
            .collect();
        self.node_registry.refresh_machine_nodes(machine_id, ids);
        self.node_registry
            .send_to_machine(machine_id, "sync.nodes", json!({ "nodes": briefs }));
    }

    pub async fn get_nodes(&self, sorts: &[SortClause]) -> AppResult<Vec<AdminServerDto>> {
        let servers = self.store.list_servers_sorted(sorts).await?;
        let groups = self.store.list_server_groups().await?;
        let group_map: HashMap<i64, String> = groups.into_iter().map(|g| (g.id, g.name)).collect();
        let online_ids: HashSet<i64> = self
            .node_registry
            .connected_node_ids()
            .into_iter()
            .collect();
        let runtime_map: HashMap<i64, ServerRuntimeState> = self
            .store
            .list_server_runtime_states()
            .await?
            .into_iter()
            .map(|r| (r.server_id, r))
            .collect();
        let now = Utc::now().timestamp();

        Ok(servers
            .into_iter()
            .map(|s: Server| {
                let resolved_groups: Vec<ServerGroupBrief> = s
                    .group_ids
                    .0
                    .iter()
                    .filter_map(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|st| st.parse::<i64>().ok()))
                    })
                    .filter_map(|gid| {
                        group_map.get(&gid).map(|name| ServerGroupBrief {
                            id: gid,
                            name: name.clone(),
                        })
                    })
                    .collect();
                let rate_str = format!(
                    "{}.{:02}",
                    s.rate_bps / 10_000,
                    (s.rate_bps.abs() % 10_000) / 100
                );
                let runtime = runtime_map.get(&s.id);
                let available_status = node_available_status(
                    runtime.and_then(|r| r.last_check_at),
                    runtime.and_then(|r| r.last_push_at),
                    now,
                );
                AdminServerDto {
                    // Online = live WS connection OR fresh heartbeat
                    // (available_status > 0); WS alone marked every
                    // HTTP-reporting node offline.
                    is_online: online_ids.contains(&s.id) || available_status > 0,
                    // A stale runtime row keeps its last online_user_count
                    // forever; an offline node has no online users.
                    online_user_count: if available_status > 0 {
                        runtime.and_then(|r| r.online_user_count)
                    } else {
                        Some(0)
                    },
                    load_status: runtime.and_then(|r| r.load_status.clone()),
                    metrics: runtime.and_then(|r| r.metrics.clone()),
                    last_check_at: runtime.and_then(|r| r.last_check_at),
                    last_push_at: runtime.and_then(|r| r.last_push_at),
                    available_status,
                    id: s.id,
                    server_type: s.server_type,
                    code: s.code,
                    parent_id: s.parent_id,
                    machine_id: s.machine_id,
                    group_ids: s.group_ids.0,
                    groups: resolved_groups,
                    route_ids: s.route_ids.0,
                    name: s.name,
                    rate: rate_str,
                    rate_bps: s.rate_bps,
                    rate_time_enable: s.rate_time_enable,
                    rate_time_ranges: s.rate_time_ranges.map(|j| j.0),
                    transfer_enable: s.transfer_enable,
                    u: s.u,
                    d: s.d,
                    tags: s.tags.0,
                    excludes: s.excludes.map(|j| j.0),
                    ips: s.ips.map(|j| j.0),
                    host: s.host,
                    port: s.port,
                    server_port: s.server_port,
                    protocol_settings: s.protocol_settings.0,
                    custom_outbounds: s.custom_outbounds.map(|j| j.0),
                    custom_routes: s.custom_routes.map(|j| j.0),
                    // Plaintext, like the original panel: the admin edits
                    // dns_env / key_content directly in the node form.
                    cert_config: s.cert_config.map(|j| j.0),
                    show: s.show,
                    enabled: s.enabled.unwrap_or(true),
                    sort: s.sort,
                    created_at: s.created_at,
                    updated_at: s.updated_at,
                }
            })
            .collect())
    }

    pub async fn save_server(&self, req: &ServerSaveRequest) -> AppResult<bool> {
        let server_type = req.server_type.parse::<ServerType>()?;
        if req.name.trim().is_empty() {
            return Err(AppError::validation("节点名称不能为空"));
        }
        if req.host.trim().is_empty() {
            return Err(AppError::validation("节点地址不能为空"));
        }
        // C-L2: a node host is a bare IP or DNS name — reject userinfo/path/query
        // smuggling (`victim.com@attacker.com`, `host/path`) at save time.
        validate_node_host(&req.host)?;
        let port_str = match &req.port {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => return Err(AppError::validation("连接端口不能为空")),
        };
        if port_str.is_empty() {
            return Err(AppError::validation("连接端口不能为空"));
        }
        let rate_raw = match &req.rate {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.trim().to_string(),
            _ => return Err(AppError::validation("倍率格式不正确")),
        };
        let rate_bps = parse_decimal_str_scaled(&rate_raw, 4)
            .filter(|&v| v >= 0)
            .ok_or_else(|| AppError::validation("倍率格式不正确"))?;

        let protocol_settings = if req.protocol_settings.is_object() {
            req.protocol_settings.clone()
        } else {
            json!({})
        };
        validate_server_json_shapes(
            &protocol_settings,
            req.custom_outbounds.as_ref(),
            req.custom_routes.as_ref(),
        )?;

        // Existing node for edits: reused for the cert-secret merge below and
        // for the machine-membership change detection after save.
        let existing_server = match req.id {
            Some(id) => self
                .store
                .list_servers()
                .await?
                .into_iter()
                .find(|s| s.id == id),
            None => None,
        };
        let old_machine_id = existing_server.as_ref().and_then(|s| s.machine_id);
        let old_enabled = existing_server.as_ref().and_then(|s| s.enabled);

        // A legacy mask placeholder saved back (stale masked-UI tab) keeps
        // the stored secret instead of overwriting it. Only applies to
        // edits; new nodes have nothing stored yet.
        let cert_config = match (&req.id, &req.cert_config) {
            (Some(_), Some(incoming)) => {
                let existing = existing_server
                    .as_ref()
                    .and_then(|s| s.cert_config.clone().map(|j| j.0));
                Some(cert_config::merge_cert_config_for_save(
                    existing.as_ref(),
                    incoming,
                ))
            }
            (_, other) => other.clone(),
        };

        let spec = NormalizedServerSave {
            id: req.id,
            server_type: server_type.as_str().to_string(),
            code: req.code.clone().filter(|c| !c.trim().is_empty()),
            parent_id: req.parent_id,
            machine_id: req.machine_id.filter(|&id| id > 0),
            group_ids: req.group_ids.clone(),
            route_ids: req.route_ids.clone(),
            name: req.name.trim().to_string(),
            rate_bps,
            rate_time_enable: req.rate_time_enable,
            rate_time_ranges: req.rate_time_ranges.clone(),
            transfer_enable: req.transfer_enable,
            tags: req.tags.clone(),
            excludes: req.excludes.clone(),
            ips: req.ips.clone(),
            host: req.host.trim().to_string(),
            port: port_str,
            server_port: req.server_port,
            protocol_settings,
            custom_outbounds: req.custom_outbounds.clone(),
            custom_routes: req.custom_routes.clone(),
            cert_config,
            show: req.show.as_ref().is_some_and(value_to_bool),
            enabled: req.enabled.unwrap_or(true),
        };
        let new_machine_id = spec.machine_id;
        let ok = self.store.save_server(&spec).await?;
        self.node_registry.bump_config_cache_epoch();
        // Original `ServerObserver`: a machine-id or enabled change pushes
        // `sync.nodes` to the affected machine(s) so xbnode picks the new
        // node set up immediately.
        let membership_changed =
            old_machine_id != new_machine_id || old_enabled.is_some_and(|old| old != spec.enabled);
        if membership_changed {
            if let Some(old) = old_machine_id
                && old != new_machine_id.unwrap_or(-1)
            {
                self.notify_machine_nodes_changed(old).await;
            }
            if let Some(new) = new_machine_id {
                self.notify_machine_nodes_changed(new).await;
            }
        }
        Ok(ok)
    }

    pub async fn quick_update_server(&self, req: &ServerQuickUpdateRequest) -> AppResult<bool> {
        let old = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .find(|s| s.id == req.id);
        let old_machine_id = old.as_ref().and_then(|s| s.machine_id);
        let old_enabled = old.as_ref().and_then(|s| s.enabled);
        let show = req.show.as_ref().map(value_to_bool);
        let machine_id = req.machine_id.map(|opt| opt.filter(|&id| id > 0));
        let ok = self
            .store
            .quick_update_server(req.id, show, machine_id, req.enabled)
            .await?;
        self.node_registry.bump_config_cache_epoch();
        if let Some(new_machine) = machine_id {
            if old_machine_id != new_machine {
                if let Some(old) = old_machine_id {
                    self.notify_machine_nodes_changed(old).await;
                }
                if let Some(new) = new_machine {
                    self.notify_machine_nodes_changed(new).await;
                }
            }
        } else if let Some(enabled) = req.enabled
            && old_enabled.is_some_and(|old| old != enabled)
            && let Some(machine) = old_machine_id
        {
            self.notify_machine_nodes_changed(machine).await;
        }
        Ok(ok)
    }

    pub async fn drop_server(&self, id: i64) -> AppResult<bool> {
        let old_machine_id = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| s.machine_id);
        let ok = self.store.drop_server(id).await?;
        self.node_registry.bump_config_cache_epoch();
        if let Some(machine) = old_machine_id {
            self.notify_machine_nodes_changed(machine).await;
        }
        Ok(ok)
    }

    pub async fn copy_server(&self, id: i64) -> AppResult<bool> {
        // The copy inherits the source node's machine binding, so it joins
        // that machine's node set (original `ServerObserver::created`).
        let machine_id = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .find(|s| s.id == id)
            .and_then(|s| s.machine_id);
        let ok = self.store.copy_server(id).await?;
        self.node_registry.bump_config_cache_epoch();
        if let Some(machine) = machine_id {
            self.notify_machine_nodes_changed(machine).await;
        }
        Ok(ok)
    }

    /// Returns the number of nodes whose sort order was actually saved, so
    /// the UI can report a real count instead of a blanket success.
    pub async fn sort_servers(&self, items: &[SortItem]) -> AppResult<u64> {
        let affected = self.store.sort_servers(items).await?;
        self.node_registry.bump_config_cache_epoch();
        Ok(affected)
    }

    pub async fn batch_delete_servers(&self, ids: &[i64]) -> AppResult<u64> {
        if ids.is_empty() {
            return Err(AppError::business(400, 400, "请选择要删除的节点"));
        }
        let machines: Vec<i64> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|s| ids.contains(&s.id))
            .filter_map(|s| s.machine_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let affected = self.store.batch_delete_servers(ids).await?;
        self.node_registry.bump_config_cache_epoch();
        for machine in machines {
            self.notify_machine_nodes_changed(machine).await;
        }
        Ok(affected)
    }

    pub async fn batch_update_servers(&self, req: &ServerBatchUpdateRequest) -> AppResult<u64> {
        if req.ids.is_empty() {
            return Err(AppError::business(400, 400, "请选择要更新的节点"));
        }
        let show = req.show.as_ref().map(value_to_bool);
        let machine_id = req.machine_id.map(|opt| opt.filter(|&id| id > 0));
        if show.is_none() && req.enabled.is_none() && machine_id.is_none() {
            return Err(AppError::business(400, 400, "没有可更新的字段"));
        }
        let mut machines: std::collections::HashSet<i64> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|s| req.ids.contains(&s.id))
            .filter_map(|s| s.machine_id)
            .collect();
        if let Some(Some(m)) = machine_id {
            // `Some(Some(id))` binds to a new machine; `Some(None)` unbinds
            // (the old machines are already in the set above).
            machines.insert(m);
        }
        let affected = self
            .store
            .batch_update_servers(&req.ids, show, req.enabled, machine_id)
            .await?;
        self.node_registry.bump_config_cache_epoch();
        // Only a machine-id or enabled change affects machine membership.
        if machine_id.is_some() || req.enabled.is_some() {
            for machine in machines {
                self.notify_machine_nodes_changed(machine).await;
            }
        }
        Ok(affected)
    }

    /// Single-row reset keeps the old contract: 0 rows is a 404
    /// ("服务器不存在"), exactly like the other single-row endpoints.
    pub async fn reset_server_traffic(&self, id: i64) -> AppResult<bool> {
        if self.store.reset_server_traffic(&[id]).await? == 0 {
            return Err(AppError::business(404, 400202, "服务器不存在"));
        }
        Ok(true)
    }

    pub async fn batch_reset_server_traffic(&self, ids: &[i64]) -> AppResult<u64> {
        if ids.is_empty() {
            return Err(AppError::business(400, 400, "请选择要重置的节点"));
        }
        self.store.reset_server_traffic(ids).await
    }

    pub fn generate_ech_key(&self, public_name: Option<&str>) -> AppResult<EchKeyPair> {
        // No placeholder fallback: a missing public_name must fail loudly
        // instead of silently generating a key for a domain the node does
        // not serve (previously `ech.example.com`).
        let domain = public_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                AppError::business(
                    400,
                    400,
                    "生成 ECH 密钥需要 public_name，请填写 ECH public_name 或节点 SNI",
                )
            })?;
        generate_ech_key_pair(domain)
    }

    // --- Machines ---
    pub async fn list_machines(&self) -> AppResult<Vec<ServerMachineDto>> {
        self.store.list_machines().await
    }

    pub async fn save_machine(
        &self,
        req: &ServerMachineSaveRequest,
        fallback_origin: Option<&str>,
    ) -> AppResult<Value> {
        if req.name.trim().is_empty() {
            return Err(AppError::validation("机器名称不能为空"));
        }
        if req.id.is_some() {
            self.store.save_machine(req, None).await?;
            return Ok(json!(true));
        }
        let token = format!("{}{}", random_hex_32(), random_hex_32());
        let created = self.store.save_machine(req, Some(&token)).await?;
        let install_command = self
            .build_machine_install_command(created.id, &created.token, fallback_origin)
            .await?;
        Ok(json!(ServerMachineCreatedDto {
            id: created.id,
            token: created.token,
            install_command,
        }))
    }

    pub async fn reset_machine_token(&self, id: i64) -> AppResult<MachineTokenDto> {
        let token = format!("{}{}", random_hex_32(), random_hex_32());
        if !self.store.update_machine_token(id, &token).await? {
            return Err(AppError::NotFound("机器不存在".to_string()));
        }
        Ok(MachineTokenDto { token })
    }

    pub async fn get_machine_token(&self, id: i64) -> AppResult<MachineTokenDto> {
        let machine = self
            .store
            .find_machine(id)
            .await?
            .ok_or_else(|| AppError::NotFound("机器不存在".to_string()))?;
        Ok(MachineTokenDto {
            token: machine.token,
        })
    }

    pub async fn get_machine_install_command(
        &self,
        id: i64,
        fallback_origin: Option<&str>,
    ) -> AppResult<MachineInstallCommandDto> {
        let machine = self
            .store
            .find_machine(id)
            .await?
            .ok_or_else(|| AppError::NotFound("机器不存在".to_string()))?;
        let command = self
            .build_machine_install_command(machine.id, &machine.token, fallback_origin)
            .await?;
        Ok(MachineInstallCommandDto { command })
    }

    async fn build_machine_install_command(
        &self,
        machine_id: i64,
        token: &str,
        fallback_origin: Option<&str>,
    ) -> AppResult<String> {
        let app_url = self.settings.get_string("app_url", "").await?;
        let panel_url = if !app_url.trim().is_empty() {
            // Machine endpoint: origin only, no frontend entry path.
            origin_url(&app_url)
        } else {
            fallback_origin
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|orig| validate_public_http_url(orig, false).ok())
                .map(|u| u.as_str().trim_end_matches('/').to_string())
                .unwrap_or_else(|| "http://127.0.0.1:7001".to_string())
        };
        Ok(format!(
            "curl -fsSL https://raw.githubusercontent.com/emmaforge/Xboard-Node/dev/install.sh | sudo bash -s -- --mode machine --panel {} --token {} --machine-id {machine_id}",
            shell_quote(&panel_url),
            shell_quote(token),
        ))
    }

    pub async fn drop_machine(&self, id: i64) -> AppResult<bool> {
        if !self.store.drop_machine(id).await? {
            return Err(AppError::NotFound("机器不存在".to_string()));
        }
        // Nodes were detached in the store; push an (now empty) `sync.nodes`
        // so a still-connected machine stops its nodes at once instead of
        // waiting for its next pull tick (original `MachineController::drop`
        // → `notifyMachineNodesChanged`).
        self.notify_machine_nodes_changed(id).await;
        Ok(true)
    }

    pub async fn list_machine_nodes(
        &self,
        machine_id: i64,
    ) -> AppResult<Vec<ServerMachineNodeDto>> {
        self.store.list_machine_nodes(machine_id).await
    }

    pub async fn list_machine_history(
        &self,
        query: &MachineHistoryQuery,
    ) -> AppResult<Vec<MachineLoadHistoryItemDto>> {
        self.store.list_machine_history(query).await
    }

    // =========================================================================
    // 3. Plans
    // =========================================================================

    pub async fn list_plans(&self) -> AppResult<Vec<AdminPlanDto>> {
        let rows = self.store.list_plans().await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let p = r.plan;
                AdminPlanDto {
                    id: p.id,
                    group_id: p.group_id,
                    group: p.group_id.and_then(|gid| {
                        r.group_name.map(|name| ServerGroupBrief { id: gid, name })
                    }),
                    transfer_enable: p.transfer_enable / GIB,
                    transfer_enable_bytes: p.transfer_enable,
                    name: p.name,
                    prices: p.prices.0,
                    sell: p.sell,
                    speed_limit: p.speed_limit,
                    device_limit: p.device_limit,
                    show: p.show,
                    sort: p.sort,
                    renew: p.renew,
                    content: p.content,
                    tags: p.tags.0,
                    reset_traffic_method: p.reset_traffic_method,
                    capacity_limit: p.capacity_limit,
                    force_update: p.force_update,
                    users_count: r.users_count,
                    active_users_count: r.active_users_count,
                    created_at: p.created_at,
                    updated_at: p.updated_at,
                }
            })
            .collect())
    }

    pub async fn save_plan(&self, req: &PlanSaveRequest) -> AppResult<bool> {
        if req.name.trim().is_empty() || req.name.chars().count() > 255 {
            return Err(AppError::validation("套餐名称不能为空且不能超过255字符"));
        }
        if req.transfer_enable < 1 {
            return Err(AppError::validation("流量配额必须大于 0"));
        }
        let transfer_enable_bytes = req
            .transfer_enable
            .checked_mul(GIB)
            .ok_or_else(|| AppError::validation("流量配额超出最大允许范围"))?;

        let mut prices_cents = BTreeMap::new();
        for (raw_period, raw_price) in &req.prices {
            let period = PlanPeriod::parse_flexible(raw_period)
                .ok_or_else(|| AppError::validation(format!("不支持的订阅周期: {raw_period}")))?;
            if raw_price.is_null() || raw_price.as_str().is_some_and(|s| s.trim().is_empty()) {
                continue;
            }
            let cents = parse_yuan_value_to_cents(raw_price)
                .ok_or_else(|| AppError::validation("价格必须是数字格式"))?;
            if cents < 0 {
                return Err(AppError::validation("价格不能为负数"));
            }
            // Audit pass 3 (¥0 period): a zero price is a real free period
            // and must be stored; "unpriced" is represented by a null/empty
            // input, which `continue`s above — never by dropping the zero.
            if cents >= 0 {
                prices_cents.insert(period.as_key().to_string(), cents);
            }
        }

        let spec = NormalizedPlanSave {
            id: req.id,
            name: req.name.trim().to_string(),
            content: req.content.clone(),
            reset_traffic_method: req.reset_traffic_method,
            transfer_enable_bytes,
            prices_cents,
            group_id: req.group_id,
            speed_limit: req.speed_limit,
            device_limit: req.device_limit,
            capacity_limit: req.capacity_limit,
            tags: req.tags.clone(),
            force_update: req.force_update,
        };
        self.store.save_plan(&spec).await
    }

    pub async fn quick_update_plan(&self, req: &PlanQuickUpdateRequest) -> AppResult<bool> {
        self.store
            .quick_update_plan(req.id, req.show, req.renew, req.sell)
            .await
    }

    pub async fn drop_plan(&self, id: i64) -> AppResult<bool> {
        self.store.drop_plan(id).await
    }

    pub async fn sort_plans(&self, ids: &[i64]) -> AppResult<u64> {
        self.store.sort_plans(ids).await
    }

    // =========================================================================
    // 4. Orders
    // =========================================================================

    fn map_order_dto(
        order: Order,
        plan_name: Option<String>,
        user_email: Option<String>,
    ) -> AdminOrderItemDto {
        let plan_id = order.plan_id;
        AdminOrderItemDto {
            id: order.id,
            invite_user_id: order.invite_user_id,
            user_id: order.user_id,
            user_email,
            plan_id,
            plan: plan_name.map(|name| PlanBriefDto { id: plan_id, name }),
            coupon_id: order.coupon_id,
            payment_id: order.payment_id,
            order_type: order.order_type,
            period: to_legacy_period(&order.period).to_string(),
            trade_no: order.trade_no,
            callback_no: order.callback_no,
            manual_paid: order.manual_paid,
            total_amount: order.total_amount,
            handling_amount: order.handling_amount,
            discount_amount: order.discount_amount,
            surplus_amount: order.surplus_amount,
            surplus_credit: order.surplus_credit,
            balance_amount: order.balance_amount,
            surplus_order_ids: order.surplus_order_ids.map(|j| j.0),
            status: order.status,
            commission_status: order.commission_status,
            commission_balance: order.commission_balance,
            actual_commission_balance: order.actual_commission_balance,
            paid_at: order.paid_at,
            created_at: order.created_at,
            updated_at: order.updated_at,
        }
    }

    pub async fn fetch_orders(
        &self,
        query: &AdminOrderQuery,
    ) -> AppResult<PaginatedData<AdminOrderItemDto>> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 200);
        let (rows, total) = self.store.query_orders(query).await?;
        let data = rows
            .into_iter()
            .map(|r| Self::map_order_dto(r.order, r.plan_name, r.user_email))
            .collect();
        Ok(PaginatedData::new(total, current, page_size, data))
    }

    /// Audit #13: paginated `v2_payment_reconciliation` list for the admin
    /// UI — the read side of the durable queue written by #1/#8.
    pub async fn fetch_payment_reconciliations(
        &self,
        query: &PaymentReconciliationQuery,
    ) -> AppResult<PaginatedData<PaymentReconciliationDto>> {
        // R-L8: cap the page number — `(current - 1) * page_size`
        // overflows at `i64::MAX`, and no admin UI ever needs page
        // 10001 of the reconciliation list.
        let current = query.current.unwrap_or(1).clamp(1, 10_000);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 200);
        let offset = (current - 1) * page_size;
        let status = query
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (rows, total) = self
            .store
            .list_payment_reconciliations(status, page_size, offset)
            .await?;
        Ok(PaginatedData::new(total, current, page_size, rows))
    }

    /// Audit #13: mark one reconciliation row handled (`refunded` — money
    /// returned — or `confirmed` — verified as a legitimate payment to
    /// keep). Only `pending_refund` rows move; anything else is an error.
    pub async fn update_payment_reconciliation(
        &self,
        req: &PaymentReconciliationUpdateRequest,
    ) -> AppResult<bool> {
        let target = req.status.trim();
        if !matches!(target, "refunded" | "confirmed") {
            return Err(AppError::validation("status must be refunded or confirmed"));
        }
        if !self
            .store
            .update_payment_reconciliation_status(req.id, target)
            .await?
        {
            return Err(AppError::business(400, 400, "对账记录不存在或已处理"));
        }
        Ok(true)
    }

    pub async fn order_detail(&self, id: i64) -> AppResult<AdminOrderDetailDto> {
        let rec = self
            .store
            .find_order_detail(id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "订单不存在"))?;
        let plan_name = rec.plan.as_ref().map(|p| p.name.clone());
        let user_email = rec.user.as_ref().map(|u| u.email.clone());
        let order_dto = Self::map_order_dto(rec.order, plan_name, user_email);
        let surplus_orders = rec
            .surplus_orders
            .into_iter()
            .map(|o| Self::map_order_dto(o, None, None))
            .collect();

        Ok(AdminOrderDetailDto {
            order: order_dto,
            user: rec.user.and_then(|u| serde_json::to_value(u).ok()),
            invite_user: rec.invite_user.and_then(|u| serde_json::to_value(u).ok()),
            surplus_orders,
        })
    }

    pub async fn mark_order_paid(&self, trade_no: &str) -> AppResult<bool> {
        self.ops.paid_manual(trade_no).await
    }

    pub async fn cancel_order(&self, trade_no: &str) -> AppResult<bool> {
        self.ops.cancel(trade_no).await
    }

    pub async fn update_order_commission(
        &self,
        req: &OrderUpdateCommissionRequest,
    ) -> AppResult<bool> {
        if !matches!(
            req.commission_status,
            crate::services::admin_ops::COMMISSION_STATUS_PENDING
                | crate::services::admin_ops::COMMISSION_STATUS_ISSUING
                | crate::services::admin_ops::COMMISSION_STATUS_INVALID
        ) {
            return Err(AppError::validation(
                "非法的目标佣金状态（仅支持 0=待确认、1=发放中、3=已驳回）",
            ));
        }
        let updated = self
            .store
            .update_order_commission_status(&req.trade_no, req.commission_status)
            .await?;
        if !updated {
            return Err(AppError::business(404, 400202, "订单不存在"));
        }
        Ok(true)
    }

    pub async fn assign_order(&self, req: &AdminOrderAssignRequest) -> AppResult<String> {
        self.ops.assign_order(req).await
    }

    // =========================================================================
    // 5. Users
    // =========================================================================

    async fn build_subscribe_url(&self, token: &str) -> String {
        let sub_base = self
            .settings
            .get_string("subscribe_url", "")
            .await
            .unwrap_or_default();
        let app_base = self
            .settings
            .get_string("app_url", "")
            .await
            .unwrap_or_default();
        let app_origin = origin_url(&app_base);
        let base = sub_base
            .split(',')
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| app_origin.trim())
            .trim_end_matches('/');
        let sub_path = self
            .settings
            .get_string("subscribe_path", "s")
            .await
            .unwrap_or_else(|_| "s".to_string());
        let clean = sub_path.trim().trim_matches('/');
        if clean.is_empty() {
            format!("{base}/api/v1/client/subscribe?token={token}")
        } else {
            format!("{base}/{clean}/{token}")
        }
    }

    async fn map_user_dto(&self, rel: UserWithRelations) -> AdminUserDto {
        let u = rel.user;
        let subscribe_url = self.build_subscribe_url(&u.token).await;
        let total_used = u.total_used_traffic();
        let balance_yuan = (u.balance as f64) / 100.0;
        let comm_yuan = (u.commission_balance as f64) / 100.0;
        let group_id = u.group_id;
        let plan_id = u.plan_id;
        let invite_user_id = u.invite_user_id;

        AdminUserDto {
            id: u.id,
            invite_user_id,
            invite_user: invite_user_id.and_then(|iid| {
                rel.invite_user_email
                    .map(|email| UserInviteBriefDto { id: iid, email })
            }),
            telegram_id: u.telegram_id,
            email: u.email,
            balance: balance_yuan,
            balance_cents: u.balance,
            discount: u.discount,
            commission_type: u.commission_type,
            commission_rate: u.commission_rate,
            commission_balance: comm_yuan,
            commission_balance_cents: u.commission_balance,
            t: u.t,
            u: u.u,
            d: u.d,
            total_used,
            transfer_enable: u.transfer_enable,
            banned: u.banned,
            is_admin: u.is_admin,
            is_staff: u.is_staff,
            last_login_at: u.last_login_at,
            last_login_ip: u.last_login_ip,
            uuid: u.uuid,
            group_id,
            group: group_id.and_then(|gid| {
                rel.group_name
                    .map(|name| ServerGroupBrief { id: gid, name })
            }),
            plan_id,
            plan: plan_id.and_then(|pid| rel.plan_name.map(|name| PlanBriefDto { id: pid, name })),
            speed_limit: u.speed_limit,
            device_limit: u.device_limit,
            online_count: u.online_count,
            last_online_at: u.last_online_at,
            remind_expire: u.remind_expire,
            remind_traffic: u.remind_traffic,
            token: u.token,
            subscribe_url,
            expired_at: u.expired_at,
            next_reset_at: u.next_reset_at,
            remarks: u.remarks,
            created_at: u.created_at,
            updated_at: u.updated_at,
        }
    }

    pub fn resolve_bulk_scope(req: &AdminUserBulkScopeRequest) -> AppResult<BulkScope> {
        let scope = match req.scope.as_deref() {
            Some("selected") => BulkScope::Selected,
            Some("filtered") => BulkScope::Filtered,
            Some("all") => BulkScope::All,
            _ => {
                if !req.user_ids.is_empty() {
                    BulkScope::Selected
                } else if !req.filter.is_empty() {
                    BulkScope::Filtered
                } else {
                    BulkScope::All
                }
            }
        };
        if scope == BulkScope::Selected && req.user_ids.is_empty() {
            return Err(AppError::validation("user_ids不能为空"));
        }
        if scope == BulkScope::Filtered {
            if req.filter.is_empty() {
                return Err(AppError::validation(
                    "filtered scope 需要至少一个有效筛选条件",
                ));
            }
            pg_store::validate_user_filters(&req.filter)?;
        }
        Ok(scope)
    }

    pub async fn fetch_users(
        &self,
        query: &AdminUserQuery,
    ) -> AppResult<PaginatedData<AdminUserDto>> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 200);
        let (rows, total) = self.store.query_users(query).await?;
        let mut data = Vec::with_capacity(rows.len());
        for rel in rows {
            data.push(self.map_user_dto(rel).await);
        }
        Ok(PaginatedData::new(total, current, page_size, data))
    }

    pub async fn get_user_info_by_id(&self, id: i64) -> AppResult<AdminUserDto> {
        let rel = self
            .store
            .find_user_by_id(id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "用户不存在"))?;
        Ok(self.map_user_dto(rel).await)
    }

    pub async fn update_user(&self, req: &AdminUserUpdateRequest) -> AppResult<bool> {
        let existing = self
            .store
            .find_user_by_id(req.id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "用户不存在"))?;

        let mut spec = NormalizedUserUpdate {
            id: req.id,
            transfer_enable: req.transfer_enable,
            expired_at: req
                .expired_at
                .map(|opt| opt.and_then(|ts| DateTime::from_timestamp(ts, 0))),
            banned: req.banned,
            commission_rate: req.commission_rate,
            discount: req.discount,
            is_admin: req.is_admin,
            is_staff: req.is_staff,
            u: req.u,
            d: req.d,
            commission_type: req.commission_type,
            remarks: req.remarks.clone(),
            speed_limit: req.speed_limit,
            device_limit: req.device_limit,
            ..Default::default()
        };

        if let Some(ref raw_email) = req.email {
            let norm = validate_and_normalize_email(raw_email)
                .ok_or_else(|| AppError::validation("邮箱格式不正确"))?;
            if let Some(other) = self.store.find_user_by_email(&norm).await?
                && other.id != existing.user.id
            {
                return Err(AppError::business(400, 400201, "邮箱已被使用"));
            }
            spec.email = Some(norm);
        }

        if let Some(ref pw) = req.password
            && !pw.is_empty()
        {
            validate_new_password(pw)?;
            spec.password_hash = Some(hash_password_argon2_async(pw).await?);
        }

        if let Some(opt_pid) = req.plan_id {
            if let Some(pid) = opt_pid {
                let plan = self
                    .store
                    .find_plan(pid)
                    .await?
                    .ok_or_else(|| AppError::business(404, 400202, "订阅计划不存在"))?;
                spec.plan_id = Some(Some(plan.id));
                spec.group_id = Some(plan.group_id);
            } else {
                spec.plan_id = Some(None);
                spec.group_id = Some(None);
            }
        }

        if let Some(ref inv_email) = req.invite_user_email {
            if inv_email.trim().is_empty() {
                spec.invite_user_id = Some(None);
            } else if let Some(inviter) = self.store.find_user_by_email(inv_email).await? {
                if inviter.id == existing.user.id {
                    return Err(AppError::validation("邀请关系不能指向自身"));
                }
                spec.invite_user_id = Some(Some(inviter.id));
            } else {
                spec.invite_user_id = Some(None);
            }
        }

        if let Some(ref bal) = req.balance {
            spec.balance_cents = Some(
                parse_yuan_value_to_cents(bal)
                    .ok_or_else(|| AppError::validation("余额格式不正确"))?,
            );
        }
        if let Some(ref cbal) = req.commission_balance {
            spec.commission_balance_cents = Some(
                parse_yuan_value_to_cents(cbal)
                    .ok_or_else(|| AppError::validation("佣金格式不正确"))?,
            );
        }

        if let Some(Some(r)) = req.commission_rate
            && !(0..=100).contains(&r)
        {
            return Err(AppError::validation("推荐返利比例范围须在0-100之间"));
        }
        if let Some(Some(d)) = req.discount
            && !(0..=100).contains(&d)
        {
            return Err(AppError::validation("专属折扣比例范围须在0-100之间"));
        }

        let revoke_sessions = req.banned == Some(true)
            || spec.password_hash.is_some()
            || req.is_admin == Some(false)
            || req.is_staff == Some(false);
        let updated = self.store.update_user(&spec, revoke_sessions).await?;
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(spec.id).await;
        }
        self.node_registry.bump_users_cache_epoch();
        // Fast cutoff: an edit that bans, expires, or shrinks quota
        // below usage removes the user from nodes immediately (the
        // helper re-reads post-update state and no-ops when the user
        // is still available, e.g. unban or quota raise).
        if req.banned == Some(true)
            || req.expired_at.is_some()
            || req.transfer_enable.is_some()
            || req.u.is_some()
            || req.d.is_some()
            || req.plan_id.is_some()
        {
            self.push_fast_cutoff_removal(&[spec.id]).await;
        }
        Ok(updated)
    }

    pub async fn generate_users(
        &self,
        req: &AdminUserGenerateRequest,
    ) -> AppResult<AdminUserGenerateOutcome> {
        let suffix = req.email_suffix.trim().trim_start_matches('@');
        if suffix.is_empty() {
            return Err(AppError::validation("邮箱后缀不能为空"));
        }
        let count = req.generate_count.unwrap_or(0);
        if count > 500 {
            return Err(AppError::validation("生成数量最大为500个"));
        }

        let plan = if let Some(pid) = req.plan_id {
            Some(
                self.store
                    .find_plan(pid)
                    .await?
                    .ok_or_else(|| AppError::business(404, 400202, "订阅计划不存在"))?,
            )
        } else {
            None
        };

        let remind_expire = self
            .settings
            .get_bool("default_remind_expire", true)
            .await?;
        let remind_traffic = self
            .settings
            .get_bool("default_remind_traffic", true)
            .await?;
        let expired_at = req
            .expired_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0));

        let prefix_opt = req
            .email_prefix
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let is_single = prefix_opt.is_some() && count == 0;
        let emails: Vec<String> = if let Some(prefix) = prefix_opt {
            if count == 0 {
                let email = validate_and_normalize_email(&format!("{prefix}@{suffix}"))
                    .ok_or_else(|| {
                        AppError::validation("生成邮箱格式无效或规范化后长度超过64个字符")
                    })?;
                if self.store.find_user_by_email(&email).await?.is_some() {
                    return Err(AppError::business(400, 400201, "邮箱已存在于系统中"));
                }
                vec![email]
            } else {
                let mut list = Vec::with_capacity(count as usize);
                for i in 1..=count {
                    let email = validate_and_normalize_email(&format!("{prefix}_{i}@{suffix}"))
                        .ok_or_else(|| {
                            AppError::validation("生成邮箱格式无效或规范化后长度超过64个字符")
                        })?;
                    list.push(email);
                }
                let existing = self.store.find_existing_emails(&list).await?;
                if let Some(dup) = list.iter().find(|e| existing.contains(*e)) {
                    return Err(AppError::business(
                        400,
                        400201,
                        format!("邮箱 {dup} 已存在于系统中"),
                    ));
                }
                list
            }
        } else {
            if count == 0 {
                return Err(AppError::validation(
                    "请提供 email_prefix 或 generate_count",
                ));
            }
            let mut list = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let email =
                    validate_and_normalize_email(&format!("{}@{suffix}", random_alphanum(6)))
                        .ok_or_else(|| {
                            AppError::validation("生成邮箱格式无效或规范化后长度超过64个字符")
                        })?;
                list.push(email);
            }
            list
        };

        let mut plain_pairs = Vec::with_capacity(emails.len());
        for email in emails {
            let plain_pw = req
                .password
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&email)
                .to_string();
            validate_new_password(&plain_pw)?;
            plain_pairs.push((email, plain_pw));
        }

        // Compute Argon2 hashes with bounded concurrency (8 workers) instead of serial blocking
        use futures_util::stream::{self, StreamExt};
        let hashed: Vec<AppResult<(String, String, String)>> = stream::iter(plain_pairs)
            .map(|(email, plain_pw)| async move {
                let pw_hash = hash_password_argon2_async(&plain_pw).await?;
                Ok((email, plain_pw, pw_hash))
            })
            .buffered(8)
            .collect()
            .await;

        let mut specs = Vec::with_capacity(hashed.len());
        for item in hashed {
            let (email, plain_pw, pw_hash) = item?;
            specs.push(GeneratedUserSpec {
                email,
                password_hash: pw_hash,
                plain_password: plain_pw,
                uuid: Uuid::new_v4(),
                token: random_hex_32(),
                plan_id: plan.as_ref().map(|p| p.id),
                group_id: plan.as_ref().and_then(|p| p.group_id),
                transfer_enable: plan.as_ref().map(|p| p.transfer_enable).unwrap_or(0),
                speed_limit: plan.as_ref().and_then(|p| p.speed_limit),
                device_limit: plan.as_ref().and_then(|p| p.device_limit),
                expired_at,
                remind_expire,
                remind_traffic,
            });
        }

        let created = self.store.create_generated_users(&specs).await?;
        if is_single {
            return Ok(AdminUserGenerateOutcome::SingleCreated);
        }

        let mut dtos = Vec::with_capacity(created.len());
        for (user, spec) in created.iter().zip(specs.iter()) {
            let subscribe_url = self.build_subscribe_url(&user.token).await;
            dtos.push(GeneratedUserDto {
                email: user.email.clone(),
                password: spec.plain_password.clone(),
                expired_at: user
                    .expired_at
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| "长期有效".to_string()),
                uuid: user.uuid,
                created_at: user.created_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                subscribe_url,
            });
        }

        if req.download_csv {
            let mut csv = String::from("\u{FEFF}账号,密码,过期时间,UUID,创建时间,订阅地址\r\n");
            for item in &dtos {
                csv.push_str(&format!(
                    "{},{},{},{},{},{}\r\n",
                    csv_escape(&item.email),
                    csv_escape(&item.password),
                    csv_escape(&item.expired_at),
                    item.uuid,
                    csv_escape(&item.created_at),
                    csv_escape(&item.subscribe_url),
                ));
            }
            return Ok(AdminUserGenerateOutcome::BatchCsv(csv));
        }

        Ok(AdminUserGenerateOutcome::BatchJson(dtos))
    }

    pub async fn dump_users_csv(&self, req: &AdminUserBulkScopeRequest) -> AppResult<String> {
        let scope = Self::resolve_bulk_scope(req)?;
        let mut csv = String::from(
            "\u{FEFF}邮箱,余额,推广佣金,总流量,剩余流量,套餐到期时间,订阅计划,订阅地址\r\n",
        );

        const CHUNK_SIZE: i64 = 1000;
        let mut last_id: i64 = 0;
        loop {
            let users = self
                .store
                .list_users_by_scope_page(scope, req, last_id, CHUNK_SIZE)
                .await?;
            let page_len = users.len() as i64;
            if let Some(last) = users.last() {
                if last.user.id <= last_id {
                    break;
                }
                last_id = last.user.id;
            }
            for rel in users {
                let u = &rel.user;
                let sub_url = self.build_subscribe_url(&u.token).await;
                let bal = crate::services::telegram::cents_to_yuan_string(u.balance);
                let comm = crate::services::telegram::cents_to_yuan_string(u.commission_balance);
                let total_tf = format_traffic_bytes(u.transfer_enable);
                let rem_tf = format_traffic_bytes(u.remaining_traffic());
                let exp = u
                    .expired_at
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| "长期有效".to_string());
                let plan_name = rel.plan_name.as_deref().unwrap_or("无订阅");

                csv.push_str(&format!(
                    "{},{},{},{},{},{},{},{}\r\n",
                    csv_escape(&u.email),
                    bal,
                    comm,
                    csv_escape(&total_tf),
                    csv_escape(&rem_tf),
                    csv_escape(&exp),
                    csv_escape(plan_name),
                    csv_escape(&sub_url),
                ));
            }
            if page_len < CHUNK_SIZE {
                break;
            }
        }
        Ok(csv)
    }

    pub async fn send_mass_mail(&self, req: &AdminUserSendMailRequest) -> AppResult<usize> {
        if req.subject.trim().is_empty() || req.content.trim().is_empty() {
            return Err(AppError::validation("主题和内容不能为空"));
        }
        let scope_req = AdminUserBulkScopeRequest {
            scope: req.scope.clone(),
            user_ids: req.user_ids.clone(),
            filter: req.filter.clone(),
            sort: req.sort.clone(),
        };
        let scope = Self::resolve_bulk_scope(&scope_req)?;

        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self.settings.get_string("app_url", "").await?;
        let now_str = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();

        use futures_util::stream::{self, StreamExt};
        const CHUNK_SIZE: i64 = 1000;
        let mut last_id: i64 = 0;
        let mut sent_count = 0usize;

        loop {
            let users = self
                .store
                .list_users_by_scope_page(scope, &scope_req, last_id, CHUNK_SIZE)
                .await?;
            let page_len = users.len() as i64;
            if let Some(last) = users.last() {
                if last.user.id <= last_id {
                    break;
                }
                last_id = last.user.id;
            }
            if users.is_empty() {
                break;
            }

            let mail_requests: Vec<SendMailRequest> = users
                .into_iter()
                .map(|rel| {
                    let u = &rel.user;
                    let mut placeholders = HashMap::new();
                    placeholders.insert("app.name".to_string(), app_name.clone());
                    placeholders.insert("app.url".to_string(), frontend_url(&app_url));
                    placeholders.insert("now".to_string(), now_str.clone());
                    placeholders.insert("user.id".to_string(), u.id.to_string());
                    placeholders.insert("user.email".to_string(), u.email.clone());
                    placeholders.insert("user.uuid".to_string(), u.uuid.to_string());
                    placeholders.insert(
                        "user.plan_name".to_string(),
                        rel.plan_name.clone().unwrap_or_default(),
                    );
                    placeholders.insert(
                        "user.expired_at".to_string(),
                        u.expired_at
                            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_default(),
                    );
                    placeholders.insert(
                        "user.transfer_enable".to_string(),
                        u.transfer_enable.to_string(),
                    );
                    placeholders.insert(
                        "user.transfer_used".to_string(),
                        u.total_used_traffic().to_string(),
                    );
                    placeholders.insert(
                        "user.transfer_left".to_string(),
                        u.remaining_traffic().to_string(),
                    );

                    let rendered_subject = render_placeholders(&req.subject, &placeholders);
                    let rendered_content = render_placeholders(&req.content, &placeholders);

                    let mut tpl_vars = HashMap::new();
                    tpl_vars.insert("name".to_string(), app_name.clone());
                    tpl_vars.insert("url".to_string(), frontend_url(&app_url));
                    tpl_vars.insert("content".to_string(), rendered_content);

                    SendMailRequest {
                        email: u.email.clone(),
                        subject: rendered_subject,
                        template_name: "notify".to_string(),
                        template_vars: tpl_vars,
                    }
                })
                .collect();

            // Dispatch with bounded concurrency (8 workers) per page and ONLY count mails whose SMTP
            // delivery genuinely succeeded (`Ok(None)`, not `Ok(Some(smtp_err))` or `Err(_)`).
            let mail_svc = self.mail.clone();
            let outcomes: Vec<bool> = stream::iter(mail_requests)
                .map(move |mail_req| {
                    let svc = mail_svc.clone();
                    async move { matches!(svc.send_email(mail_req).await, Ok(None)) }
                })
                .buffer_unordered(8)
                .collect()
                .await;

            sent_count += outcomes.into_iter().filter(|&ok| ok).count();
            if page_len < CHUNK_SIZE {
                break;
            }
        }
        Ok(sent_count)
    }

    /// Fast cutoff (best-effort, `fast_cutoff_enable`-gated): after an
    /// admin ban / expiry / quota edit, immediately push
    /// `sync.user.delta` removal for the affected users who are now
    /// cutoff, instead of waiting for their next traffic report or
    /// the periodic check job. Never fails the admin operation —
    /// errors are logged and the legacy paths remain the fallback.
    async fn push_fast_cutoff_removal(&self, user_ids: &[i64]) {
        if user_ids.is_empty() {
            return;
        }
        let enabled = self
            .settings
            .get_bool(crate::services::server::FAST_CUTOFF_ENABLE_KEY, true)
            .await
            .unwrap_or(false);
        if !enabled {
            return;
        }
        let cutoff = match self.store.find_cutoff_users_by_ids(user_ids).await {
            Ok(users) => users,
            Err(err) => {
                tracing::warn!(error = %err, "Fast-cutoff admin lookup failed; legacy removal paths remain fallback");
                return;
            }
        };
        if cutoff.is_empty() {
            return;
        }
        let servers = match self.store.list_servers().await {
            Ok(servers) => servers,
            Err(err) => {
                tracing::warn!(error = %err, "Fast-cutoff admin server lookup failed; legacy removal paths remain fallback");
                return;
            }
        };
        let mut by_group: BTreeMap<i64, Vec<crate::services::server::CutoffUser>> = BTreeMap::new();
        for user in cutoff {
            by_group.entry(user.group_id).or_default().push(user);
        }
        for (group_id, users) in by_group {
            let server_ids: Vec<i64> = servers
                .iter()
                .filter(|srv| srv.enabled.unwrap_or(true))
                .filter(|srv| {
                    crate::services::server::extract_server_group_ids(srv).contains(&group_id)
                })
                .map(|srv| srv.id)
                .collect();
            if !server_ids.is_empty() {
                crate::services::server::push_user_removal_delta(
                    &self.node_registry,
                    &server_ids,
                    &users,
                )
                .await;
            }
        }
    }

    pub async fn ban_users(&self, req: &AdminUserBulkScopeRequest) -> AppResult<usize> {
        let scope = Self::resolve_bulk_scope(req)?;
        let banned_ids = self.store.ban_users_by_scope(scope, req).await?;
        if let Some(ref auth) = self.auth {
            use futures_util::stream::{self, StreamExt};

            // Invalidate concurrently: bulk bans must not wait for one Pub/Sub publish per user.
            stream::iter(banned_ids.iter().copied().map(|uid| {
                let auth = auth.clone();
                async move { auth.invalidate_user(uid).await }
            }))
            .buffer_unordered(16)
            .collect::<Vec<()>>()
            .await;
        }
        if !banned_ids.is_empty() {
            self.node_registry.bump_users_cache_epoch();
            self.push_fast_cutoff_removal(&banned_ids).await;
        }
        Ok(banned_ids.len())
    }

    pub async fn reset_user_secret(&self, id: i64) -> AppResult<bool> {
        let ok = self
            .store
            .reset_user_secret(id, &random_hex_32(), Uuid::new_v4())
            .await?;
        if !ok {
            return Err(AppError::business(404, 400202, "用户不存在"));
        }
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(id).await;
        }
        self.node_registry.bump_users_cache_epoch();
        Ok(true)
    }

    pub async fn set_invite_user(&self, req: &AdminSetInviteUserRequest) -> AppResult<bool> {
        if self.store.find_user_by_id(req.id).await?.is_none() {
            return Err(AppError::business(404, 400202, "用户不存在"));
        }
        if let Some(parent_id) = req.invite_user_id {
            if parent_id == req.id {
                return Err(AppError::validation("邀请关系不能形成循环"));
            }
            if self.store.find_user_by_id(parent_id).await?.is_none() {
                return Err(AppError::validation("邀请人不存在"));
            }
            // Traverse ancestor chain to prevent cycles (`UserController::setInviteUser`)
            let mut visited = HashSet::new();
            visited.insert(req.id);
            let mut cursor = Some(parent_id);
            while let Some(cur) = cursor {
                if !visited.insert(cur) {
                    return Err(AppError::validation("邀请关系不能形成循环"));
                }
                cursor = self
                    .store
                    .find_user_by_id(cur)
                    .await?
                    .and_then(|u| u.user.invite_user_id);
            }
        }
        self.store.set_user_invite(req.id, req.invite_user_id).await
    }

    pub async fn destroy_user(&self, id: i64) -> AppResult<bool> {
        if !self.store.destroy_user(id).await? {
            return Err(AppError::business(404, 400202, "用户不存在"));
        }
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(id).await;
        }
        Ok(true)
    }

    // =========================================================================
    // 5b. Batch user operations (explicit id list)
    //
    // Every operation loops over the existing single-user service methods and
    // reports a per-item outcome. The batch never aborts on one bad id.
    // Each single-user call commits on its own (per-item transactions):
    // a failure rolls back only that item, successes before/after it stay
    // committed. This is deliberate — an admin re-running the batch after a
    // partial failure only retries the failed ids.
    // =========================================================================

    pub async fn batch_set_banned(
        &self,
        req: &BatchSetBannedRequest,
    ) -> AppResult<BatchUserResult> {
        let ids = validate_batch_user_ids(&req.ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let outcome = if req.banned {
                let scope_req = AdminUserBulkScopeRequest {
                    scope: Some("selected".to_string()),
                    user_ids: vec![id],
                    filter: Vec::new(),
                    sort: Vec::new(),
                };
                match self.ban_users(&scope_req).await {
                    Ok(affected) if affected > 0 => Ok(()),
                    // `ban_users` returns a count, not an error, for ids that
                    // match no row: the only way a single id bans zero rows is
                    // that the user does not exist (banning is idempotent for
                    // an existing user).
                    Ok(_) => Err(AppError::business(404, 400202, "用户不存在")),
                    Err(err) => Err(err),
                }
            } else {
                let update_req = AdminUserUpdateRequest {
                    id,
                    banned: Some(false),
                    ..Default::default()
                };
                self.update_user(&update_req).await.map(|_| ())
            };
            items.push(batch_item_result(id, outcome));
        }
        Ok(collect_batch_user_result(items))
    }

    pub async fn batch_destroy_users(&self, ids: &[i64]) -> AppResult<BatchUserResult> {
        let ids = validate_batch_user_ids(ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let outcome = self.destroy_user(id).await.map(|_| ());
            items.push(batch_item_result(id, outcome));
        }
        Ok(collect_batch_user_result(items))
    }

    pub async fn batch_reset_user_secrets(&self, ids: &[i64]) -> AppResult<BatchUserResult> {
        let ids = validate_batch_user_ids(ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let outcome = self.reset_user_secret(id).await.map(|_| ());
            items.push(batch_item_result(id, outcome));
        }
        Ok(collect_batch_user_result(items))
    }

    pub async fn batch_reset_user_traffic(
        &self,
        ids: &[i64],
        admin_id: i64,
    ) -> AppResult<BatchUserResult> {
        let ids = validate_batch_user_ids(ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let outcome = self
                .traffic_reset_manual(
                    &ManualTrafficResetRequest {
                        user_id: id,
                        reason: None,
                    },
                    admin_id,
                )
                .await
                .map(|_| ());
            items.push(batch_item_result(id, outcome));
        }
        Ok(collect_batch_user_result(items))
    }

    // =========================================================================
    // 6. Coupons
    // =========================================================================

    fn map_coupon_dto(c: Coupon) -> AdminCouponDto {
        AdminCouponDto {
            id: c.id,
            code: c.code,
            name: c.name,
            coupon_type: c.coupon_type,
            value: c.value,
            show: c.show,
            limit_use: c.limit_use,
            limit_use_with_user: c.limit_use_with_user,
            limit_plan_ids: c.limit_plan_ids.map(|j| j.0),
            limit_period: c.limit_period.map(|j| j.0),
            started_at: c.started_at,
            ended_at: c.ended_at,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }

    pub async fn fetch_coupons(
        &self,
        query: &AdminCouponQuery,
    ) -> AppResult<PaginatedData<AdminCouponDto>> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 200);
        let (rows, total) = self.store.query_coupons(query).await?;
        let data = rows.into_iter().map(Self::map_coupon_dto).collect();
        Ok(PaginatedData::new(total, current, page_size, data))
    }

    pub async fn generate_coupon(
        &self,
        req: &CouponGenerateRequest,
    ) -> AppResult<CouponGenerateOutcome> {
        if req.name.trim().is_empty() {
            return Err(AppError::validation("名称不能为空"));
        }
        if !matches!(req.coupon_type, 1 | 2) {
            return Err(AppError::validation("类型格式有误"));
        }
        let started_at = DateTime::from_timestamp(req.started_at, 0)
            .ok_or_else(|| AppError::validation("开始时间格式有误"))?;
        let ended_at = DateTime::from_timestamp(req.ended_at, 0)
            .ok_or_else(|| AppError::validation("结束时间格式有误"))?;

        if let Some(count) = req.generate_count
            && count > 0
        {
            if count > 500 {
                return Err(AppError::validation("生成数量最大为500个"));
            }
            let now = Utc::now();
            let mut specs = Vec::with_capacity(count as usize);
            for _ in 0..count {
                specs.push(NewCouponSpec {
                    code: random_alphanum(8),
                    name: req.name.trim().to_string(),
                    coupon_type: req.coupon_type,
                    value: req.value,
                    show: true,
                    limit_use: req.limit_use,
                    limit_use_with_user: req.limit_use_with_user,
                    limit_plan_ids: req.limit_plan_ids.clone(),
                    limit_period: req.limit_period.clone(),
                    started_at,
                    ended_at,
                });
            }
            self.store.insert_coupons_batch(&specs).await?;

            let mut csv = String::from(
                "名称,类型,金额或比例,开始时间,结束时间,可用次数,可用于订阅,券码,生成时间\r\n",
            );
            let start_s = started_at.format("%Y-%m-%d %H:%M:%S").to_string();
            let end_s = ended_at.format("%Y-%m-%d %H:%M:%S").to_string();
            let create_s = now.format("%Y-%m-%d %H:%M:%S").to_string();
            let type_s = if req.coupon_type == 1 {
                "金额"
            } else {
                "比例"
            };
            let val_s = if req.coupon_type == 1 {
                crate::services::telegram::cents_to_yuan_string(req.value)
            } else {
                req.value.to_string()
            };
            let limit_use_s = req
                .limit_use
                .map(|v| v.to_string())
                .unwrap_or_else(|| "不限制".to_string());
            let plans_s = req
                .limit_plan_ids
                .as_ref()
                .filter(|v| !v.is_empty())
                .map(|ids| {
                    ids.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("/")
                })
                .unwrap_or_else(|| "不限制".to_string());

            for s in &specs {
                csv.push_str(&format!(
                    "{},{type_s},{val_s},{start_s},{end_s},{limit_use_s},{plans_s},{},{create_s}\r\n",
                    csv_escape(&s.name),
                    s.code
                ));
            }
            return Ok(CouponGenerateOutcome::BatchCsv(csv));
        }

        let code = req
            .code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| random_alphanum(8));
        let spec = NewCouponSpec {
            code,
            name: req.name.trim().to_string(),
            coupon_type: req.coupon_type,
            value: req.value,
            show: false,
            limit_use: req.limit_use,
            limit_use_with_user: req.limit_use_with_user,
            limit_plan_ids: req.limit_plan_ids.clone(),
            limit_period: req.limit_period.clone(),
            started_at,
            ended_at,
        };
        self.store.save_coupon(req.id, &spec).await?;
        Ok(CouponGenerateOutcome::Saved)
    }

    pub async fn toggle_coupon_show(&self, id: i64) -> AppResult<bool> {
        if !self.store.toggle_coupon_show(id).await? {
            return Err(AppError::business(404, 400202, "优惠券不存在"));
        }
        Ok(true)
    }

    pub async fn update_coupon(&self, req: &CouponUpdateRequest) -> AppResult<bool> {
        let show = req.show.unwrap_or(false);
        if !self.store.update_coupon_show(req.id, show).await? {
            return Err(AppError::business(404, 400201, "优惠券不存在"));
        }
        Ok(true)
    }

    pub async fn drop_coupon(&self, id: i64) -> AppResult<bool> {
        if !self.store.drop_coupon(id).await? {
            return Err(AppError::business(404, 400202, "优惠券不存在"));
        }
        Ok(true)
    }

    // =========================================================================
    // 7. Gift Cards
    // =========================================================================

    pub fn gift_card_types(&self) -> BTreeMap<i16, &'static str> {
        // Built from `gift_card_type_name` (single source of truth in the
        // gift-card service) so a new card type shows up here automatically.
        BTreeMap::from([
            (1, gift_card_type_name(1)),
            (2, gift_card_type_name(2)),
            (3, gift_card_type_name(3)),
            (4, gift_card_type_name(4)),
        ])
    }

    pub async fn fetch_gift_templates(
        &self,
        query: &GiftCardTemplateQuery,
    ) -> AppResult<PaginatedData<GiftCardTemplateDto>> {
        let page = query.page.unwrap_or(1).max(1);
        let per_page = query.per_page.unwrap_or(15).clamp(1, 1000);
        let (rows, total) = self.store.query_gift_templates(query).await?;
        let data = rows
            .into_iter()
            .map(|r| {
                let t = r.template;
                GiftCardTemplateDto {
                    id: t.id,
                    name: t.name,
                    description: t.description,
                    type_name: gift_card_type_name(t.card_type).to_string(),
                    card_type: t.card_type,
                    status: t.status,
                    conditions: t.conditions.map(|j| j.0),
                    rewards: t.rewards.0,
                    limits: t.limits.map(|j| j.0),
                    special_config: t.special_config.map(|j| j.0),
                    icon: t.icon,
                    background_image: t.background_image,
                    theme_color: t.theme_color,
                    sort: t.sort,
                    admin_id: t.admin_id,
                    codes_count: r.codes_count,
                    used_count: r.used_count,
                    created_at: t.created_at,
                    updated_at: t.updated_at,
                }
            })
            .collect();
        Ok(PaginatedData::new(total, page, per_page, data))
    }

    pub async fn create_gift_template(
        &self,
        req: &GiftCardTemplateCreateRequest,
        admin_id: i64,
    ) -> AppResult<GiftCardTemplate> {
        if req.name.trim().is_empty() {
            return Err(AppError::validation("礼品卡名称不能为空"));
        }
        if !matches!(req.card_type, 1..=4) {
            return Err(AppError::validation("无效的礼品卡类型"));
        }
        if !req.rewards.is_object() && !req.rewards.is_array() {
            return Err(AppError::validation("奖励配置不能为空"));
        }
        validate_gift_card_conditions(req.conditions.as_ref()).map_err(AppError::validation)?;
        validate_gift_card_limits(req.limits.as_ref()).map_err(AppError::validation)?;
        validate_gift_card_special_config(req.special_config.as_ref())
            .map_err(AppError::validation)?;
        validate_gift_card_rewards(req.card_type, &req.rewards, req.special_config.as_ref())
            .map_err(AppError::validation)?;
        self.validate_gift_template_plan_ids(req.card_type, &req.rewards, req.conditions.as_ref())
            .await?;
        self.store.create_gift_template(req, admin_id).await
    }

    /// Rejects template rewards/conditions that reference a plan id that does
    /// not exist (a plan card bound to a missing plan could never redeem).
    async fn validate_gift_template_plan_ids(
        &self,
        _card_type: i16,
        rewards: &Value,
        conditions: Option<&Value>,
    ) -> AppResult<()> {
        let mut ids: Vec<i64> = vec![];
        if let Some(pid) = rewards.get("plan_id").and_then(Value::as_i64) {
            ids.push(pid);
        }
        if let Some(obj) = conditions.and_then(Value::as_object) {
            for key in ["plan_ids", "allowed_plans"] {
                if let Some(arr) = obj.get(key).and_then(Value::as_array) {
                    ids.extend(arr.iter().filter_map(Value::as_i64));
                }
            }
        }
        for pid in ids {
            if self.store.find_plan(pid).await?.is_none() {
                return Err(AppError::validation(format!("套餐不存在: {pid}")));
            }
        }
        Ok(())
    }

    pub async fn update_gift_template(
        &self,
        req: &GiftCardTemplateUpdateRequest,
    ) -> AppResult<GiftCardTemplate> {
        if let Some(ct) = req.card_type
            && !matches!(ct, 1..=4)
        {
            return Err(AppError::validation("无效的礼品卡类型"));
        }
        // Update is partial: validate the MERGED template so cross-field
        // rules (e.g. min <= max) still hold when only one side changes.
        if req.conditions.is_some()
            || req.limits.is_some()
            || req.special_config.is_some()
            || req.rewards.is_some()
            || req.card_type.is_some()
        {
            let current = self
                .store
                .find_gift_template(req.id)
                .await?
                .ok_or_else(|| AppError::NotFound("模板不存在".to_string()))?;
            let card_type = req.card_type.unwrap_or(current.card_type);
            let rewards = req.rewards.clone().unwrap_or(current.rewards.0);
            let conditions = match &req.conditions {
                Some(Some(v)) => Some(v.clone()),
                Some(None) => None,
                None => current.conditions.map(|c| c.0),
            };
            let limits = match &req.limits {
                Some(Some(v)) => Some(v.clone()),
                Some(None) => None,
                None => current.limits.map(|c| c.0),
            };
            let special = match &req.special_config {
                Some(Some(v)) => Some(v.clone()),
                Some(None) => None,
                None => current.special_config.map(|c| c.0),
            };
            validate_gift_card_conditions(conditions.as_ref()).map_err(AppError::validation)?;
            validate_gift_card_limits(limits.as_ref()).map_err(AppError::validation)?;
            validate_gift_card_special_config(special.as_ref()).map_err(AppError::validation)?;
            validate_gift_card_rewards(card_type, &rewards, special.as_ref())
                .map_err(AppError::validation)?;
            self.validate_gift_template_plan_ids(card_type, &rewards, conditions.as_ref())
                .await?;
        }
        self.store.update_gift_template(req).await
    }

    pub async fn delete_gift_template(&self, id: i64) -> AppResult<bool> {
        if !self.store.delete_gift_template(id).await? {
            return Err(AppError::NotFound("模板不存在".to_string()));
        }
        Ok(true)
    }

    pub async fn generate_gift_codes(
        &self,
        req: &GiftCardGenerateCodesRequest,
    ) -> AppResult<GiftCardGenerateCodesOutcome> {
        if req.count == 0 || req.count > 10_000 {
            return Err(AppError::validation("生成数量须在 1 到 10000 之间"));
        }
        let prefix = req.prefix.as_deref().unwrap_or("GC").trim();
        if prefix.len() > 10
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(AppError::validation(
                "前缀只能包含大写字母和数字，且不超过10位",
            ));
        }

        let template = self
            .store
            .find_gift_template(req.template_id)
            .await?
            .ok_or_else(|| AppError::NotFound("模板不存在".to_string()))?;
        if !template.status {
            return Err(AppError::business(400, 400, "模板已被禁用"));
        }

        let max_usage = req.max_usage.unwrap_or(1).clamp(1, 1000);
        let expires_at = req
            .expires_hours
            .filter(|&h| h > 0)
            .map(|h| Utc::now() + Duration::hours(h));
        let batch_id = format!("batch_{}", random_alphanum(12));

        let mut seen = HashSet::with_capacity(req.count as usize);
        let mut specs = Vec::with_capacity(req.count as usize);
        for _ in 0..req.count {
            let mut code = format!("{prefix}{}", random_upper_alphanum(12));
            while !seen.insert(code.clone()) {
                code = format!("{prefix}{}", random_upper_alphanum(12));
            }
            specs.push(NewGiftCardCodeSpec {
                template_id: template.id,
                code,
                batch_id: batch_id.clone(),
                expires_at,
                max_usage,
            });
        }

        let created = self.store.insert_gift_codes_batch(&specs).await?;

        if req.download_csv {
            let rewards_str = serde_json::to_string(&template.rewards.0).unwrap_or_default();
            let mut csv = String::from(
                "\u{FEFF}兑换码,前缀,有效期,最大使用次数,批次号,创建时间,模板名称,模板类型,模板奖励,状态\r\n",
            );
            for c in &created {
                let exp = c
                    .expires_at
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| "长期有效".to_string());
                let created_s = c.created_at.format("%Y-%m-%d %H:%M:%S").to_string();
                csv.push_str(&format!(
                    "{},{},{},{},{},{},{},{},{},{}\r\n",
                    c.code,
                    prefix,
                    exp,
                    c.max_usage,
                    batch_id,
                    created_s,
                    csv_escape(&template.name),
                    template.card_type,
                    csv_escape(&rewards_str),
                    gift_card_status_name(c.status),
                ));
            }
            return Ok(GiftCardGenerateCodesOutcome::Csv(csv));
        }

        Ok(GiftCardGenerateCodesOutcome::Json(
            GiftCardBatchGeneratedDto {
                batch_id,
                count: created.len(),
                message: "生成成功".to_string(),
            },
        ))
    }

    pub async fn fetch_gift_codes(
        &self,
        query: &GiftCardCodeQuery,
    ) -> AppResult<PaginatedData<GiftCardCodeDto>> {
        let page = query.page.unwrap_or(1).max(1);
        let per_page = query.per_page.unwrap_or(15).clamp(1, 500);
        let (rows, total) = self.store.query_gift_codes(query).await?;
        let data = rows
            .into_iter()
            .map(|r| {
                let c = r.code;
                GiftCardCodeDto {
                    id: c.id,
                    template_id: c.template_id,
                    template_name: r.template_name,
                    code: c.code,
                    batch_id: c.batch_id,
                    status_name: gift_card_status_name(c.status).to_string(),
                    status: c.status,
                    user_id: c.user_id,
                    user_email: r.user_email.as_deref().map(mask_email),
                    used_at: c.used_at,
                    expires_at: c.expires_at,
                    usage_count: c.usage_count,
                    max_usage: c.max_usage,
                    created_at: c.created_at,
                }
            })
            .collect();
        Ok(PaginatedData::new(total, page, per_page, data))
    }

    pub async fn toggle_gift_code(&self, req: &GiftCardToggleCodeRequest) -> AppResult<Value> {
        let code = self
            .store
            .find_gift_code(req.id)
            .await?
            .ok_or_else(|| AppError::NotFound("兑换码不存在".to_string()))?;

        let new_status = match req.action.as_str() {
            "disable" => 3,
            "enable" => {
                if code.status == 3 {
                    0
                } else {
                    code.status
                }
            }
            _ => return Err(AppError::validation("action 必须为 disable 或 enable")),
        };
        self.store
            .update_gift_code(&GiftCardUpdateCodeRequest {
                id: code.id,
                expires_at: None,
                max_usage: None,
                status: Some(new_status),
            })
            .await?;
        Ok(json!({
            "message": if req.action == "disable" { "已禁用" } else { "已启用" }
        }))
    }

    pub async fn export_gift_codes_txt(&self, batch_id: &str) -> AppResult<String> {
        let codes = self.store.list_gift_codes_by_batch(batch_id).await?;
        if codes.is_empty() {
            return Err(AppError::NotFound("批次不存在或无兑换码".to_string()));
        }
        Ok(codes.join("\n"))
    }

    pub async fn update_gift_code(
        &self,
        req: &GiftCardUpdateCodeRequest,
    ) -> AppResult<GiftCardCode> {
        self.store.update_gift_code(req).await
    }

    pub async fn delete_gift_code(&self, id: i64) -> AppResult<Value> {
        self.store.delete_gift_code(id).await?;
        Ok(json!({ "message": "删除成功" }))
    }

    pub async fn fetch_gift_usages(
        &self,
        query: &GiftCardUsageQuery,
    ) -> AppResult<PaginatedData<GiftCardUsageDto>> {
        let page = query.page.unwrap_or(1).max(1);
        let per_page = query.per_page.unwrap_or(15).clamp(1, 500);
        let (rows, total) = self.store.query_gift_usages(query).await?;
        let data = rows
            .into_iter()
            .map(|r| GiftCardUsageDto {
                id: r.id,
                code: r.code,
                template_name: r.template_name,
                user_email: r.user_email,
                invite_user_email: r.invite_user_email.as_deref().map(mask_email),
                rewards_given: r.rewards_given,
                invite_rewards: r.invite_rewards,
                multiplier_applied: f64::from(r.multiplier_bps) / 10_000.0,
                created_at: r.created_at,
            })
            .collect();
        Ok(PaginatedData::new(total, page, per_page, data))
    }

    pub async fn gift_card_statistics(
        &self,
        query: &GiftCardStatisticsQuery,
    ) -> AppResult<GiftCardStatisticsDto> {
        let now = Utc::now();
        // Default range is the last 30 Shanghai calendar days (the store
        // groups by `AT TIME ZONE 'Asia/Shanghai'`).
        let cst_now = now.with_timezone(&CST);
        let start = query.start_date.clone().unwrap_or_else(|| {
            (cst_now - Duration::days(30))
                .format("%Y-%m-%d")
                .to_string()
        });
        let end = query
            .end_date
            .clone()
            .unwrap_or_else(|| cst_now.format("%Y-%m-%d").to_string());
        self.store.gift_card_statistics(&start, &end).await
    }

    // =========================================================================
    // 8. Tickets
    // =========================================================================

    pub async fn fetch_tickets(&self, query: &AdminTicketQuery) -> AppResult<Value> {
        if let Some(id) = query.id {
            let rec = self
                .store
                .find_ticket_detail(id)
                .await?
                .ok_or_else(|| AppError::business(404, 400202, "工单不存在"))?;
            let user_dto = match rec.user {
                Some(u) => Some(self.map_user_dto(u).await),
                None => None,
            };
            let owner_id = rec.ticket.user_id;
            let app_url = self.settings.get_opt_string("app_url").await?;
            let hosts_raw = self
                .settings
                .get_opt_string(crate::services::ticket_image::TICKET_IMAGE_HOSTS_SETTING_KEY)
                .await?
                .unwrap_or_default();
            let hosts = crate::services::ticket_image::parse_image_hosts(&hosts_raw);
            let hosts_enabled = self
                .settings
                .get_bool(
                    crate::services::ticket_image::TICKET_IMAGE_HOSTS_ENABLED_SETTING_KEY,
                    true,
                )
                .await?;
            let messages: Vec<AdminTicketMessageDto> = rec
                .messages
                .into_iter()
                .map(|m| {
                    let linked_images = crate::services::ticket_image::extract_allowed_image_links(
                        &m.message,
                        app_url.as_deref(),
                        &hosts,
                        hosts_enabled,
                    );
                    AdminTicketMessageDto {
                        id: m.id,
                        user_id: m.user_id,
                        ticket_id: m.ticket_id,
                        message: m.message,
                        is_me: m.user_id == owner_id,
                        is_admin: m.user_id != owner_id,
                        images: m.images.0.clone(),
                        linked_images,
                        created_at: m.created_at,
                        updated_at: m.updated_at,
                    }
                })
                .collect();
            let detail = AdminTicketDetailDto {
                id: rec.ticket.id,
                user_id: rec.ticket.user_id,
                subject: rec.ticket.subject,
                level: rec.ticket.level,
                status: rec.ticket.status,
                reply_status: rec.ticket.reply_status,
                last_reply_user_id: rec.ticket.last_reply_user_id,
                user: user_dto,
                created_at: rec.ticket.created_at,
                updated_at: rec.ticket.updated_at,
                messages,
            };
            return Ok(json!(detail));
        }

        let (rows, total) = self.store.query_tickets(query).await?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let user_dto = match row.user {
                Some(u) => Some(self.map_user_dto(u).await),
                None => None,
            };
            items.push(AdminTicketItemDto {
                id: row.ticket.id,
                user_id: row.ticket.user_id,
                subject: row.ticket.subject,
                level: row.ticket.level,
                status: row.ticket.status,
                reply_status: row.ticket.reply_status,
                last_reply_user_id: row.ticket.last_reply_user_id,
                user: user_dto,
                created_at: row.ticket.created_at,
                updated_at: row.ticket.updated_at,
            });
        }
        Ok(json!(AdminTicketPageDto { data: items, total }))
    }

    pub async fn reply_ticket(
        &self,
        req: &AdminTicketReplyRequest,
        admin_user_id: i64,
    ) -> AppResult<TicketReplyResultDto> {
        let (_ticket, _ticket_msg, mail_sent) = self
            .ops
            .reply_ticket_by_admin(req.id, &req.message, req.images.clone(), admin_user_id)
            .await?;
        Ok(TicketReplyResultDto { mail_sent })
    }

    /// Reads the global `ticket_image_upload_enable` switch live
    /// (default true). The admin upload endpoint gates on this.
    pub async fn ticket_image_upload_enabled(&self) -> AppResult<bool> {
        crate::services::ticket_image::ticket_image_upload_enabled(&self.settings).await
    }

    pub async fn close_ticket(&self, id: i64) -> AppResult<bool> {
        self.ops.close_ticket_admin(id).await
    }

    // =========================================================================
    // 9. Payments
    // =========================================================================

    pub fn payment_methods(&self) -> Vec<String> {
        list_payment_method_names()
    }

    pub async fn fetch_payments(&self) -> AppResult<Vec<AdminPaymentDto>> {
        let app_url = self.settings.get_string("app_url", "").await?;
        let base_origin_owned = origin_url(&app_url);
        let base_origin = base_origin_owned.trim_end_matches('/');
        let rows = self.store.list_payments().await?;

        Ok(rows
            .into_iter()
            .map(|p: Payment| {
                let path = format!("/api/v1/guest/payment/notify/{}/{}", p.payment, p.uuid);
                let notify_url = match p
                    .notify_domain
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(domain) => format!("{}{path}", domain.trim_end_matches('/')),
                    None => format!("{base_origin}{path}"),
                };
                // F-25: gateway secrets are masked, never returned in full.
                let config = mask_payment_config(&p.payment, p.config.0);
                AdminPaymentDto {
                    id: p.id,
                    uuid: p.uuid,
                    payment: p.payment,
                    name: p.name,
                    icon: p.icon,
                    config,
                    notify_domain: p.notify_domain,
                    notify_url,
                    handling_fee_fixed: p.handling_fee_fixed,
                    handling_fee_percent: p
                        .handling_fee_percent_bps
                        .map(|bps| f64::from(bps) / 100.0),
                    enable: p.enable,
                    sort: p.sort,
                    created_at: p.created_at,
                    updated_at: p.updated_at,
                }
            })
            .collect())
    }

    pub async fn get_payment_form(
        &self,
        req: &PaymentFormRequest,
    ) -> AppResult<BTreeMap<String, PaymentFormFieldDto>> {
        let existing_cfg = if let Some(id) = req.id {
            self.store.find_payment(id).await?.map(|p| p.config.0)
        } else {
            None
        };
        let mut form = payment_driver_form(&req.payment, existing_cfg.as_ref())?;
        // F-25: form field values for secrets are masked, never returned in full.
        for key in payment_secret_keys(&req.payment) {
            if let Some(field) = form.get_mut(*key)
                && let Value::String(s) = &mut field.value
                && !s.trim().is_empty()
            {
                *s = MASKED_SECRET.to_string();
            }
        }
        Ok(form)
    }

    pub async fn save_payment(&self, req: &PaymentSaveRequest) -> AppResult<bool> {
        let app_url = self.settings.get_string("app_url", "").await?;
        if app_url.trim().is_empty() {
            return Err(AppError::business(400, 400, "请在站点配置中配置站点地址"));
        }
        if req.name.trim().is_empty() {
            return Err(AppError::validation("显示名称不能为空"));
        }
        if req.payment.trim().is_empty() {
            return Err(AppError::validation("网关参数不能为空"));
        }
        // R-M1 allowlist: only a method the driver registry resolves may
        // be saved, stored under its canonical name. An unknown/typo'd
        // method must not create a row that settles payments (the
        // registry resolves case-insensitively and alias-aware) while
        // masking/form/schema miss it.
        let canonical_method = canonical_payment_method(&req.payment).ok_or_else(|| {
            AppError::validation(format!("未知的支付方式：{}", req.payment.trim()))
        })?;
        if let Some(ref domain) = req.notify_domain
            && !domain.trim().is_empty()
            && validate_public_http_url(domain.trim(), false).is_err()
        {
            return Err(AppError::validation(
                "自定义通知域名格式有误，必须为合法 http(s):// 地址",
            ));
        }
        let handling_fee_percent_bps = match &req.handling_fee_percent {
            Some(v) if !v.is_null() => {
                let raw = match v {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.trim().to_string(),
                    _ => return Err(AppError::validation("百分比手续费格式有误")),
                };
                if raw.is_empty() {
                    None
                } else {
                    let bps = parse_decimal_str_scaled(&raw, 2)
                        .ok_or_else(|| AppError::validation("百分比手续费格式有误"))?;
                    if !(0..=10_000).contains(&bps) {
                        return Err(AppError::validation("百分比手续费范围须在0-100之间"));
                    }
                    Some(i32::try_from(bps).unwrap_or(0))
                }
            }
            _ => None,
        };

        // F-25: masked placeholders in the submitted config mean "keep the stored
        // secret" — restore them from the stored payment config before persisting.
        // R-M1: restore against the canonical method, so an alias-spelled
        // row restores its secrets instead of persisting the mask literally.
        let stored_cfg = if let Some(id) = req.id {
            self.store.find_payment(id).await?.map(|p| p.config.0)
        } else {
            None
        };
        let config = restore_masked_payment_config(
            canonical_method,
            req.config.clone(),
            stored_cfg.as_ref(),
        );

        let spec = NormalizedPaymentSave {
            id: req.id,
            uuid: random_alphanum(8),
            payment: canonical_method.to_string(),
            name: req.name.trim().to_string(),
            icon: req.icon.clone(),
            config,
            notify_domain: req.notify_domain.clone().filter(|s| !s.trim().is_empty()),
            handling_fee_fixed: req.handling_fee_fixed,
            handling_fee_percent_bps,
        };
        self.store.save_payment(&spec).await
    }

    pub async fn toggle_payment(&self, id: i64) -> AppResult<bool> {
        if !self.store.toggle_payment(id).await? {
            return Err(AppError::business(404, 400202, "支付方式不存在"));
        }
        Ok(true)
    }

    pub async fn drop_payment(&self, id: i64) -> AppResult<bool> {
        if !self.store.drop_payment(id).await? {
            return Err(AppError::business(404, 400202, "支付方式不存在"));
        }
        Ok(true)
    }

    pub async fn sort_payments(&self, ids: &[i64]) -> AppResult<u64> {
        self.store.sort_payments(ids).await
    }

    // =========================================================================
    // 10. Notices & Knowledge
    // =========================================================================

    pub async fn list_notices(&self) -> AppResult<Vec<AdminNoticeDto>> {
        let rows = self.store.list_notices().await?;
        Ok(rows
            .into_iter()
            .map(|n: Notice| AdminNoticeDto {
                id: n.id,
                sort: n.sort,
                title: n.title,
                content: n.content,
                show: n.show,
                img_url: n.img_url,
                tags: n.tags.0,
                created_at: n.created_at,
                updated_at: n.updated_at,
            })
            .collect())
    }

    pub async fn save_notice(&self, req: &NoticeSaveRequest) -> AppResult<bool> {
        if req.title.trim().is_empty() {
            return Err(AppError::validation("标题不能为空"));
        }
        if req.content.trim().is_empty() {
            return Err(AppError::validation("内容不能为空"));
        }
        if let Some(ref url_s) = req.img_url
            && !url_s.trim().is_empty()
            && url::Url::parse(url_s.trim()).is_err()
        {
            return Err(AppError::validation("图片URL格式不正确"));
        }
        self.store.save_notice(req).await
    }

    pub async fn toggle_notice_show(&self, id: i64) -> AppResult<bool> {
        if !self.store.toggle_notice_show(id).await? {
            return Err(AppError::business(404, 400202, "公告不存在"));
        }
        Ok(true)
    }

    pub async fn drop_notice(&self, id: i64) -> AppResult<bool> {
        if !self.store.drop_notice(id).await? {
            return Err(AppError::business(404, 400202, "公告不存在"));
        }
        Ok(true)
    }

    pub async fn sort_notices(&self, ids: &[i64]) -> AppResult<u64> {
        self.store.sort_notices(ids).await
    }

    pub async fn fetch_knowledge(&self, id: Option<i64>) -> AppResult<Value> {
        if let Some(kid) = id {
            let k = self
                .store
                .find_knowledge(kid)
                .await?
                .ok_or_else(|| AppError::business(404, 400202, "知识不存在"))?;
            return Ok(json!(AdminKnowledgeDto {
                id: k.id,
                language: k.language,
                category: k.category,
                title: k.title,
                body: k.body,
                sort: k.sort,
                show: k.show,
                created_at: k.created_at,
                updated_at: k.updated_at,
            }));
        }
        let rows = self.store.list_knowledge().await?;
        let list: Vec<Value> = rows
            .into_iter()
            .map(|k: Knowledge| {
                json!({
                    "id": k.id,
                    "title": k.title,
                    "category": k.category,
                    "language": k.language,
                    "show": k.show,
                    "sort": k.sort,
                    "updated_at": k.updated_at.timestamp(),
                })
            })
            .collect();
        Ok(json!(list))
    }

    pub async fn list_knowledge_categories(&self) -> AppResult<Vec<String>> {
        self.store.list_knowledge_categories().await
    }

    pub async fn save_knowledge(&self, req: &KnowledgeSaveRequest) -> AppResult<bool> {
        if req.title.trim().is_empty()
            || req.category.trim().is_empty()
            || req.language.trim().is_empty()
            || req.body.trim().is_empty()
        {
            return Err(AppError::validation("标题、分类、语言与内容均不能为空"));
        }
        self.store.save_knowledge(req).await
    }

    pub async fn toggle_knowledge_show(&self, id: i64) -> AppResult<bool> {
        if !self.store.toggle_knowledge_show(id).await? {
            return Err(AppError::business(404, 400202, "知识不存在"));
        }
        Ok(true)
    }

    pub async fn drop_knowledge(&self, id: i64) -> AppResult<bool> {
        if !self.store.drop_knowledge(id).await? {
            return Err(AppError::business(404, 400202, "知识不存在"));
        }
        Ok(true)
    }

    pub async fn sort_knowledge(&self, ids: &[i64]) -> AppResult<u64> {
        self.store.sort_knowledge(ids).await
    }

    // =========================================================================
    // 11. Statistics & Traffic Reset Delegates
    // =========================================================================

    pub async fn stat_override(&self) -> AppResult<StatOverrideResponse> {
        self.stats.get_override().await
    }

    pub async fn stat_dashboard(&self) -> AppResult<StatDashboardResponse> {
        self.stats.get_stats().await
    }

    pub async fn stat_server_last_rank(&self) -> AppResult<Vec<ServerRankItemDto>> {
        self.stats.get_server_rank("today").await
    }

    pub async fn stat_server_yesterday_rank(&self) -> AppResult<Vec<ServerRankItemDto>> {
        self.stats.get_server_rank("yesterday").await
    }

    pub async fn stat_order(&self, query: &StatOrderQuery) -> AppResult<StatOrderResponse> {
        self.stats.get_order(query).await
    }

    pub async fn stat_user(&self, query: &StatUserQuery) -> AppResult<StatUserPageResponse> {
        self.stats.get_stat_user(query).await
    }

    pub async fn stat_ranking(&self, query: &StatRankingQuery) -> AppResult<Vec<Value>> {
        self.stats.get_ranking(query).await
    }

    pub async fn stat_record(&self, query: &StatRecordQuery) -> AppResult<Vec<Value>> {
        self.stats.get_stat_record(query).await
    }

    pub async fn stat_traffic_rank(
        &self,
        query: &StatTrafficRankQuery,
    ) -> AppResult<TrafficRankResponse> {
        self.stats.get_traffic_rank(query).await
    }

    pub async fn traffic_reset_logs(
        &self,
        filter: &TrafficResetLogFilter,
    ) -> AppResult<TrafficResetLogsResponse> {
        self.traffic_reset.list_logs(filter).await
    }

    pub async fn traffic_reset_stats(&self, days: i64) -> AppResult<TrafficResetStatsDto> {
        self.traffic_reset.get_stats(days).await
    }

    pub async fn traffic_reset_user_history(
        &self,
        user_id: i64,
        limit: i64,
    ) -> AppResult<UserTrafficResetHistoryResponse> {
        self.traffic_reset.get_user_history(user_id, limit).await
    }

    pub async fn traffic_reset_manual(
        &self,
        req: &ManualTrafficResetRequest,
        admin_id: i64,
    ) -> AppResult<ManualTrafficResetResult> {
        self.traffic_reset.manual_reset(req, admin_id).await
    }
}

fn validate_server_json_shapes(
    protocol_settings: &Value,
    custom_outbounds: Option<&Value>,
    custom_routes: Option<&Value>,
) -> AppResult<()> {
    if let Some(fm) = protocol_settings.get("finalmask")
        && !fm.is_null()
        && !fm.is_object()
    {
        return Err(AppError::validation(
            "finalmask 必须是 JSON 对象（例如 {\"tcp\": [...]}），不能是数组或基础类型",
        ));
    }

    if let Some(extra) = protocol_settings.pointer("/network_settings/extra")
        && !extra.is_null()
    {
        let Some(extra_map) = extra.as_object() else {
            return Err(AppError::validation(
                "XHTTP extra 必须是 JSON 对象（例如 {...}），不能是数组或基础类型",
            ));
        };
        if protocol_settings
            .get("network")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case("xhttp"))
            && let Some(headers) = extra_map.get("headers").and_then(Value::as_object)
            && headers.keys().any(|k| k.eq_ignore_ascii_case("host"))
        {
            return Err(AppError::validation(
                "XHTTP extra.headers 不能包含 Host 字段，请改用顶层伪装域名 (Host)",
            ));
        }
    }

    if let Some(co) = custom_outbounds
        && !co.is_null()
        && !co.is_array()
    {
        return Err(AppError::validation(
            "custom_outbounds 必须是 JSON 数组（例如 [...]）",
        ));
    }

    if let Some(cr) = custom_routes
        && !cr.is_null()
        && !cr.is_array()
    {
        return Err(AppError::validation(
            "custom_routes 必须是 JSON 数组（例如 [...]）",
        ));
    }

    Ok(())
}

fn value_as_template_str(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

// =============================================================================
// Batch user operation helpers (pure; unit-tested below)
// =============================================================================

/// Maximum ids accepted in one batch user request.
pub const BATCH_USER_MAX_IDS: usize = 500;

/// Validates a batch id list and returns it deduplicated in first-seen order.
/// Empty lists and oversized lists are rejected before any row is touched.
pub fn validate_batch_user_ids(ids: &[i64]) -> AppResult<Vec<i64>> {
    if ids.is_empty() {
        return Err(AppError::validation("请选择要操作的用户"));
    }
    if ids.len() > BATCH_USER_MAX_IDS {
        return Err(AppError::validation("一次最多操作 500 位用户"));
    }
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen.insert(id) {
            deduped.push(id);
        }
    }
    Ok(deduped)
}

fn batch_item_result(id: i64, outcome: AppResult<()>) -> BatchUserItemResult {
    match outcome {
        Ok(()) => BatchUserItemResult {
            id,
            success: true,
            error: None,
        },
        Err(err) => BatchUserItemResult {
            id,
            success: false,
            error: Some(err.to_string()),
        },
    }
}

fn collect_batch_user_result(items: Vec<BatchUserItemResult>) -> BatchUserResult {
    let succeeded = items.iter().filter(|item| item.success).count() as i64;
    let failed = items.len() as i64 - succeeded;
    BatchUserResult {
        items,
        succeeded,
        failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_available_status_matches_original_panel() {
        // Original `Server::getAvailableStatusAttribute` with CHECK_INTERVAL 300.
        let now = 1_700_000_000i64;
        // Never checked in -> offline.
        assert_eq!(node_available_status(None, None, now), 0);
        // Stale check-in -> offline.
        assert_eq!(node_available_status(Some(now - 300), Some(now), now), 0);
        assert_eq!(node_available_status(Some(now - 301), Some(now), now), 0);
        // Fresh check, no push -> online, no push.
        assert_eq!(node_available_status(Some(now - 10), None, now), 1);
        // Fresh check, stale push -> online, no push.
        assert_eq!(
            node_available_status(Some(now - 10), Some(now - 300), now),
            1
        );
        // Fresh check and fresh push -> online.
        assert_eq!(
            node_available_status(Some(now - 10), Some(now - 10), now),
            2
        );
    }

    #[test]
    fn protected_config_keys_are_rejected_by_save_config() {
        // R-L5: security kill-switches and the update.* namespace are never
        // writable through the generic config endpoint.
        for key in [
            "legacy_password_verify_enabled",
            "node_auth_require_machine_token",
            "telegram_api_base_allow_private",
            // Audit pass 1 M2: the 2FA master switch is a protected key.
            "admin_two_factor_enabled",
            // P3-L6: display-only flag (whether the admin-captcha value
            // was explicitly saved); the UI never sends it back.
            "admin_captcha_enable_explicit",
            "update.state",
            "update.check_cache",
            "update.check_cached_at",
            "update.backup_path",
            "update.target_tag",
            "update.anything_future",
        ] {
            assert!(is_protected_config_key(key), "{key} must be protected");
        }
        // Every key the admin UI legitimately sends stays writable.
        for key in [
            "app_name",
            "app_url",
            "server_token",
            "email_password",
            "telegram_bot_token",
            "secure_path",
            "frontend_theme",
            "server_ws_url",
            "subscribe_template_singbox",
            "redis_cache_enable",
            "captcha_type",
            "commission_withdraw_method",
        ] {
            assert!(!is_protected_config_key(key), "{key} must stay writable");
        }
    }

    #[test]
    fn config_allowlist_is_sorted() {
        // G-L7: `is_known_config_key` uses binary_search, so the list
        // must stay sorted. This guards future edits that append a key
        // at the end instead of in alphabetical order.
        assert!(
            KNOWN_CONFIG_KEYS.windows(2).all(|w| w[0] <= w[1]),
            "KNOWN_CONFIG_KEYS must stay sorted for binary_search"
        );
    }

    #[test]
    fn config_allowlist_covers_ui_and_internal_callers() {
        // G-L7: every key the admin UI can send and every key the
        // in-repo `save_config` callers pass must be known — otherwise
        // a legitimate save would be rejected. (The full SettingsPage
        // mutate lists, the conditional `admin_captcha_enable`, and the
        // subscribe_guard_* / subscribe_risk_* internal callers.)
        for key in [
            "admin_captcha_enable",
            "app_description",
            "app_name",
            "app_url",
            "captcha_enable",
            "captcha_type",
            "commission_auto_check_enable",
            "commission_first_time_enable",
            "commission_withdraw_limit",
            "commission_withdraw_method",
            "currency",
            "currency_symbol",
            "email_encryption",
            "email_from_address",
            "email_host",
            "email_password",
            "email_port",
            "email_username",
            "email_verify",
            "fast_cutoff_enable",
            "email_whitelist_enable",
            "email_whitelist_suffix",
            "force_https",
            "frontend_background_url",
            "frontend_background_url_mobile",
            "invite_commission",
            "invite_force",
            "invite_gen_limit",
            "logo",
            "password_limit_enable",
            "plan_change_enable",
            "recaptcha_key",
            "recaptcha_site_key",
            "remind_mail_enable",
            "reset_traffic_method",
            "secure_path",
            "server_pull_interval",
            "server_push_interval",
            "server_token",
            "server_ws_enable",
            "server_ws_url",
            "show_info_to_server_enable",
            "show_protocol_to_server_enable",
            "stop_register",
            "subscribe_path",
            "subscribe_template_clashmeta",
            "subscribe_template_singbox",
            "subscribe_url",
            "surplus_enable",
            "telegram_bot_enable",
            "telegram_bot_token",
            "telegram_discuss_link",
            "ticket_image_retention_days",
            "ticket_image_upload_enable",
            "ticket_must_wait_reply",
            "tos_url",
            "try_out_hour",
            "try_out_plan_id",
            "turnstile_secret_key",
            "turnstile_site_key",
            "withdraw_close_enable",
            "subscribe_guard_action_mode",
            "subscribe_guard_ban_reason",
            "subscribe_guard_enable_subnet_grouping",
            "subscribe_guard_enable_telegram_notify",
            "subscribe_guard_exclude_admin",
            "subscribe_guard_ip_whitelist",
            "subscribe_guard_log_retention_days",
            "subscribe_guard_max_unique_ips",
            "subscribe_guard_rate_limit_seconds",
            "subscribe_guard_time_window_hours",
            "subscribe_risk_burn_delay_seconds",
            "subscribe_risk_burn_enabled",
            "subscribe_risk_exclude_admin",
            "subscribe_risk_ip_action",
            "subscribe_risk_ip_block_seconds",
            "subscribe_risk_ip_limit_enabled",
            "subscribe_risk_ip_window_seconds",
            "subscribe_risk_max_pulls",
            "subscribe_risk_max_unique_ips",
            "subscribe_risk_rate_action",
            "subscribe_risk_rate_block_seconds",
            "subscribe_risk_rate_enabled",
            "subscribe_risk_rate_window_seconds",
            "subscribe_risk_ua_action",
            "subscribe_risk_ua_blacklist",
            "subscribe_risk_ua_blacklist_enabled",
        ] {
            assert!(is_known_config_key(key), "{key} must be known");
        }
    }

    #[test]
    fn config_allowlist_rejects_unknown_keys() {
        // G-L7: typos, junk keys, and keys owned by other save paths
        // must NOT be known to the generic endpoint.
        for key in [
            "foo",
            "unknown_setting",
            "app_nam",                           // typo of app_name
            "server_tokens",                     // typo of server_token
            "theme_color",                       // theme config, own save path
            "custom_html",                       // theme config, own save path
            "telegram_suite_checkin_reward_min", // Telegram Suite, own save_config
            "finalmask",                         // node protocol settings, not global settings
            "utls",                              // node protocol settings, not global settings
        ] {
            assert!(!is_known_config_key(key), "{key} must be unknown");
        }
        // Protected keys are known-but-unwritable: they return false
        // here and are rejected earlier with their own error.
        for key in [
            "legacy_password_verify_enabled",
            "node_auth_require_machine_token",
            "telegram_api_base_allow_private",
            "admin_two_factor_enabled",
            "admin_captcha_enable_explicit",
            "update.state",
        ] {
            assert!(
                !is_known_config_key(key),
                "{key} must not be in the allowlist"
            );
            assert!(is_protected_config_key(key), "{key} must be protected");
        }
        // Spot-check known keys across categories.
        for key in [
            "app_name",
            "server_token",
            "admin_captcha_enable",
            "frontend_admin_path",
            "stripe_pk_live",
            "telegram_api_base",
            "app_enable_register",
            "subscribe_guard_action_mode",
            "subscribe_risk_ip_action",
        ] {
            assert!(is_known_config_key(key), "{key} must be known");
        }
    }

    #[test]
    fn browser_only_url_keys_accept_http_lan_but_reject_bad_urls() {
        // G-M2: the six browser-only keys moved off the strict SSRF
        // validator onto syntax-only `validate_browser_url` — an
        // `http://` LAN URL must now save, while a non-URL and a
        // credential-embedded value must still be rejected, for each
        // key. The two server-side keys stay strict: the webhook
        // (Telegram requires an HTTPS public callback) and the API
        // base (fetched server-side) still reject `http://` LAN.
        for key in [
            "tos_url",
            "logo",
            "telegram_discuss_link",
            "windows_download_url",
            "macos_download_url",
            "android_download_url",
        ] {
            assert!(
                validate_config_url_value(key, "http://192.168.1.10:8080/x").is_ok(),
                "{key} must accept an http:// LAN URL"
            );
            assert!(
                validate_config_url_value(key, "https://example.com/x").is_ok(),
                "{key} must accept an https:// URL"
            );
            assert!(
                validate_config_url_value(key, "not-a-url").is_err(),
                "{key} must reject a non-URL"
            );
            assert!(
                validate_config_url_value(key, "https://user:pass@example.com/x").is_err(),
                "{key} must reject a credential-embedded URL"
            );
            assert!(
                validate_config_url_value(key, "").is_ok(),
                "{key} must accept empty (unset)"
            );
        }
        // Background URLs keep the P3-M1 behaviour.
        assert!(
            validate_config_url_value("frontend_background_url", "http://192.168.1.10/bg.jpg")
                .is_ok()
        );
        // Strict keys unchanged.
        for key in ["telegram_webhook_url", "telegram_api_base"] {
            assert!(
                validate_config_url_value(key, "http://192.168.1.10/hook").is_err(),
                "{key} must stay strict: http:// LAN rejected"
            );
            assert!(
                validate_config_url_value(key, "https://panel.example.com/hook").is_ok(),
                "{key} must stay strict: https:// public accepted"
            );
            assert!(
                validate_config_url_value(key, "https://user:pass@panel.example.com/hook").is_err(),
                "{key} must still reject a credential-embedded URL"
            );
        }
    }

    #[test]
    fn audit_action_resolution_and_secret_redaction_work() {
        assert_eq!(
            resolve_audit_action("/api/v2/mysecretpath/user/update"),
            "user.update"
        );
        assert_eq!(
            resolve_audit_action("/api/v2/admin/server/manage/sort"),
            "server_manage.sort"
        );
        assert_eq!(
            resolve_audit_action("/api/v2/admin/gift-card/create-template"),
            "gift_card.create_template"
        );

        let sanitized = sanitize_audit_payload(&json!({
            "email": "a@example.com",
            "password": "super-secret-password",
            "token": "abc",
            "nested": {
                "api_key": "xyz",
                "name": "ok"
            }
        }));
        assert_eq!(sanitized["email"], json!("a@example.com"));
        assert!(sanitized.get("password").is_none());
        assert!(sanitized.get("token").is_none());
        assert!(sanitized["nested"].get("api_key").is_none());
        assert_eq!(sanitized["nested"]["name"], json!("ok"));
    }

    #[test]
    fn secret_settings_are_masked_but_public_keys_and_unset_values_are_not() {
        let mut cfg = json!({
            "server": {
                "server_token": "global-node-secret",
            },
            "email": {
                "email_password": "smtp-pass",
                "email_username": "admin@example.com"
            },
            "safe": {
                "recaptcha_key": "recaptcha-secret",
                "recaptcha_site_key": "public-site-key",
                "turnstile_secret_key": "",
                "turnstile_site_key": "public-turnstile-key"
            },
            "telegram": {
                "telegram_bot_token": "123456:ABCDEF",
                "telegram_webhook_url": "https://panel.example.com/hook"
            }
        });
        mask_secret_settings(&mut cfg);
        assert_eq!(cfg["server"]["server_token"], json!(MASKED_SECRET));
        assert_eq!(cfg["email"]["email_password"], json!(MASKED_SECRET));
        assert_eq!(cfg["email"]["email_username"], json!("admin@example.com"));
        assert_eq!(cfg["safe"]["recaptcha_key"], json!(MASKED_SECRET));
        assert_eq!(cfg["safe"]["recaptcha_site_key"], json!("public-site-key"));
        assert_eq!(cfg["safe"]["turnstile_secret_key"], json!(""));
        assert_eq!(
            cfg["safe"]["turnstile_site_key"],
            json!("public-turnstile-key")
        );
        assert_eq!(cfg["telegram"]["telegram_bot_token"], json!(MASKED_SECRET));
        assert_eq!(
            cfg["telegram"]["telegram_webhook_url"],
            json!("https://panel.example.com/hook")
        );
        assert!(is_secret_setting_key("server_token"));
        assert!(!is_secret_setting_key("turnstile_site_key"));
        assert!(!is_secret_setting_key("app_url"));
    }

    #[test]
    fn server_json_shape_validation_rejects_arrays_for_finalmask_and_xhttp_extra() {
        // Valid shapes pass
        assert!(
            validate_server_json_shapes(
                &json!({
                    "network": "xhttp",
                    "network_settings": {
                        "path": "/xhttp",
                        "extra": {
                            "noGRPCHeader": true,
                            "headers": { "User-Agent": "Mozilla/5.0" }
                        }
                    },
                    "finalmask": {
                        "tcp": [{ "type": "fragment" }]
                    }
                }),
                Some(&json!([{ "tag": "direct", "protocol": "freedom" }])),
                Some(&json!([{ "type": "field", "outboundTag": "direct" }])),
            )
            .is_ok()
        );

        // Array `finalmask` rejected
        assert!(
            validate_server_json_shapes(
                &json!({ "finalmask": [{ "type": "fragment" }] }),
                None,
                None,
            )
            .is_err()
        );

        // Array XHTTP `extra` rejected
        assert!(
            validate_server_json_shapes(
                &json!({
                    "network": "xhttp",
                    "network_settings": { "extra": [{ "noGRPCHeader": true }] }
                }),
                None,
                None,
            )
            .is_err()
        );

        // XHTTP `extra.headers` containing `Host` rejected (matches Xray SplitHTTPConfig.Build)
        assert!(
            validate_server_json_shapes(
                &json!({
                    "network": "xhttp",
                    "network_settings": {
                        "extra": { "headers": { "Host": "bad.example.com" } }
                    }
                }),
                None,
                None,
            )
            .is_err()
        );

        // Non-array `custom_outbounds` / `custom_routes` rejected
        assert!(
            validate_server_json_shapes(&json!({}), Some(&json!({ "tag": "direct" })), None)
                .is_err()
        );
        assert!(
            validate_server_json_shapes(&json!({}), None, Some(&json!({ "type": "field" })))
                .is_err()
        );
    }

    #[test]
    fn resolve_bulk_scope_rejects_empty_or_unknown_filtered_scope() {
        let empty_filtered = AdminUserBulkScopeRequest {
            scope: Some("filtered".into()),
            user_ids: vec![],
            filter: vec![],
            sort: vec![],
        };
        assert!(
            AdminService::resolve_bulk_scope(&empty_filtered).is_err(),
            "explicit filtered scope with no filters must not degrade to all users"
        );

        let unknown_filtered = AdminUserBulkScopeRequest {
            scope: Some("filtered".into()),
            user_ids: vec![],
            filter: vec![FilterItem {
                id: "bogus_field".into(),
                value: json!("eq:1"),
                logic: None,
            }],
            sort: vec![],
        };
        assert!(
            AdminService::resolve_bulk_scope(&unknown_filtered).is_err(),
            "unknown filter field must not degrade to all users"
        );
    }

    #[test]
    fn batch_user_ids_validation_and_dedupe() {
        assert!(
            validate_batch_user_ids(&[]).is_err(),
            "empty batch must be rejected before any row is touched"
        );
        let oversized: Vec<i64> = (1..=(BATCH_USER_MAX_IDS as i64 + 1)).collect();
        assert!(
            validate_batch_user_ids(&oversized).is_err(),
            "oversized batch must be rejected"
        );
        assert_eq!(
            validate_batch_user_ids(&[3, 1, 3, 2, 1]).unwrap(),
            vec![3, 1, 2],
            "duplicates are dropped, first-seen order is kept"
        );
        assert_eq!(
            validate_batch_user_ids(&[7]).unwrap(),
            vec![7],
            "single id batch is valid"
        );
    }

    #[test]
    fn batch_user_result_counts_and_serde_round_trip() {
        let items = vec![
            batch_item_result(1, Ok(())),
            batch_item_result(2, Err(AppError::validation("boom"))),
            batch_item_result(3, Ok(())),
        ];
        let result = collect_batch_user_result(items);
        assert_eq!(result.succeeded, 2);
        assert_eq!(result.failed, 1);
        assert_eq!(result.items.len(), 3);
        assert!(result.items[0].success && result.items[0].error.is_none());
        assert!(!result.items[1].success);
        assert_eq!(result.items[1].error.as_deref(), Some("boom"));

        let json = serde_json::to_string(&result).unwrap();
        let back: BatchUserResult = serde_json::from_str(&json).unwrap();
        assert_eq!(back.succeeded, 2);
        assert_eq!(back.failed, 1);
        assert_eq!(back.items[1].id, 2);
    }
}
