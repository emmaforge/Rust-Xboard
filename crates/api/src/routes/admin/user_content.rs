use axum::Json;
use axum::extract::{Multipart, Path, Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::AppError;
use xboard_core::services::admin::dto::{
    AdminNoticeDto, AdminSetInviteUserRequest, AdminTicketQuery, AdminTicketReplyRequest,
    AdminUserBulkScopeRequest, AdminUserDto, AdminUserGenerateOutcome, AdminUserGenerateRequest,
    AdminUserQuery, AdminUserSendMailRequest, AdminUserUpdateRequest, BatchDestroyUsersRequest,
    BatchSetBannedRequest, BatchUserResult, DestroyUserRequest, IdRequest, IdsRequest,
    KnowledgeFetchQuery, KnowledgeSaveRequest, LogCleanupRequest, LogCleanupResultDto,
    NoticeSaveRequest, PaginatedData, TicketReplyResultDto,
};
use xboard_core::services::statistical::{
    ServerRankItemDto, StatDashboardResponse, StatOrderQuery, StatOrderResponse,
    StatOverrideResponse, StatRankingQuery, StatRecordQuery, StatTrafficRankQuery,
    StatUserPageResponse, StatUserQuery, TrafficRankResponse,
};
use xboard_core::services::ticket::TicketImageUploadResponse;
use xboard_core::services::ticket_image::{TICKET_IMAGE_MAX_BYTES, validate_attached_urls};
use xboard_core::services::traffic_reset_admin::{
    ManualTrafficResetRequest, ManualTrafficResetResult, TrafficResetLogFilter,
    TrafficResetLogsResponse, TrafficResetStatsDto, UserTrafficResetHistoryResponse,
};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::TicketImageUploadRequest;
use crate::routes::admin::{OptionalFlexibleBody, SortIdsRequest, csv_attachment_response};
use crate::state::AppState;

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TrafficResetStatsQuery {
    pub days: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TrafficResetHistoryQuery {
    pub limit: Option<i64>,
}

// =============================================================================
// 1. User Management (`V2\Admin\UserController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/user/fetch",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated users list", body = ApiEnvelope<PaginatedData<AdminUserDto>>)
    )
)]
pub async fn user_fetch_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<AdminUserQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminUserDto>>>> {
    let page = state.admin_service()?.fetch_users(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/fetch",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserQuery,
    responses(
        (status = 200, description = "Paginated filtered & sorted users list", body = ApiEnvelope<PaginatedData<AdminUserDto>>)
    )
)]
pub async fn user_fetch_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<AdminUserQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminUserDto>>>> {
    let page = state.admin_service()?.fetch_users(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/user/getUserInfoById",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("id" = i64, Query, description = "Target user ID")
    ),
    responses(
        (status = 200, description = "User profile detail", body = ApiEnvelope<AdminUserDto>)
    )
)]
pub async fn user_get_by_id(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<AdminUserDto>>> {
    let user = state.admin_service()?.get_user_info_by_id(query.id).await?;
    Ok(ApiEnvelope::success(user))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/update",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserUpdateRequest,
    responses(
        (status = 200, description = "User updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminUserUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    // Load the old profile first so the Telegram Suite can notify the
    // user (and the old email) about what changed.
    let old = state
        .admin_service()?
        .get_user_info_by_id(req.id)
        .await
        .ok();
    let ok = state.admin_service()?.update_user(&req).await?;
    if ok && let Some(old) = old {
        let mut changes: Vec<String> = Vec::new();
        if let Some(e) = &req.email
            && e != &old.email
        {
            changes.push(format!("邮箱（{} → {}）", old.email, e));
        }
        if let Some(b) = req.banned
            && b != old.banned
        {
            let label = |v: bool| if v { "已封禁" } else { "未封禁" };
            changes.push(format!("封禁状态（{} → {}）", label(old.banned), label(b)));
        }
        if let Some(d) = &req.device_limit
            && *d != old.device_limit
        {
            let label = |v: Option<i32>| match v {
                Some(n) if n > 0 => format!("{n} 台"),
                _ => "不限制".to_string(),
            };
            changes.push(format!(
                "设备限制（{} → {}）",
                label(old.device_limit),
                label(*d)
            ));
        }
        if !changes.is_empty()
            && let Ok(tg) = state.telegram_service()
            && let Some(suite) = tg.suite_service()
        {
            let suite = suite.clone();
            let user_id = req.id;
            let old_email = Some(old.email.clone());
            tokio::spawn(async move {
                suite
                    .hook_admin_user_updated(user_id, old_email, changes)
                    .await;
            });
        }
    }
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/generate",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserGenerateRequest,
    responses(
        (status = 200, description = "JSON data is true for a single user or an array for a batch; CSV is a download attachment", content((ApiEnvelope<Value> = "application/json"), (String = "text/csv")))
    )
)]
pub async fn user_generate(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminUserGenerateRequest>,
) -> ApiResult<Response> {
    match state.admin_service()?.generate_users(&req).await? {
        AdminUserGenerateOutcome::SingleCreated => Ok(ApiEnvelope::success(true).into_response()),
        AdminUserGenerateOutcome::BatchJson(users) => {
            Ok(ApiEnvelope::success(users).into_response())
        }
        AdminUserGenerateOutcome::BatchCsv(csv) => {
            Ok(csv_attachment_response("generated_users.csv", csv))
        }
    }
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/dumpCSV",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserBulkScopeRequest,
    responses(
        (status = 200, description = "Exported users CSV attachment", body = String, content_type = "text/csv")
    )
)]
pub async fn user_dump_csv(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<AdminUserBulkScopeRequest>,
) -> ApiResult<Response> {
    let csv = state.admin_service()?.dump_users_csv(&req).await?;
    Ok(csv_attachment_response("users.csv", csv))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/sendMail",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserSendMailRequest,
    responses(
        (status = 200, description = "Number of emails dispatched", body = ApiEnvelope<Value>)
    )
)]
pub async fn user_send_mail(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminUserSendMailRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let sent = state.admin_service()?.send_mass_mail(&req).await?;
    Ok(ApiEnvelope::success(json!({ "sent": sent })))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/ban",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminUserBulkScopeRequest,
    responses(
        (status = 200, description = "Users banned", body = ApiEnvelope<Value>)
    )
)]
pub async fn user_ban(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<AdminUserBulkScopeRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let affected = state.admin_service()?.ban_users(&req).await?;
    Ok(ApiEnvelope::success(json!({ "affected": affected })))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/resetSecret",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "User UUID and subscription token reset", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_reset_secret(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.reset_user_secret(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/setInviteUser",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminSetInviteUserRequest,
    responses(
        (status = 200, description = "Inviter relationship updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_set_invite_user(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminSetInviteUserRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.set_invite_user(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/destroy",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = DestroyUserRequest,
    responses(
        (status = 200, description = "User and related records destroyed", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_destroy(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<DestroyUserRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .destroy_user(req.id, req.confirm_destroy)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 1b. Batch User Management (explicit id list; per-item outcomes)
// =============================================================================

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/batchSetBanned",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = BatchSetBannedRequest,
    responses(
        (status = 200, description = "Per-item ban/unban outcomes", body = ApiEnvelope<BatchUserResult>)
    )
)]
pub async fn user_batch_set_banned(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<BatchSetBannedRequest>,
) -> ApiResult<Json<ApiEnvelope<BatchUserResult>>> {
    let data = state.admin_service()?.batch_set_banned(&req).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/batchDestroy",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = BatchDestroyUsersRequest,
    responses(
        (status = 200, description = "Per-item destroy outcomes", body = ApiEnvelope<BatchUserResult>)
    )
)]
pub async fn user_batch_destroy(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<BatchDestroyUsersRequest>,
) -> ApiResult<Json<ApiEnvelope<BatchUserResult>>> {
    let data = state
        .admin_service()?
        .batch_destroy_users(&req.ids, req.confirm_destroy)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/batchResetSecret",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdsRequest,
    responses(
        (status = 200, description = "Per-item UUID/token reset outcomes", body = ApiEnvelope<BatchUserResult>)
    )
)]
pub async fn user_batch_reset_secret(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdsRequest>,
) -> ApiResult<Json<ApiEnvelope<BatchUserResult>>> {
    let data = state
        .admin_service()?
        .batch_reset_user_secrets(&req.ids)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/user/batchResetTraffic",
    tag = "AdminUser",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdsRequest,
    responses(
        (status = 200, description = "Per-item traffic reset outcomes", body = ApiEnvelope<BatchUserResult>)
    )
)]
pub async fn user_batch_reset_traffic(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdsRequest>,
) -> ApiResult<Json<ApiEnvelope<BatchUserResult>>> {
    let data = state
        .admin_service()?
        .batch_reset_user_traffic(&req.ids, admin.user().id)
        .await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// 2. Statistics & Dashboard (`V2\Admin\StatController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getOverride",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Legacy dashboard overview KPIs", body = ApiEnvelope<StatOverrideResponse>)
    )
)]
pub async fn stat_get_override(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<StatOverrideResponse>>> {
    let data = state.admin_service()?.stat_override().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getStats",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Dashboard KPI cards and day-over-day growth metrics", body = ApiEnvelope<StatDashboardResponse>)
    )
)]
pub async fn stat_get_stats(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<StatDashboardResponse>>> {
    let data = state.admin_service()?.stat_dashboard().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getServerLastRank",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Today top nodes traffic ranking", body = ApiEnvelope<Vec<ServerRankItemDto>>)
    )
)]
pub async fn stat_get_server_last_rank(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<ServerRankItemDto>>>> {
    let data = state.admin_service()?.stat_server_last_rank().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getServerYesterdayRank",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Yesterday top nodes traffic ranking", body = ApiEnvelope<Vec<ServerRankItemDto>>)
    )
)]
pub async fn stat_get_server_yesterday_rank(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<ServerRankItemDto>>>> {
    let data = state.admin_service()?.stat_server_yesterday_rank().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getOrder",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("start_date" = Option<String>, Query, description = "Range start date (YYYY-MM-DD, Shanghai)"),
        ("end_date" = Option<String>, Query, description = "Range end date (YYYY-MM-DD, Shanghai, inclusive)"),
        ("type" = Option<String>, Query, description = "Metric (paid_total, paid_count, commission_total, commission_count)")
    ),
    responses(
        (status = 200, description = "Order income & commission trend chart data", body = ApiEnvelope<StatOrderResponse>)
    )
)]
pub async fn stat_get_order(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<StatOrderQuery>,
) -> ApiResult<Json<ApiEnvelope<StatOrderResponse>>> {
    let data = state.admin_service()?.stat_order(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getStatUser",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("user_id" = i64, Query, description = "Target user ID"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated per-user daily traffic records", body = ApiEnvelope<StatUserPageResponse>)
    )
)]
pub async fn stat_get_stat_user_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<StatUserQuery>,
) -> ApiResult<Json<ApiEnvelope<StatUserPageResponse>>> {
    let data = state.admin_service()?.stat_user(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/stat/getStatUser",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = StatUserQuery,
    responses(
        (status = 200, description = "Paginated per-user daily traffic records", body = ApiEnvelope<StatUserPageResponse>)
    )
)]
pub async fn stat_get_stat_user_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(query): FlexibleBody<StatUserQuery>,
) -> ApiResult<Json<ApiEnvelope<StatUserPageResponse>>> {
    let data = state.admin_service()?.stat_user(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getRanking",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("type" = String, Query, description = "Ranking dimension (server_traffic_rank, user_consumption_rank, invite_rank)"),
        ("start_at" = Option<i64>, Query, description = "Range start Unix timestamp (UTC, inclusive)"),
        ("end_at" = Option<i64>, Query, description = "Range end Unix timestamp (UTC, exclusive)"),
        ("limit" = Option<i64>, Query, description = "Top N limit")
    ),
    responses(
        (status = 200, description = "Ranking records", body = ApiEnvelope<Value>)
    )
)]
pub async fn stat_get_ranking(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<StatRankingQuery>,
) -> ApiResult<Json<ApiEnvelope<Vec<Value>>>> {
    let data = state.admin_service()?.stat_ranking(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getStatRecord",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("type" = String, Query, description = "Metric type (paid_total, paid_count, commission_total, commission_count)"),
        ("start_time" = Option<i64>, Query, description = "Range start Unix timestamp"),
        ("end_time" = Option<i64>, Query, description = "Range end Unix timestamp")
    ),
    responses(
        (status = 200, description = "Daily chart series points", body = ApiEnvelope<Value>)
    )
)]
pub async fn stat_get_record(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<StatRecordQuery>,
) -> ApiResult<Json<ApiEnvelope<Vec<Value>>>> {
    let data = state.admin_service()?.stat_record(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/stat/getTrafficRank",
    tag = "AdminStat",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("type" = Option<String>, Query, description = "Dimension (node or user)"),
        ("start_time" = Option<i64>, Query, description = "Range start Unix timestamp"),
        ("end_time" = Option<i64>, Query, description = "Range end Unix timestamp"),
        ("limit" = Option<i64>, Query, description = "Top N limit")
    ),
    responses(
        (status = 200, description = "Traffic ranking with previous-period change percentage", body = ApiEnvelope<TrafficRankResponse>)
    )
)]
pub async fn stat_get_traffic_rank(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<StatTrafficRankQuery>,
) -> ApiResult<Json<ApiEnvelope<TrafficRankResponse>>> {
    let data = state.admin_service()?.stat_traffic_rank(&query).await?;
    Ok(ApiEnvelope::success(data))
}

