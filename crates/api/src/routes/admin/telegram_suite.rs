//! Telegram Suite admin API (sidebar "Telegram 套件" page).
//!
//! Endpoints: config get/save (42 items), backup/restore, dashboard
//! stats, delivery/audit/checkin/jackpot/broadcast/report lists, and
//! public Bot command sync. All handlers go through the suite service
//! (built from the TelegramService's pool/transport); when the suite
//! migration has not run yet the service is absent and every endpoint
//! returns 503 instead of half-working.
//!
//! All POST mutations are recorded in `v2_admin_audit_log` automatically
//! by the admin audit middleware
//! (`admin_secure_path_and_audit_middleware`).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::{AppError, AppResult};
use xboard_core::services::admin::dto::{LogCleanupRange, LogCleanupRequest, LogCleanupResultDto};
use xboard_core::services::telegram_suite::config::{
    CONFIG_DEFS, ConfigKind, MAX_CHAT_CLEANUP_DELAY_SECS, TelegramSuiteConfig, load_config,
    save_config, validate_restore,
};
use xboard_core::services::telegram_suite::engagement;
use xboard_core::services::telegram_suite::service::{TelegramSuiteService, cst_now};
use xboard_core::services::telegram_suite::store::{
    AuditRow, BroadcastRow, CheckinRow, DeliveryRow, JackpotRow, ReportRow, TelegramSuiteLogKind,
    audit_list, broadcast_list, checkin_list, delivery_by_key, delivery_counts, delivery_list,
    jackpot_list, report_list,
};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

fn suite(state: &AppState) -> AppResult<Arc<TelegramSuiteService>> {
    match state.telegram_service()?.suite_service() {
        Some(svc) => Ok(svc),
        None => Err(AppError::business(
            503,
            503,
            "Telegram 套件尚未安装：请先在测试机上运行 20261208000006_telegram_suite 迁移。",
        )),
    }
}

fn page_params(current: Option<i64>, page_size: Option<i64>) -> (i64, i64, i64) {
    let current = current.unwrap_or(1).max(1);
    let size = page_size.unwrap_or(20).clamp(1, 100);
    (current, size, (current - 1).saturating_mul(size))
}

