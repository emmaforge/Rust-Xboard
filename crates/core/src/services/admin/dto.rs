use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::services::client::SubscribeIpStat;
use crate::services::theme::ThemeConfigField;

// =============================================================================
// Shared Request / Pagination / Dynamic Filter Primitives
// =============================================================================

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct IdRequest {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct IdsRequest {
    pub ids: Vec<i64>,
}

/// M22: destroying a user is irreversible (no soft delete, by
/// decision) and now also refuses users with balances/financial
/// history. The request must carry an explicit second confirmation
/// (`confirm_destroy: true`, set by the admin UI's confirm dialog)
/// so a stray/scripted POST cannot delete an account; the POST is
/// recorded in `v2_admin_audit_log` by the audit middleware.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DestroyUserRequest {
    pub id: i64,
    #[serde(default)]
    pub confirm_destroy: bool,
}

/// Batch form of [`DestroyUserRequest`] (same confirmation bar).
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct BatchDestroyUsersRequest {
    pub ids: Vec<i64>,
    #[serde(default)]
    pub confirm_destroy: bool,
}

/// Request body for batch ban / unban by explicit id list.
/// `banned = true` bans, `banned = false` unbans. `banned` is intentionally
/// required (no serde default) so a missing flag can never silently flip
/// accounts in either direction.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct BatchSetBannedRequest {
    #[serde(default)]
    pub ids: Vec<i64>,
    pub banned: bool,
}

/// Per-item outcome of a batch user operation. The batch as a whole never
/// fails because of one bad id: every item is attempted and reported.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BatchUserItemResult {
    pub id: i64,
    pub success: bool,
    pub error: Option<String>,
}

/// Aggregate result of a batch user operation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct BatchUserResult {
    pub items: Vec<BatchUserItemResult>,
    pub succeeded: i64,
    pub failed: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortItem {
    pub id: i64,
    pub order: i32,
}