// =============================================================================
// 3. Notices (`V2\Admin\NoticeController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/notice/fetch",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "All notices list", body = ApiEnvelope<Vec<AdminNoticeDto>>)
    )
)]
pub async fn notice_fetch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<AdminNoticeDto>>>> {
    let list = state.admin_service()?.list_notices().await?;
    Ok(ApiEnvelope::success(list))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/notice/save",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = NoticeSaveRequest,
    responses(
        (status = 200, description = "Notice created or updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn notice_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<NoticeSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_notice(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/notice/update",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = NoticeSaveRequest,
    responses(
        (status = 200, description = "Notice updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn notice_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<NoticeSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_notice(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/notice/drop",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Notice deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn notice_drop(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.drop_notice(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/notice/show",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Notice visibility toggled", body = ApiEnvelope<bool>)
    )
)]
pub async fn notice_show(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.toggle_notice_show(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/notice/sort",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SortIdsRequest,
    responses(
        (status = 200, description = "Notice sort order saved", body = ApiEnvelope<u64>)
    )
)]
pub async fn notice_sort(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SortIdsRequest>,
) -> ApiResult<Json<ApiEnvelope<u64>>> {
    let affected = state.admin_service()?.sort_notices(&req.ids).await?;
    Ok(ApiEnvelope::success(affected))
}

// =============================================================================
// 4. Knowledge Base (`V2\Admin\KnowledgeController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/knowledge/fetch",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("id" = Option<i64>, Query, description = "Optional single article ID")
    ),
    responses(
        (status = 200, description = "Knowledge articles list or single article detail", body = ApiEnvelope<Value>)
    )
)]
pub async fn knowledge_fetch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<KnowledgeFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.fetch_knowledge(query.id).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/knowledge/getCategory",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Distinct knowledge article categories", body = ApiEnvelope<Vec<String>>)
    )
)]
pub async fn knowledge_get_category(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<String>>>> {
    let cats = state.admin_service()?.list_knowledge_categories().await?;
    Ok(ApiEnvelope::success(cats))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/knowledge/save",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = KnowledgeSaveRequest,
    responses(
        (status = 200, description = "Knowledge article saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn knowledge_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<KnowledgeSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_knowledge(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/knowledge/show",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Knowledge visibility toggled", body = ApiEnvelope<bool>)
    )
)]
pub async fn knowledge_show(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.toggle_knowledge_show(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/knowledge/drop",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Knowledge article deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn knowledge_drop(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.drop_knowledge(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/knowledge/sort",
    tag = "AdminContent",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SortIdsRequest,
    responses(
        (status = 200, description = "Knowledge sort order saved", body = ApiEnvelope<u64>)
    )
)]
pub async fn knowledge_sort(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SortIdsRequest>,
) -> ApiResult<Json<ApiEnvelope<u64>>> {
    let affected = state.admin_service()?.sort_knowledge(&req.ids).await?;
    Ok(ApiEnvelope::success(affected))
}

// =============================================================================
// 5. Tickets (`V2\Admin\TicketController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/ticket/fetch",
    tag = "AdminTicket",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("id" = Option<i64>, Query, description = "Single ticket ID for detail view"),
        ("status" = Option<i16>, Query, description = "Ticket status (0=open, 1=closed)"),
        ("email" = Option<String>, Query, description = "Filter by user email"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated tickets list or single ticket detail with messages", body = ApiEnvelope<Value>)
    )
)]
pub async fn ticket_fetch_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<AdminTicketQuery>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.fetch_tickets(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/ticket/fetch",
    tag = "AdminTicket",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminTicketQuery,
    responses(
        (status = 200, description = "Paginated tickets list or single ticket detail with messages", body = ApiEnvelope<Value>)
    )
)]
pub async fn ticket_fetch_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<AdminTicketQuery>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.fetch_tickets(&query).await?;
    Ok(ApiEnvelope::success(data))
}