#[test]
fn telegram_suite_page_offset_respects_bounds() {
    assert_eq!(page_params(None, None), (1, 20, 0));
    assert_eq!(page_params(Some(-1), Some(0)), (1, 1, 0));
    assert_eq!(page_params(Some(3), Some(101)), (3, 100, 200));
    assert_eq!(page_params(Some(7), Some(25)), (7, 25, 150));
    assert_eq!(
        page_params(Some(i64::MAX), Some(1)),
        (i64::MAX, 1, i64::MAX - 1)
    );
    assert_eq!(page_params(Some(i64::MAX), None), (i64::MAX, 20, i64::MAX));
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteConfigItemDto {
    pub key: String,
    pub kind: ConfigKind,
    pub label: String,
    pub description: String,
    pub value: Value,
    pub default: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteConfigDto {
    pub items: Vec<TelegramSuiteConfigItemDto>,
    pub values: TelegramSuiteConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteConfigSaveRequest {
    pub values: serde_json::Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteConfigSaveDto {
    pub saved: Vec<String>,
    pub values: TelegramSuiteConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteRestoreRequest {
    pub json: Value,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteRestoreDto {
    pub applied: bool,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteDeliveryStatusCount {
    pub status: String,
    pub count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteDashboardDto {
    pub delivery_by_status: Vec<TelegramSuiteDeliveryStatusCount>,
    pub checkins_today: i64,
    pub bound_users: i64,
    pub latest_jackpot: Option<JackpotRow>,
    pub latest_broadcast: Option<BroadcastRow>,
    pub latest_report: Option<ReportRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PageDto<T> {
    pub list: Vec<T>,
    pub total: i64,
    pub current: i64,
    pub page_size: i64,
}

impl<T> PageDto<T> {
    fn new(list: Vec<T>, total: i64, current: i64, page_size: i64) -> Self {
        Self {
            list,
            total,
            current,
            page_size,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteListQuery {
    pub current: Option<i64>,
    pub page_size: Option<i64>,
    pub status: Option<String>,
    pub kind: Option<String>,
    pub action: Option<String>,
    pub user_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteSyncDto {
    pub synced: bool,
}

/// R-L3/S-L2 backfill: replay the settled-ranks run of a missed 00:05
/// date. `date` is the CST date of the run that should have happened
/// (e.g. the Monday whose run never executed); omitted it defaults to
/// yesterday. The replay draws the jackpot for the just-ended period
/// (idempotent — an already-drawn period is skipped), then pushes the
/// boards and personal summaries for that date's settled period. Keys
/// already set are skipped, so replaying a date that did push is a
/// no-op rather than a duplicate send.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TelegramSuiteRepushRanksRequest {
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteRepushRanksDto {
    /// The 00:05 run date that was replayed (CST, `YYYY-MM-DD`).
    pub date: String,
    /// Periods due on that run date (`day` always, plus `week` on
    /// Monday / `month` on the 1st).
    pub periods: Vec<String>,
    /// Jackpot winner user id, when the configured cycle was due and a
    /// draw happened for the settled period.
    pub jackpot_winner: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct TelegramSuiteCleanupRequest {
    /// Which log table to clean: delivery / audit / checkin / jackpot /
    /// broadcast / report. The kind maps to a fixed table name server-side
    /// and can never address the kv payload table or the chat-cleanup queue.
    pub kind: TelegramSuiteLogKind,
    /// Keep rows from the last 7/30/90 days, or delete all rows.
    pub range: LogCleanupRange,
    /// `true` only counts the matching rows (preview in the confirm dialog).
    #[serde(default)]
    pub dry_run: bool,
    /// Custom cutoff (RFC 3339 UTC); when set it overrides `range`.
    #[serde(default)]
    pub before: Option<DateTime<Utc>>,
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Telegram Suite configuration (42 items)", body = ApiEnvelope<TelegramSuiteConfigDto>)
    )
)]
pub async fn telegram_suite_config_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteConfigDto>>> {
    let svc = suite(&state)?;
    let cfg = svc.config().await;
    let values = cfg.to_map();
    let items = CONFIG_DEFS
        .iter()
        .map(|def| TelegramSuiteConfigItemDto {
            key: def.key.to_string(),
            kind: def.kind,
            label: def.label.to_string(),
            description: def.description.to_string(),
            value: values.get(def.key).cloned().unwrap_or(Value::Null),
            default: xboard_core::services::telegram_suite::config::default_value(def.key),
        })
        .collect();
    Ok(ApiEnvelope::success(TelegramSuiteConfigDto {
        items,
        values: cfg,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteConfigSaveRequest,
    responses(
        (status = 200, description = "Saved configuration", body = ApiEnvelope<TelegramSuiteConfigSaveDto>)
    )
)]
pub async fn telegram_suite_config_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TelegramSuiteConfigSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteConfigSaveDto>>> {
    let svc = suite(&state)?;
    // Over-cap cleanup delay is rejected with the reason (Bot API can
    // only delete messages sent within 48 hours) instead of silently
    // skipped like other invalid values: the admin must pick a delay
    // that can actually be deleted.
    if let Some(delay) = req.values.get("chat_cleanup_delay_seconds")
        && let Some(n) = delay.as_f64()
        && n > MAX_CHAT_CLEANUP_DELAY_SECS as f64
    {
        return Err(AppError::validation(format!(
            "对话清理延时不能超过 {MAX_CHAT_CLEANUP_DELAY_SECS} 秒（47 小时）：Bot API 只能删除 48 小时内发送的消息，超期消息删不掉"
        ))
        .into());
    }
    let saved = save_config(&svc.settings, &req.values).await?;
    let values = load_config(&svc.settings).await;
    Ok(ApiEnvelope::success(TelegramSuiteConfigSaveDto {
        saved,
        values,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/backup",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Config backup JSON", body = ApiEnvelope<Value>)
    )
)]
pub async fn telegram_suite_backup_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let svc = suite(&state)?;
    let cfg = svc.config().await;
    Ok(ApiEnvelope::success(json!({
        "format": "telegram_suite_config_v1",
        "created_at": xboard_core::services::telegram_suite::store::now_unix(),
        "values": cfg.to_map(),
    })))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/restore",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteRestoreRequest,
    responses(
        (status = 200, description = "Restore preview or applied result", body = ApiEnvelope<TelegramSuiteRestoreDto>)
    )
)]
pub async fn telegram_suite_restore_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TelegramSuiteRestoreRequest>,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteRestoreDto>>> {
    let svc = suite(&state)?;
    let validated = validate_restore(&req.json).map_err(AppError::validation)?;
    let current = svc.config().await.to_map();
    let changes: Vec<String> = validated
        .iter()
        .filter_map(|(k, v)| {
            let old = current.get(k);
            if old == Some(v) {
                return None;
            }
            let old_s = old
                .map(|o| match o {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_else(|| "（未设置）".to_string());
            let new_s = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            Some(format!("{k}：{old_s} → {new_s}"))
        })
        .collect();
    if !req.confirm {
        return Ok(ApiEnvelope::success(TelegramSuiteRestoreDto {
            applied: false,
            changes,
        }));
    }
    if changes.is_empty() {
        return Ok(ApiEnvelope::success(TelegramSuiteRestoreDto {
            applied: true,
            changes,
        }));
    }
    let saved = save_config(&svc.settings, &validated).await?;
    let applied_changes: Vec<String> = changes
        .into_iter()
        .filter(|line| {
            let key = line.split('：').next().unwrap_or("");
            saved.iter().any(|s| s == key)
        })
        .collect();
    Ok(ApiEnvelope::success(TelegramSuiteRestoreDto {
        applied: true,
        changes: applied_changes,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/dashboard",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Telegram Suite dashboard statistics", body = ApiEnvelope<TelegramSuiteDashboardDto>)
    )
)]
pub async fn telegram_suite_dashboard(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteDashboardDto>>> {
    let svc = suite(&state)?;
    let pool = &svc.pool;
    let delivery_by_status = delivery_counts(pool)
        .await?
        .into_iter()
        .map(|(status, count)| TelegramSuiteDeliveryStatusCount { status, count })
        .collect();
    let today = xboard_core::services::telegram_suite::service::cst_today_string();
    let checkins_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin WHERE checkin_date = $1",
    )
    .bind(&today)
    .fetch_one(pool)
    .await
    .map_err(AppError::from)?;
    let bound_users = xboard_core::services::telegram_suite::store::count_bound_users(pool).await?;
    let latest_jackpot = jackpot_list(pool, 1, 0).await?.0.into_iter().next();
    let latest_broadcast =
        xboard_core::services::telegram_suite::store::broadcast_latest(pool).await?;
    let latest_report = report_list(pool, 1, 0).await?.0.into_iter().next();
    Ok(ApiEnvelope::success(TelegramSuiteDashboardDto {
        delivery_by_status,
        checkins_today,
        bound_users,
        latest_jackpot,
        latest_broadcast,
        latest_report,
    }))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/delivery",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("status" = Option<String>, Query, description = "Filter by delivery status"),
        ("kind" = Option<String>, Query, description = "Filter by delivery kind")
    ),
    responses(
        (status = 200, description = "Paginated delivery outbox", body = ApiEnvelope<PageDto<DeliveryRow>>)
    )
)]
pub async fn telegram_suite_delivery_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<DeliveryRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = delivery_list(
        &svc.pool,
        query.status.as_deref(),
        query.kind.as_deref(),
        size,
        offset,
    )
    .await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/delivery",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteListQuery,
    responses(
        (status = 200, description = "Paginated delivery outbox", body = ApiEnvelope<PageDto<DeliveryRow>>)
    )
)]
pub async fn telegram_suite_delivery_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<DeliveryRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = delivery_list(
        &svc.pool,
        query.status.as_deref(),
        query.kind.as_deref(),
        size,
        offset,
    )
    .await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/delivery/{key}",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("key" = String, Path, description = "Delivery dedupe key")
    ),
    responses(
        (status = 200, description = "Single delivery row by dedupe key", body = ApiEnvelope<Option<DeliveryRow>>)
    )
)]
pub async fn telegram_suite_delivery_by_key(
    State(state): State<AppState>,
    Path((_secure_path, key)): Path<(String, String)>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Option<DeliveryRow>>>> {
    let svc = suite(&state)?;
    let row = delivery_by_key(&svc.pool, &key).await?;
    Ok(ApiEnvelope::success(row))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/audit",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("action" = Option<String>, Query, description = "Filter by action"),
        ("user_id" = Option<i64>, Query, description = "Filter by target user id")
    ),
    responses(
        (status = 200, description = "Paginated suite audit log", body = ApiEnvelope<PageDto<AuditRow>>)
    )
)]
pub async fn telegram_suite_audit_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<AuditRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = audit_list(
        &svc.pool,
        query.action.as_deref(),
        query.user_id,
        size,
        offset,
    )
    .await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/audit",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteListQuery,
    responses(
        (status = 200, description = "Paginated suite audit log", body = ApiEnvelope<PageDto<AuditRow>>)
    )
)]
pub async fn telegram_suite_audit_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<AuditRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = audit_list(
        &svc.pool,
        query.action.as_deref(),
        query.user_id,
        size,
        offset,
    )
    .await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/checkins",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("user_id" = Option<i64>, Query, description = "Filter by user id")
    ),
    responses(
        (status = 200, description = "Paginated check-in records", body = ApiEnvelope<PageDto<CheckinRow>>)
    )
)]
pub async fn telegram_suite_checkins_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<CheckinRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = checkin_list(&svc.pool, query.user_id, size, offset).await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/jackpots",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)")
    ),
    responses(
        (status = 200, description = "Paginated jackpot draws", body = ApiEnvelope<PageDto<JackpotRow>>)
    )
)]
pub async fn telegram_suite_jackpots_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<JackpotRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = jackpot_list(&svc.pool, size, offset).await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/broadcasts",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)")
    ),
    responses(
        (status = 200, description = "Paginated broadcasts", body = ApiEnvelope<PageDto<BroadcastRow>>)
    )
)]
pub async fn telegram_suite_broadcasts_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<BroadcastRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = broadcast_list(&svc.pool, size, offset).await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/telegram-suite/reports",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)")
    ),
    responses(
        (status = 200, description = "Paginated archived reports", body = ApiEnvelope<PageDto<ReportRow>>)
    )
)]
pub async fn telegram_suite_reports_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TelegramSuiteListQuery>,
) -> ApiResult<Json<ApiEnvelope<PageDto<ReportRow>>>> {
    let svc = suite(&state)?;
    let (current, size, offset) = page_params(query.current, query.page_size);
    let (list, total) = report_list(&svc.pool, size, offset).await?;
    Ok(ApiEnvelope::success(PageDto::new(
        list, total, current, size,
    )))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/sync-commands",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Public Bot command list sync result", body = ApiEnvelope<TelegramSuiteSyncDto>)
    )
)]
pub async fn telegram_suite_sync_commands(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteSyncDto>>> {
    let svc = suite(&state)?;
    svc.sync_public_commands().await?;
    Ok(ApiEnvelope::success(TelegramSuiteSyncDto { synced: true }))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/cleanup",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete Telegram Suite log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn telegram_suite_cleanup(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<TelegramSuiteCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let svc = suite(&state)?;
    let core_req = LogCleanupRequest {
        range: req.range,
        dry_run: req.dry_run,
        before: req.before,
    };
    let result = svc.cleanup_logs(req.kind, &core_req).await?;
    Ok(ApiEnvelope::success(result))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/telegram-suite/repush-ranks",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = TelegramSuiteRepushRanksRequest,
    responses(
        (status = 200, description = "Replayed settled-ranks run result", body = ApiEnvelope<TelegramSuiteRepushRanksDto>)
    )
)]
pub async fn telegram_suite_repush_ranks(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<TelegramSuiteRepushRanksRequest>,
) -> ApiResult<Json<ApiEnvelope<TelegramSuiteRepushRanksDto>>> {
    // Validate the requested date BEFORE acquiring the suite service,
    // so a malformed / out-of-window date is a 422 even when the suite
    // is not installed (and so the API tests can pin the bound without
    // a live suite).
    let today = cst_now().date_naive();
    let date = match req.date {
        Some(raw) => NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
            .map_err(|_| AppError::validation("date 必须是 YYYY-MM-DD 格式，例如 2026-12-07"))?,
        // No date given: replay the most recent 00:05 run (last night).
        None => today - chrono::Duration::days(1),
    };
    if date > today {
        return Err(AppError::validation("date 不能是未来的日期").into());
    }
    // V-L3: no open-ended backfill — a mistyped year (e.g. 2025-12-07)
    // would otherwise draw (and credit) a jackpot for a long-settled
    // period. Replays are for a recently missed 00:05 run, so anything
    // older than 31 days is rejected; the replayed date is already
    // recorded in the admin audit log by the secure-path middleware
    // (`admin_secure_path_and_audit_middleware` logs every POST body).
    if date < today - chrono::Duration::days(31) {
        return Err(AppError::validation("date 距今天超过 31 天，无法回放").into());
    }
    let svc = suite(&state)?;
    let outcome = engagement::run_settled_ranks_for_date(&svc, date).await?;
    Ok(ApiEnvelope::success(TelegramSuiteRepushRanksDto {
        date: date.format("%Y-%m-%d").to_string(),
        periods: outcome.periods,
        jackpot_winner: outcome.jackpot_winner,
    }))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(
            telegram_suite_config_get,
            telegram_suite_config_post
        ))
        .routes(routes!(
            telegram_suite_backup_get,
            telegram_suite_restore_post
        ))
        .routes(routes!(telegram_suite_dashboard))
        .routes(routes!(
            telegram_suite_delivery_get,
            telegram_suite_delivery_post
        ))
        .routes(routes!(telegram_suite_delivery_by_key))
        .routes(routes!(telegram_suite_audit_get, telegram_suite_audit_post))
        .routes(routes!(telegram_suite_checkins_get))
        .routes(routes!(telegram_suite_jackpots_get))
        .routes(routes!(telegram_suite_broadcasts_get))
        .routes(routes!(telegram_suite_reports_get))
        .routes(routes!(telegram_suite_sync_commands))
        .routes(routes!(telegram_suite_repush_ranks))
        // NB: one handler per `routes!()` call — the macro folds every
        // handler in one call onto a single MethodRouter, so grouping two
        // POST handlers (different paths) panics with "Overlapping method
        // route" at router build time.
        .routes(routes!(telegram_suite_cleanup))
}