/// T8: cap filter/sort arrays (PG param limit / CPU).
pub fn capped_filter<'de, D>(d: D) -> Result<Vec<FilterItem>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Vec::<FilterItem>::deserialize(d)?;
    if v.len() > 50 {
        return Err(serde::de::Error::custom("filter too many items (max 50)"));
    }
    Ok(v)
}
pub fn capped_sort<'de, D>(d: D) -> Result<Vec<SortClause>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Vec::<SortClause>::deserialize(d)?;
    if v.len() > 20 {
        return Err(serde::de::Error::custom("sort too many items (max 20)"));
    }
    Ok(v)
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct FilterItem {
    pub id: String,
    pub value: Value,
    #[serde(default)]
    pub logic: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct SortClause {
    pub id: String,
    #[serde(default)]
    pub desc: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaginatedData<T: Serialize> {
    pub total: i64,
    pub current_page: i64,
    pub per_page: i64,
    pub last_page: i64,
    pub data: Vec<T>,
}

impl<T: Serialize> PaginatedData<T> {
    pub fn new(total: i64, current_page: i64, per_page: i64, data: Vec<T>) -> Self {
        let safe_pp = per_page.clamp(1, 200);
        Self {
            total: total.max(0),
            current_page: current_page.max(1),
            per_page: safe_pp,
            last_page: crate::services::last_page(total, safe_pp),
            data,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkScope {
    Selected,
    Filtered,
    All,
}

// =============================================================================
// Config, Mail Templates, Theme, Plugin & System DTOs
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ConfigFetchQuery {
    pub key: Option<String>,
}

/// Step-up re-authentication fields for sensitive admin actions
/// (R3 P1-19): password always, plus TOTP/recovery code when the
/// admin has 2FA enabled. Verified by `TwoFactorService::verify_step_up`
/// in the route layer, bound to the session admin.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct StepUpRequest {
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SetTelegramWebhookRequest {
    pub telegram_bot_token: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MailTemplateListItem {
    pub name: String,
    pub label: String,
    pub customized: bool,
    pub subject: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MailTemplateDetail {
    pub name: String,
    pub label: String,
    pub required_vars: Vec<String>,
    pub optional_vars: Vec<String>,
    pub customized: bool,
    pub subject: String,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MailTemplateNameRequest {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MailTemplateSaveRequest {
    pub name: String,
    pub subject: String,
    pub content: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MailTemplateTestRequest {
    pub name: String,
    pub email: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SystemStatusDto {
    pub schedule: bool,
    pub horizon: bool,
    pub schedule_last_runtime: Option<i64>,
}

/// Request payload for
/// `POST /api/v2/{secure_path}/config/nodeAuthRequireMachineToken`.
///
/// `node_auth_require_machine_token` is a protected config key: the
/// generic config endpoint must never flip it, so the settings page
/// sends it here instead, with the admin's password as re-authentication
/// (same bar as the 2FA global switch). Enabling it immediately rejects
/// every node that is not bound to a machine.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct NodeAuthRequireMachineTokenRequest {
    pub enabled: bool,
    pub password: String,
    /// TOTP/recovery code when 2FA is enabled (R3 P1-19: this
    /// endpoint previously checked the password only).
    #[serde(default)]
    pub code: Option<String>,
}

/// Request payload for `POST /api/v2/{secure_path}/system/redisCache`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ToggleRedisCacheRequest {
    pub enabled: bool,
    /// Optional live switch between standalone (`REDIS_URL`) and Cluster (`REDIS_NODES`) modes.
    pub cluster: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct QueueWorkloadItemDto {
    pub name: String,
    pub length: usize,
    pub wait: f64,
    pub processes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct QueuePeriodsDto {
    pub failed_jobs: i64,
    pub recent_jobs: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct QueueStatsDto {
    pub failed_jobs: u64,
    pub jobs_per_minute: f64,
    pub paused_masters: u64,
    pub periods: Value,
    pub processes: usize,
    pub queue_with_max_runtime: Option<String>,
    pub queue_with_max_throughput: Option<String>,
    pub recent_jobs: u64,
    pub status: bool,
    pub wait: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FailedJobDto {
    pub id: String,
    pub queue: String,
    pub name: String,
    pub exception: String,
    pub failed_at: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct FailedJobsQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct FailedJobsPageDto {
    pub data: Vec<FailedJobDto>,
    pub total: i64,
    pub current: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AuditLogQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    pub action: Option<String>,
    pub admin_id: Option<i64>,
    pub keyword: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuditLogAdminBrief {
    pub id: i64,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuditLogItemDto {
    pub id: i64,
    pub admin_id: i64,
    pub admin: Option<AuditLogAdminBrief>,
    pub action: String,
    pub method: String,
    pub uri: String,
    pub request_data: Option<Value>,
    pub ip: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AuditLogPageDto {
    pub data: Vec<AuditLogItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone)]
pub struct NewAuditLog {
    pub admin_id: i64,
    pub action: String,
    pub method: String,
    pub uri: String,
    pub request_data: Option<Value>,
    pub ip: Option<String>,
}

/// One login attempt, as recorded in `v2_user_login_log` (admin
/// "用户登录日志" page). Passwords are never stored — failures carry only
/// the attempted email and a short failure reason.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct UserLoginLogQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    /// Matches the attempted email or the login IP (substring).
    pub keyword: Option<String>,
    /// `Some(true)` = successes only, `Some(false)` = failures only.
    pub success: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserLoginLogItemDto {
    pub id: i64,
    /// `None` when the attempted email belongs to no account.
    pub user_id: Option<i64>,
    pub email: String,
    /// Login IP; `未知 IP` when not recorded.
    pub ip: String,
    /// Human-readable device label parsed from the login User-Agent
    /// (e.g. `iPhone · Safari`); `未知设备` when not recorded.
    pub device: String,
    /// Raw login User-Agent (`None` when not recorded). The login-log
    /// detail drawer shows this alongside the parsed `device` label.
    pub user_agent: Option<String>,
    pub success: bool,
    /// Short failure reason (`None` on success), e.g. `密码错误`.
    pub failure_reason: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserLoginLogPageDto {
    pub data: Vec<UserLoginLogItemDto>,
    pub total: i64,
}

/// One email delivery, as recorded in `v2_mail_log` (admin "邮件日志" page).
/// Mail logs have NO automatic pruning (the original never deletes them);
/// the admin deletes them manually from this page instead.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct MailLogQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    /// Matches the recipient email or the subject (substring).
    pub keyword: Option<String>,
    /// Exact match on the template name
    /// (verify, notify, remindExpire, remindTraffic, mailLogin).
    pub template_name: Option<String>,
    /// `Some(true)` = delivered only, `Some(false)` = failed only.
    pub success: Option<bool>,
    /// Only rows with `created_at >= start` (RFC 3339).
    pub start: Option<DateTime<Utc>>,
    /// Only rows with `created_at < end` (RFC 3339).
    pub end: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MailLogItemDto {
    pub id: i64,
    pub email: String,
    pub subject: String,
    pub template_name: String,
    /// Delivery failure message (`None` when the send succeeded).
    pub error: Option<String>,
    /// `true` when `error` is `None`.
    pub success: bool,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MailLogPageDto {
    pub data: Vec<MailLogItemDto>,
    pub total: i64,
}

/// One background-job execution, as recorded in `v2_job_run_log` (admin
/// "任务运行记录" tab). Successes and failures are both recorded.
/// `error` is the FULL failure message (`None` on success) — the list
/// view may truncate it, the detail view must show it whole.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct JobRunLogQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    /// Matches the job name or the queue (substring).
    pub keyword: Option<String>,
    /// `Some(true)` = successes only, `Some(false)` = failures only.
    pub success: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct JobRunLogItemDto {
    pub id: i64,
    pub queue: String,
    pub job_name: String,
    pub success: bool,
    /// Full failure message (`None` on success).
    pub error: Option<String>,
    /// Execution attempts used (0 = never ran, e.g. enqueue failure).
    pub attempts: i32,
    /// Wall-clock run time in milliseconds.
    pub duration_ms: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub started_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct JobRunLogPageDto {
    pub data: Vec<JobRunLogItemDto>,
    pub total: i64,
}

// =============================================================================
// Manual log cleanup (admin "清理日志" button on the login-log, system-log
// and system-monitor pages). The daily `reset:log` job already prunes audit
// logs (90 days) and job-run logs (30 days); login logs and traffic-reset
// logs have no automatic pruning. This is the manual complement: an admin
// picks a range, previews how many rows match, confirms, and the rows are
// deleted in chunks. Deleting is irreversible.
// =============================================================================

/// Range for a manual log cleanup: keep the newest N days, or delete all rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ToSchema)]
pub enum LogCleanupRange {
    /// Keep rows from the last 7 days, delete older ones.
    #[serde(rename = "7d")]
    Keep7d,
    /// Keep rows from the last 30 days, delete older ones.
    #[serde(rename = "30d")]
    Keep30d,
    /// Keep rows from the last 90 days, delete older ones.
    #[serde(rename = "90d")]
    Keep90d,
    /// Delete every row in the table.
    #[serde(rename = "all")]
    All,
}

impl LogCleanupRange {
    /// Cutoff timestamp: rows strictly older than this are in range.
    /// `None` means every row is in range (`All`).
    pub fn cutoff(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        use chrono::Duration;
        match self {
            LogCleanupRange::Keep7d => Some(now - Duration::days(7)),
            LogCleanupRange::Keep30d => Some(now - Duration::days(30)),
            LogCleanupRange::Keep90d => Some(now - Duration::days(90)),
            LogCleanupRange::All => None,
        }
    }
}

/// Request body for a manual log cleanup. `dry_run = true` only counts the
/// matching rows (preview shown in the confirm dialog) and deletes nothing.
/// `before`, when set, overrides `range`: delete rows with `created_at` (or
/// the table's timestamp column) strictly before it. Only the mail-log and
/// Telegram cleanups honor `before` (custom date in their dialogs); the
/// job-run-log and traffic-reset cleanups ignore it and use `range` only.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct LogCleanupRequest {
    pub range: LogCleanupRange,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub before: Option<DateTime<Utc>>,
}

/// Outcome of a manual log cleanup: `matched` rows are in the chosen range
/// (what the preview shows); `deleted` rows were actually removed (0 on a
/// dry run).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct LogCleanupResultDto {
    pub matched: u64,
    pub deleted: u64,
}

// =============================================================================
// SubscriptionGuard — subscription anti-sharing (admin "订阅防共享" page)
// =============================================================================

/// Dashboard statistics (mirrors the original plugin's `dashboard` endpoint).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeGuardDashboardDto {
    /// Subscription pulls today.
    pub today_pulls: i64,
    /// Distinct users who pulled today.
    pub today_users: i64,
    /// Users with >= 3 distinct IPs in the last 24h.
    pub suspicious_users: i64,
    /// Total abuse records (`v2_subscribe_abuse` rows).
    pub total_abuse: i64,
    /// Total log rows (`v2_subscribe_log` rows).
    pub total_logs: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeLogQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    pub user_id: Option<i64>,
    /// Matches user email or the fetch IP (substring).
    pub keyword: Option<String>,
    /// `Some(true)` = successes only, `Some(false)` = failures only.
    pub success: Option<bool>,
    /// Unix seconds, inclusive lower bound on `created_at`.
    pub start_ts: Option<i64>,
    /// Unix seconds, inclusive upper bound on `created_at`.
    pub end_ts: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeLogItemDto {
    pub id: i64,
    /// `None` for failed fetches with an unknown token.
    pub user_id: Option<i64>,
    /// `None` when the user was deleted or the token is unknown.
    pub email: Option<String>,
    pub ip: String,
    pub ip_region: Option<String>,
    pub client: String,
    pub user_agent: Option<String>,
    /// First 8 chars of the token only — never the full credential.
    pub token_prefix: Option<String>,
    pub success: bool,
    pub failure_reason: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    /// Whether the user is currently banned (`v2_user.banned`).
    /// `false` when the user is unknown/deleted (the LEFT JOIN yields NULL).
    pub user_banned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeLogPageDto {
    pub data: Vec<SubscribeLogItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeAbuseItemDto {
    pub id: i64,
    pub user_id: i64,
    /// `None` when the user was deleted after the abuse was recorded.
    pub email: Option<String>,
    pub unique_ip_count: i64,
    /// JSON array of `{ip, region, count}`.
    pub ip_list: Value,
    /// `auto_ban` | `reset_only` | `alert_only`.
    pub action_taken: String,
    pub details: Option<Value>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    /// Whether the user is currently banned (`v2_user.banned`).
    /// `false` when the user was deleted (the LEFT JOIN yields NULL).
    pub user_banned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeAbusePageDto {
    pub data: Vec<SubscribeAbuseItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeAbuseQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    /// Matches user email (substring).
    pub keyword: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeUserStatsQuery {
    /// Window in hours (default 24).
    pub hours: Option<i64>,
    /// Minimum distinct IPs to include (default 2).
    pub min_ips: Option<i64>,
    pub current: Option<i64>,
    pub page_size: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeUserStatDto {
    pub user_id: i64,
    /// `None` when the user was deleted.
    pub email: Option<String>,
    pub unique_ips: i64,
    pub total_pulls: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub last_pull: DateTime<Utc>,
    /// Whether the user is currently banned (`v2_user.banned`).
    /// `false` when the user was deleted (the LEFT JOIN yields NULL).
    pub user_banned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeUserStatsPageDto {
    pub data: Vec<SubscribeUserStatDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeUserIpDetailQuery {
    pub user_id: i64,
    /// Window in hours (default 24).
    pub hours: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeUserIpDetailDto {
    pub user_id: i64,
    /// `None` when the user was deleted.
    pub email: Option<String>,
    pub hours: i64,
    pub unique_ips: i64,
    pub total_pulls: i64,
    pub ips: Vec<SubscribeIpStat>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SubscribeGuardUserIdRequest {
    pub user_id: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeGuardCleanLogsRequest {
    /// Days of logs to keep (default 30).
    pub days: Option<i64>,
}

/// Guard configuration as shown on the admin page. `ip_whitelist` is the
/// raw textarea content (one IP or CIDR per line).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeGuardConfigDto {
    pub max_unique_ips: i64,
    pub time_window_hours: i64,
    pub action_mode: String,
    pub enable_subnet_grouping: bool,
    pub ip_whitelist: String,
    pub enable_telegram_notify: bool,
    pub rate_limit_seconds: i64,
    pub log_retention_days: i64,
    pub exclude_admin: bool,
    pub ban_reason: String,
}

// =============================================================================
// Subscription Risk Control — subscription_risk_control v1.0.1 port
// (admin "订阅风控" page). Mirrors the SubscriptionGuard DTOs above.
// =============================================================================

/// Risk-control configuration as shown on the admin page — the 16
/// keys of the original plugin's `config.json`, in the same order and
/// with the same defaults (see `SubscribeRiskConfig`). `ua_blacklist` is
/// the raw textarea content (one UA substring per line, `#` comments).
/// All durations are in SECONDS, exactly as in the original.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskConfigDto {
    pub ip_limit_enabled: bool,
    pub max_unique_ips: i64,
    pub ip_window_seconds: i64,
    pub ip_block_seconds: i64,
    pub ip_action: String,
    pub rate_enabled: bool,
    pub max_pulls: i64,
    pub rate_window_seconds: i64,
    pub rate_block_seconds: i64,
    pub rate_action: String,
    pub ua_blacklist_enabled: bool,
    pub ua_blacklist: String,
    pub ua_action: String,
    pub burn_enabled: bool,
    pub burn_delay_seconds: i64,
    pub exclude_admin: bool,
}

/// Original `RiskAdminController::dashboard`: today's allows/blocks,
/// pending burn countdowns, total events.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskDashboardDto {
    pub today_allowed: i64,
    pub today_blocked: i64,
    pub pending_burns: i64,
    pub total_events: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeRiskEventQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    pub user_id: Option<i64>,
    /// Matches user email or event IP (substring).
    pub keyword: Option<String>,
    /// Filter by decision: `allow` | `deny` | `failed`.
    pub decision: Option<String>,
    /// Filter by reason: `ua_blacklist` | `ip_limit` | `rate_limit` |
    /// `unknown_ip` | `evaluation_error` | `subscription_failed`.
    pub reason: Option<String>,
    /// Unix seconds, inclusive lower bound on `created_at`.
    pub start_ts: Option<i64>,
    /// Unix seconds, inclusive upper bound on `created_at`.
    pub end_ts: Option<i64>,
}

/// One `v2_subscription_risk_events` row. `ip_region` is computed at
/// display time from `ip` via Ip2Region (the original table stores no
/// region); `blocked_until` is a unix second (or `null`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskEventItemDto {
    pub id: i64,
    pub user_id: i64,
    /// `None` when the user was deleted after the event was recorded.
    pub email: Option<String>,
    pub ip: Option<String>,
    pub ip_region: Option<String>,
    pub user_agent: Option<String>,
    /// `allow` | `deny` | `failed`.
    pub decision: String,
    /// `ua_blacklist` | `ip_limit` | `rate_limit` | `unknown_ip` |
    /// `evaluation_error` | `subscription_failed`.
    pub reason: String,
    pub response_status: Option<i64>,
    pub blocked_until: Option<i64>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskEventPageDto {
    pub data: Vec<SubscribeRiskEventItemDto>,
    pub total: i64,
}

/// One pending `v2_subscription_risk_burns` row (plus finished ones when
/// listed). `status` is derived: `pending` | `rotated` | `cancelled`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskBurnItemDto {
    pub user_id: i64,
    /// `None` when the user was deleted after the burn was armed.
    pub email: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub first_success_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub expires_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub rotated_at: Option<DateTime<Utc>>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub cancelled_at: Option<DateTime<Utc>>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SubscribeRiskBurnPageDto {
    pub data: Vec<SubscribeRiskBurnItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeRiskBurnQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    pub user_id: Option<i64>,
    /// Matches user email (substring).
    pub keyword: Option<String>,
    /// Filter by derived status: `pending` | `rotated` | `cancelled`.
    pub status: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeRiskCancelBurnRequest {
    pub user_id: i64,
}

/// Original `RiskAdminController::cleanEvents`: deletes events whose
/// `created_at` falls inside `[start_at, end_at]` (unix seconds, batched
/// 1000 per delete). The page computes the range from a days input.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct SubscribeRiskCleanEventsRequest {
    pub start_at: i64,
    pub end_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ThemeInfoDto {
    pub name: String,
    pub version: String,
    pub description: String,
    pub is_system: bool,
    pub can_delete: bool,
    /// Effective config: manifest defaults overlaid with stored values.
    pub config: Value,
    /// The manifest's `configs[]` field schema (drives the admin config editor).
    pub configs: Vec<ThemeConfigField>,
    /// Whether installed files still match the SHA-256 manifest recorded at upload.
    pub integrity_ok: bool,
    pub has_css: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ThemeListResponse {
    pub themes: Vec<ThemeInfoDto>,
    pub active: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ThemeNameRequest {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SaveThemeConfigRequest {
    pub name: String,
    pub config: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PluginTypeDto {
    pub value: String,
    pub label: String,
    pub description: String,
    pub icon: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PluginInfoDto {
    pub code: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    #[serde(rename = "type")]
    pub plugin_type: String,
    pub is_installed: bool,
    pub is_enabled: bool,
    pub is_protected: bool,
    pub can_be_deleted: bool,
    pub config: Value,
    pub readme: String,
    pub need_upgrade: bool,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct PluginListQuery {
    #[serde(rename = "type")]
    pub plugin_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PluginCodeRequest {
    pub code: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PluginConfigUpdateRequest {
    pub code: String,
    pub config: Value,
}

// =============================================================================
// Server Group, Route, Node & Machine DTOs
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerGroupDto {
    pub id: i64,
    pub name: String,
    pub users_count: i64,
    pub server_count: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ServerGroupSaveRequest {
    pub id: Option<i64>,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerRouteDto {
    pub id: i64,
    pub remarks: String,
    #[serde(rename = "match")]
    pub matches: Vec<String>,
    pub action: String,
    pub action_value: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ServerRouteSaveRequest {
    pub id: Option<i64>,
    pub remarks: String,
    #[serde(rename = "match")]
    pub matches: Vec<String>,
    pub action: String,
    pub action_value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerGroupBrief {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminServerDto {
    pub id: i64,
    #[serde(rename = "type")]
    pub server_type: String,
    pub code: Option<String>,
    pub parent_id: Option<i64>,
    pub machine_id: Option<i64>,
    pub group_ids: Vec<Value>,
    pub groups: Vec<ServerGroupBrief>,
    pub route_ids: Vec<i64>,
    pub name: String,
    pub rate: String,
    pub rate_bps: i64,
    pub rate_time_enable: bool,
    pub rate_time_ranges: Option<Value>,
    pub transfer_enable: Option<i64>,
    pub u: i64,
    pub d: i64,
    pub tags: Vec<String>,
    pub excludes: Option<Value>,
    pub ips: Option<Value>,
    pub host: String,
    pub port: String,
    pub server_port: i32,
    pub protocol_settings: Value,
    pub custom_outbounds: Option<Value>,
    pub custom_routes: Option<Value>,
    pub cert_config: Option<Value>,
    pub show: bool,
    pub enabled: bool,
    pub sort: Option<i32>,
    pub is_online: bool,
    /// Online users reported by the node (`SERVER_<TYPE>_ONLINE_USER`); `None`
    /// when the node never reported.
    pub online_user_count: Option<i32>,
    /// Node-reported load status JSON (`cpu`/`memory`/`swap`/`disk`), if any.
    pub load_status: Option<Value>,
    /// Node-reported runtime metrics JSON (uptime, connections, speed...).
    pub metrics: Option<Value>,
    /// Last node check-in / push timestamps (Unix seconds), if ever reported.
    pub last_check_at: Option<i64>,
    pub last_push_at: Option<i64>,
    /// Availability like the original panel (`0` 未运行 / `1` 无人使用或异常 /
    /// `2` 运行正常), derived from `last_check_at`/`last_push_at` with the
    /// original 5-minute check interval.
    pub available_status: i32,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ServerSaveRequest {
    pub id: Option<i64>,
    #[serde(rename = "type")]
    pub server_type: String,
    pub code: Option<String>,
    pub parent_id: Option<i64>,
    pub machine_id: Option<i64>,
    #[serde(default)]
    pub group_ids: Vec<Value>,
    #[serde(default)]
    pub route_ids: Vec<i64>,
    pub name: String,
    /// Traffic multiplier (e.g. `1`, `1.5`, `"0.5"`), parsed into exact `rate_bps` (`10000` = `1.00x`).
    pub rate: Value,
    #[serde(default)]
    pub rate_time_enable: bool,
    pub rate_time_ranges: Option<Value>,
    pub transfer_enable: Option<i64>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub excludes: Option<Value>,
    pub ips: Option<Value>,
    pub host: String,
    pub port: Value,
    pub server_port: i32,
    #[serde(default)]
    pub protocol_settings: Value,
    pub custom_outbounds: Option<Value>,
    pub custom_routes: Option<Value>,
    pub cert_config: Option<Value>,
    pub show: Option<Value>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct NormalizedServerSave {
    pub id: Option<i64>,
    pub server_type: String,
    pub code: Option<String>,
    pub parent_id: Option<i64>,
    pub machine_id: Option<i64>,
    pub group_ids: Vec<Value>,
    pub route_ids: Vec<i64>,
    pub name: String,
    pub rate_bps: i64,
    pub rate_time_enable: bool,
    pub rate_time_ranges: Option<Value>,
    pub transfer_enable: Option<i64>,
    pub tags: Vec<String>,
    pub excludes: Option<Value>,
    pub ips: Option<Value>,
    pub host: String,
    pub port: String,
    pub server_port: i32,
    pub protocol_settings: Value,
    pub custom_outbounds: Option<Value>,
    pub custom_routes: Option<Value>,
    pub cert_config: Option<Value>,
    pub show: bool,
    pub enabled: bool,
    /// Round-27 cross-face (`round27_node_route_carry_in_tx`):
    /// out-of-range rate/transfer carried verbatim, the raw
    /// cert_config submission for in-transaction masked
    /// merge, and absent show/enabled preservation -- all
    /// re-verified/resolved against the CURRENT row under
    /// its lock, never from a service-side snapshot.
    pub carry_rate_bps: Option<i64>,
    pub carry_transfer_enable: Option<i64>,
    pub cert_incoming: Option<Value>,
    pub preserve_show: bool,
    pub preserve_enabled: bool,
}

/// Deserializes an explicitly-present field as `Option<Option<T>>`.
///
/// Plain serde collapses an explicit JSON `null` to `None`, so a bare
/// `Option<Option<i64>>` field can never express "clear this value" — a
/// `{"machine_id": null}` unbind arrives as "absent" and is silently
/// ignored. With `#[serde(default, deserialize_with = "double_option")]`
/// the key being present is what produces the outer `Some`: present-null
/// becomes `Some(None)` (clear), present-value becomes `Some(Some(v))`,
/// and a missing key falls back to `None` via `default` (leave unchanged).
pub fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerQuickUpdateRequest {
    pub id: i64,
    pub show: Option<Value>,
    #[serde(default, deserialize_with = "double_option")]
    pub machine_id: Option<Option<i64>>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ServerBatchUpdateRequest {
    pub ids: Vec<i64>,
    pub show: Option<Value>,
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub machine_id: Option<Option<i64>>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct EchKeyQuery {
    pub public_name: Option<String>,
}

/// Request body for `POST /server/manage/generateVlessenc`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct VlessencGenerateRequest {
    /// Static authentication: `mlkem768` (default, post-quantum) or `x25519`.
    pub auth: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerMachineDto {
    pub id: i64,
    pub name: String,
    pub notes: Option<String>,
    pub is_active: bool,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub last_seen_at: Option<DateTime<Utc>>,
    pub load_status: Option<Value>,
    pub servers_count: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ServerMachineSaveRequest {
    pub id: Option<i64>,
    pub name: String,
    pub notes: Option<String>,
    pub is_active: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerMachineCreatedDto {
    pub id: i64,
    pub token: String,
    pub install_command: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MachineTokenDto {
    pub token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MachineInstallCommandDto {
    pub command: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MachineIdQuery {
    pub machine_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerMachineNodeDto {
    pub id: i64,
    pub name: String,
    #[serde(rename = "type")]
    pub server_type: String,
    pub host: String,
    pub port: String,
    pub show: bool,
    pub enabled: bool,
    pub sort: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct MachineHistoryQuery {
    pub machine_id: i64,
    pub limit: Option<i64>,
    pub range_hours: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct MachineLoadHistoryItemDto {
    pub cpu: f64,
    pub mem_total: i64,
    pub mem_used: i64,
    pub disk_total: i64,
    pub disk_used: i64,
    pub net_in_speed: Option<i64>,
    pub net_out_speed: Option<i64>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub recorded_at: DateTime<Utc>,
}

// =============================================================================
// Plan DTOs
// =============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminPlanDto {
    pub id: i64,
    pub group_id: Option<i64>,
    pub group: Option<ServerGroupBrief>,
    /// Transfer quota in GB (integer) for legacy admin UI compatibility, alongside exact bytes.
    pub transfer_enable: i64,
    pub transfer_enable_bytes: i64,
    /// Round-26 C26-P2-1 form2 (`round26_plan_small_bytes`):
    /// stored `transfer_enable` verbatim. Values in
    /// (0, 1MiB) are ambiguous (legacy GiB count vs exact
    /// bytes); the DTO heuristic reads them as GiB, so the
    /// admin UI must warn and require re-entering the quota
    /// instead of silently exploding a 512KiB plan on rename.
    pub transfer_enable_raw: i64,
    pub name: String,
    /// Period -> price in cents (`i64`).
    pub prices: BTreeMap<String, i64>,
    pub sell: bool,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub show: bool,
    pub sort: Option<i32>,
    pub renew: bool,
    pub content: Option<String>,
    pub tags: Vec<String>,
    pub reset_traffic_method: Option<i16>,
    pub capacity_limit: Option<i32>,
    /// Persistent "force sync on save" switch (stored on the plan since
    /// migration `20261208000011`): when true, saving this plan re-syncs
    /// all current holders (group, traffic cap, speed limit, device limit).
    #[serde(default)]
    pub force_update: bool,
    pub users_count: i64,
    pub active_users_count: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PlanSaveRequest {
    pub id: Option<i64>,
    pub name: String,
    pub content: Option<String>,
    pub reset_traffic_method: Option<i16>,
    /// Quota in GB (`>= 1`), multiplied by `1_073_741_824` into exact `BIGINT` bytes.
    pub transfer_enable: i64,
    /// Round-25 (`round25_plan_exact_transfer`): exact
    /// quota bytes; when present (> 0) it wins over the
    /// GiB field so a non-whole-GiB stored quota (e.g.
    /// 1.5 GiB from import) survives a rename instead of
    /// being truncated by the GiB round-trip.
    #[serde(default)]
    pub transfer_enable_bytes: Option<i64>,
    /// Round-25: unchanged stored price entries carried
    /// verbatim in cents (unknown period keys, negative
    /// stored cents). Every entry must match the existing
    /// plan's stored key+value exactly; edited prices go
    /// through `prices` (yuan) as before.
    #[serde(default)]
    pub prices_verbatim_cents: BTreeMap<String, i64>,
    /// Period -> price in yuan (a decimal string or JSON number, e.g.
    /// `"29.9"` or `29.9`; normalized to `i64` cents by
    /// `parse_yuan_value_to_cents`). The value is ALWAYS yuan — an
    /// integer is yuan, not cents (`29` means ¥29, i.e. 2900 cents).
    #[serde(default)]
    pub prices: BTreeMap<String, Value>,
    pub group_id: Option<i64>,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub capacity_limit: Option<i32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub force_update: bool,
}

#[derive(Debug, Clone)]
pub struct NormalizedPlanSave {
    pub id: Option<i64>,
    pub name: String,
    pub content: Option<String>,
    pub reset_traffic_method: Option<i16>,
    pub transfer_enable_bytes: i64,
    pub prices_cents: BTreeMap<String, i64>,
    pub group_id: Option<i64>,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub capacity_limit: Option<i32>,
    pub tags: Vec<String>,
    pub force_update: bool,
    /// Round-26 A26-P2-1 (`round26_carry_equal_in_tx`):
    /// verbatim price entries carried from the stored plan.
    /// The write transaction re-verifies each entry still
    /// equals the CURRENT stored value under the money
    /// advisory lock; a stale form whose dirty value was
    /// already corrected by another admin is loud-rejected
    /// instead of resurrecting it.
    pub carry_prices_cents: BTreeMap<String, i64>,
    /// Round-28 A28-P2-1 (`round28_plan_carry_transfer_in_tx`):
    /// small-bytes (<1MiB) quota carried unchanged from the
    /// stored plan. The write transaction re-verifies the
    /// CURRENT stored transfer_enable still equals this
    /// value; a stale form cannot resurrect a quota another
    /// admin already corrected to >=1MiB.
    pub carry_transfer_bytes: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PlanQuickUpdateRequest {
    pub id: i64,
    pub show: Option<bool>,
    pub renew: Option<bool>,
    pub sell: Option<bool>,
}

// =============================================================================
// Order DTOs
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AdminOrderQuery {
    pub current: Option<i64>,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    #[serde(default)]
    pub is_commission: Option<bool>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlanBriefDto {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminOrderItemDto {
    pub id: i64,
    pub invite_user_id: Option<i64>,
    pub user_id: i64,
    pub user_email: Option<String>,
    pub plan_id: i64,
    pub plan: Option<PlanBriefDto>,
    pub coupon_id: Option<i64>,
    pub payment_id: Option<i64>,
    #[serde(rename = "type")]
    pub order_type: i16,
    pub period: String,
    pub trade_no: String,
    pub callback_no: Option<String>,
    #[serde(default)]
    pub manual_paid: bool,
    pub total_amount: i64,
    pub handling_amount: Option<i64>,
    pub discount_amount: Option<i64>,
    pub surplus_amount: Option<i64>,
    pub surplus_credit: Option<i64>,
    pub balance_amount: Option<i64>,
    pub surplus_order_ids: Option<Vec<i64>>,
    pub status: i16,
    pub commission_status: i16,
    pub commission_balance: i64,
    pub actual_commission_balance: Option<i64>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub paid_at: Option<DateTime<Utc>>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminOrderDetailDto {
    #[serde(flatten)]
    pub order: AdminOrderItemDto,
    pub user: Option<Value>,
    pub invite_user: Option<Value>,
    pub surplus_orders: Vec<AdminOrderItemDto>,
}

/// One row of `v2_payment_reconciliation` (audit #13): the durable queue of
/// verified gateway payments that could not settle an order (amount/currency
/// mismatch, late payment after cancel, duplicate payment, stuck PROCESSING
/// open failure, admin-cancelled PROCESSING order). Statuses:
/// `pending_refund` (awaiting admin action), `refunded` (money returned),
/// `confirmed` (verified as a legitimate payment to keep),
/// `superseded` (round-14 A14-P2-3: dead-letter row closed because
/// the order opened/cancelled; same money as another row, excluded
/// from ledger count and sum alike).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, sqlx::FromRow)]
pub struct PaymentReconciliationDto {
    pub id: i64,
    pub order_id: i64,
    pub trade_no: String,
    pub user_id: i64,
    pub payment_id: Option<i64>,
    pub callback_no: String,
    pub paid_amount: i64,
    pub order_status: i16,
    pub reason: String,
    pub status: String,
    pub notes: Option<String>,
    #[serde(default)]
    pub handled_by: Option<i64>,
    #[serde(default, with = "chrono::serde::ts_seconds_option")]
    pub handled_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub gateway_refund_no: Option<String>,
    #[serde(default)]
    pub refund_amount: Option<i64>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct PaymentReconciliationQuery {
    pub current: Option<i64>,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentReconciliationUpdateRequest {
    pub id: i64,
    pub status: String,
    /// M03 registration metadata: the gateway refund number the
    /// operator obtained OUTSIDE the panel. Marking `refunded` only
    /// registers that fact locally; it never calls a gateway refund API.
    #[serde(default)]
    pub gateway_refund_no: Option<String>,
    #[serde(default)]
    pub refund_amount: Option<i64>,
}

/// M03 one-click clawback request (admin only). The operator must have
/// already refunded / confirmed the chargeback at the gateway and pass
/// its refund number plus an explicit confirmation.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderClawbackRequest {
    pub reconciliation_id: Option<i64>,
    pub trade_no: Option<String>,
    pub gateway_refund_no: String,
    pub refund_amount: Option<i64>,
    pub confirm_refund_returned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderClawbackResultDto {
    pub clawback_id: i64,
    pub order_id: i64,
    pub trade_no: String,
    pub user_id: i64,
    /// True when this order was already clawed back earlier; nothing
    /// was changed again (idempotent repeat click).
    pub already_done: bool,
    pub entitlement_action: String,
    pub commission_clawed: i64,
    pub commission_debt: i64,
    pub balance_clawed: i64,
    pub balance_debt: i64,
    pub balance_restored: i64,
}

/// Pure clawback balance math: deduct `deduct` from balance (shortfall
/// becomes debt, balance never goes negative), then restore `restore`
/// (offsets debt first). Returns
/// `(new_balance, new_debt, clawed_from_balance, debt_added, restored_net)`.
pub fn clawback_balance_math(
    balance: i64,
    debt: i64,
    deduct: i64,
    restore: i64,
) -> crate::error::AppResult<(i64, i64, i64, i64, i64)> {
    use crate::services::order::{add_cents, credit_balance_math};
    let balance = balance.max(0);
    let deduct = deduct.max(0);
    let clawed = balance.min(deduct);
    let debt_added = deduct - clawed;
    let remaining = balance - clawed;
    // Net the new debt against this refund first. Both inputs are in
    // 0..=MAX, so their difference fits even when debt + debt_added does not.
    let net = restore.max(0) - debt_added;
    let (balance, debt) = if net < 0 {
        (remaining, add_cents(debt.max(0), -net)?)
    } else {
        credit_balance_math(remaining, debt, net)?
    };
    Ok((balance, debt, clawed, debt_added, balance - remaining))
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OrderTradeNoRequest {
    pub trade_no: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct OrderUpdateCommissionRequest {
    pub trade_no: String,
    pub commission_status: i16,
}

// =============================================================================
// User DTOs
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AdminUserQuery {
    pub current: Option<i64>,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserInviteBriefDto {
    pub id: i64,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminUserDto {
    pub id: i64,
    pub invite_user_id: Option<i64>,
    pub invite_user: Option<UserInviteBriefDto>,
    pub telegram_id: Option<i64>,
    pub email: String,
    /// Balance in yuan (`balance_cents / 100`) matching `UserController::transformUserData`.
    pub balance: f64,
    pub balance_cents: i64,
    pub discount: Option<i32>,
    pub commission_type: i16,
    pub commission_rate: Option<i32>,
    pub commission_balance: f64,
    pub commission_balance_cents: i64,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub t: Option<DateTime<Utc>>,
    pub u: i64,
    pub d: i64,
    pub total_used: i64,
    pub transfer_enable: i64,
    pub banned: bool,
    pub is_admin: bool,
    pub is_staff: bool,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub last_login_at: Option<DateTime<Utc>>,
    pub last_login_ip: Option<String>,
    pub uuid: Uuid,
    pub group_id: Option<i64>,
    pub group: Option<ServerGroupBrief>,
    pub plan_id: Option<i64>,
    pub plan: Option<PlanBriefDto>,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub online_count: i32,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub last_online_at: Option<DateTime<Utc>>,
    pub remind_expire: bool,
    pub remind_traffic: bool,
    pub token: String,
    pub subscribe_url: String,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub expired_at: Option<DateTime<Utc>>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub next_reset_at: Option<DateTime<Utc>>,
    pub remarks: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AdminUserUpdateRequest {
    pub id: i64,
    pub email: Option<String>,
    pub password: Option<String>,
    pub transfer_enable: Option<i64>,
    #[serde(default, deserialize_with = "double_option")]
    pub expired_at: Option<Option<i64>>,
    pub banned: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub plan_id: Option<Option<i64>>,
    #[serde(default, deserialize_with = "double_option")]
    pub commission_rate: Option<Option<i32>>,
    #[serde(default, deserialize_with = "double_option")]
    pub discount: Option<Option<i32>>,
    pub is_admin: Option<bool>,
    pub is_staff: Option<bool>,
    pub u: Option<i64>,
    pub d: Option<i64>,
    /// Balance in yuan (parsed with integer math into exact `i64` cents).
    pub balance: Option<Value>,
    /// R3 P1-14 field-level optimistic lock: when the admin edits
    /// balance/commission, the opened cents value rides along and
    /// the update 409s if a concurrent credit landed meanwhile,
    /// instead of silently overwriting it. Whole-row updated_at
    /// cannot serve here (traffic reports bump it constantly).
    pub expected_balance_cents: Option<i64>,
    pub expected_commission_balance_cents: Option<i64>,
    pub commission_type: Option<i16>,
    /// Commission balance in yuan (parsed with integer math into exact `i64` cents).
    pub commission_balance: Option<Value>,
    pub invite_user_email: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub remarks: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub speed_limit: Option<Option<i32>>,
    #[serde(default, deserialize_with = "double_option")]
    pub device_limit: Option<Option<i32>>,
}

#[derive(Debug, Clone, Default)]
pub struct NormalizedUserUpdate {
    pub id: i64,
    pub email: Option<String>,
    pub password_hash: Option<String>,
    pub transfer_enable: Option<i64>,
    pub expired_at: Option<Option<DateTime<Utc>>>,
    pub banned: Option<bool>,
    pub plan_id: Option<Option<i64>>,
    pub group_id: Option<Option<i64>>,
    pub commission_rate: Option<Option<i32>>,
    pub discount: Option<Option<i32>>,
    pub is_admin: Option<bool>,
    pub is_staff: Option<bool>,
    pub u: Option<i64>,
    pub d: Option<i64>,
    pub balance_cents: Option<i64>,
    /// Round-5 U2: CAS expectations carried into the UPDATE's WHERE
    /// clause; the service-level pre-check alone was check-then-act.
    pub expected_balance_cents: Option<i64>,
    pub commission_type: Option<i16>,
    pub commission_balance_cents: Option<i64>,
    pub expected_commission_balance_cents: Option<i64>,
    pub invite_user_id: Option<Option<i64>>,
    pub remarks: Option<Option<String>>,
    pub speed_limit: Option<Option<i32>>,
    pub device_limit: Option<Option<i32>>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AdminUserGenerateRequest {
    pub email_prefix: Option<String>,
    pub email_suffix: String,
    pub password: Option<String>,
    pub plan_id: Option<i64>,
    pub expired_at: Option<i64>,
    pub generate_count: Option<u32>,
    #[serde(default)]
    pub download_csv: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GeneratedUserDto {
    pub email: String,
    pub password: String,
    pub expired_at: String,
    pub uuid: Uuid,
    pub created_at: String,
    pub subscribe_url: String,
}

#[derive(Debug, Clone)]
pub enum AdminUserGenerateOutcome {
    SingleCreated,
    BatchJson(Vec<GeneratedUserDto>),
    BatchCsv(String),
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AdminUserBulkScopeRequest {
    pub scope: Option<String>,
    #[serde(default)]
    pub user_ids: Vec<i64>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AdminUserSendMailRequest {
    pub subject: String,
    pub content: String,
    pub scope: Option<String>,
    #[serde(default)]
    pub user_ids: Vec<i64>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AdminSetInviteUserRequest {
    pub id: i64,
    pub invite_user_id: Option<i64>,
}

// =============================================================================
// Coupon & Gift Card DTOs
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AdminCouponQuery {
    pub current: Option<i64>,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminCouponDto {
    pub id: i64,
    pub code: String,
    pub name: String,
    #[serde(rename = "type")]
    pub coupon_type: i16,
    pub value: i64,
    pub show: bool,
    pub limit_use: Option<i32>,
    pub limit_use_with_user: Option<i32>,
    pub limit_plan_ids: Option<Vec<i64>>,
    pub limit_period: Option<Vec<String>>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub started_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub ended_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CouponGenerateRequest {
    pub id: Option<i64>,
    pub generate_count: Option<u32>,
    pub code: Option<String>,
    pub name: String,
    #[serde(rename = "type")]
    pub coupon_type: i16,
    pub value: i64,
    pub started_at: i64,
    pub ended_at: i64,
    pub limit_use: Option<i32>,
    pub limit_use_with_user: Option<i32>,
    pub limit_plan_ids: Option<Vec<i64>>,
    pub limit_period: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub enum CouponGenerateOutcome {
    Saved,
    BatchCsv(String),
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct CouponUpdateRequest {
    pub id: i64,
    pub show: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardTemplateQuery {
    #[serde(rename = "type")]
    pub card_type: Option<i16>,
    pub status: Option<i16>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardTemplateDto {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub card_type: i16,
    pub type_name: String,
    pub status: bool,
    pub conditions: Option<Value>,
    pub rewards: Value,
    pub limits: Option<Value>,
    pub special_config: Option<Value>,
    pub icon: Option<String>,
    pub background_image: Option<String>,
    pub theme_color: String,
    pub sort: i32,
    pub admin_id: i64,
    pub codes_count: i64,
    pub used_count: i64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct GiftCardTemplateCreateRequest {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub card_type: i16,
    pub status: Option<bool>,
    pub conditions: Option<Value>,
    pub rewards: Value,
    pub limits: Option<Value>,
    pub special_config: Option<Value>,
    pub icon: Option<String>,
    pub background_image: Option<String>,
    pub theme_color: Option<String>,
    pub sort: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GiftCardTemplateUpdateRequest {
    pub id: i64,
    pub name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(rename = "type")]
    pub card_type: Option<i16>,
    pub status: Option<bool>,
    #[serde(default, deserialize_with = "double_option")]
    pub conditions: Option<Option<Value>>,
    pub rewards: Option<Value>,
    #[serde(default, deserialize_with = "double_option")]
    pub limits: Option<Option<Value>>,
    #[serde(default, deserialize_with = "double_option")]
    pub special_config: Option<Option<Value>>,
    #[serde(default, deserialize_with = "double_option")]
    pub icon: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub background_image: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub theme_color: Option<Option<String>>,
    pub sort: Option<i32>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct GiftCardGenerateCodesRequest {
    pub template_id: i64,
    pub count: u32,
    pub prefix: Option<String>,
    pub expires_hours: Option<i64>,
    pub max_usage: Option<i32>,
    #[serde(default)]
    pub download_csv: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardBatchGeneratedDto {
    pub batch_id: String,
    pub count: usize,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum GiftCardGenerateCodesOutcome {
    Json(GiftCardBatchGeneratedDto),
    Csv(String),
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardCodeQuery {
    pub template_id: Option<i64>,
    pub batch_id: Option<String>,
    pub status: Option<i16>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardCodeDto {
    pub id: i64,
    pub template_id: i64,
    pub template_name: String,
    pub code: String,
    pub batch_id: Option<String>,
    pub status: i16,
    pub status_name: String,
    pub user_id: Option<i64>,
    pub user_email: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub used_at: Option<DateTime<Utc>>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub expires_at: Option<DateTime<Utc>>,
    pub usage_count: i32,
    pub max_usage: i32,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct GiftCardToggleCodeRequest {
    pub id: i64,
    pub action: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct GiftCardExportCodesQuery {
    pub batch_id: String,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GiftCardUpdateCodeRequest {
    pub id: i64,
    #[serde(default, deserialize_with = "double_option")]
    pub expires_at: Option<Option<i64>>,
    pub max_usage: Option<i32>,
    pub status: Option<i16>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardUsageQuery {
    pub template_id: Option<i64>,
    pub user_id: Option<i64>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardUsageDto {
    pub id: i64,
    pub code: String,
    pub template_name: String,
    pub user_email: String,
    pub invite_user_email: Option<String>,
    pub rewards_given: Value,
    pub invite_rewards: Option<Value>,
    pub multiplier_applied: f64,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardStatisticsQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardTotalStatsDto {
    pub templates_count: i64,
    pub active_templates_count: i64,
    pub codes_count: i64,
    pub used_codes_count: i64,
    pub usages_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardDailyUsageDto {
    pub date: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardTypeStatDto {
    pub template_name: String,
    pub type_name: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardStatisticsDto {
    pub total_stats: GiftCardTotalStatsDto,
    pub daily_usages: Vec<GiftCardDailyUsageDto>,
    pub type_stats: Vec<GiftCardTypeStatDto>,
}

// =============================================================================
// Ticket, Payment, Notice & Knowledge DTOs
// =============================================================================

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct AdminTicketQuery {
    pub id: Option<i64>,
    pub status: Option<i16>,
    #[serde(default)]
    pub reply_status: Vec<i16>,
    pub email: Option<String>,
    pub current: Option<i64>,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    #[serde(default, deserialize_with = "capped_filter")]
    pub filter: Vec<FilterItem>,
    #[serde(default, deserialize_with = "capped_sort")]
    pub sort: Vec<SortClause>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminTicketMessageDto {
    pub id: i64,
    pub user_id: i64,
    pub ticket_id: i64,
    pub message: String,
    pub is_me: bool,
    pub is_admin: bool,
    /// Directly uploaded images attached to this message.
    #[serde(default)]
    pub images: Vec<String>,
    /// Image-host URLs found in the message body that passed the
    /// allowlist (rendered as thumbnails; the body text is untouched).
    #[serde(default)]
    pub linked_images: Vec<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

/// T8: ticket lists embed only id+email, never the full user
/// DTO (which carries subscribe token/url).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminTicketUserBriefDto {
    pub id: i64,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminTicketItemDto {
    pub id: i64,
    pub user_id: i64,
    pub subject: String,
    pub level: i16,
    pub status: i16,
    pub reply_status: i16,
    pub last_reply_user_id: Option<i64>,
    pub user: Option<AdminTicketUserBriefDto>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminTicketDetailDto {
    pub id: i64,
    pub user_id: i64,
    pub subject: String,
    pub level: i16,
    pub status: i16,
    pub reply_status: i16,
    pub last_reply_user_id: Option<i64>,
    pub user: Option<AdminTicketUserBriefDto>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
    pub messages: Vec<AdminTicketMessageDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminTicketPageDto {
    pub data: Vec<AdminTicketItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AdminTicketReplyRequest {
    pub id: i64,
    pub message: String,
    /// Relative `/uploads/ticket/...` URLs from `POST /ticket/upload`
    /// to attach to this reply (at most 5, each verified to exist on
    /// disk by the handler). Empty for text-only replies.
    #[serde(default)]
    pub images: Vec<String>,
}

/// Outcome of an admin ticket reply. The reply itself is always saved;
/// `mail_sent` reports the owner notification mail only: `Some(true)`
/// sent, `Some(false)` attempted but failed (the failure is in
/// `v2_mail_log` and the server log), `None` no mail was attempted
/// (throttled — a reply mail was already sent for this ticket recently —
/// or the owner could not be loaded). The UI warns on `Some(false)` so
/// a failed notification is never silently reported as sent.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TicketReplyResultDto {
    pub mail_sent: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminPaymentDto {
    pub id: i64,
    pub uuid: String,
    pub payment: String,
    pub name: String,
    pub icon: Option<String>,
    pub config: Value,
    pub notify_domain: Option<String>,
    pub notify_url: String,
    pub handling_fee_fixed: Option<i64>,
    pub handling_fee_percent: Option<f64>,
    /// Round-25 (`round25_payment_fee_exact`): exact stored
    /// bps (unclamped) so the admin form displays/carries
    /// the true value instead of a clamped percent.
    pub handling_fee_percent_bps: Option<i32>,
    pub enable: bool,
    pub sort: Option<i32>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PaymentFormRequest {
    pub payment: String,
    pub id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentFormFieldDto {
    #[serde(rename = "type")]
    pub field_type: String,
    pub label: String,
    pub placeholder: String,
    pub description: String,
    pub value: Value,
    pub options: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PaymentSaveRequest {
    pub id: Option<i64>,
    pub name: String,
    pub icon: Option<String>,
    pub payment: String,
    pub config: Value,
    pub notify_domain: Option<String>,
    pub handling_fee_fixed: Option<i64>,
    /// Handling fee percent (0..=100, converted to `handling_fee_percent_bps: i32` via integer math).
    pub handling_fee_percent: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminNoticeDto {
    pub id: i64,
    pub sort: Option<i32>,
    pub title: String,
    pub content: String,
    pub show: bool,
    pub img_url: Option<String>,
    pub tags: Vec<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct NoticeSaveRequest {
    pub id: Option<i64>,
    pub title: String,
    pub content: String,
    pub img_url: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub show: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct KnowledgeFetchQuery {
    pub id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AdminKnowledgeDto {
    pub id: i64,
    pub language: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub sort: Option<i32>,
    pub show: bool,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct KnowledgeSaveRequest {
    pub id: Option<i64>,
    pub language: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub show: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clawback_balance_math_never_negative_and_offsets_debt() {
        // Balance covers deduction; restore lands in balance.
        assert_eq!(
            clawback_balance_math(1000, 0, 400, 100).unwrap(),
            (700, 0, 400, 0, 100)
        );
        // Shortfall becomes debt; balance floors at zero.
        assert_eq!(
            clawback_balance_math(300, 0, 1000, 0).unwrap(),
            (0, 700, 300, 700, 0)
        );
        // Restore offsets existing debt first.
        assert_eq!(
            clawback_balance_math(0, 500, 0, 800).unwrap(),
            (300, 0, 0, 0, 300)
        );
        // Deduct then restore in one clawback (top-up + balance part).
        assert_eq!(
            clawback_balance_math(200, 100, 500, 250).unwrap(),
            (0, 150, 200, 300, 0)
        );
        assert!(clawback_balance_math(0, i64::MAX, 1, 0).is_err());
        assert!(clawback_balance_math(i64::MAX, 0, 0, 1).is_err());
        assert_eq!(
            clawback_balance_math(0, i64::MAX, i64::MAX, i64::MAX).unwrap(),
            (0, i64::MAX, 0, i64::MAX, 0)
        );
    }

    /// F-22: `per_page` is clamped to 1..=200 and huge totals cannot overflow
    /// the `last_page` computation.
    #[test]
    fn paginated_data_clamps_per_page_and_survives_huge_totals() {
        let page: PaginatedData<i32> = PaginatedData::new(100, 1, 10_000, vec![1, 2]);
        assert_eq!(page.per_page, 200, "unbounded page_size must be clamped");
        assert_eq!(page.last_page, 1);

        let page: PaginatedData<i32> = PaginatedData::new(95, 1, 10, vec![]);
        assert_eq!(page.last_page, 10);

        let page: PaginatedData<i32> = PaginatedData::new(i64::MAX, 1, 200, vec![]);
        assert_eq!(page.last_page, 46_116_860_184_273_880);
        assert!(
            page.last_page > 0,
            "huge totals must not overflow last_page"
        );

        let page: PaginatedData<i32> = PaginatedData::new(0, 0, 0, vec![]);
        assert_eq!(page.per_page, 1);
        assert_eq!(page.current_page, 1);
        assert_eq!(page.last_page, 1);
    }

    /// Manual log cleanup ranges: cutoffs are exact day boundaries, and
    /// `All` has no cutoff (every row is in range).
    #[test]
    fn log_cleanup_range_cutoffs_are_exact_day_boundaries() {
        use chrono::Duration;
        let now = Utc::now();
        assert_eq!(
            LogCleanupRange::Keep7d.cutoff(now),
            Some(now - Duration::days(7))
        );
        assert_eq!(
            LogCleanupRange::Keep30d.cutoff(now),
            Some(now - Duration::days(30))
        );
        assert_eq!(
            LogCleanupRange::Keep90d.cutoff(now),
            Some(now - Duration::days(90))
        );
        assert_eq!(LogCleanupRange::All.cutoff(now), None);
    }

    /// The range wire format is the short `"7d" / "30d" / "90d" / "all"`
    /// strings the admin confirm dialog sends; anything else is rejected
    /// rather than silently mapping to a different range.
    #[test]
    fn log_cleanup_range_deserializes_only_known_values() {
        assert_eq!(
            serde_json::from_str::<LogCleanupRange>(r#""7d""#).unwrap(),
            LogCleanupRange::Keep7d
        );
        assert_eq!(
            serde_json::from_str::<LogCleanupRange>(r#""30d""#).unwrap(),
            LogCleanupRange::Keep30d
        );
        assert_eq!(
            serde_json::from_str::<LogCleanupRange>(r#""90d""#).unwrap(),
            LogCleanupRange::Keep90d
        );
        assert_eq!(
            serde_json::from_str::<LogCleanupRange>(r#""all""#).unwrap(),
            LogCleanupRange::All
        );
        assert!(serde_json::from_str::<LogCleanupRange>(r#""365d""#).is_err());
        assert!(serde_json::from_str::<LogCleanupRange>(r#""""#).is_err());
    }

    /// `dry_run` defaults to false so a request that omits it can never
    /// accidentally become a preview — and a preview request never deletes.
    #[test]
    fn log_cleanup_request_dry_run_defaults_to_false() {
        let req: LogCleanupRequest = serde_json::from_str(r#"{"range":"30d"}"#).unwrap();
        assert!(!req.dry_run);
        let req: LogCleanupRequest =
            serde_json::from_str(r#"{"range":"all","dry_run":true}"#).unwrap();
        assert!(req.dry_run);
    }

    /// Explicit JSON null unbinds the node: `{"machine_id": null}` must
    /// deserialize to `Some(None)` (clear), distinct from an absent key
    /// (`None`, leave unchanged). A bare `0` is also treated as clear by
    /// the service layer, but the wire contract is null.
    #[test]
    fn quick_update_machine_id_null_means_unbind() {
        let req: ServerQuickUpdateRequest =
            serde_json::from_str(r#"{"id": 11, "machine_id": null}"#).unwrap();
        assert_eq!(req.machine_id, Some(None));
        let req: ServerQuickUpdateRequest = serde_json::from_str(r#"{"id": 11}"#).unwrap();
        assert_eq!(req.machine_id, None);
        let req: ServerQuickUpdateRequest =
            serde_json::from_str(r#"{"id": 11, "machine_id": 1}"#).unwrap();
        assert_eq!(req.machine_id, Some(Some(1)));
    }
    #[test]
    fn user_update_expired_at_null_means_lifetime() {
        let req: AdminUserUpdateRequest =
            serde_json::from_str(r#"{"id": 1, "expired_at": null}"#).unwrap();
        assert_eq!(req.expired_at, Some(None));
        let req: AdminUserUpdateRequest = serde_json::from_str(r#"{"id": 1}"#).unwrap();
        assert_eq!(req.expired_at, None);
    }

    #[test]
    fn user_update_speed_device_limit_null_means_unlimited() {
        // Empty in the admin form sends explicit null = clear to unlimited.
        let req: AdminUserUpdateRequest =
            serde_json::from_str(r#"{"id": 1, "speed_limit": null, "device_limit": null}"#)
                .unwrap();
        assert_eq!(req.speed_limit, Some(None));
        assert_eq!(req.device_limit, Some(None));
        let req: AdminUserUpdateRequest =
            serde_json::from_str(r#"{"id": 1, "speed_limit": 1000, "device_limit": 99}"#).unwrap();
        assert_eq!(req.speed_limit, Some(Some(1000)));
        assert_eq!(req.device_limit, Some(Some(99)));
        // Absent = leave unchanged.
        let req: AdminUserUpdateRequest = serde_json::from_str(r#"{"id": 1}"#).unwrap();
        assert_eq!(req.speed_limit, None);
        assert_eq!(req.device_limit, None);
    }

    #[test]
    fn gift_template_null_clears_round4_t8() {
        let req: GiftCardTemplateUpdateRequest = serde_json::from_str(
            r#"{"id":1,"description":null,"conditions":null,"limits":null,"special_config":null,"icon":null,"background_image":null,"theme_color":null}"#,
        ).unwrap();
        assert_eq!(req.description, Some(None));
        assert_eq!(req.conditions, Some(None));
        assert_eq!(req.limits, Some(None));
        assert_eq!(req.special_config, Some(None));
        assert_eq!(req.icon, Some(None));
        assert_eq!(req.theme_color, Some(None));
        let req: GiftCardTemplateUpdateRequest = serde_json::from_str(r#"{"id":1}"#).unwrap();
        assert_eq!(req.description, None);
        assert_eq!(req.theme_color, None);
        let req: GiftCardUpdateCodeRequest =
            serde_json::from_str(r#"{"id":1,"expires_at":null}"#).unwrap();
        assert_eq!(req.expires_at, Some(None));
        // deny_unknown_fields on write DTOs
        assert!(
            serde_json::from_str::<GiftCardTemplateUpdateRequest>(r#"{"id":1,"conditons":null}"#)
                .is_err()
        );
    }
}