/// `POST /api/v2/{secure_path}/ticket/upload` — Upload one image for a
/// support ticket reply (admin). Same pipeline as the user endpoint:
/// multipart field `file`, PNG/JPEG/GIF/WebP, at most 5 MiB before
/// compression, server-side compression + random name under
/// `/uploads/ticket/`. Admin-only; gated by the global
/// `ticket_image_upload_enable` setting (default true); disabled → 403.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/ticket/upload",
    tag = "AdminTicket",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body(content = TicketImageUploadRequest, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Image uploaded", body = ApiEnvelope<TicketImageUploadResponse>),
        (status = 400, description = "Invalid image (type, size, or compression failed)"),
        (status = 403, description = "Ticket image upload is disabled")
    )
)]
pub async fn admin_ticket_upload_image(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    mut multipart: Multipart,
) -> ApiResult<Json<ApiEnvelope<TicketImageUploadResponse>>> {
    if !state.admin_service()?.ticket_image_upload_enabled().await? {
        return Err(AppError::business(403, 403, "工单图片上传已关闭").into());
    }
    let mut data: Option<Vec<u8>> = None;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::validation(format!("读取上传文件失败: {e}")))?
    {
        if field.name() != Some("file") {
            continue;
        }
        if data.is_some() {
            return Err(AppError::validation("一次只能上传一张图片").into());
        }
        // Stream with an early cap: never buffer an unbounded upload.
        let mut bytes = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| AppError::validation(format!("读取上传文件失败: {e}")))?
        {
            if bytes.len() + chunk.len() > TICKET_IMAGE_MAX_BYTES {
                return Err(AppError::validation("图片大小不能超过 5 MB").into());
            }
            bytes.extend_from_slice(&chunk);
        }
        data = Some(bytes);
    }
    let Some(data) = data else {
        return Err(AppError::validation("未收到图片文件（multipart 字段 `file`）").into());
    };
    // Validates (size + magic bytes), compresses and stores in one step;
    // any failure rejects the upload and nothing is stored.
    let (url, size) = xboard_core::services::ticket_image::store_ticket_image_owned(
        &state.static_dirs.uploads_dir,
        &data,
        Some(admin.user().id),
    )
    .await?;
    Ok(ApiEnvelope::success(TicketImageUploadResponse {
        url,
        size,
    }))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/ticket/reply",
    tag = "AdminTicket",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminTicketReplyRequest,
    responses(
        (status = 200, description = "Ticket reply posted", body = ApiEnvelope<TicketReplyResultDto>)
    )
)]
pub async fn ticket_reply(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminTicketReplyRequest>,
) -> ApiResult<Json<ApiEnvelope<TicketReplyResultDto>>> {
    // Attached images use the same strict check as the user reply:
    // at most 5, strict `/uploads/ticket/...` shape, file must exist.
    validate_attached_urls(&req.images, &state.static_dirs.uploads_dir).await?;
    let result = state
        .admin_service()?
        .reply_ticket(&req, admin.user().id)
        .await?;
    Ok(ApiEnvelope::success(result))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/ticket/close",
    tag = "AdminTicket",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Ticket closed", body = ApiEnvelope<bool>)
    )
)]
pub async fn ticket_close(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.close_ticket(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 6. Traffic Reset (`V2\Admin\TrafficResetController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/traffic-reset/logs",
    tag = "AdminTrafficReset",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("user_id" = Option<i64>, Query, description = "Filter by user ID"),
        ("reset_type" = Option<String>, Query, description = "Filter by reset strategy"),
        ("trigger_source" = Option<String>, Query, description = "Filter by trigger source"),
        ("page" = Option<i64>, Query, description = "Page number"),
        ("per_page" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated traffic reset logs", body = ApiEnvelope<TrafficResetLogsResponse>)
    )
)]
pub async fn traffic_reset_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(filter): Query<TrafficResetLogFilter>,
) -> ApiResult<Json<ApiEnvelope<TrafficResetLogsResponse>>> {
    let data = state.admin_service()?.traffic_reset_logs(&filter).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/traffic-reset/stats",
    tag = "AdminTrafficReset",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("days" = Option<i64>, Query, description = "Lookback window in days (default 30)")
    ),
    responses(
        (status = 200, description = "Traffic reset aggregate stats", body = ApiEnvelope<TrafficResetStatsDto>)
    )
)]
pub async fn traffic_reset_stats(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TrafficResetStatsQuery>,
) -> ApiResult<Json<ApiEnvelope<TrafficResetStatsDto>>> {
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let data = state.admin_service()?.traffic_reset_stats(days).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/traffic-reset/user/{userId}/history",
    tag = "AdminTrafficReset",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("userId" = i64, Path, description = "Target user ID"),
        ("limit" = Option<i64>, Query, description = "Max history entries (default 20)")
    ),
    responses(
        (status = 200, description = "User traffic reset summary & history", body = ApiEnvelope<UserTrafficResetHistoryResponse>)
    )
)]
pub async fn traffic_reset_user_history(
    State(state): State<AppState>,
    Path((_secure_path, user_id)): Path<(String, i64)>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<TrafficResetHistoryQuery>,
) -> ApiResult<Json<ApiEnvelope<UserTrafficResetHistoryResponse>>> {
    let limit = query.limit.unwrap_or(20).clamp(1, 200);
    let data = state
        .admin_service()?
        .traffic_reset_user_history(user_id, limit)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/traffic-reset/reset-user",
    tag = "AdminTrafficReset",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ManualTrafficResetRequest,
    responses(
        (status = 200, description = "User traffic manually reset", body = ApiEnvelope<ManualTrafficResetResult>)
    )
)]
pub async fn traffic_reset_manual(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<ManualTrafficResetRequest>,
) -> ApiResult<Json<ApiEnvelope<ManualTrafficResetResult>>> {
    let data = state
        .admin_service()?
        .traffic_reset_manual(&req, admin.user().id)
        .await?;
    Ok(ApiEnvelope::success(data))
}

// Manual log cleanup (admin "清理日志" button on the system-monitor page).
// `dry_run = true` only counts the matching rows (preview in the confirm
// dialog) and deletes nothing. Only the `v2_traffic_reset_logs` flow
// records are ever deleted — user traffic data itself is never touched.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/traffic-reset/logs/cleanup",
    tag = "AdminTrafficReset",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = LogCleanupRequest,
    responses(
        (status = 200, description = "Preview or delete traffic reset log rows", body = ApiEnvelope<LogCleanupResultDto>)
    )
)]
pub async fn traffic_reset_logs_cleanup(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<LogCleanupRequest>,
) -> ApiResult<Json<ApiEnvelope<LogCleanupResultDto>>> {
    let data = state
        .admin_service()?
        .cleanup_traffic_reset_logs(&req)
        .await?;
    Ok(ApiEnvelope::success(data))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(user_fetch_get, user_fetch_post))
        .routes(routes!(user_get_by_id))
        .routes(routes!(user_update))
        .routes(routes!(user_generate))
        .routes(routes!(user_dump_csv))
        .routes(routes!(user_send_mail))
        .routes(routes!(user_ban))
        .routes(routes!(user_reset_secret))
        .routes(routes!(user_set_invite_user))
        .routes(routes!(user_destroy))
        .routes(routes!(user_batch_set_banned))
        .routes(routes!(user_batch_destroy))
        .routes(routes!(user_batch_reset_secret))
        .routes(routes!(user_batch_reset_traffic))
        .routes(routes!(stat_get_override))
        .routes(routes!(stat_get_stats))
        .routes(routes!(stat_get_server_last_rank))
        .routes(routes!(stat_get_server_yesterday_rank))
        .routes(routes!(stat_get_order))
        .routes(routes!(stat_get_stat_user_get, stat_get_stat_user_post))
        .routes(routes!(stat_get_ranking))
        .routes(routes!(stat_get_record))
        .routes(routes!(stat_get_traffic_rank))
        .routes(routes!(notice_fetch))
        .routes(routes!(notice_save))
        .routes(routes!(notice_update))
        .routes(routes!(notice_drop))
        .routes(routes!(notice_show))
        .routes(routes!(notice_sort))
        .routes(routes!(knowledge_fetch))
        .routes(routes!(knowledge_get_category))
        .routes(routes!(knowledge_save))
        .routes(routes!(knowledge_show))
        .routes(routes!(knowledge_drop))
        .routes(routes!(knowledge_sort))
        .routes(routes!(ticket_fetch_get, ticket_fetch_post))
        .routes(routes!(admin_ticket_upload_image))
        .routes(routes!(ticket_reply))
        .routes(routes!(ticket_close))
        .routes(routes!(traffic_reset_logs))
        .routes(routes!(traffic_reset_logs_cleanup))
        .routes(routes!(traffic_reset_stats))
        .routes(routes!(traffic_reset_user_history))
        .routes(routes!(traffic_reset_manual))
}
