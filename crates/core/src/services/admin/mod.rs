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
    PluginUpgradeDecision, build_unknown_plugin_info, effective_plugin_config,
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

/// L40: admin-facing timestamps are Beijing time (storage stays
/// UTC). Every naive `"%Y-%m-%d %H:%M:%S"` display string in this
/// module goes through here so the panel never shows UTC wall time.
fn fmt_beijing(t: DateTime<Utc>) -> String {
    t.with_timezone(&CST)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn fmt_beijing_minute(t: DateTime<Utc>) -> String {
    t.with_timezone(&CST).format("%Y-%m-%d %H:%M").to_string()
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
                // M56: broadened denylist -- step-up codes, auth
                // headers, cookies, private keys, recovery material
                // must never land in the audit table.
                let is_sensitive = lower == "key"
                    || lower.ends_with("_key")
                    || lower.contains("password")
                    || lower.contains("token")
                    || lower.contains("secret")
                    || lower.contains("api_key")
                    || lower == "code"
                    || lower.ends_with("_code")
                    || lower.contains("authorization")
                    || lower.contains("cookie")
                    || lower.contains("private")
                    || lower.contains("credential")
                    || lower.contains("otp")
                    || lower.contains("totp")
                    || lower.contains("recovery")
                    || lower.contains("signature")
                    // M08: entry paths are secrets too.
                    || lower == "secure_path"
                    || lower == "frontend_admin_path"
                    // Round-3 P0-2: node cert material saved via
                    // server/manage/save leaked into the audit table —
                    // `key_content` matched none of the rules above.
                    // `dns_env` carries DNS provider credentials,
                    // `psk`/`auth` are protocol secrets.
                    || lower == "key_content"
                    || lower == "cert_content"
                    || lower == "dns_env"
                    || lower == "psk"
                    || lower.ends_with("_psk")
                    // Round-5 U1: VLESS encryption server private key
                    // (protocol_settings.encryption.decryption). Exact
                    // match only: the paired client-side `encryption`
                    // value is a public key and stays visible.
                    || lower == "decryption"
                    || lower == "passwd"
                    || lower == "pwd"
                    || lower == "dsn"
                    || lower == "passphrase"
                    || lower == "salt"
                    || lower == "database_url"
                    || lower == "signing_key"
                    || lower == "auth"
                    || lower.ends_with("_auth")
                    || lower.starts_with("auth_");
                // Value-based backstop (round-3 P0-2): a PEM private key
                // must never land in the audit table whatever field name
                // carried it.
                let pem_private_key = matches!(v, Value::String(text)
                    if (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK")));
                if is_sensitive || pem_private_key {
                    continue;
                }
                out.insert(k.clone(), sanitize_audit_payload(v));
            }
            Value::Object(out)
        }
        // Round-4 T3 (D4-M2): a bare PEM string inside an array (at any
        // nesting depth) is dropped, same as an object value. The old
        // array branch recursed into scalars and returned them verbatim.
        Value::Array(items) => Value::Array(
            items
                .iter()
                .filter(|item| {
                    !matches!(item, Value::String(text) if (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK")))
                })
                .map(sanitize_audit_payload)
                .collect(),
        ),
        Value::String(text) if (text.contains("PRIVATE KEY-----") || text.contains("PRIVATE KEY BLOCK")) => Value::Null,
        other => other.clone(),
    }
}

/// Round-4 T3 (D4-L10): redact an audit-log URI before it is stored
/// (import path; live writes already store the redacted shape).
/// Drops the query string and fragment wholesale (subscription /
/// reset tokens live there), replaces the `{secure_path}` segment
/// after `/api/v1/` or `/api/v2/` with the same placeholder live
/// writes use, and masks any remaining long token-shaped path
/// segment (>= 24 chars of hex/base64url material).
pub fn sanitize_audit_uri(uri: &str) -> String {
    let path = uri.split(['?', '#']).next().unwrap_or("").trim();
    let mut segments: Vec<String> = path.split('/').map(str::to_string).collect();
    // segments[0] is "" for a leading slash.
    let api_idx = segments
        .iter()
        .position(|s| s == "api")
        .filter(|&i| segments.get(i + 1).is_some_and(|v| v == "v1" || v == "v2"));
    if let Some(i) = api_idx
        && let Some(seg) = segments.get_mut(i + 2)
        && !seg.is_empty()
        && *seg != "{secure_path}"
    {
        *seg = "{secure_path}".to_string();
    }
    for seg in segments.iter_mut() {
        if seg.len() >= 24
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && seg.chars().any(|c| c.is_ascii_digit())
            && seg.chars().any(|c| c.is_ascii_alphabetic())
        {
            *seg = "***".to_string();
        }
    }
    segments.join("/")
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
    "admin_session_idle_minutes",
    "admin_session_ttl_hours",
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

/// R3/P1-44 (F-M19): type/range validation for the generic save_config
/// default arm. Previously most keys persisted any JSON type/range
/// (invite_commission -5 or 500, register/password limit 0, try_out_hour
/// huge, server_pull_interval 0, email_port an object...), letting an
/// admin typo silently weaken security switches or break features.
/// Values the admin UI legitimately sends are accepted in their existing
/// shapes: booleans as bool/0/1/"1"/"true", integers as number or numeric
/// string (email_port is a text field), strings as string or null
/// (unset). Anything else is a validation error naming the key.
fn validate_config_value(key: &str, v: &Value) -> AppResult<()> {
    fn as_int(v: &Value) -> Option<i64> {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    }
    fn int_range(key: &str, v: &Value, lo: i64, hi: i64) -> AppResult<()> {
        match as_int(v) {
            Some(n) if (lo..=hi).contains(&n) => Ok(()),
            _ => Err(AppError::validation(format!(
                "{key} 必须是 {lo}-{hi} 的整数"
            ))),
        }
    }
    // Array-of-strings settings (also accept a plain string: legacy rows).
    if matches!(
        key,
        "commission_withdraw_method"
            | "email_whitelist_suffix"
            | "app_withdraw_methods"
            | "app_fallback_servers"
    ) {
        return match v {
            Value::Array(items) if items.iter().all(Value::is_string) => Ok(()),
            Value::String(_) | Value::Null => Ok(()),
            _ => Err(AppError::validation(format!("{key} 必须是字符串数组"))),
        };
    }
    // Boolean switches.
    let is_bool_key = key.ends_with("_enable")
        || key.ends_with("_enabled")
        || key.starts_with("app_enable_")
        || key.starts_with("app_show_")
        || key.starts_with("app_notification_")
        || matches!(
            key,
            "force_https"
                | "stop_register"
                | "invite_force"
                | "invite_never_expire"
                | "email_verify"
                | "ticket_must_wait_reply"
                | "default_remind_expire"
                | "default_remind_traffic"
                | "app_auto_select_fastest"
                | "app_group_by_country"
                | "subscribe_guard_exclude_admin"
                | "subscribe_risk_exclude_admin"
        );
    if is_bool_key {
        let ok = match v {
            Value::Bool(_) => true,
            Value::Number(n) => matches!(n.as_i64(), Some(0 | 1)),
            Value::String(s) => matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "0" | "1" | "true" | "false" | "yes" | "no" | "on" | "off"
            ),
            _ => false,
        };
        return if ok {
            Ok(())
        } else {
            Err(AppError::validation(format!("{key} 必须是布尔值")))
        };
    }
    // Integer settings with ranges. Bounds are generous (admin intent),
    // they exist to reject 0/negative/huge values that disable or break
    // the feature, not to second-guess legitimate tuning.
    let range: Option<(i64, i64)> = match key {
        "invite_commission"
        | "commission_distribution_l1"
        | "commission_distribution_l2"
        | "commission_distribution_l3" => Some((0, 100)),
        "invite_gen_limit" => Some((0, 10_000)),
        "commission_withdraw_limit" => Some((0, 100_000_000)),
        "try_out_hour" => Some((0, 24 * 365)),
        "try_out_plan_id"
        | "new_order_event_id"
        | "renew_order_event_id"
        | "change_order_event_id" => Some((0, i64::MAX)),
        "register_limit_count" | "password_limit_count" => Some((1, 10_000)),
        "register_limit_expire" | "password_limit_expire" => Some((1, 43_200)),
        "server_pull_interval" | "server_push_interval" => Some((5, 86_400)),
        "email_port" => Some((1, 65_535)),
        // Round-29 C29-P2-3 (`round29_reset_method_range`):
        // consumer constants are 0-5 (4 yearly, 5 daily);
        // validation capped at 3 made the UI's yearly
        // option unsavable and blocked the whole tab when
        // 4 was stored. device_limit_mode stays 0-3.
        "reset_traffic_method" => Some((0, 5)),
        "device_limit_mode" => Some((0, 3)),
        "ticket_image_retention_days" => Some((0, 3_650)),
        "subscribe_guard_max_unique_ips"
        | "subscribe_guard_rate_limit_seconds"
        | "subscribe_guard_time_window_hours"
        | "subscribe_guard_log_retention_days"
        | "subscribe_risk_max_pulls"
        | "subscribe_risk_max_unique_ips"
        | "subscribe_risk_ip_window_seconds"
        | "subscribe_risk_ip_block_seconds"
        | "subscribe_risk_rate_window_seconds"
        | "subscribe_risk_rate_block_seconds"
        | "subscribe_risk_burn_delay_seconds" => Some((0, 31_536_000)),
        "app_auto_disconnect_after_minutes"
        | "app_config_cache_duration"
        | "app_connection_timeout_seconds"
        | "app_health_check_interval_seconds"
        | "app_max_concurrent_connections"
        | "app_max_login_attempts"
        | "app_min_password_length"
        | "app_min_withdraw_amount"
        | "app_server_list_cache_duration"
        | "app_session_timeout_minutes"
        | "app_subscription_reminder_days"
        | "app_switch_threshold_ms"
        | "app_user_info_cache_duration" => Some((0, 31_536_000)),
        _ => None,
    };
    if let Some((lo, hi)) = range {
        // email_port may be unset (null / empty text field).
        if key == "email_port" && (v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty())) {
            return Ok(());
        }
        return int_range(key, v, lo, hi);
    }
    // Float settings.
    if matches!(
        key,
        "recaptcha_v3_score_threshold" | "app_traffic_warning_threshold" | "app_withdraw_fee_rate"
    ) {
        let n = v
            .as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
        let hi = if key == "recaptcha_v3_score_threshold" {
            1.0
        } else {
            100.0
        };
        return match n {
            Some(n) if (0.0..=hi).contains(&n) => Ok(()),
            _ => Err(AppError::validation(format!("{key} 必须是 0-{hi} 的数字"))),
        };
    }
    // Everything else known is a string setting (names, URLs already
    // handled by their own arms, secrets, templates, whitelists...).
    match v {
        Value::String(_) | Value::Null => Ok(()),
        _ => Err(AppError::validation(format!("{key} 必须是字符串"))),
    }
}

/// Round-27 A27-P2-2 + cross-face (`round27_settings_merge_in_tx`):
/// merged cross-key validation against the CURRENT raw rows,
/// run inside the settings write transaction. The service-side
/// pre-checks read through caches outside any lock, so two
/// concurrent partial saves could each pass against a stale
/// snapshot (commission l1=60 + l2=60 -> sum 120; secure_path
/// vs subscribe_path collision). Carry keys (guard/risk
/// numerics carried verbatim) must still equal the current
/// stored raw value, or the stale form is loud-rejected
/// instead of resurrecting a corrected value.
fn validate_settings_merge_round27(
    batch: &HashMap<String, Value>,
    carry_keys: &HashSet<String>,
    current: &HashMap<String, Option<String>>,
) -> AppResult<()> {
    fn raw_i64(current: &HashMap<String, Option<String>>, key: &str) -> Option<i64> {
        let raw = current.get(key)?.as_deref()?;
        let parsed = SettingService::parse_raw_setting(Some(raw));
        match parsed {
            Value::Number(n) => n.as_i64(),
            Value::String(v) => v.trim().parse::<i64>().ok(),
            Value::Bool(b) => Some(i64::from(b)),
            _ => None,
        }
    }
    fn batch_i64(v: &Value) -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64(),
            Value::String(v) => v.trim().parse::<i64>().ok(),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }
    for key in carry_keys {
        let Some(submitted) = batch.get(key).and_then(batch_i64) else {
            return Err(AppError::validation(format!("{key} 必须是整数")));
        };
        if raw_i64(current, key) != Some(submitted) {
            return Err(AppError::validation(format!(
                "{key} 存量保全与现有配置不一致（可能已被其他管理员修改，请刷新后重试）"
            )));
        }
    }
    let commission_keys = [
        "commission_distribution_l1",
        "commission_distribution_l2",
        "commission_distribution_l3",
    ];
    if commission_keys.iter().any(|k| batch.contains_key(*k)) {
        let mut levels = [0i64; 3];
        for (i, key) in commission_keys.iter().enumerate() {
            levels[i] = match batch.get(*key) {
                Some(v) => {
                    batch_i64(v).ok_or_else(|| AppError::validation(format!("{key} 必须是整数")))?
                }
                None => raw_i64(current, key).unwrap_or(0),
            };
        }
        if levels.iter().any(|l| *l < 0) {
            return Err(AppError::validation("三级佣金分成不能为负数"));
        }
        if levels.iter().sum::<i64>() > 100 {
            return Err(AppError::validation(
                "三级佣金分成之和不能超过 100（可能已被其他管理员修改，请刷新后重试）",
            ));
        }
    }
    let path_keys = ["secure_path", "frontend_admin_path", "subscribe_path"];
    if path_keys.iter().any(|k| batch.contains_key(*k)) {
        let mut finals: Vec<String> = Vec::new();
        for key in path_keys {
            let v = match batch.get(key) {
                Some(v) => v.as_str().unwrap_or_default().to_string(),
                None => current.get(key).cloned().flatten().unwrap_or_else(|| {
                    if key == "subscribe_path" {
                        "s".to_string()
                    } else {
                        String::new()
                    }
                }),
            };
            finals.push(v.trim().trim_matches('/').to_ascii_lowercase());
        }
        for i in 0..finals.len() {
            for j in (i + 1)..finals.len() {
                if !finals[i].is_empty() && finals[i] == finals[j] {
                    return Err(AppError::validation(format!(
                        "{} 不能与 {} 相同（可能已被其他管理员修改，请刷新后重试）",
                        path_keys[i], path_keys[j]
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Raw stored i64 for a setting key (no clamping), for
/// guard/risk carry-equal checks and raw DTO display.
async fn raw_setting_i64_round27(settings: &SettingService, key: &str) -> Option<i64> {
    match settings.get(key).await.ok().flatten()? {
        Value::Number(n) => n.as_i64(),
        Value::String(v) => v.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(i64::from(b)),
        _ => None,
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

/// M08: first-segment words the user portal / API already own — a
/// secure_path equal to one would hijack that route.
pub const RESERVED_PATH_SEGMENTS: &[&str] = &[
    "api",
    "theme",
    "uploads",
    "assets",
    "static",
    "login",
    "register",
    "dashboard",
    "plans",
    "plan",
    "orders",
    "order",
    "tickets",
    "ticket",
    "invites",
    "invite",
    "profile",
    "docs",
    "doc",
    "topup",
    "gift-cards",
    "giftcards",
    "forgot-password",
    "reset-password",
    "user",
    "passport",
    "guest",
    "client",
    "server",
    "health",
    "admin",
    "s",
    "favicon.ico",
    "robots.txt",
    "index.html",
];

/// Shared validation for `secure_path` / `frontend_admin_path` (M08):
/// string, 8–64 chars, `[A-Za-z0-9_-]`, not a reserved segment.
/// Empty is allowed only when `allow_empty` (frontend_admin_path unset).
pub fn validate_admin_path_value(key: &str, v: &Value, allow_empty: bool) -> AppResult<String> {
    let Some(s) = v.as_str() else {
        return Err(AppError::validation(format!("{key} 必须是字符串")));
    };
    let s = s.trim().trim_matches('/');
    if s.is_empty() {
        if allow_empty {
            return Ok(String::new());
        }
        return Err(AppError::validation(format!("{key} 不能为空")));
    }
    if s.len() < 8
        || s.len() > 64
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(AppError::validation(
            "后台路径长度为8-64位，且只能包含字母、数字、下划线或中划线",
        ));
    }
    if RESERVED_PATH_SEGMENTS
        .iter()
        .any(|r| r.eq_ignore_ascii_case(s))
    {
        return Err(AppError::validation(format!(
            "后台路径不能使用保留词 {s}（会与用户端/API 路由冲突）"
        )));
    }
    Ok(s.to_string())
}

/// T4/A4-M6: required config keys per canonical driver (mirrors
/// each driver's `config_form` required flags). Validated when a
/// channel is enabled (save of an enabled row, or toggle-on);
/// a disabled draft may stay incomplete.
/// Round-7 A7-P2-3 / staging F5: currency rules apply even to a
/// DISABLED draft -- saving Stripe JPY disabled then enabling was
/// the only barrier, contradicting the save-time rejection口径.
/// Required-field completeness stays enable-time (drafts may be
/// incomplete); zero/three-decimal Stripe currency may not save.
pub fn validate_payment_currency_draft(canonical: &str, config: &Value) -> AppResult<()> {
    if canonical == "Stripe"
        && let Some(s) = config
            .as_object()
            .and_then(|o| o.get("currency"))
            .and_then(Value::as_str)
        && !s.trim().is_empty()
        && !crate::payments::stripe::stripe_currency_supported(s)
    {
        return Err(AppError::validation(
            "Stripe 仅支持两位小数币种，JPY/KRW/KWD 等零/三小数币种不可用",
        ));
    }
    Ok(())
}

pub fn validate_payment_config(canonical: &str, config: &Value) -> AppResult<()> {
    let Some(obj) = config.as_object() else {
        return Err(AppError::validation("支付配置必须是对象"));
    };
    let required: &[&str] = match canonical {
        "AlipayF2F" => &["app_id", "private_key", "public_key"],
        "EPay" => &["url", "pid", "key"],
        "Stripe" => &["stripe_sk_live", "stripe_webhook_key"],
        "BTCPay" => &[
            "btcpay_url",
            "btcpay_storeId",
            "btcpay_api_key",
            "btcpay_webhook_key",
        ],
        "Coinbase" => &["coinbase_url", "coinbase_api_key", "coinbase_webhook_key"],
        "CoinPayments" => &[
            "coinpayments_merchant_id",
            "coinpayments_ipn_secret",
            "coinpayments_currency",
        ],
        "MGate" => &["mgate_url", "mgate_app_id", "mgate_app_secret"],
        _ => &[],
    };
    for key in required {
        // Round-5 U2: only `pid` may be numeric (EPay merchant id);
        // a numeric secret/url used to pass here and then read as
        // None at runtime -- an enabled-but-unusable channel.
        let ok = match obj.get(*key) {
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(Value::Number(_)) => *key == "pid",
            _ => false,
        };
        if !ok {
            return Err(AppError::validation(format!("支付配置缺少必填项：{key}")));
        }
    }
    // URL-shaped fields must be https (redirect/outbound checks
    // downstream reject http anyway; fail at save with a reason).
    // Round-5 U2: non-string values and query/fragment are rejected
    // here too -- drivers append paths to these bases, so
    // `https://host/path?x=1` produced `...?x=1/submit.php`.
    for key in [
        "url",
        "btcpay_url",
        "coinbase_url",
        "mgate_url",
        "gateway_url",
        "stripe_api_base",
    ] {
        match obj.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                let s = s.trim();
                if s.is_empty() {
                    continue;
                }
                if !s.to_ascii_lowercase().starts_with("https://")
                    || s.contains('?')
                    || s.contains('#')
                    || s.chars().any(char::is_whitespace)
                    || s[8..].split('/').next().is_none_or(|h| h.is_empty())
                {
                    return Err(AppError::validation(format!(
                        "{key} 必须为不带 query/fragment 的 https 地址"
                    )));
                }
            }
            Some(_) => {
                return Err(AppError::validation(format!("{key} 必须为 https 地址")));
            }
        }
    }
    // Round-5 U2: currency fields feed attempt snapshots and callback
    // comparison; constrain shape (3-8 alphanumerics, e.g. CNY, USDT,
    // LTCT) instead of persisting arbitrary strings.
    for key in [
        "currency",
        "mgate_source_currency",
        "coinpayments_currency",
        "coinbase_currency",
        "btcpay_currency",
    ] {
        match obj.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => {
                let s = s.trim();
                if !s.is_empty()
                    && (!(3..=8).contains(&s.len())
                        || !s.chars().all(|c| c.is_ascii_alphanumeric()))
                {
                    return Err(AppError::validation(format!(
                        "{key} 须为 3-8 位字母数字币种代码"
                    )));
                }
            }
            Some(_) => {
                return Err(AppError::validation(format!(
                    "{key} 须为 3-8 位字母数字币种代码"
                )));
            }
        }
    }
    // Round-6 V3 (A6-M2 拍板拒绝): Stripe zero/three-decimal
    // currencies would charge 100x/0.1x of the cent amount.
    if canonical == "Stripe"
        && let Some(Value::String(s)) = obj.get("currency")
        && !s.trim().is_empty()
        && !crate::payments::stripe::stripe_currency_supported(s)
    {
        return Err(AppError::validation(
            "Stripe 仅支持两位小数币种，JPY/KRW/KWD 等零/三小数币种不可用",
        ));
    }
    if let Some(v) = obj.get("payment_method_types") {
        let ok = matches!(v, Value::String(s) if s.split(',').all(|m| {
            let m = m.trim();
            m.is_empty() || m.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })) || v.is_null();
        if !ok {
            return Err(AppError::validation(
                "payment_method_types 须为逗号分隔的支付方式列表",
            ));
        }
    }
    if let Some(v) = obj.get("webhook_tolerance_secs") {
        let n = v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
        if !v.is_null() && !(matches!(v, Value::String(s) if s.trim().is_empty())) {
            match n {
                Some(n) if (0..=3600).contains(&n) => {}
                _ => {
                    return Err(AppError::validation(
                        "webhook_tolerance_secs 须为 0-3600 的整数",
                    ));
                }
            }
        }
    }
    Ok(())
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
        // E7-P2-24: re-validate stored value on every resolve (a
        // hand-written settings row must not become a multi-segment
        // / script-breaking path).
        fn valid(raw: &str) -> Option<String> {
            let v = raw.trim().trim_matches('/');
            if !v.is_empty()
                && v.len() <= 64
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                Some(v.to_string())
            } else {
                None
            }
        }
        if let Some(sp) = self.settings.get_opt_string("secure_path").await?
            && let Some(v) = valid(&sp)
        {
            return Ok(v);
        }
        if let Some(fp) = self.settings.get_opt_string("frontend_admin_path").await?
            && let Some(v) = valid(&fp)
        {
            return Ok(v);
        }
        Ok("admin".to_string())
    }

    /// C-L5: generates and persists a random `secure_path` the first time the panel
    /// boots without one, so a fresh install no longer exposes the admin API under
    /// the guessable default `admin`. Only generates when NEITHER `secure_path` NOR
    /// `frontend_admin_path` is set, and never rotates an existing value. The
    /// generated path is NOT logged in plaintext (M08) — it surfaces via the
    /// install result / settings table. Best-effort: a persistence failure is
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
                // M08: never log the generated entry path in plaintext.
                tracing::warn!(
                    "no admin secure_path was configured — generated a random one and saved it; \
                     retrieve it from the install result or the settings table (key: secure_path)"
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

    pub async fn record_audit_log(&self, mut log: NewAuditLog) -> AppResult<()> {
        // Round-5 U1 defence in depth: scrub at the single write
        // funnel, not only at call sites that remember to.
        log.uri = sanitize_audit_uri(&log.uri);
        log.request_data = log.request_data.as_ref().map(sanitize_audit_payload);
        self.store.insert_audit_log(&log).await
    }

    // =========================================================================
    // 1. Config & Mail Templates & Theme & Plugin & System
    // =========================================================================

    /// Round-28 C28-P2-1: stored raw shapes the normalized
    /// fetch display cannot represent. Bool keys: raw not
    /// parseable by get_bool rules. Numeric keys: raw not
    /// parseable by get_i64 rules. String keys: raw
    /// object/array (rendered as JSON text). Raw-passthrough
    /// keys (email_port, commission levels, whitelist /
    /// withdraw arrays) are skipped -- the frontend sees
    /// them verbatim already.
    async fn dirty_raw_config_keys_round28(&self, mappings: &Value) -> AppResult<Vec<String>> {
        const RAW_PASSTHROUGH: &[&str] = &[
            "email_port",
            "commission_distribution_l1",
            "commission_distribution_l2",
            "commission_distribution_l3",
            "email_whitelist_suffix",
            "commission_withdraw_method",
            "admin_captcha_enable_explicit",
        ];
        fn bool_parseable(v: &Value) -> bool {
            match v {
                Value::Bool(_) => true,
                Value::Number(n) => n.as_i64().is_some(),
                Value::String(s) => matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on" | "0" | "false" | "no" | "off" | ""
                ),
                _ => false,
            }
        }
        fn i64_parseable(v: &Value) -> bool {
            match v {
                Value::Number(n) => n.as_i64().is_some(),
                Value::String(s) => s.trim().parse::<i64>().is_ok(),
                Value::Bool(_) => true,
                _ => false,
            }
        }
        let mut dirty = Vec::new();
        if let Some(sections) = mappings.as_object() {
            for (section, values) in sections {
                if section == "subscribe_template" {
                    continue;
                }
                let Some(values) = values.as_object() else {
                    continue;
                };
                for (k, displayed) in values {
                    if RAW_PASSTHROUGH.contains(&k.as_str()) {
                        continue;
                    }
                    // Round-29 C29-P2-2: recaptcha_enable is a
                    // mirror of captcha_enable -- listing both
                    // double-reported one stored value.
                    if k == "recaptcha_enable" {
                        continue;
                    }
                    let raw_key = k.as_str();
                    let Some(raw) = self.settings.get(raw_key).await? else {
                        continue;
                    };
                    let is_dirty = match displayed {
                        Value::Bool(_) => !bool_parseable(&raw),
                        Value::Number(_) => !i64_parseable(&raw),
                        Value::String(_) => {
                            matches!(raw, Value::Object(_) | Value::Array(_))
                        }
                        _ => false,
                    };
                    if is_dirty && !dirty.contains(k) {
                        dirty.push(k.clone());
                    }
                }
            }
        }
        dirty.sort();
        Ok(dirty)
    }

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
                // Round-30 C30-P2-4 (`round30_reset_daily`):
                // fetch default = consumer default (1), else
                // an untouched subscribe-tab save pinned 0
                // and silently changed the effective method.
                "reset_traffic_method": self.settings.get_i64("reset_traffic_method", 1).await?,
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
                "admin_session_ttl_hours": self.settings.get_i64("admin_session_ttl_hours", 24).await?,
                "admin_session_idle_minutes": self.settings.get_i64("admin_session_idle_minutes", 120).await?,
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

        // Round-28 C28-P2-1 (`round28_settings_dirty_raw_keys`):
        // normalized display hides dirty stored shapes (bool
        // 'maybe' -> default, try_out 'abc' -> 0, currency
        // object -> JSON string). Pass the dirty KEY names
        // (never values -- secrets stay masked) so the admin
        // dirty list can name them; raw-passthrough keys are
        // already visible to the frontend list as-is.
        let dirty_raw_keys = self.dirty_raw_config_keys_round28(&mappings).await?;
        if let Some(obj) = mappings.as_object_mut() {
            obj.insert("_dirty_raw_keys".to_string(), json!(dirty_raw_keys));
        }
        // F-25: never return a stored secret in full to any admin session.
        mask_secret_settings(&mut mappings);

        if let Some(k) = key.map(str::trim).filter(|s| !s.is_empty())
            && let Some(section) = mappings.get(k)
        {
            return Ok(json!({
                k: section,
                "_dirty_raw_keys": mappings.get("_dirty_raw_keys").cloned().unwrap_or_else(|| json!([])),
            }));
        }
        Ok(mappings)
    }

    /// R3 P1-19: does this generic config payload actually CHANGE a
    /// sensitive value (node key, entry/subscribe paths, Telegram
    /// bot token/webhook, stored secrets, safe-mode switch)? The
    /// route layer requires step-up re-authentication only then, so
    /// ordinary tab saves — which always echo masked secrets and
    /// unchanged paths — are not prompted. Masked secret = keep
    /// stored value = no change. A non-string sensitive value counts
    /// as a change (step-up first, then save_config validation
    /// rejects it) so type confusion cannot skip the gate.
    pub async fn sensitive_config_change(
        &self,
        payload: &HashMap<String, Value>,
    ) -> AppResult<bool> {
        const STRING_KEYS: &[(&str, &str)] = &[
            ("server_token", ""),
            ("secure_path", "admin"),
            ("frontend_admin_path", ""),
            ("subscribe_path", "s"),
            ("telegram_bot_token", ""),
            ("telegram_webhook_url", ""),
            ("telegram_webhook_secret", ""),
            ("email_password", ""),
            ("recaptcha_key", ""),
            ("recaptcha_v3_secret_key", ""),
            ("turnstile_secret_key", ""),
            // Round-30 E30-P2-2 (`round30_stepup_redirect_keys`):
            // redirect keys exfiltrate the credential they
            // point at -- telegram_api_base carries the bot
            // token in the request URL, email_* carries the
            // stored SMTP password to the configured host,
            // app_url carries magic-link tokens to its host.
            ("telegram_api_base", ""),
            ("email_host", ""),
            ("email_encryption", ""),
            ("email_username", ""),
            ("email_from_address", ""),
            ("app_url", ""),
        ];
        fn normalize(key: &str, raw: &str) -> String {
            match key {
                "secure_path" | "frontend_admin_path" | "subscribe_path" => {
                    raw.trim().trim_matches('/').to_string()
                }
                "telegram_webhook_url" | "telegram_api_base" | "app_url" => {
                    raw.trim().trim_end_matches('/').to_string()
                }
                _ => raw.to_string(),
            }
        }
        for (key, default) in STRING_KEYS {
            let Some(value) = payload.get(*key) else {
                continue;
            };
            if is_secret_setting_key(key) && value.as_str().is_some_and(|v| v == MASKED_SECRET) {
                continue;
            }
            let Some(submitted) = value.as_str() else {
                return Ok(true);
            };
            let stored = if *key == "secure_path" {
                self.resolve_secure_path().await?
            } else {
                self.settings
                    .get_opt_string(key)
                    .await?
                    .unwrap_or_else(|| (*default).to_string())
            };
            if normalize(key, submitted) != normalize(key, &stored) {
                return Ok(true);
            }
        }
        // Round-30 E30-P2-2 (`round30_stepup_redirect_keys`):
        // email_port is numeric/text dual-shape; compare
        // canonically so an unchanged echo never prompts.
        if let Some(value) = payload.get("email_port") {
            fn canon_port(v: &Value) -> Option<String> {
                match v {
                    Value::Null => Some(String::new()),
                    Value::Number(n) => n.as_i64().map(|n| n.to_string()),
                    Value::String(text) => {
                        let t = text.trim();
                        if t.is_empty() {
                            Some(String::new())
                        } else {
                            t.parse::<i64>().ok().map(|n| n.to_string())
                        }
                    }
                    _ => None,
                }
            }
            let stored = self.settings.get("email_port").await?;
            let stored_canon = stored.as_ref().and_then(canon_port).unwrap_or_default();
            match canon_port(value) {
                Some(submitted) if submitted == stored_canon => {}
                _ => return Ok(true),
            }
        }
        // telegram_api_base_allow_private widens where the
        // bot token may be sent; same gate as safe_mode.
        for bool_key in ["safe_mode_enable", "telegram_api_base_allow_private"] {
            if let Some(value) = payload.get(bool_key) {
                let submitted = match value {
                    Value::Bool(b) => Some(*b),
                    Value::Number(n) => n.as_i64().map(|n| n != 0),
                    Value::String(v) => match v.trim().to_ascii_lowercase().as_str() {
                        "1" | "true" | "yes" | "on" => Some(true),
                        "0" | "false" | "no" | "off" | "" => Some(false),
                        _ => None,
                    },
                    _ => None,
                };
                match submitted {
                    Some(v) if v == self.settings.get_bool(bool_key, false).await? => {}
                    _ => return Ok(true),
                }
            }
        }
        Ok(false)
    }

    pub async fn save_config(&self, payload: HashMap<String, Value>) -> AppResult<bool> {
        self.save_config_carry_round27(payload, HashSet::new())
            .await
    }

    /// Round-27 (`round27_settings_merge_in_tx` +
    /// `round27_guard_risk_carry_equal`): `carry_keys` are
    /// numeric settings carried verbatim from the stored raw
    /// value (possibly out of the new-value range); they skip
    /// the per-key range check and are re-verified equal to
    /// the current row inside the write transaction.
    async fn save_config_carry_round27(
        &self,
        payload: HashMap<String, Value>,
        carry_keys: HashSet<String>,
    ) -> AppResult<bool> {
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

        // Round-14 C14/E14: saving frontend_theme through the
        // generic config endpoint is a theme switch; hold the
        // theme mutation lock for the whole save so delete /
        // re-upload cannot interleave between the existence
        // check and the batch write.
        let _theme_guard = if payload.contains_key("frontend_theme") {
            Some(crate::services::theme::theme_mutation_guard_round14().await)
        } else {
            None
        };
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
                "admin_session_ttl_hours" | "admin_session_idle_minutes" => {
                    let (lo, hi) = if k.as_str() == "admin_session_ttl_hours" {
                        (1, 168)
                    } else {
                        (5, 1440)
                    };
                    let n = v
                        .as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()));
                    match n {
                        Some(n) if (lo..=hi).contains(&n) => {
                            settings_batch.insert(k, json!(n));
                        }
                        _ => {
                            return Err(AppError::validation(format!(
                                "{k} 必须是 {lo}-{hi} 的整数"
                            )));
                        }
                    }
                }
                "secure_path" | "frontend_admin_path" => {
                    let cleaned = validate_admin_path_value(
                        k.as_str(),
                        &v,
                        k.as_str() == "frontend_admin_path",
                    )?;
                    // Must not collide with the short-subscribe segment.
                    if !cleaned.is_empty() {
                        let sub = self
                            .settings
                            .get_opt_string("subscribe_path")
                            .await?
                            .unwrap_or_else(|| "s".to_string());
                        if cleaned.eq_ignore_ascii_case(sub.trim().trim_matches('/')) {
                            return Err(AppError::validation("后台路径不能与订阅短链路径相同"));
                        }
                    }
                    settings_batch.insert(k, json!(cleaned));
                }
                "server_token" => {
                    // R3/P1-44 (F-M19): an empty/non-string server_token
                    // silently disables node authentication. Reject
                    // non-strings and short values; an empty value is
                    // only a no-op when nothing is stored yet (fresh
                    // install UI sends ""), never a way to clear a
                    // configured token.
                    match v.as_str() {
                        Some(s) if s.trim().is_empty() => {
                            let existing = self
                                .settings
                                .get_opt_string("server_token")
                                .await?
                                .unwrap_or_default();
                            if !existing.trim().is_empty() {
                                return Err(AppError::validation(
                                    "通讯密钥不能为空（清空会关闭节点鉴权）",
                                ));
                            }
                        }
                        Some(s) if s.len() < 16 => {
                            return Err(AppError::validation("通讯密钥长度必须大于16位"));
                        }
                        Some(_) => {
                            settings_batch.insert(k, v);
                        }
                        None => {
                            return Err(AppError::validation("通讯密钥必须是字符串"));
                        }
                    }
                }
                "subscribe_path" => {
                    // R3/P1-44: forward collision check (the secure_path
                    // arm already checks against subscribe_path; changing
                    // subscribe_path itself was unchecked).
                    let Some(s) = v.as_str().map(str::trim) else {
                        return Err(AppError::validation("subscribe_path 必须是字符串"));
                    };
                    let cleaned = s.trim_matches('/');
                    if cleaned.is_empty()
                        || cleaned.len() > 64
                        || cleaned.contains('/')
                        || !cleaned
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    {
                        return Err(AppError::validation(
                            "订阅短链路径只能包含字母、数字、-、_，长度 1-64，且不能为空",
                        ));
                    }
                    // Round-3 P1-16: reserved first segments belong to
                    // the portal/API ("s" is the subscribe default
                    // itself, so it stays allowed here).
                    if RESERVED_PATH_SEGMENTS
                        .iter()
                        .any(|r| *r != "s" && r.eq_ignore_ascii_case(cleaned))
                    {
                        return Err(AppError::validation(format!(
                            "订阅短链路径不能使用保留词 {cleaned}（会与用户端/API 路由冲突）"
                        )));
                    }
                    for other_key in ["secure_path", "frontend_admin_path"] {
                        if let Some(other) = self.settings.get_opt_string(other_key).await?
                            && cleaned.eq_ignore_ascii_case(other.trim().trim_matches('/'))
                        {
                            return Err(AppError::validation("订阅短链路径不能与后台路径相同"));
                        }
                    }
                    settings_batch.insert(k, json!(cleaned));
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
                    if !carry_keys.contains(&k) {
                        validate_config_value(&k, &v)?;
                    }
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

        // Round-3 P1-16: the per-key arms above only compare against
        // the STORED values, so one payload setting secure_path and
        // subscribe_path (or frontend_admin_path) to the same new
        // value passed both checks and the admin segment swallowed
        // every subscribe short link. Validate the FINAL triple
        // (batch override else stored) for pairwise collision.
        {
            let keys = ["secure_path", "frontend_admin_path", "subscribe_path"];
            if keys.iter().any(|k| settings_batch.contains_key(*k)) {
                let mut finals: Vec<String> = Vec::new();
                for key in keys {
                    let v = match settings_batch.get(key) {
                        Some(v) => v.as_str().unwrap_or_default().to_string(),
                        None => self.settings.get_opt_string(key).await?.unwrap_or_else(|| {
                            if key == "subscribe_path" {
                                "s".to_string()
                            } else {
                                String::new()
                            }
                        }),
                    };
                    finals.push(v.trim().trim_matches('/').to_ascii_lowercase());
                }
                for i in 0..finals.len() {
                    for j in (i + 1)..finals.len() {
                        if !finals[i].is_empty() && finals[i] == finals[j] {
                            return Err(AppError::validation(format!(
                                "{} 不能与 {} 相同",
                                keys[i], keys[j]
                            )));
                        }
                    }
                }
            }
        }

        let node_interval_changed = settings_batch.contains_key("server_push_interval")
            || settings_batch.contains_key("server_pull_interval");
        if !settings_batch.is_empty() {
            // Round-27 (`round27_settings_merge_in_tx`): merged
            // cross-key checks + carry-equal re-verification
            // run inside the write transaction against the
            // current rows; the pre-checks above are only an
            // early error, never the authority.
            let needs_checked = !carry_keys.is_empty()
                || [
                    "commission_distribution_l1",
                    "commission_distribution_l2",
                    "commission_distribution_l3",
                    "secure_path",
                    "frontend_admin_path",
                    "subscribe_path",
                ]
                .iter()
                .any(|k| settings_batch.contains_key(*k));
            if needs_checked {
                let batch_for_check = settings_batch.clone();
                let carry_for_check = carry_keys.clone();
                let mut check_keys: Vec<&str> = vec![
                    "commission_distribution_l1",
                    "commission_distribution_l2",
                    "commission_distribution_l3",
                    "secure_path",
                    "frontend_admin_path",
                    "subscribe_path",
                ];
                check_keys.extend(carry_keys.iter().map(String::as_str));
                self.settings
                    .save_batch_checked_round27(
                        &settings_batch,
                        &check_keys,
                        Arc::new(move |current| {
                            validate_settings_merge_round27(
                                &batch_for_check,
                                &carry_for_check,
                                current,
                            )
                        }),
                    )
                    .await?;
            } else {
                self.settings.save_batch(&settings_batch).await?;
            }
        }
        // Round-29 A29-P2-1 (`round29_settings_hooks_after_batch`):
        // token eviction + interval resync depend only on the
        // committed batch, so they run immediately after it,
        // BEFORE redis/templates side effects -- a side-effect
        // failure used to skip them while the new token /
        // intervals were already live (old sessions survived
        // rotation, nodes kept old intervals).
        if settings_batch.contains_key("server_token") {
            // Round-9 B9-P2-4: live single-node sessions authenticated
            // with the old global token; close them now.
            self.node_registry.evict_all_single_node_sessions();
        }
        if node_interval_changed {
            // Round-8 B8-P2-8: WS nodes only learn base_config
            // (push/pull interval) from a full sync; flag every
            // connected node instead of waiting for reconnect.
            self.node_registry.bump_config_cache_epoch();
            self.mark_all_connected_needs_resync();
        }
        // Round-28 A28-P2-3 (`round28_settings_side_effects_last`):
        // checked batch first; redis toggle / subscribe
        // templates only after validation passes, so a
        // concurrent-merge rejection leaves zero side effects.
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
        Ok(true)
    }

    /// Returns the stored `server_token` in full to an admin session.
    ///
    /// `fetch_config` deliberately masks it (F-25), so provisioning a node
    /// needs this dedicated reveal. The reveal is recorded here explicitly
    /// (the audit middleware excludes this path to avoid double-counting);
    /// the value itself is
    /// never logged (no request data is attached).
    pub async fn reveal_server_token(&self, admin_id: i64) -> AppResult<Option<String>> {
        let token = self.settings.get_opt_string("server_token").await?;
        self.record_audit_log(NewAuditLog {
            admin_id,
            action: "config.reveal_server_token".to_string(),
            method: "POST".to_string(),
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
        // Round-9 B9-P2-4: "old value stops immediately" must include
        // already-connected single-node WS sessions.
        self.node_registry.evict_all_single_node_sessions();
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
        if enabled {
            // Round-9 B9-P2-4: existing global-token sessions no
            // longer satisfy node auth once machine tokens are required.
            self.node_registry.evict_all_single_node_sessions();
        }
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
        if self.store.find_plugin(spec.code).await?.is_none() {
            self.install_plugin(spec.code).await?;
        }
        // R-L18 + F-25 + Round-27 A27-P2-1
        // (`round27_payment_config_merge_in_tx`): partial-save
        // merge and masked-secret restore happen inside the
        // store write transaction against the CURRENT row,
        // not from a snapshot read here.
        self.store
            .update_plugin_config_merged_round27(
                spec.code,
                config,
                spec.payment_method.map(str::to_string),
            )
            .await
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
            fmt_beijing_minute(Utc::now())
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
        let line = format!("[{}] 管理员解封", fmt_beijing_minute(Utc::now()));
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
        // Round-3 P1-17: days <= 0 used to delete EVERY subscribe log
        // (anti-sharing evidence) in one unbounded DELETE.
        if days < 1 {
            return Err(AppError::validation("清理天数必须至少为 1 天"));
        }
        self.store.clean_subscribe_logs(days).await
    }

    pub async fn get_subscribe_guard_config(&self) -> AppResult<SubscribeGuardConfigDto> {
        let cfg = load_subscribe_guard_config(&self.settings).await;
        // Round-27 cross-face (`round27_guard_risk_carry_equal`):
        // DTO shows the RAW stored numerics (runtime loader
        // still clamps), so an out-of-range stored value is
        // visible and carries verbatim instead of being
        // silently rewritten to the clamp bound on save.
        Ok(SubscribeGuardConfigDto {
            max_unique_ips: raw_setting_i64_round27(
                &self.settings,
                "subscribe_guard_max_unique_ips",
            )
            .await
            .unwrap_or(cfg.max_unique_ips),
            time_window_hours: raw_setting_i64_round27(
                &self.settings,
                "subscribe_guard_time_window_hours",
            )
            .await
            .unwrap_or(cfg.time_window_hours),
            action_mode: cfg.action_mode,
            enable_subnet_grouping: cfg.enable_subnet_grouping,
            ip_whitelist: cfg.ip_whitelist.join("\n"),
            enable_telegram_notify: cfg.enable_telegram_notify,
            rate_limit_seconds: raw_setting_i64_round27(
                &self.settings,
                "subscribe_guard_rate_limit_seconds",
            )
            .await
            .unwrap_or(cfg.rate_limit_seconds),
            log_retention_days: raw_setting_i64_round27(
                &self.settings,
                "subscribe_guard_log_retention_days",
            )
            .await
            .unwrap_or(cfg.log_retention_days),
            exclude_admin: cfg.exclude_admin,
            ban_reason: cfg.ban_reason,
        })
    }

    pub async fn save_subscribe_guard_config(
        &self,
        req: &SubscribeGuardConfigDto,
    ) -> AppResult<bool> {
        let mut payload: HashMap<String, Value> = HashMap::new();
        // L34: reject out-of-range at save time (read side still clamps).
        // Round-27 cross-face (`round27_guard_risk_carry_equal`):
        // a value equal to the RAW stored value carries
        // verbatim (untouched out-of-range stored numeric must
        // not block an adjacent toggle); a NEW out-of-range
        // value still rejects. Carry keys are re-verified in
        // the write transaction.
        let mut carry_keys: HashSet<String> = HashSet::new();
        for (name, key, val, lo, hi) in [
            (
                "max_unique_ips",
                "subscribe_guard_max_unique_ips",
                req.max_unique_ips,
                1,
                1000,
            ),
            (
                "time_window_hours",
                "subscribe_guard_time_window_hours",
                req.time_window_hours,
                1,
                720,
            ),
            (
                "rate_limit_seconds",
                "subscribe_guard_rate_limit_seconds",
                req.rate_limit_seconds,
                0,
                86400,
            ),
            (
                "log_retention_days",
                "subscribe_guard_log_retention_days",
                req.log_retention_days,
                0,
                3650,
            ),
        ] {
            if raw_setting_i64_round27(&self.settings, key).await == Some(val) {
                carry_keys.insert(key.to_string());
            } else if !(lo..=hi).contains(&val) {
                return Err(AppError::validation(format!(
                    "{name} 必须是 {lo}-{hi} 的整数"
                )));
            }
        }
        let whitelist_entries: Vec<&str> = req
            .ip_whitelist
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if whitelist_entries.len() > 1000 {
            return Err(AppError::validation("IP 白名单最多 1000 条"));
        }
        for entry in &whitelist_entries {
            let addr = entry.split('/').next().unwrap_or("");
            let prefix_ok = entry
                .split_once('/')
                .is_none_or(|(_, p)| p.parse::<u32>().is_ok_and(|n| n <= 128));
            if addr.parse::<std::net::IpAddr>().is_err() || !prefix_ok {
                return Err(AppError::validation(format!(
                    "IP 白名单条目不合法: {entry}"
                )));
            }
        }
        payload.insert(
            "subscribe_guard_max_unique_ips".to_string(),
            json!(req.max_unique_ips),
        );
        payload.insert(
            "subscribe_guard_time_window_hours".to_string(),
            json!(req.time_window_hours),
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
            json!(req.rate_limit_seconds),
        );
        payload.insert(
            "subscribe_guard_log_retention_days".to_string(),
            json!(req.log_retention_days),
        );
        payload.insert(
            "subscribe_guard_exclude_admin".to_string(),
            json!(req.exclude_admin),
        );
        let reason = req.ban_reason.trim().to_string();
        if reason.is_empty() || reason.chars().count() > 500 {
            return Err(AppError::validation("封禁原因不能为空且不超过 500 字"));
        }
        payload.insert("subscribe_guard_ban_reason".to_string(), json!(reason));
        self.save_config_carry_round27(payload, carry_keys).await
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
        // Round-27 (`round27_guard_risk_carry_equal`): raw
        // stored numerics in the DTO (runtime still clamps).
        macro_rules! raw_or {
            ($key:expr, $fallback:expr) => {
                raw_setting_i64_round27(&self.settings, $key)
                    .await
                    .unwrap_or($fallback)
            };
        }
        Ok(SubscribeRiskConfigDto {
            ip_limit_enabled: cfg.ip_limit_enabled,
            max_unique_ips: raw_or!("subscribe_risk_max_unique_ips", cfg.max_unique_ips),
            ip_window_seconds: raw_or!("subscribe_risk_ip_window_seconds", cfg.ip_window_seconds),
            ip_block_seconds: raw_or!("subscribe_risk_ip_block_seconds", cfg.ip_block_seconds),
            ip_action: cfg.ip_action,
            rate_enabled: cfg.rate_enabled,
            max_pulls: raw_or!("subscribe_risk_max_pulls", cfg.max_pulls),
            rate_window_seconds: raw_or!(
                "subscribe_risk_rate_window_seconds",
                cfg.rate_window_seconds
            ),
            rate_block_seconds: raw_or!(
                "subscribe_risk_rate_block_seconds",
                cfg.rate_block_seconds
            ),
            rate_action: cfg.rate_action,
            ua_blacklist_enabled: cfg.ua_blacklist_enabled,
            ua_blacklist: cfg.ua_blacklist.clone(),
            ua_action: cfg.ua_action,
            burn_enabled: cfg.burn_enabled,
            burn_delay_seconds: raw_or!(
                "subscribe_risk_burn_delay_seconds",
                cfg.burn_delay_seconds
            ),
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
        // Round-27 (`round27_guard_risk_carry_equal`): a
        // numeric equal to the RAW stored value carries
        // verbatim (no silent clamp rewrite, re-verified in
        // the write transaction); a NEW value clamps to the
        // original range as before.
        let mut carry_keys: HashSet<String> = HashSet::new();
        let mut numerics: HashMap<&str, i64> = HashMap::new();
        for (key, val, lo, hi) in [
            ("subscribe_risk_max_unique_ips", req.max_unique_ips, 1, 100),
            (
                "subscribe_risk_ip_window_seconds",
                req.ip_window_seconds,
                60,
                604800,
            ),
            (
                "subscribe_risk_ip_block_seconds",
                req.ip_block_seconds,
                0,
                2592000,
            ),
            ("subscribe_risk_max_pulls", req.max_pulls, 1, 10000),
            (
                "subscribe_risk_rate_window_seconds",
                req.rate_window_seconds,
                60,
                2592000,
            ),
            (
                "subscribe_risk_rate_block_seconds",
                req.rate_block_seconds,
                0,
                2592000,
            ),
            (
                "subscribe_risk_burn_delay_seconds",
                req.burn_delay_seconds,
                1,
                2592000,
            ),
        ] {
            if raw_setting_i64_round27(&self.settings, key).await == Some(val) {
                carry_keys.insert(key.to_string());
                numerics.insert(key, val);
            } else {
                numerics.insert(key, val.clamp(lo, hi));
            }
        }
        let mut payload: HashMap<String, Value> = HashMap::new();
        payload.insert(
            "subscribe_risk_ip_limit_enabled".to_string(),
            json!(req.ip_limit_enabled),
        );
        payload.insert(
            "subscribe_risk_max_unique_ips".to_string(),
            json!(numerics["subscribe_risk_max_unique_ips"]),
        );
        payload.insert(
            "subscribe_risk_ip_window_seconds".to_string(),
            json!(numerics["subscribe_risk_ip_window_seconds"]),
        );
        payload.insert(
            "subscribe_risk_ip_block_seconds".to_string(),
            json!(numerics["subscribe_risk_ip_block_seconds"]),
        );
        payload.insert("subscribe_risk_ip_action".to_string(), json!(ip_action));
        payload.insert(
            "subscribe_risk_rate_enabled".to_string(),
            json!(req.rate_enabled),
        );
        payload.insert(
            "subscribe_risk_max_pulls".to_string(),
            json!(numerics["subscribe_risk_max_pulls"]),
        );
        payload.insert(
            "subscribe_risk_rate_window_seconds".to_string(),
            json!(numerics["subscribe_risk_rate_window_seconds"]),
        );
        payload.insert(
            "subscribe_risk_rate_block_seconds".to_string(),
            json!(numerics["subscribe_risk_rate_block_seconds"]),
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
            json!(numerics["subscribe_risk_burn_delay_seconds"]),
        );
        payload.insert(
            "subscribe_risk_exclude_admin".to_string(),
            json!(req.exclude_admin),
        );
        self.save_config_carry_round27(payload, carry_keys).await
    }

    // =========================================================================
    // 2. Server Groups, Routes, Nodes & Machines
    // =========================================================================

    pub async fn list_server_groups(&self) -> AppResult<Vec<ServerGroupDto>> {
        self.store.list_server_groups().await
    }

    /// B7-P2-7: group/route changes affect every connected node's
    /// user set / config; flag full resync (bounded by connected
    /// nodes, snapshot supersedes).
    fn mark_all_connected_needs_resync(&self) {
        for nid in self.node_registry.connected_node_ids() {
            self.node_registry.mark_node_needs_resync(nid);
        }
    }

    /// Round-9 B9-P1-3/4, B9-P2-9: mark every enabled node serving
    /// any of `groups` for full resync (snapshot carries users +
    /// devices, so peer device counts refresh too).
    async fn mark_group_nodes_resync(&self, groups: &[i64]) {
        if groups.is_empty() {
            return;
        }
        if let Ok(servers) = self.store.list_servers().await {
            for s in servers.iter().filter(|s| s.enabled.unwrap_or(true)) {
                let gids = crate::services::server::extract_server_group_ids(s);
                if gids.iter().any(|g| groups.contains(g)) {
                    self.node_registry.mark_node_needs_resync(s.id);
                }
            }
        }
    }

    /// Round-9 B9-P1-3: removal delta for the OLD uuid + resync of
    /// the serving group, shared by reset/destroy.
    async fn push_user_cutoff(&self, id: i64, uuid: uuid::Uuid, group_id: Option<i64>) {
        self.node_registry.bump_users_cache_epoch();
        let Some(group_id) = group_id else { return };
        let Ok(servers) = self.store.list_servers().await else {
            return;
        };
        let server_ids: Vec<i64> = servers
            .iter()
            .filter(|s| s.enabled.unwrap_or(true))
            .filter(|s| crate::services::server::extract_server_group_ids(s).contains(&group_id))
            .map(|s| s.id)
            .collect();
        if server_ids.is_empty() {
            return;
        }
        let cutoff = vec![crate::services::server::CutoffUser { id, uuid, group_id }];
        crate::services::server::push_user_removal_delta(&self.node_registry, &server_ids, &cutoff)
            .await;
        for sid in &server_ids {
            self.node_registry.mark_node_needs_resync(*sid);
        }
    }

    pub async fn save_server_group(&self, req: &ServerGroupSaveRequest) -> AppResult<bool> {
        if req.name.trim().is_empty() {
            return Err(AppError::validation("组名不能为空"));
        }
        let ok = self.store.save_server_group(req).await?;
        self.mark_all_connected_needs_resync();
        Ok(ok)
    }

    pub async fn drop_server_group(&self, id: i64) -> AppResult<bool> {
        let ok = self.store.drop_server_group(id).await?;
        self.mark_all_connected_needs_resync();
        Ok(ok)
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
            // Round-21 C21-P2-1 (`round21_stock_enum_preserve`):
            // an unknown action already stored on THIS row may
            // be re-saved unchanged (unrelated edit must not
            // silently rewrite it to block, nor be blocked);
            // creating a row with, or changing a row to, an
            // unknown action stays rejected. Preservation is
            // not new support for the value.
            let preserved = match req.id {
                Some(id) => self
                    .store
                    .list_server_routes()
                    .await?
                    .iter()
                    .any(|r| r.id == id && r.action == req.action),
                None => false,
            };
            if !preserved {
                return Err(AppError::validation("动作类型参数有误"));
            }
        }
        let ok = self.store.save_server_route(req).await?;
        self.node_registry.bump_config_cache_epoch();
        self.mark_all_connected_needs_resync();
        Ok(ok)
    }

    pub async fn drop_server_route(&self, id: i64) -> AppResult<bool> {
        let ok = self.store.drop_server_route(id).await?;
        self.node_registry.bump_config_cache_epoch();
        self.mark_all_connected_needs_resync();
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
        // B15-P2-1: claim generation before snapshot.
        let brief_gen = self.node_registry.begin_machine_brief_round15(machine_id);
        let nodes = match self.store.list_machine_nodes(machine_id).await {
            Ok(nodes) => nodes,
            Err(err) => {
                tracing::warn!(machine_id, error = %err, "failed to load machine nodes for sync.nodes push");
                // Round-17 B17-P2-1: a change happened but the
                // fresh set could not be read -- advance the
                // observed watermark (older snapshots are
                // known-stale) and mark brief pending for the
                // tick to re-read.
                self.node_registry
                    .mark_machine_snapshot_failed_round17(machine_id, brief_gen);
                return;
            }
        };
        // Round-7 B7-P1-1: disabled nodes must not bind / appear in
        // sync.nodes (node-side list is enabled-only; binding a
        // disabled node served its users). Disabling a bound node
        // unbinds it here immediately.
        let nodes: Vec<_> = nodes.into_iter().filter(|n| n.enabled).collect();
        let ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
        let briefs: Vec<Value> = nodes
            .iter()
            .map(|n| {
                json!({"id": n.id, "type": crate::models::ServerType::canonical_storage_type_round14(&n.server_type), "name": n.name})
            })
            .collect();
        // Round-16 B16-P2-1: refresh carries the snapshot
        // generation; a stale snapshot neither rebinds the
        // registry nor sends its brief.
        let (_bound, newly_bound, applied) = self
            .node_registry
            .refresh_machine_nodes_gen_round16(machine_id, ids, brief_gen);
        if !applied {
            return;
        }
        // Round-5 U3: newly bound nodes start gated; flag them so
        // the owning session's tick full-syncs and opens the gate
        // even if its DB-set refresh path does not see a change.
        for nid in &newly_bound {
            self.node_registry.mark_node_needs_resync(*nid);
        }
        self.node_registry.send_machine_brief_round15(
            machine_id,
            json!({ "nodes": briefs }),
            &newly_bound,
            brief_gen,
        );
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
                // Round-23 C23-P2-1 (`round23_nodeform_top_exact`):
                // exact four-decimal rate with sign (was 2dp,
                // sign dropped for -1<rate<0).
                let rate_str = {
                    let sign = if s.rate_bps < 0 { "-" } else { "" };
                    let abs = s.rate_bps.unsigned_abs();
                    let frac = format!("{:04}", abs % 10_000);
                    let frac = frac.trim_end_matches('0');
                    if frac.is_empty() {
                        format!("{sign}{}", abs / 10_000)
                    } else {
                        format!("{sign}{}.{frac}", abs / 10_000)
                    }
                };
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
                    // B15-P2-3: admin DTO canonical type.
                    server_type: crate::models::ServerType::canonical_storage_type_round14(
                        &s.server_type,
                    ),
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
        // E7-P2-25: field bounds.
        if req.name.trim().chars().count() > 255 || req.host.trim().len() > 255 {
            return Err(AppError::validation("节点名称或地址过长"));
        }
        if req.code.as_deref().is_some_and(|c| c.len() > 64) {
            return Err(AppError::validation("节点代码过长"));
        }
        if !(1..=65535).contains(&req.server_port) {
            return Err(AppError::validation("服务端口必须在 1-65535 之间"));
        }
        // Round-24 C24-P2-1 form5 (`round24_legacy_rate_transfer_rename`):
        // a legacy out-of-range rate/transfer value carried
        // VERBATIM from the stored row must not block a
        // rename; only a NEW out-of-range value is rejected.
        let existing_for_bounds = match req.id {
            Some(id) => self
                .store
                .list_servers()
                .await?
                .into_iter()
                .find(|sv| sv.id == id),
            None => None,
        };
        if req.transfer_enable.is_some_and(|t| t < 0)
            && req.transfer_enable
                != existing_for_bounds
                    .as_ref()
                    .and_then(|sv| sv.transfer_enable)
        {
            return Err(AppError::validation("流量上限不能为负数"));
        }
        if req.tags.len() > 64 || req.tags.iter().any(|t| t.len() > 64) {
            return Err(AppError::validation("节点标签过多或过长"));
        }
        let rate_raw = match &req.rate {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.trim().to_string(),
            _ => return Err(AppError::validation("倍率格式不正确")),
        };
        let rate_bps = parse_decimal_str_scaled(&rate_raw, 4)
            .filter(|&v| {
                (0..=1_000_000).contains(&v)
                    || existing_for_bounds
                        .as_ref()
                        .is_some_and(|sv| sv.rate_bps == v)
            })
            .ok_or_else(|| AppError::validation("倍率格式不正确"))?;

        let mut protocol_settings = if req.protocol_settings.is_object() {
            req.protocol_settings.clone()
        } else {
            json!({})
        };
        validate_server_json_shapes(
            server_type.as_str(),
            &mut protocol_settings,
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
        let old_group_ids: Vec<i64> = existing_server
            .as_ref()
            .map(crate::services::server::extract_server_group_ids)
            .unwrap_or_default();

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
            // E7-P2-25: absent show/enabled preserve existing.
            show: match &req.show {
                Some(v) => value_to_bool(v),
                None => existing_server.as_ref().map(|s| s.show).unwrap_or(true),
            },
            enabled: req.enabled.or(old_enabled).unwrap_or(true),
            // Round-27 cross-face (`round27_node_route_carry_in_tx`).
            carry_rate_bps: if (0..=1_000_000).contains(&rate_bps) {
                None
            } else {
                Some(rate_bps)
            },
            carry_transfer_enable: req.transfer_enable.filter(|t| *t < 0),
            cert_incoming: if req.id.is_some() {
                req.cert_config.clone()
            } else {
                None
            },
            preserve_show: req.id.is_some() && req.show.is_none(),
            preserve_enabled: req.id.is_some() && req.enabled.is_none(),
        };
        let new_machine_id = spec.machine_id;
        let ok = self.store.save_server(&spec).await?;
        self.node_registry.bump_config_cache_epoch();
        // Original `ServerObserver`: a machine-id or enabled change pushes
        // `sync.nodes` to the affected machine(s) so xbnode picks the new
        // node set up immediately.
        // Round-24 B24-P2-4 (`round24_admin_cleanup_symmetry`):
        // enabled NULL means enabled (legacy rows); the old
        // `old_enabled.is_some()` gate missed NULL->disabled.
        let old_enabled_eff = old_enabled.unwrap_or(true);
        let membership_changed = old_machine_id != new_machine_id
            || (existing_server.is_some() && old_enabled_eff != spec.enabled);
        // Round-7 B7-P2-7: config/group edits also push sync.nodes
        // (rediscover re-pulls config) and mark the node for full
        // user resync; previously only membership changes pushed
        // and config waited for the node's own pull tick.
        if let Some(id) = req.id {
            self.node_registry.mark_node_needs_resync(id);
            if !spec.enabled {
                // Round-8 B8-P2-1: disabled single-node session
                // closes now, not at the 30s tick.
                self.node_registry.evict_node_session(id);
            }
        }
        // Round-9 B9-P2-9: group change leaves stale device counts
        // on old-group peers until TTL; resync old+new group nodes
        // (full sync carries sync.devices).
        {
            let mut new_group_ids: Vec<i64> = req
                .group_ids
                .iter()
                .filter_map(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                })
                .collect();
            new_group_ids.sort_unstable();
            new_group_ids.dedup();
            let mut old_sorted = old_group_ids.clone();
            old_sorted.sort_unstable();
            old_sorted.dedup();
            if req.id.is_some() && old_sorted != new_group_ids {
                let mut groups = old_sorted;
                for g in new_group_ids {
                    if !groups.contains(&g) {
                        groups.push(g);
                    }
                }
                self.mark_group_nodes_resync(&groups).await;
            }
        }
        // Round-23 staging merge (`round23_unbind_cleanup_obligation`):
        // unbind/disable records a clear-needed obligation
        // directly -- when the machine is offline or connected
        // as a single-node session, refresh records nothing
        // and device rows/online_count residual survived.
        // Record ONLY on actual unbind (machine -> none) or
        // actual disable (enabled -> disabled). Bind/switch
        // alone must not record: the 5s drain cleared a
        // legitimately bound HTTP node's fresh rows.
        if let Some(id) = req.id
            && ((old_machine_id.is_some() && new_machine_id.is_none())
                || (existing_server.is_some() && old_enabled_eff && !spec.enabled))
        {
            self.node_registry.record_pending_cleanup_round20(id, &[]);
        }
        if membership_changed || new_machine_id.is_some() {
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
        // Round-7 B7-P2-4: machine_id and enabled judged
        // independently (else-if skipped the enabled notify when
        // both changed in one request).
        let mut notify: Vec<i64> = Vec::new();
        if let Some(new_machine) = machine_id
            && old_machine_id != new_machine
        {
            if let Some(old) = old_machine_id {
                notify.push(old);
            }
            if let Some(new) = new_machine {
                notify.push(new);
            }
        }
        if let Some(enabled) = req.enabled
            && old.is_some()
            && old_enabled.unwrap_or(true) != enabled
            && let Some(machine) = machine_id.flatten().or(old_machine_id)
            && !notify.contains(&machine)
        {
            notify.push(machine);
        }
        // Round-24 B24-P2-4: same rule as save/batch --
        // actual unbind or actual disable only (bind,
        // switch, already-disabled no-change record nothing).
        if (machine_id == Some(None) && old_machine_id.is_some())
            || (req.enabled == Some(false) && old.is_some() && old_enabled.unwrap_or(true))
        {
            self.node_registry
                .record_pending_cleanup_round20(req.id, &[]);
        }
        for machine in notify {
            self.notify_machine_nodes_changed(machine).await;
        }
        if req.enabled == Some(false) {
            self.node_registry.evict_node_session(req.id);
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
        // Round-9 B9-P2-1: unbind (notify) BEFORE pruning ack
        // watermarks, so claimed rows stay supersede-protected.
        self.node_registry.record_pending_cleanup_round20(id, &[]);
        if let Some(machine) = old_machine_id {
            self.notify_machine_nodes_changed(machine).await;
        }
        self.node_registry.evict_node_session_and_prune(id);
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
        // R3 P1-18: bounded batch/sort payloads (the store loops
        // per item; an unbounded list is an O(n) write amplifier).
        if items.len() > 2000 {
            return Err(AppError::validation("排序节点数超过上限 2000"));
        }
        let affected = self.store.sort_servers(items).await?;
        self.node_registry.bump_config_cache_epoch();
        Ok(affected)
    }

    pub async fn batch_delete_servers(&self, ids: &[i64]) -> AppResult<u64> {
        if ids.is_empty() {
            return Err(AppError::business(400, 400, "请选择要删除的节点"));
        }
        if ids.len() > 1000 {
            return Err(AppError::validation("批量操作节点数超过上限 1000"));
        }
        let ids_set: HashSet<i64> = ids.iter().copied().collect();
        let machines: Vec<i64> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|s| ids_set.contains(&s.id))
            .filter_map(|s| s.machine_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let affected = self.store.batch_delete_servers(ids).await?;
        self.node_registry.bump_config_cache_epoch();
        for machine in machines {
            self.notify_machine_nodes_changed(machine).await;
        }
        for id in ids {
            self.node_registry.record_pending_cleanup_round20(*id, &[]);
            self.node_registry.evict_node_session_and_prune(*id);
        }
        Ok(affected)
    }

    pub async fn batch_update_servers(&self, req: &ServerBatchUpdateRequest) -> AppResult<u64> {
        if req.ids.len() > 1000 {
            return Err(AppError::validation("批量操作节点数超过上限 1000"));
        }
        if req.ids.is_empty() {
            return Err(AppError::business(400, 400, "请选择要更新的节点"));
        }
        let show = req.show.as_ref().map(value_to_bool);
        let machine_id = req.machine_id.map(|opt| opt.filter(|&id| id > 0));
        if show.is_none() && req.enabled.is_none() && machine_id.is_none() {
            return Err(AppError::business(400, 400, "没有可更新的字段"));
        }
        let req_ids_set: HashSet<i64> = req.ids.iter().copied().collect();
        let old_servers: Vec<_> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|s| req_ids_set.contains(&s.id))
            .collect();
        let mut machines: std::collections::HashSet<i64> =
            old_servers.iter().filter_map(|s| s.machine_id).collect();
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
        // Round-24 B24-P2-4: per-node actual-change rule,
        // identical to save/quick (batch bind recorded
        // nothing while quick/save recorded -- and batch
        // unbind of an already-unbound node recorded).
        for old in &old_servers {
            if (machine_id == Some(None) && old.machine_id.is_some())
                || (req.enabled == Some(false) && old.enabled.unwrap_or(true))
            {
                self.node_registry
                    .record_pending_cleanup_round20(old.id, &[]);
            }
        }
        // Only a machine-id or enabled change affects machine membership.
        if machine_id.is_some() || req.enabled.is_some() {
            for machine in machines {
                self.notify_machine_nodes_changed(machine).await;
            }
        }
        if req.enabled == Some(false) {
            for id in &req.ids {
                self.node_registry.evict_node_session(*id);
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
        if ids.len() > 1000 {
            return Err(AppError::validation("批量操作节点数超过上限 1000"));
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
        if let Some(machine_id) = req.id {
            // Round-25 B25-P2-3 (`round25_save_machine_actual_change`):
            // read the OLD is_active first -- only an actual
            // true -> false deactivation records obligations.
            // Re-saving an already-deactivated machine (rename /
            // notes edit, form carries is_active=false back) used
            // to re-record whole-machine clear obligations and
            // drain deleted still-HTTP-reporting nodes' rows.
            let was_active = self
                .store
                .find_machine(machine_id)
                .await?
                .is_some_and(|m| m.is_active);
            self.store.save_machine(req, None).await?;
            if was_active && req.is_active == Some(false) {
                // Round-24 B24-P2-4: deactivation is a
                // whole-machine disable -- record per-node
                // obligations like drop_machine.
                for sv in self.store.list_servers().await? {
                    if sv.machine_id == Some(machine_id) {
                        self.node_registry
                            .record_pending_cleanup_round20(sv.id, &[]);
                    }
                }
                // Round-8 B8-P2-1: deactivated machine's live
                // session closes now, not at the tick.
                self.node_registry.evict_machine_session(machine_id);
            }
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
        // Round-8 B8-P2-1: the old token's live session must not
        // keep receiving deltas/device sync until the tick.
        self.node_registry.evict_machine_session(id);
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
        // Round-24 B24-P2-4 (`round24_drop_machine_cleanup`):
        // capture the machine's nodes BEFORE detaching; an
        // offline machine's refresh never runs, so without
        // per-node obligations the whole machine's device
        // rows/online_count survived to TTL.
        let node_ids: Vec<i64> = self
            .store
            .list_servers()
            .await?
            .into_iter()
            .filter(|sv| sv.machine_id == Some(id))
            .map(|sv| sv.id)
            .collect();
        if !self.store.drop_machine(id).await? {
            return Err(AppError::NotFound("机器不存在".to_string()));
        }
        for nid in &node_ids {
            self.node_registry.record_pending_cleanup_round20(*nid, &[]);
        }
        // Nodes were detached in the store; push an (now empty) `sync.nodes`
        // so a still-connected machine stops its nodes at once instead of
        // waiting for its next pull tick (original `MachineController::drop`
        // → `notifyMachineNodesChanged`).
        self.notify_machine_nodes_changed(id).await;
        self.node_registry.evict_machine_session(id);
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
                    transfer_enable_bytes: crate::services::guest::plan_transfer_to_bytes(
                        p.transfer_enable,
                    ),
                    transfer_enable_raw: p.transfer_enable,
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
        if req.transfer_enable_bytes.is_none() && req.transfer_enable < 1 {
            return Err(AppError::validation("流量配额必须大于 0"));
        }
        if req.transfer_enable_bytes.is_some_and(|b| b <= 0) {
            return Err(AppError::validation("流量配额必须大于 0"));
        }
        // Round-10 C10-P1-2: limit fields are Option (null =
        // unlimited; 0 = unlimited for speed/device, sold-out for
        // capacity). Negatives have no meaning and must not save
        // (frontend NaN->null is the other half; DB CHECK in
        // migration 00005 is the third).
        for (label, v) in [
            ("限速", req.speed_limit),
            ("设备数上限", req.device_limit),
            ("容量上限", req.capacity_limit),
        ] {
            if v.is_some_and(|n| n < 0) {
                return Err(AppError::validation(format!("{label}不能为负数")));
            }
        }
        let mut carry_transfer_bytes: Option<i64> = None;
        let transfer_enable_bytes = match req.transfer_enable_bytes {
            Some(bytes) => {
                // Round-27 C27-P2-2
                // (`round27_plan_small_bytes_block`): chosen
                // side = block. A new/changed exact quota in
                // (0, 1MiB) is read user-side as a legacy GiB
                // count (~10^9x amplification); only carrying
                // the stored raw value unchanged is allowed.
                if bytes > 0 && bytes < 1_048_576 {
                    let carry_ok = match req.id {
                        Some(pid) => self
                            .store
                            .find_plan(pid)
                            .await?
                            .is_some_and(|plan| plan.transfer_enable == bytes),
                        None => false,
                    };
                    if !carry_ok {
                        return Err(AppError::validation(
                            "流量配额精确字节小于 1MiB 会被用户面按旧版 GiB 数解读放大，已阻止保存；请改到至少 1MiB",
                        ));
                    }
                    // Round-28 A28-P2-1
                    // (`round28_plan_carry_transfer_in_tx`):
                    // snapshot compare above is only an early
                    // error; the write tx re-verifies.
                    carry_transfer_bytes = Some(bytes);
                }
                bytes
            }
            None => req
                .transfer_enable
                .checked_mul(GIB)
                .ok_or_else(|| AppError::validation("流量配额超出最大允许范围"))?,
        };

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
        // Round-25 (`round25_plan_exact_transfer`): verbatim
        // stored price entries (unknown period keys /
        // negative cents) carry back only when they match
        // the existing plan exactly -- an unknown key can
        // no longer deadlock a rename, and no new unknown
        // key can be invented through this path.
        if !req.prices_verbatim_cents.is_empty() {
            let existing = match req.id {
                Some(pid) => self.store.find_plan(pid).await?,
                None => None,
            };
            let stored = existing
                .as_ref()
                .map(|plan| &plan.prices.0)
                .ok_or_else(|| AppError::validation("存量价格保全仅适用于已有套餐"))?;
            for (key, cents) in &req.prices_verbatim_cents {
                if stored.get(key) != Some(cents) {
                    return Err(AppError::validation(format!(
                        "存量价格保全与现有套餐不一致: {key}"
                    )));
                }
                prices_cents.insert(key.clone(), *cents);
            }
        }

        // Round-9 B9-P1-4 + round-10 B10-P2-3: force_update
        // rewrites every holder's group/limits in bulk. Holders'
        // actual groups can diverge from the plan's old group
        // (earlier non-force group change, imported users), so
        // marking only old+new plan groups漏s the nodes actually
        // serving migrated holders. Force-update is a rare admin
        // action: resync every connected node.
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
            carry_prices_cents: req.prices_verbatim_cents.clone(),
            carry_transfer_bytes,
        };
        let ok = self.store.save_plan(&spec).await?;
        if req.force_update {
            self.node_registry.bump_users_cache_epoch();
            self.mark_all_connected_needs_resync();
        }
        Ok(ok)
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
        self.update_payment_reconciliation_as(req, None).await
    }

    /// M03: registration only — marking `refunded` records that the
    /// operator refunded at the gateway (with its refund number); the
    /// panel never calls a gateway refund API.
    pub async fn update_payment_reconciliation_as(
        &self,
        req: &PaymentReconciliationUpdateRequest,
        admin_id: Option<i64>,
    ) -> AppResult<bool> {
        let target = req.status.trim();
        if !matches!(target, "refunded" | "confirmed") {
            return Err(AppError::validation("status must be refunded or confirmed"));
        }
        if target == "refunded"
            && req
                .gateway_refund_no
                .as_deref()
                .is_none_or(|v| v.trim().is_empty())
        {
            return Err(AppError::validation(
                "登记退款必须填写支付平台退款单号（此处仅登记，不会向网关发起退款）",
            ));
        }
        if !self
            .store
            .update_payment_reconciliation_registration(
                req.id,
                target,
                admin_id,
                req.gateway_refund_no.clone(),
                req.refund_amount,
            )
            .await?
        {
            return Err(AppError::business(400, 400, "对账记录不存在或已处理"));
        }
        Ok(true)
    }

    /// M03: one-click clawback after gateway refund/chargeback.
    pub async fn clawback_order(
        &self,
        req: &OrderClawbackRequest,
        admin_id: Option<i64>,
    ) -> AppResult<OrderClawbackResultDto> {
        self.store.clawback_order(req.clone(), admin_id).await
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
        // R1/P0-18 (B-M9/F-M16): an unknown or missing scope must never
        // degrade to All — this scope drives ban_users, send_mass_mail
        // and dump_users_csv (all subscription tokens), so one typo
        // ("selecetd") used to mean "every user". All requires the
        // explicit string "all"; a missing scope is only inferred from
        // a non-empty user_ids/filter (legacy callers), never guessed.
        let scope = match req.scope.as_deref() {
            Some("selected") => BulkScope::Selected,
            Some("filtered") => BulkScope::Filtered,
            Some("all") => BulkScope::All,
            Some(other) => {
                return Err(AppError::validation(format!(
                    "未知 scope: {other}（须为 selected/filtered/all）"
                )));
            }
            None => {
                if !req.user_ids.is_empty() {
                    BulkScope::Selected
                } else if !req.filter.is_empty() {
                    BulkScope::Filtered
                } else {
                    return Err(AppError::validation(
                        "缺少 scope：全站操作须显式传 scope=all",
                    ));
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

        // R3/P1-45 (F-M17): reject values that used to be silently
        // reinterpreted — an out-of-range expired_at became "lifetime",
        // negative quotas/limits persisted as-is.
        if let Some(Some(ts)) = req.expired_at
            && DateTime::from_timestamp(ts, 0).is_none()
        {
            return Err(AppError::validation("过期时间超出有效范围"));
        }
        for (name, val) in [
            ("总流量", req.transfer_enable),
            ("已用上行流量", req.u),
            ("已用下行流量", req.d),
        ] {
            if val.is_some_and(|v| v < 0) {
                return Err(AppError::validation(format!("{name}不能为负数")));
            }
        }
        if req.speed_limit.flatten().is_some_and(|v| v < 0) {
            return Err(AppError::validation("限速不能为负数"));
        }
        if req.device_limit.flatten().is_some_and(|v| v < 0) {
            return Err(AppError::validation("设备数上限不能为负数"));
        }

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
                // R3/P1-45 (F-M17): an invite email that matches nobody
                // used to silently CLEAR the invite relation (a typo
                // erased commission attribution). Clearing is the
                // explicit empty-string path above; unknown = error.
                return Err(AppError::validation("邀请人不存在"));
            }
        }

        if let Some(ref bal) = req.balance {
            // T8: optimistic lock is mandatory with a balance edit.
            let Some(expected) = req.expected_balance_cents else {
                return Err(AppError::validation(
                    "修改余额须携带 expected_balance_cents",
                ));
            };
            if expected != existing.user.balance {
                return Err(AppError::business(
                    409,
                    400409,
                    "余额已被其他操作更新，请刷新后重试",
                ));
            }
            spec.expected_balance_cents = Some(expected);
            spec.balance_cents = Some(
                parse_yuan_value_to_cents(bal)
                    .ok_or_else(|| AppError::validation("余额格式不正确"))?,
            );
        }
        if let Some(ref cbal) = req.commission_balance {
            let Some(expected) = req.expected_commission_balance_cents else {
                return Err(AppError::validation(
                    "修改佣金余额须携带 expected_commission_balance_cents",
                ));
            };
            if expected != existing.user.commission_balance {
                return Err(AppError::business(
                    409,
                    400409,
                    "佣金余额已被其他操作更新，请刷新后重试",
                ));
            }
            spec.expected_commission_balance_cents = Some(expected);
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
        // Round-8 B8-P1-3: plan/group change (and speed/device
        // limit edits) must reach nodes now -- old-group nodes kept
        // serving and new-group nodes never learned the user until
        // pull (up to 86400s). Full resync of connected nodes in
        // the old OR new group; snapshot is the truth either way.
        if req.plan_id.is_some() || req.speed_limit.is_some() || req.device_limit.is_some() {
            let old_group = existing.user.group_id;
            let new_group = spec.group_id.flatten().or(old_group);
            if let Ok(servers) = self.store.list_servers().await {
                for srv in servers.iter().filter(|s| s.enabled.unwrap_or(true)) {
                    let groups = crate::services::server::extract_server_group_ids(srv);
                    if old_group.is_some_and(|g| groups.contains(&g))
                        || new_group.is_some_and(|g| groups.contains(&g))
                    {
                        self.node_registry.mark_node_needs_resync(srv.id);
                    }
                }
            }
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
        // R3/P1-45 (F-M18): out-of-range expired_at must not silently
        // become lifetime.
        let expired_at = match req.expired_at {
            Some(ts) => Some(
                DateTime::from_timestamp(ts, 0)
                    .ok_or_else(|| AppError::validation("过期时间超出有效范围"))?,
            ),
            None => None,
        };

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
            // R3/P1-45 (F-M18): random prefixes were not deduplicated
            // and not checked against existing users, so one collision
            // failed the whole batch insert. Regenerate colliding
            // prefixes (bounded attempts) instead.
            let mut list: Vec<String> = Vec::with_capacity(count as usize);
            let mut seen: HashSet<String> = HashSet::with_capacity(count as usize);
            for _ in 0..count {
                let mut email = None;
                for _attempt in 0..32 {
                    let candidate =
                        validate_and_normalize_email(&format!("{}@{suffix}", random_alphanum(8)))
                            .ok_or_else(|| {
                            AppError::validation("生成邮箱格式无效或规范化后长度超过64个字符")
                        })?;
                    if seen.contains(&candidate) {
                        continue;
                    }
                    let existing = self
                        .store
                        .find_existing_emails(std::slice::from_ref(&candidate))
                        .await?;
                    if existing.contains(&candidate) {
                        continue;
                    }
                    email = Some(candidate);
                    break;
                }
                let email = email.ok_or_else(|| {
                    AppError::validation("随机邮箱多次碰撞，请换一个邮箱后缀重试")
                })?;
                seen.insert(email.clone());
                list.push(email);
            }
            list
        };

        // R3/P1-45 (F-M18): the default password used to BE the email
        // address (a known credential for every generated account).
        // Batch generation now assigns a random password per account
        // (returned in the JSON/CSV outcome); single generation returns
        // no password, so it requires an explicit one.
        if is_single && req.password.as_deref().filter(|s| !s.is_empty()).is_none() {
            return Err(AppError::validation(
                "单个生成用户须设置密码（不再默认使用邮箱作为密码）",
            ));
        }
        let mut plain_pairs = Vec::with_capacity(emails.len());
        for email in emails {
            let plain_pw = match req.password.as_deref().filter(|s| !s.is_empty()) {
                Some(pw) => pw.to_string(),
                None => random_alphanum(16),
            };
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
                    .map(fmt_beijing)
                    .unwrap_or_else(|| "长期有效".to_string()),
                uuid: user.uuid,
                created_at: fmt_beijing(user.created_at),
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
        // R3 P1-18: bounded export. The CSV is built in memory
        // inside a 30s request timeout; an unbounded all-users
        // export used to die mid-build with nothing. Fail loudly
        // past the cap so the admin narrows the filter instead.
        const MAX_EXPORT_ROWS: usize = 50_000;
        let mut exported_rows = 0usize;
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
            exported_rows += users.len();
            if exported_rows > MAX_EXPORT_ROWS {
                return Err(AppError::validation(format!(
                    "导出用户数超过上限 {MAX_EXPORT_ROWS}，请缩小筛选范围后分批导出"
                )));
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
                    .map(fmt_beijing)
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

    /// R3 P1-18 (F3-19): mass mail is single-flight and, past a
    /// small inline threshold, runs in the background. The old
    /// shape sent synchronously inside the 30s HTTP timeout: a
    /// large scope timed out part-way with no record of who got
    /// mail, and the natural retry re-sent to everyone. Now:
    /// a second concurrent mass mail is refused, recipients are
    /// collected up front (bounded), small sends stay inline and
    /// return the true sent count, large sends return the
    /// recipient count as "accepted" and log the final
    /// sent/failed tally when the background task finishes.
    pub async fn send_mass_mail(&self, req: &AdminUserSendMailRequest) -> AppResult<usize> {
        if req.subject.trim().is_empty() || req.content.trim().is_empty() {
            return Err(AppError::validation("主题和内容不能为空"));
        }
        static MASS_MAIL_PERMIT: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
            std::sync::OnceLock::new();
        let semaphore = MASS_MAIL_PERMIT
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone();
        let permit = semaphore.try_acquire_owned().map_err(|_| {
            AppError::business(409, 409, "已有群发邮件正在进行，请等待其完成后再发送")
        })?;
        let scope_req = AdminUserBulkScopeRequest {
            scope: req.scope.clone(),
            user_ids: req.user_ids.clone(),
            filter: req.filter.clone(),
            sort: req.sort.clone(),
        };
        let scope = Self::resolve_bulk_scope(&scope_req)?;
        let app_name = self.settings.get_string("app_name", "XBoard").await?;
        let app_url = self.settings.get_string("app_url", "").await?;
        let now_str = fmt_beijing(Utc::now());

        const CHUNK_SIZE: i64 = 1000;
        const MAX_RECIPIENTS: usize = 100_000;
        const INLINE_THRESHOLD: usize = 200;
        let mut mail_requests: Vec<SendMailRequest> = Vec::new();
        let mut last_id: i64 = 0;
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
            for rel in users {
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
                    u.expired_at.map(fmt_beijing).unwrap_or_default(),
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
                mail_requests.push(SendMailRequest {
                    email: u.email.clone(),
                    subject: rendered_subject,
                    template_name: "notify".to_string(),
                    template_vars: tpl_vars,
                });
            }
            if mail_requests.len() > MAX_RECIPIENTS {
                return Err(AppError::validation(format!(
                    "群发收件人数超过上限 {MAX_RECIPIENTS}，请缩小筛选范围后分批发送"
                )));
            }
            if page_len < CHUNK_SIZE {
                break;
            }
        }

        let recipients = mail_requests.len();
        let mail_svc = self.mail.clone();
        let dispatch = async move {
            use futures_util::stream::{self, StreamExt};
            let outcomes: Vec<bool> = stream::iter(mail_requests)
                .map(move |mail_req| {
                    let svc = mail_svc.clone();
                    async move { matches!(svc.send_email(mail_req).await, Ok(None)) }
                })
                .buffer_unordered(8)
                .collect()
                .await;
            outcomes.into_iter().filter(|&ok| ok).count()
        };
        if recipients <= INLINE_THRESHOLD {
            let sent = dispatch.await;
            drop(permit);
            return Ok(sent);
        }
        tokio::spawn(async move {
            let _permit = permit;
            let sent = dispatch.await;
            tracing::info!(
                recipients,
                sent,
                failed = recipients - sent,
                "mass mail background dispatch finished"
            );
        });
        Ok(recipients)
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
        // Round-8 B8-P1-3: capture the OLD uuid/group first -- a
        // secret reset is leak response, and nodes kept honouring
        // the old uuid until their next pull (up to 86400s).
        let before = self.store.find_user_by_id(id).await?;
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
        if let Some(before) = before {
            self.push_user_cutoff(id, before.user.uuid, before.user.group_id)
                .await;
        } else {
            self.node_registry.bump_users_cache_epoch();
        }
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

    pub async fn destroy_user(&self, id: i64, confirm_destroy: bool) -> AppResult<bool> {
        // M22 second confirmation (see DestroyUserRequest). The
        // operation itself is audit-logged by the admin middleware.
        if !confirm_destroy {
            // R3/P1-29 (D-M12): state the cascade scope explicitly —
            // FK CASCADE removes personal tokens, invite codes,
            // tickets/messages, per-user stats, traffic-reset logs and
            // 2FA enrolment together with the user; financial history
            // instead blocks deletion (see pg_store destroy_user).
            return Err(AppError::validation(
                "删除用户不可恢复：将同时删除其登录令牌、邀请码、工单、流量统计、重置记录与两步验证；存在订单/佣金等财务记录时拒绝删除。请二次确认后再删除",
            ));
        }
        // Round-9 B9-P1-3: capture uuid/group BEFORE deletion so
        // nodes drop the user now, not at next pull (up to 86400s).
        let before = self.store.find_user_by_id(id).await?;
        if !self.store.destroy_user(id).await? {
            return Err(AppError::business(404, 400202, "用户不存在"));
        }
        if let Some(ref auth) = self.auth {
            auth.invalidate_user(id).await;
        }
        if let Some(before) = before {
            self.push_user_cutoff(id, before.user.uuid, before.user.group_id)
                .await;
        } else {
            self.node_registry.bump_users_cache_epoch();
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

    pub async fn batch_destroy_users(
        &self,
        ids: &[i64],
        confirm_destroy: bool,
    ) -> AppResult<BatchUserResult> {
        if !confirm_destroy {
            return Err(AppError::validation(
                "批量删除用户不可恢复，请二次确认后再删除",
            ));
        }
        let ids = validate_batch_user_ids(ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for id in ids {
            let outcome = self.destroy_user(id, true).await.map(|_| ());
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
        // Round-9 A附带: value range by type (fixed cents / percent).
        match req.coupon_type {
            1 if req.value <= 0 => {
                return Err(AppError::validation("优惠金额须大于 0"));
            }
            2 if !(1..=100).contains(&req.value) => {
                return Err(AppError::validation("优惠比例须在 1 到 100 之间"));
            }
            _ => {}
        }
        if req.limit_use.is_some_and(|v| v < 0) || req.limit_use_with_user.is_some_and(|v| v < 0) {
            return Err(AppError::validation("可用次数不能为负数"));
        }
        // Round-10 A10-P2-5: dead-coupon guards (inverted window;
        // zero limit on a NEW coupon -- editing an exhausted coupon
        // with limit 0 stays legal).
        if req.started_at > req.ended_at {
            return Err(AppError::validation("开始时间不能晚于结束时间"));
        }
        // Round-11 A附带④: batch generate always creates NEW
        // coupons, even when an id rides along.
        if (req.id.is_none() || req.generate_count.is_some_and(|c| c > 0))
            && (req.limit_use == Some(0) || req.limit_use_with_user == Some(0))
        {
            return Err(AppError::validation("可用次数须大于 0（不限制请留空）"));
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
            let start_s = fmt_beijing(started_at);
            let end_s = fmt_beijing(ended_at);
            let create_s = fmt_beijing(now);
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

    /// Round-11 A11-P2-1: enabling (show false->true) runs the
    /// generate-time validation, so an import-disabled dirty
    /// coupon cannot be one-click revived. Disabling never
    /// validates. Limit 0 stays legal (exhausted coupon).
    fn validate_coupon_enable(c: &Coupon) -> AppResult<()> {
        if c.name.trim().is_empty() {
            return Err(AppError::validation("优惠券名称不能为空，修复后再启用"));
        }
        match c.coupon_type {
            1 if c.value <= 0 => {
                return Err(AppError::validation("优惠金额须大于 0，修复后再启用"));
            }
            2 if !(1..=100).contains(&c.value) => {
                return Err(AppError::validation(
                    "优惠比例须在 1 到 100 之间，修复后再启用",
                ));
            }
            1 | 2 => {}
            _ => return Err(AppError::validation("优惠券类型格式有误，修复后再启用")),
        }
        if c.limit_use.is_some_and(|v| v < 0) || c.limit_use_with_user.is_some_and(|v| v < 0) {
            return Err(AppError::validation("可用次数不能为负数，修复后再启用"));
        }
        if c.started_at > c.ended_at {
            return Err(AppError::validation(
                "开始时间不能晚于结束时间，修复后再启用",
            ));
        }
        Ok(())
    }

    pub async fn toggle_coupon_show(&self, id: i64) -> AppResult<bool> {
        let current = self
            .store
            .find_coupon(id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "优惠券不存在"))?;
        if !current.show {
            Self::validate_coupon_enable(&current)?;
        }
        if !self.store.toggle_coupon_show(id).await? {
            return Err(AppError::business(404, 400202, "优惠券不存在"));
        }
        Ok(true)
    }

    pub async fn update_coupon(&self, req: &CouponUpdateRequest) -> AppResult<bool> {
        let show = req.show.unwrap_or(false);
        if show {
            let current = self
                .store
                .find_coupon(req.id)
                .await?
                .ok_or_else(|| AppError::business(404, 400201, "优惠券不存在"))?;
            if !current.show {
                Self::validate_coupon_enable(&current)?;
            }
        }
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
        let per_page = query.per_page.unwrap_or(15).clamp(1, 200); // R3/P1-46: match store clamp so PaginatedData metadata is truthful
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

    /// R3/P1-46 (F-M20): template display fields are returned to users
    /// (check preview), so icon/background_image must be http(s) URLs
    /// (or empty) and theme_color a plain CSS color token — no
    /// javascript:/data: URLs or CSS injection fragments.
    fn validate_gift_template_fields(
        name: Option<&str>,
        icon: Option<Option<&str>>,
        background_image: Option<Option<&str>>,
        theme_color: Option<&str>,
    ) -> AppResult<()> {
        if let Some(name) = name
            && name.trim().is_empty()
        {
            return Err(AppError::validation("礼品卡名称不能为空"));
        }
        for (label, val) in [("图标", icon), ("背景图", background_image)] {
            if let Some(Some(url)) = val {
                let url = url.trim();
                if !url.is_empty() && !(url.starts_with("https://") || url.starts_with("http://")) {
                    return Err(AppError::validation(format!(
                        "{label}必须是 http(s):// 地址"
                    )));
                }
                if url.len() > 2048 {
                    return Err(AppError::validation(format!("{label}地址过长")));
                }
            }
        }
        if let Some(color) = theme_color {
            let color = color.trim();
            let ok = !color.is_empty()
                && color.len() <= 32
                && color
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" #(),.%".contains(&b));
            if !ok {
                return Err(AppError::validation("主题色格式不正确"));
            }
        }
        Ok(())
    }

    pub async fn create_gift_template(
        &self,
        req: &GiftCardTemplateCreateRequest,
        admin_id: i64,
    ) -> AppResult<GiftCardTemplate> {
        Self::validate_gift_template_fields(
            Some(&req.name),
            Some(req.icon.as_deref()),
            Some(req.background_image.as_deref()),
            req.theme_color.as_deref(),
        )?;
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
        self.validate_gift_template_plan_ids(
            req.card_type,
            &req.rewards,
            req.conditions.as_ref(),
            true,
            true,
        )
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
        include_rewards: bool,
        include_conditions: bool,
    ) -> AppResult<()> {
        let mut ids: Vec<i64> = vec![];
        if include_rewards && let Some(pid) = rewards.get("plan_id").and_then(Value::as_i64) {
            ids.push(pid);
        }
        if include_conditions && let Some(obj) = conditions.and_then(Value::as_object) {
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
        Self::validate_gift_template_fields(
            req.name.as_deref(),
            req.icon.as_ref().map(|o| o.as_deref()),
            req.background_image.as_ref().map(|o| o.as_deref()),
            req.theme_color.as_ref().and_then(|o| o.as_deref()),
        )?;
        if let Some(ct) = req.card_type
            && !matches!(ct, 1..=4)
        {
            return Err(AppError::validation("无效的礼品卡类型"));
        }
        // Update is partial: validate the MERGED template so cross-field
        // rules (e.g. min <= max) still hold when only one side changes.
        // Round-11 A11-P2-1: status false->true (enabling an
        // import-disabled template) also runs the merged
        // validation; a status-only enable must not revive a
        // dirty template unchecked. Disabling never validates.
        // Round-27 A27-P2-3 (`round27_gift_carry_equal`): a
        // container submitted EXACTLY equal to the stored
        // value (frontend untouched carry, possibly
        // non-object/dirty) skips its validator -- rename
        // must not deadlock on a dirty container. Enabling a
        // disabled template still validates everything
        // (round-11), and a card_type change re-validates
        // rewards against the new type. Carry containers are
        // re-verified in the write transaction so a stale
        // form cannot resurrect a corrected container.
        let mut carry: Vec<String> = Vec::new();
        if req.conditions.is_some()
            || req.limits.is_some()
            || req.special_config.is_some()
            || req.rewards.is_some()
            || req.card_type.is_some()
            || req.status == Some(true)
        {
            let current = self
                .store
                .find_gift_template(req.id)
                .await?
                .ok_or_else(|| AppError::NotFound("模板不存在".to_string()))?;
            let enabling = req.status == Some(true) && !current.status;
            let fields_changed = req.conditions.is_some()
                || req.limits.is_some()
                || req.special_config.is_some()
                || req.rewards.is_some()
                || req.card_type.is_some();
            if fields_changed || enabling {
                let card_type = req.card_type.unwrap_or(current.card_type);
                let type_changed = req.card_type.is_some_and(|ct| ct != current.card_type);
                let rewards = req
                    .rewards
                    .clone()
                    .unwrap_or_else(|| current.rewards.0.clone());
                let conditions = match &req.conditions {
                    Some(Some(v)) => Some(v.clone()),
                    Some(None) => None,
                    None => current.conditions.clone().map(|c| c.0),
                };
                let limits = match &req.limits {
                    Some(Some(v)) => Some(v.clone()),
                    Some(None) => None,
                    None => current.limits.clone().map(|c| c.0),
                };
                let special = match &req.special_config {
                    Some(Some(v)) => Some(v.clone()),
                    Some(None) => None,
                    None => current.special_config.clone().map(|c| c.0),
                };
                // Absent = unchanged: also skips validation
                // (partial edit of one container must not be
                // blocked by a dirty untouched neighbour).
                let carry_conditions = !enabling
                    && (req.conditions.is_none()
                        || conditions == current.conditions.clone().map(|c| c.0));
                let carry_limits = !enabling
                    && (req.limits.is_none() || limits == current.limits.clone().map(|c| c.0));
                let carry_special = !enabling
                    && (req.special_config.is_none()
                        || special == current.special_config.clone().map(|c| c.0));
                let carry_rewards = !enabling
                    && !type_changed
                    && (req.rewards.is_none() || rewards == current.rewards.0);
                // Round-28 A28-P2-2 (`round28_gift_absent_skip`):
                // absent = unchanged also skips validation.
                if carry_conditions {
                    if req.conditions.is_some() {
                        carry.push("conditions".to_string());
                    }
                } else {
                    validate_gift_card_conditions(conditions.as_ref())
                        .map_err(AppError::validation)?;
                }
                // Round-28 A28-P2-2 (`round28_gift_absent_skip`):
                // absent = unchanged also skips validation.
                if carry_limits {
                    if req.limits.is_some() {
                        carry.push("limits".to_string());
                    }
                } else {
                    validate_gift_card_limits(limits.as_ref()).map_err(AppError::validation)?;
                }
                // Round-28 A28-P2-2 (`round28_gift_absent_skip`):
                // absent = unchanged also skips validation.
                if carry_special {
                    if req.special_config.is_some() {
                        carry.push("special_config".to_string());
                    }
                } else {
                    validate_gift_card_special_config(special.as_ref())
                        .map_err(AppError::validation)?;
                }
                // Round-28 A28-P2-2 (`round28_gift_absent_skip`):
                // absent = unchanged also skips validation.
                if carry_rewards {
                    if req.rewards.is_some() {
                        carry.push("rewards".to_string());
                    }
                } else {
                    validate_gift_card_rewards(card_type, &rewards, special.as_ref())
                        .map_err(AppError::validation)?;
                }
                self.validate_gift_template_plan_ids(
                    card_type,
                    &rewards,
                    conditions.as_ref(),
                    !carry_rewards,
                    !carry_conditions,
                )
                .await?;
            }
        }
        self.store
            .update_gift_template_carry_round27(req, &carry)
            .await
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
        if prefix.is_empty()
            || prefix.len() > 10
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(AppError::validation(
                "前缀只能包含大写字母和数字，且为1-10位",
            ));
        }
        // R3/P1-46 (F-M20/A8): unbounded expires_hours reached the
        // panicking Duration::hours / DateTime+Duration constructors;
        // negative silently meant lifetime. 0/absent = lifetime,
        // otherwise 1 hour .. 10 years.
        if let Some(h) = req.expires_hours
            && !(0..=24 * 365 * 10).contains(&h)
        {
            return Err(AppError::validation(
                "有效期小时数须在 0（长期）到 87600（10年）之间",
            ));
        }
        if let Some(mu) = req.max_usage
            && !(1..=1000).contains(&mu)
        {
            return Err(AppError::validation("最大使用次数须在 1 到 1000 之间"));
        }

        let template = self
            .store
            .find_gift_template(req.template_id)
            .await?
            .ok_or_else(|| AppError::NotFound("模板不存在".to_string()))?;
        if !template.status {
            return Err(AppError::business(400, 400, "模板已被禁用"));
        }

        let max_usage = req.max_usage.unwrap_or(1);
        let expires_at = match req.expires_hours.filter(|&h| h > 0) {
            Some(h) => Some(
                Utc::now()
                    .checked_add_signed(Duration::hours(h))
                    .ok_or_else(|| AppError::validation("有效期超出有效范围"))?,
            ),
            None => None,
        };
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
                    .map(fmt_beijing)
                    .unwrap_or_else(|| "长期有效".to_string());
                let created_s = fmt_beijing(c.created_at);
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
        let per_page = query.per_page.unwrap_or(15).clamp(1, 200); // R3/P1-46: match store clamp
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
        // R3/P1-46 (F-M20): previously any max_usage/status/expires_at
        // persisted — negative max_usage, arbitrary status, and an
        // out-of-range timestamp silently clearing expiry to lifetime.
        if let Some(mu) = req.max_usage
            && !(1..=1000).contains(&mu)
        {
            return Err(AppError::validation("最大使用次数须在 1 到 1000 之间"));
        }
        if let Some(st) = req.status
            && !matches!(st, 0..=3)
        {
            return Err(AppError::validation("兑换码状态不合法"));
        }
        if let Some(Some(ts)) = req.expires_at
            && DateTime::from_timestamp(ts, 0).is_none()
        {
            return Err(AppError::validation("过期时间超出有效范围"));
        }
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
        let per_page = query.per_page.unwrap_or(15).clamp(1, 200); // R3/P1-46: match store clamp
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
        // R3/P1-46 (F-M20): validate dates and cap the daily range
        // (unbounded range = unbounded daily rows).
        let parse = |s: &str| {
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .map_err(|_| AppError::validation("日期格式须为 YYYY-MM-DD"))
        };
        let (start_d, end_d) = (parse(&start)?, parse(&end)?);
        if start_d > end_d {
            return Err(AppError::validation("开始日期不能晚于结束日期"));
        }
        if (end_d - start_d).num_days() > 366 {
            return Err(AppError::validation("统计日期范围不能超过 366 天"));
        }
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
            let user_dto = rec.user.map(|u| AdminTicketUserBriefDto {
                id: u.user.id,
                email: u.user.email,
            });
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
            let user_dto = row.user.map(|u| AdminTicketUserBriefDto {
                id: u.user.id,
                email: u.user.email,
            });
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
                let path = format!("/api/v1/guest/payment/notify/{}", p.uuid);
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
                    // Round-25: no DTO clamp -- display the
                    // stored fee truthfully; save allows an
                    // unchanged out-of-range value back.
                    handling_fee_fixed: p.handling_fee_fixed,
                    handling_fee_percent: p
                        .handling_fee_percent_bps
                        .map(|bps| f64::from(bps) / 100.0),
                    handling_fee_percent_bps: p.handling_fee_percent_bps,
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
        // Round-25: unchanged stored fee/config shapes
        // carry back even when out of the new-value range.
        let existing_for_carry = if let Some(id) = req.id {
            self.store.find_payment(id).await?
        } else {
            None
        };
        // T4/A4-M6: fixed fee / icon / config shape.
        if let Some(fixed) = req.handling_fee_fixed
            && !(0..=10_000_000).contains(&fixed)
            && existing_for_carry
                .as_ref()
                .and_then(|p| p.handling_fee_fixed)
                != Some(fixed)
        {
            return Err(AppError::validation("固定手续费须在 0-100000 元之间"));
        }
        // Round-5 U2: `//host` and `/\host` are protocol-relative
        // external URLs, not site paths.
        if let Some(icon) = req.icon.as_deref().map(str::trim).filter(|s| !s.is_empty())
            && !(icon.starts_with("https://")
                || (icon.starts_with('/') && !icon.starts_with("//") && !icon.starts_with("/\\")))
        {
            return Err(AppError::validation("图标须为 https 地址或站内路径"));
        }
        if !req.config.is_object()
            && existing_for_carry
                .as_ref()
                .is_none_or(|p| p.config.0 != req.config)
        {
            return Err(AppError::validation("支付配置必须是对象"));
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
                    if !(0..=10_000).contains(&bps)
                        && existing_for_carry
                            .as_ref()
                            .and_then(|p| p.handling_fee_percent_bps)
                            .map(i64::from)
                            != Some(bps)
                    {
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
        let existing = existing_for_carry;
        let existing_enabled = existing.as_ref().is_some_and(|p| p.enable);
        // Round-6 V3 (A6-L6): swapping the driver of an ENABLED
        // channel orphans in-flight attempts (callbacks verify
        // against the new driver and fail with no record).
        if existing_enabled
            && let Some(prev) = existing.as_ref()
            && canonical_payment_method(&prev.payment) != Some(canonical_method)
        {
            return Err(AppError::validation(
                "已启用的支付渠道不能直接更换驱动，请先禁用并确认无在途订单后再改",
            ));
        }
        // A7-P2-3: on driver change, stored keys/secrets of the old
        // driver must not merge into the new driver's config.
        let driver_changed = existing
            .as_ref()
            .is_some_and(|p| canonical_payment_method(&p.payment) != Some(canonical_method));
        let stored_cfg = if driver_changed {
            None
        } else {
            existing.map(|p| p.config.0)
        };
        // Round-6 V3 (A6-M4): preserve stored keys the form did not
        // submit (hand-set/imported values) instead of washing
        // them on every UI save. An explicitly submitted key --
        // including empty string -- still wins/clears.
        let mut merged = req.config.clone();
        if let (Some(Value::Object(stored)), Value::Object(submitted)) =
            (stored_cfg.as_ref(), &mut merged)
        {
            for (k, v) in stored {
                submitted.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        let config = restore_masked_payment_config(canonical_method, merged, stored_cfg.as_ref());

        validate_payment_currency_draft(canonical_method, &config)?;
        if existing_enabled {
            validate_payment_config(canonical_method, &config)?;
        }
        // Round-26 A26-P2-1: record which values only passed
        // validation via the carry-equal rule, so the write
        // transaction can re-verify them against the current
        // row (the reads above are outside the transaction).
        let carry_fee_fixed = req
            .handling_fee_fixed
            .filter(|fixed| !(0..=10_000_000).contains(fixed));
        let carry_fee_percent_bps =
            handling_fee_percent_bps.filter(|bps| !(0..=10_000).contains(bps));
        let carry_config = if req.config.is_object() {
            None
        } else {
            Some(req.config.clone())
        };
        let spec = NormalizedPaymentSave {
            id: req.id,
            uuid: random_alphanum(8),
            payment: canonical_method.to_string(),
            name: req.name.trim().to_string(),
            icon: req
                .icon
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            config,
            notify_domain: req.notify_domain.clone().filter(|s| !s.trim().is_empty()),
            handling_fee_fixed: req.handling_fee_fixed,
            handling_fee_percent_bps,
            carry_fee_fixed,
            carry_fee_percent_bps,
            carry_config,
            // Round-27 A27-P2-1: raw submitted object for the
            // in-transaction merge/restore (existing rows only).
            submitted_config: if req.id.is_some() && req.config.is_object() {
                Some(req.config.clone())
            } else {
                None
            },
        };
        self.store.save_payment(&spec).await
    }

    pub async fn toggle_payment(&self, id: i64) -> AppResult<bool> {
        // T4/A4-M6: enabling requires a complete config.
        if let Some(row) = self.store.find_payment(id).await?
            && !row.enable
        {
            let canonical = canonical_payment_method(&row.payment)
                .ok_or_else(|| AppError::validation("未知的支付方式，无法启用"))?;
            validate_payment_config(canonical, &row.config.0)?;
            // A12附带①: toggle must run the same currency draft
            // check as save/import (import-disabled Stripe JPY
            // could one-click enable into a dead channel).
            validate_payment_currency_draft(canonical, &row.config.0)?;
            if row
                .handling_fee_fixed
                .is_some_and(|f| !(0..=10_000_000).contains(&f))
            {
                return Err(AppError::validation(
                    "固定手续费须在 0-100000 元之间，请修正后再启用",
                ));
            }
            // D7-P1-2: enabling must check bps range too (imported
            // >10000 bps channels enabled straight to >100% fee).
            if row
                .handling_fee_percent_bps
                .is_some_and(|b| !(0..=10_000).contains(&b))
            {
                return Err(AppError::validation(
                    "百分比手续费超出 0-100 范围，请修正后再启用",
                ));
            }
        }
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

pub(crate) fn validate_server_json_shapes(
    server_type: &str,
    protocol_settings: &mut Value,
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
        // D15-P2-2 (`round15_xhttp_trim_gate`): trimmed judge.
        if protocol_settings
            .get("network")
            .and_then(Value::as_str)
            .is_some_and(|n| n.trim().eq_ignore_ascii_case("xhttp"))
            && let Some(headers) = extra_map.get("headers").and_then(Value::as_object)
            && headers
                .keys()
                .any(|k| k.trim().eq_ignore_ascii_case("host"))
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

    // Round-5 U7: invalid listen_ip must fail at save, not silently
    // widen to 0.0.0.0 at node-config time.
    if let Some(listen_ip) = protocol_settings.get("listen_ip")
        && !listen_ip.is_null()
    {
        let valid = listen_ip
            .as_str()
            .map(str::trim)
            .is_some_and(|v| v.is_empty() || v.parse::<std::net::IpAddr>().is_ok());
        if !valid {
            return Err(AppError::validation(
                "listen_ip 必须是合法 IP 地址（例如 0.0.0.0 或 ::）",
            ));
        }
    }

    // E7-P2-26: dirty protocol values rejected/normalized at save.
    // Round-11 D11-P1-1: hysteria/tuic/anytls tls is an object;
    // other protocols keep the 0/1/2 number. Branch on type.
    if let Some(tls) = protocol_settings.get("tls").filter(|v| !v.is_null()) {
        if crate::ops_cli::is_tls_object_server_type(server_type) {
            crate::ops_cli::validate_tls_object(tls).map_err(AppError::validation)?;
        } else {
            let ok = match tls {
                Value::Bool(_) => true,
                Value::Number(n) => n.as_i64().is_some_and(|v| (0..=2).contains(&v)),
                Value::String(s) => matches!(s.trim(), "0" | "1" | "2" | "true" | "false"),
                _ => false,
            };
            if !ok {
                return Err(AppError::validation("tls 必须是 0/1/2"));
            }
        }
    }
    if let Some(network) = protocol_settings.get("network").filter(|v| !v.is_null()) {
        let ok = network.as_str().is_some_and(|n| {
            matches!(
                n.trim().to_ascii_lowercase().as_str(),
                "tcp" | "ws" | "grpc" | "http" | "h2" | "xhttp" | "httpupgrade" | "kcp" | "quic"
            )
        });
        if !ok {
            return Err(AppError::validation("network 传输方式不受支持"));
        }
    }
    if let Some(cipher) = protocol_settings.get("cipher").filter(|v| !v.is_null()) {
        let ok = cipher.as_str().is_some_and(|c| {
            let c = c.trim().to_ascii_lowercase();
            !c.is_empty()
                && c.len() <= 64
                && c.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        });
        if !ok {
            return Err(AppError::validation("cipher 格式不正确"));
        }
    }
    if let Some(ech_opts) = protocol_settings
        .pointer("/tls_settings/ech-opts")
        .filter(|v| !v.is_null())
    {
        let Some(map) = ech_opts.as_object() else {
            return Err(AppError::validation("ech-opts 必须是 JSON 对象"));
        };
        for (k, v) in map {
            let ok = match k.as_str() {
                "enable" => v.is_boolean(),
                "config" | "query-server-name" => v.is_string(),
                _ => false,
            };
            if !ok {
                return Err(AppError::validation(format!(
                    "ech-opts 字段 {k} 不受支持或类型不正确"
                )));
            }
        }
    }
    // Round-8 E8-P2-7: normalize write-back (renderers match
    // canonical forms exactly; "true"/"WS"/"AES-128-GCM" used to
    // save and silently mis-render downstream).
    if let Some(obj) = protocol_settings.as_object_mut() {
        if let Some(tls) = obj.get("tls").cloned().filter(|v| !v.is_null()) {
            let normalized = match &tls {
                Value::Bool(true) => Some(1),
                Value::Bool(false) => Some(0),
                Value::String(s) => match s.trim() {
                    "true" => Some(1),
                    "false" => Some(0),
                    "0" => Some(0),
                    "1" => Some(1),
                    "2" => Some(2),
                    _ => None,
                },
                _ => None,
            };
            if let Some(n) = normalized {
                obj.insert("tls".to_string(), Value::from(n));
            }
        }
        // Round-12 D12-P2-2: object tls trims like the other faces.
        if crate::ops_cli::is_tls_object_server_type(server_type)
            && let Some(tls) = obj.get_mut("tls")
        {
            crate::ops_cli::normalize_tls_object_trim(tls);
        }
        for key in ["network", "cipher"] {
            if let Some(v) = obj.get(key).and_then(Value::as_str).map(str::to_string) {
                obj.insert(
                    key.to_string(),
                    Value::String(v.trim().to_ascii_lowercase()),
                );
            }
        }
    }
    validate_multiplex(server_type, protocol_settings)?;
    // Round-5 U4: persist the normalized protocol (renderers match
    // lowercase exactly; "YAMUX" used to save and silently drop).
    if let Some(proto) = protocol_settings
        .pointer_mut("/multiplex/protocol")
        .filter(|v| v.is_string())
    {
        let normalized = proto
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        *proto = Value::String(normalized);
    }
    Ok(())
}

/// Round-4 T2 (E4-M2): save-time multiplex validation, mirroring the
/// RsNode `parse_multiplex` contract so a config the node would
/// reject (unknown field, negative count, unknown protocol, brutal
/// on AnyTLS, padding/brutal while disabled) fails here with a
/// panel-visible error instead of silently taking the node down.
/// AnyTLS additionally caps `max_streams` at the protocol limit
/// 1024 (rejected, not silently clamped) and forbids Brutal
/// outright: AnyTLS multiplexes natively, there is no sing-mux
/// layer for Brutal to shape.
fn validate_multiplex(server_type: &str, protocol_settings: &Value) -> AppResult<()> {
    let Some(mux) = protocol_settings.get("multiplex") else {
        return Ok(());
    };
    if mux.is_null() {
        return Ok(());
    }
    let supports = matches!(server_type, "vmess" | "vless" | "trojan" | "anytls");
    // Legacy boolean form (RsNode accepts it too).
    if let Some(enabled) = mux.as_bool() {
        if enabled
            && server_type == "vless"
            && protocol_settings
                .get("flow")
                .and_then(Value::as_str)
                .is_some_and(|f| {
                    f.trim()
                        .to_ascii_lowercase()
                        .starts_with("xtls-rprx-vision")
                })
        {
            return Err(AppError::validation(
                "VLESS Vision flow 不能与多路复用同时开启，请关闭其中一个后保存",
            ));
        }
        if enabled && !supports {
            return Err(AppError::validation(format!(
                "{server_type} 不支持多路复用（multiplex）"
            )));
        }
        return Ok(());
    }
    let Some(obj) = mux.as_object() else {
        return Err(AppError::validation(
            "multiplex 必须是 JSON 对象（例如 {\"enabled\": true, \"max_streams\": 16}），不能是数组或基础类型",
        ));
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "enabled"
                | "protocol"
                | "max_connections"
                | "min_streams"
                | "max_streams"
                | "padding"
                | "brutal"
        ) {
            return Err(AppError::validation(format!(
                "multiplex 字段 {key} 不受支持"
            )));
        }
    }
    let bool_field = |name: &str| -> AppResult<bool> {
        match obj.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(v)) => Ok(*v),
            Some(_) => Err(AppError::validation(format!(
                "multiplex.{name} 必须是布尔值"
            ))),
        }
    };
    let enabled = bool_field("enabled")?;
    let padding = bool_field("padding")?;
    if enabled && !supports {
        return Err(AppError::validation(format!(
            "{server_type} 不支持多路复用（multiplex）"
        )));
    }
    if let Some(protocol) = obj.get("protocol").filter(|v| !v.is_null()) {
        let Some(protocol) = protocol.as_str() else {
            return Err(AppError::validation("multiplex.protocol 必须是字符串"));
        };
        let protocol = protocol.trim().to_ascii_lowercase();
        if !matches!(protocol.as_str(), "smux" | "yamux" | "h2mux") {
            return Err(AppError::validation(format!(
                "multiplex.protocol {protocol} 不受支持（可选 smux / yamux / h2mux）"
            )));
        }
    }
    for field in ["max_connections", "min_streams", "max_streams"] {
        if let Some(value) = obj.get(field).filter(|v| !v.is_null()) {
            let Some(number) = value.as_i64() else {
                return Err(AppError::validation(format!(
                    "multiplex.{field} 必须是整数"
                )));
            };
            if number < 0 {
                return Err(AppError::validation(format!(
                    "multiplex.{field} 不能为负数"
                )));
            }
            // Round-5 U4: bounded counts for every protocol (an
            // i64-extreme count saved fine and broke clients).
            let cap = if field == "max_connections" {
                1024
            } else {
                65535
            };
            if number > cap {
                return Err(AppError::validation(format!(
                    "multiplex.{field} 不能超过 {cap}"
                )));
            }
            if server_type == "anytls" && field == "max_streams" && number > 1024 {
                return Err(AppError::validation(
                    "AnyTLS multiplex.max_streams 不能超过 1024（协议上限）",
                ));
            }
        }
    }
    let mut brutal_enabled = false;
    if let Some(brutal) = obj.get("brutal").filter(|v| !v.is_null()) {
        let Some(brutal) = brutal.as_object() else {
            return Err(AppError::validation("multiplex.brutal 必须是 JSON 对象"));
        };
        for key in brutal.keys() {
            if !matches!(key.as_str(), "enabled" | "up_mbps" | "down_mbps") {
                return Err(AppError::validation(format!(
                    "multiplex.brutal 字段 {key} 不受支持"
                )));
            }
        }
        brutal_enabled = match brutal.get("enabled") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(v)) => *v,
            Some(_) => {
                return Err(AppError::validation(
                    "multiplex.brutal.enabled 必须是布尔值",
                ));
            }
        };
        for field in ["up_mbps", "down_mbps"] {
            if let Some(value) = brutal.get(field).filter(|v| !v.is_null()) {
                let Some(number) = value.as_i64() else {
                    return Err(AppError::validation(format!(
                        "multiplex.brutal.{field} 必须是整数"
                    )));
                };
                if !(0..=i64::from(u32::MAX)).contains(&number) {
                    return Err(AppError::validation(format!(
                        "multiplex.brutal.{field} 超出范围"
                    )));
                }
            }
        }
    }
    // Round-5 U4 (宝宝拍板全协议拒绝): RsNode/Aerion rejects
    // Brutal on every protocol; saving it took the node down.
    if brutal_enabled {
        return Err(AppError::validation(
            "Brutal 不受支持（节点核心会拒绝整份配置），请关闭 Brutal 后保存",
        ));
    }
    // Round-7 B7-P2-2: a present-but-disabled brutal object is
    // rejected too (all protocols, like AnyTLS already did) --
    // the node core's tolerance for the dead key is not something
    // to bet a node config on; remove the key to save.
    if obj.get("brutal").is_some_and(|v| !v.is_null()) {
        return Err(AppError::validation(
            "Brutal 不受支持，请删除 multiplex.brutal 配置后保存",
        ));
    }
    // AnyTLS multiplex is native: only enabled/max_streams exist.
    if server_type == "anytls" {
        for field in [
            "protocol",
            "padding",
            "max_connections",
            "min_streams",
            "brutal",
        ] {
            if obj.get(field).is_some_and(|v| !v.is_null()) {
                return Err(AppError::validation(format!(
                    "AnyTLS multiplex 只支持 enabled/max_streams，字段 {field} 不受支持"
                )));
            }
        }
    }
    // Count combinations.
    let count = |name: &str| obj.get(name).and_then(Value::as_i64).unwrap_or(0);
    if count("min_streams") > 0
        && count("max_streams") > 0
        && count("min_streams") > count("max_streams")
    {
        return Err(AppError::validation(
            "multiplex.min_streams 不能大于 max_streams",
        ));
    }
    if count("max_connections") > 0 && (count("min_streams") > 0 || count("max_streams") > 0) {
        return Err(AppError::validation(
            "multiplex.max_connections 不能与 min_streams/max_streams 同时设置",
        ));
    }
    // Vision + multiplex are mutually exclusive (RsNode rejects).
    if enabled
        && server_type == "vless"
        && protocol_settings
            .get("flow")
            .and_then(Value::as_str)
            .is_some_and(|f| {
                f.trim()
                    .to_ascii_lowercase()
                    .starts_with("xtls-rprx-vision")
            })
    {
        return Err(AppError::validation(
            "VLESS Vision flow 不能与多路复用同时开启，请关闭其中一个后保存",
        ));
    }
    if !enabled && (padding || brutal_enabled) {
        return Err(AppError::validation(
            "multiplex 未启用时不能开启 padding / Brutal，请先启用多路复用或关闭它们",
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
    fn validate_config_value_rejects_bad_types_and_ranges() {
        // R3/P1-44 (F-M19) regression cases from the audit.
        for (key, v) in [
            ("invite_commission", json!(-5)),
            ("invite_commission", json!(500)),
            ("register_limit_count", json!(0)),
            ("password_limit_count", json!(-1)),
            ("try_out_hour", json!(i64::MAX)),
            ("server_pull_interval", json!(0)),
            ("email_port", json!({"port": 587})),
            ("email_port", json!(70000)),
            ("captcha_enable", json!("maybe")),
            ("captcha_enable", json!(2)),
            ("app_name", json!(123)),
            ("commission_withdraw_method", json!([1, 2])),
            ("recaptcha_v3_score_threshold", json!("2")),
        ] {
            assert!(validate_config_value(key, &v).is_err(), "{key}={v}");
        }
        // Shapes the admin UI legitimately sends stay accepted.
        for (key, v) in [
            ("invite_commission", json!(10)),
            ("register_limit_count", json!(3)),
            ("email_port", json!("587")),
            ("email_port", json!("")),
            ("email_port", Value::Null),
            ("captcha_enable", json!(true)),
            ("captcha_enable", json!(1)),
            ("force_https", json!(0)),
            ("app_name", json!("XBoard")),
            ("email_host", Value::Null),
            ("commission_withdraw_method", json!(["alipay"])),
            ("email_whitelist_suffix", json!(["gmail.com"])),
            ("recaptcha_v3_score_threshold", json!("0.5")),
            ("subscribe_guard_action_mode", json!("ban")),
        ] {
            assert!(validate_config_value(key, &v).is_ok(), "{key}={v}");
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

        // Round-3 P0-2: cert material / dns credentials / psk / auth.
        let sanitized = sanitize_audit_payload(&json!({
            "cert_config": {
                "cert_mode": "content",
                "key_content": "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----",
                "cert_content": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
                "dns_env": {"CF_API_TOKEN": "dns-secret"},
                "domain": "node.example.com"
            },
            "psk": "psk-secret",
            "auth": "auth-secret",
            "renamed_field": "-----BEGIN EC PRIVATE KEY-----\nx\n-----END EC PRIVATE KEY-----",
            "name": "node-1"
        }));
        let cert = &sanitized["cert_config"];
        assert!(cert.get("key_content").is_none());
        assert!(cert.get("cert_content").is_none());
        assert!(cert.get("dns_env").is_none());
        assert_eq!(cert["domain"], json!("node.example.com"));
        assert!(sanitized.get("psk").is_none());
        assert!(sanitized.get("auth").is_none());
        assert!(sanitized.get("renamed_field").is_none());
        assert_eq!(sanitized["name"], json!("node-1"));

        // Round-4 T3: case variants, *_psk / auth_* and bare PEM
        // strings inside arrays (incl. nested arrays) are dropped.
        let sanitized = sanitize_audit_payload(&json!({
            "Key_Content": "pem-ish",
            "foo_psk": "psk-secret",
            "auth_token": "token-secret",
            "items": [
                "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----",
                "keep-me",
                ["-----BEGIN EC PRIVATE KEY-----\nx\n-----END EC PRIVATE KEY-----", 7],
                {"nested_password": "pw", "ok": true}
            ],
            "name": "node-2"
        }));
        assert!(sanitized.get("Key_Content").is_none());
        assert!(sanitized.get("foo_psk").is_none());
        assert!(sanitized.get("auth_token").is_none());
        assert_eq!(sanitized["items"], json!(["keep-me", [7], {"ok": true}]));
        assert_eq!(sanitized["name"], json!("node-2"));
        // Round-5 U1: nested VLESS encryption server private key.
        let sanitized = sanitize_audit_payload(&json!({
            "protocol_settings": {"encryption": {
                "enabled": true,
                "encryption": "mlkem768x25519plus.native.0rtt.clientPublicKey",
                "decryption": "mlkem768x25519plus.native.600s.serverPrivateKey"
            }},
            "name": "node-enc"
        }));
        let enc = &sanitized["protocol_settings"]["encryption"];
        assert!(enc.get("decryption").is_none());
        assert_eq!(enc["enabled"], json!(true));
        assert!(enc.get("encryption").is_some());
        // Top-level bare PEM string never survives either.
        assert_eq!(
            sanitize_audit_payload(&json!("-----BEGIN PRIVATE KEY-----\nx")),
            Value::Null
        );
    }

    #[test]
    fn validate_payment_config_types_round5_u2() {
        // Numeric secret/url rejected; numeric pid allowed.
        assert!(
            validate_payment_config(
                "Stripe",
                &json!({"stripe_sk_live": 123, "stripe_webhook_key": "whsec"})
            )
            .is_err()
        );
        assert!(
            validate_payment_config(
                "EPay",
                &json!({"url": "https://pay.example.com", "pid": 1001, "key": "k"})
            )
            .is_ok()
        );
        assert!(
            validate_payment_config("EPay", &json!({"url": 123, "pid": 1001, "key": "k"})).is_err()
        );
        // Gateway base with query/fragment rejected.
        assert!(
            validate_payment_config(
                "EPay",
                &json!({"url": "https://pay.example.com/p?x=1", "pid": "1", "key": "k"})
            )
            .is_err()
        );
        assert!(validate_payment_config(
            "MGate",
            &json!({"mgate_url": "https://m.example.com#frag", "mgate_app_id": "a", "mgate_app_secret": "s"})
        )
        .is_err());
        // Currency shape.
        assert!(
            validate_payment_config(
                "Stripe",
                &json!({"stripe_sk_live": "sk", "stripe_webhook_key": "wh", "currency": "CNY"})
            )
            .is_ok()
        );
        assert!(validate_payment_config(
            "Stripe",
            &json!({"stripe_sk_live": "sk", "stripe_webhook_key": "wh", "currency": "not a currency!"})
        )
        .is_err());
        assert!(
            validate_payment_config(
                "Stripe",
                &json!({"stripe_sk_live": "sk", "stripe_webhook_key": "wh", "currency": 840})
            )
            .is_err()
        );
    }

    #[test]
    fn sanitize_audit_uri_round4_t3() {
        assert_eq!(
            sanitize_audit_uri("/api/v2/real-secure-path/server/manage/save?token=abc#frag"),
            "/api/v2/{secure_path}/server/manage/save"
        );
        assert_eq!(
            sanitize_audit_uri("/api/v1/real-secure-path/user/fetch"),
            "/api/v1/{secure_path}/user/fetch"
        );
        assert_eq!(
            sanitize_audit_uri("/api/v2/{secure_path}/config/fetch"),
            "/api/v2/{secure_path}/config/fetch"
        );
        // Long token-shaped segment elsewhere is masked; ordinary
        // words and numeric ids survive.
        assert_eq!(
            sanitize_audit_uri("/client/subscribe/0123456789abcdef0123456789abcdef"),
            "/client/subscribe/***"
        );
        assert_eq!(
            sanitize_audit_uri("/server/manage/sort"),
            "/server/manage/sort"
        );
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
                "vless",
                &mut json!({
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
                "vless",
                &mut json!({ "finalmask": [{ "type": "fragment" }] }),
                None,
                None,
            )
            .is_err()
        );

        // Array XHTTP `extra` rejected
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({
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
                "vless",
                &mut json!({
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
            validate_server_json_shapes(
                "vless",
                &mut json!({}),
                Some(&json!({ "tag": "direct" })),
                None
            )
            .is_err()
        );
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({}),
                None,
                Some(&json!({ "type": "field" }))
            )
            .is_err()
        );
    }

    #[test]
    fn tls_object_shape_by_server_type_round11() {
        // D11-P1-1: hy2/tuic/anytls object tls saves; numeric
        // protocols still reject objects; object protocols
        // reject the numeric form and dirty known fields.
        for ty in ["hysteria", "hysteria2", "tuic", "anytls"] {
            assert!(
                validate_server_json_shapes(
                    ty,
                    &mut json!({"tls": {"server_name": "sni.example.com",
                        "allow_insecure": false, "alpn": ["h3"],
                        "ech": {"enabled": true, "config": "x", "key": "y"}}}),
                    None,
                    None,
                )
                .is_ok(),
                "{ty}"
            );
            assert!(
                validate_server_json_shapes(ty, &mut json!({"tls": 1}), None, None).is_err(),
                "{ty} numeric"
            );
            assert!(
                validate_server_json_shapes(
                    ty,
                    &mut json!({"tls": {"allow_insecure": "yes"}}),
                    None,
                    None,
                )
                .is_err(),
                "{ty} dirty"
            );
        }
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({"tls": {"server_name": "x"}}),
                None,
                None,
            )
            .is_err()
        );
        assert!(validate_server_json_shapes("vless", &mut json!({"tls": 1}), None, None).is_ok());
    }

    #[test]
    fn multiplex_save_validation_round4_t2() {
        let check = |ty: &str, mux: Value| {
            validate_server_json_shapes(ty, &mut json!({ "multiplex": mux }), None, None)
        };
        // Valid forms pass, incl. legacy bool and absent handled by caller.
        assert!(
            check(
                "vless",
                json!({"enabled": true, "protocol": "yamux", "max_connections": 4})
            )
            .is_ok()
        );
        // Round-5 U4: Brutal rejected on every protocol.
        for ty in ["vmess", "vless", "trojan", "anytls"] {
            assert!(check(ty, json!({"enabled": true, "brutal": {"enabled": true, "up_mbps": 100, "down_mbps": 100}})).is_err(), "{ty}");
        }
        // Vision + mux rejected; either alone fine.
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({"flow": "xtls-rprx-vision", "multiplex": {"enabled": true}}),
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({"flow": "xtls-rprx-vision-udp443", "multiplex": true}),
                None,
                None
            )
            .is_err()
        );
        assert!(
            validate_server_json_shapes(
                "vless",
                &mut json!({"flow": "xtls-rprx-vision"}),
                None,
                None
            )
            .is_ok()
        );
        // Normalization + count combos + AnyTLS extra fields.
        let mut settings = json!({"multiplex": {"enabled": true, "protocol": " YAMUX "}});
        assert!(validate_server_json_shapes("vless", &mut settings, None, None).is_ok());
        assert_eq!(settings["multiplex"]["protocol"], json!("yamux"));
        assert!(check("vless", json!({"enabled": true, "protocol": ""})).is_err());
        assert!(check("vless", json!({"enabled": true, "max_streams": 999999})).is_err());
        assert!(
            check(
                "vless",
                json!({"enabled": true, "min_streams": 10, "max_streams": 5})
            )
            .is_err()
        );
        assert!(
            check(
                "vless",
                json!({"enabled": true, "max_connections": 4, "max_streams": 16})
            )
            .is_err()
        );
        assert!(check("anytls", json!({"enabled": true, "protocol": "yamux"})).is_err());
        assert!(check("anytls", json!({"enabled": true, "padding": true})).is_err());
        assert!(check("anytls", json!({"enabled": true, "max_streams": 1024})).is_ok());
        assert!(check("anytls", json!(true)).is_ok());
        assert!(check("shadowsocks", json!(false)).is_ok());
        // AnyTLS + Brutal rejected whether mux on or off (node would
        // reject the config; panel must say so at save time).
        assert!(
            check(
                "anytls",
                json!({"enabled": true, "brutal": {"enabled": true, "up_mbps": 100}})
            )
            .is_err()
        );
        assert!(
            check(
                "anytls",
                json!({"enabled": false, "brutal": {"enabled": true}})
            )
            .is_err()
        );
        // AnyTLS max_streams over protocol cap rejected, not clamped.
        assert!(check("anytls", json!({"enabled": true, "max_streams": 1025})).is_err());
        // Shape / whitelist / value-domain rejections (RsNode parity).
        assert!(check("vless", json!("yamux")).is_err());
        assert!(check("vless", json!({"enabled": true, "bogus": 1})).is_err());
        assert!(check("vless", json!({"enabled": true, "protocol": "kcp"})).is_err());
        assert!(check("vless", json!({"enabled": true, "max_connections": -1})).is_err());
        assert!(check("vless", json!({"enabled": true, "max_streams": 1.5})).is_err());
        assert!(check("vless", json!({"enabled": "yes"})).is_err());
        assert!(check("vless", json!({"enabled": false, "padding": true})).is_err());
        assert!(
            check(
                "vless",
                json!({"enabled": false, "brutal": {"enabled": true}})
            )
            .is_err()
        );
        assert!(
            check(
                "vless",
                json!({"enabled": true, "brutal": {"enabled": true, "up_mbps": -5}})
            )
            .is_err()
        );
        // Unsupported protocol cannot enable multiplex.
        assert!(check("shadowsocks", json!({"enabled": true})).is_err());
        assert!(check("mieru", json!(true)).is_err());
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

        // R1/P0-18: typo'd scope and missing scope must not become All.
        let typo = AdminUserBulkScopeRequest {
            scope: Some("selecetd".into()),
            user_ids: vec![],
            filter: vec![],
            sort: vec![],
        };
        assert!(AdminService::resolve_bulk_scope(&typo).is_err());
        let typo_with_ids = AdminUserBulkScopeRequest {
            scope: Some("selecetd".into()),
            user_ids: vec![1],
            filter: vec![],
            sort: vec![],
        };
        assert!(
            AdminService::resolve_bulk_scope(&typo_with_ids).is_err(),
            "unknown scope is rejected even when user_ids are present"
        );
        let missing = AdminUserBulkScopeRequest {
            scope: None,
            user_ids: vec![],
            filter: vec![],
            sort: vec![],
        };
        assert!(AdminService::resolve_bulk_scope(&missing).is_err());
        let explicit_all = AdminUserBulkScopeRequest {
            scope: Some("all".into()),
            user_ids: vec![],
            filter: vec![],
            sort: vec![],
        };
        assert_eq!(
            AdminService::resolve_bulk_scope(&explicit_all).unwrap(),
            BulkScope::All
        );
        let inferred_selected = AdminUserBulkScopeRequest {
            scope: None,
            user_ids: vec![1],
            filter: vec![],
            sort: vec![],
        };
        assert_eq!(
            AdminService::resolve_bulk_scope(&inferred_selected).unwrap(),
            BulkScope::Selected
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
    #[test]
    fn round27_settings_merge_validator() {
        // A27-P2-2 + cross-face: merged commission sum,
        // path triple collision, carry-equal stale reject.
        let current: HashMap<String, Option<String>> = [
            (
                "commission_distribution_l1".to_string(),
                Some("60".to_string()),
            ),
            (
                "commission_distribution_l2".to_string(),
                Some("0".to_string()),
            ),
            (
                "commission_distribution_l3".to_string(),
                Some("0".to_string()),
            ),
            ("secure_path".to_string(), Some("admin-x".to_string())),
            ("subscribe_path".to_string(), Some("s".to_string())),
            ("guard_max_unique_ips".to_string(), Some("5000".to_string())),
        ]
        .into_iter()
        .collect();
        let batch: HashMap<String, Value> =
            [("commission_distribution_l2".to_string(), Value::from(60))]
                .into_iter()
                .collect();
        assert!(validate_settings_merge_round27(&batch, &HashSet::new(), &current).is_err());
        let batch: HashMap<String, Value> =
            [("subscribe_path".to_string(), Value::from("admin-x"))]
                .into_iter()
                .collect();
        assert!(validate_settings_merge_round27(&batch, &HashSet::new(), &current).is_err());
        let batch: HashMap<String, Value> =
            [("guard_max_unique_ips".to_string(), Value::from(5000))]
                .into_iter()
                .collect();
        let carry: HashSet<String> = ["guard_max_unique_ips".to_string()].into_iter().collect();
        assert!(validate_settings_merge_round27(&batch, &carry, &current).is_ok());
        let batch: HashMap<String, Value> =
            [("guard_max_unique_ips".to_string(), Value::from(4000))]
                .into_iter()
                .collect();
        assert!(validate_settings_merge_round27(&batch, &carry, &current).is_err());
    }
}
