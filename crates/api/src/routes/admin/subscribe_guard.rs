//! SubscriptionGuard admin API (subscription anti-sharing, admin
//! "订阅防共享" page).
//!
//! Endpoints mirror the original Xboard SubscriptionGuard plugin's
//! controller (dashboard / logs / abuse / stats / user-ip-detail / ban /
//! unban / clean-logs) plus a config get/save pair for the ten guard
//! settings. List endpoints have both GET (query string) and POST
//! (JSON or form body) variants, matching the admin login-log endpoints.
//!
//! All POST mutations are recorded in `v2_admin_audit_log` automatically
//! by the admin audit middleware (`admin_secure_path_and_audit_middleware`).

use axum::Json;
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::services::admin::dto::{
    SubscribeAbusePageDto, SubscribeAbuseQuery, SubscribeGuardCleanLogsRequest,
    SubscribeGuardConfigDto, SubscribeGuardDashboardDto, SubscribeGuardUserIdRequest,
    SubscribeLogPageDto, SubscribeLogQuery, SubscribeUserIpDetailDto, SubscribeUserIpDetailQuery,
    SubscribeUserStatsPageDto, SubscribeUserStatsQuery,
};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/dashboard",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "SubscriptionGuard dashboard statistics", body = ApiEnvelope<SubscribeGuardDashboardDto>)
    )
)]
pub async fn subscribe_guard_dashboard(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<SubscribeGuardDashboardDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_guard_dashboard()
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/logs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("user_id" = Option<i64>, Query, description = "Filter by user id"),
        ("keyword" = Option<String>, Query, description = "Search user email or fetch IP"),
        ("success" = Option<bool>, Query, description = "Filter by fetch outcome"),
        ("start_ts" = Option<i64>, Query, description = "Unix seconds, earliest created_at"),
        ("end_ts" = Option<i64>, Query, description = "Unix seconds, latest created_at")
    ),
    responses(
        (status = 200, description = "Paginated subscription fetch log", body = ApiEnvelope<SubscribeLogPageDto>)
    )
)]
pub async fn subscribe_guard_logs_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeLogQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeLogPageDto>>> {
    let data = state.admin_service()?.query_subscribe_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/logs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeLogQuery,
    responses(
        (status = 200, description = "Paginated subscription fetch log", body = ApiEnvelope<SubscribeLogPageDto>)
    )
)]
pub async fn subscribe_guard_logs_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeLogQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeLogPageDto>>> {
    let data = state.admin_service()?.query_subscribe_logs(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/abuse",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("keyword" = Option<String>, Query, description = "Search user email")
    ),
    responses(
        (status = 200, description = "Paginated abuse records", body = ApiEnvelope<SubscribeAbusePageDto>)
    )
)]
pub async fn subscribe_guard_abuse_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeAbuseQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeAbusePageDto>>> {
    let data = state.admin_service()?.query_subscribe_abuse(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/abuse",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeAbuseQuery,
    responses(
        (status = 200, description = "Paginated abuse records", body = ApiEnvelope<SubscribeAbusePageDto>)
    )
)]
pub async fn subscribe_guard_abuse_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeAbuseQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeAbusePageDto>>> {
    let data = state.admin_service()?.query_subscribe_abuse(&query).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/user-stats",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("hours" = Option<i64>, Query, description = "Window in hours (default 24)"),
        ("min_ips" = Option<i64>, Query, description = "Minimum distinct IPs (default 2)"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)")
    ),
    responses(
        (status = 200, description = "Per-user distinct-IP ranking", body = ApiEnvelope<SubscribeUserStatsPageDto>)
    )
)]
pub async fn subscribe_guard_user_stats_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeUserStatsQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeUserStatsPageDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_user_stats(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/user-stats",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeUserStatsQuery,
    responses(
        (status = 200, description = "Per-user distinct-IP ranking", body = ApiEnvelope<SubscribeUserStatsPageDto>)
    )
)]
pub async fn subscribe_guard_user_stats_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeUserStatsQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeUserStatsPageDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_user_stats(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/user-ip-detail",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("user_id" = i64, Query, description = "User id"),
        ("hours" = Option<i64>, Query, description = "Window in hours (default 24)")
    ),
    responses(
        (status = 200, description = "Per-IP fetch breakdown for one user", body = ApiEnvelope<SubscribeUserIpDetailDto>)
    )
)]
pub async fn subscribe_guard_user_ip_detail_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeUserIpDetailQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeUserIpDetailDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_user_ip_detail(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/user-ip-detail",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeUserIpDetailQuery,
    responses(
        (status = 200, description = "Per-IP fetch breakdown for one user", body = ApiEnvelope<SubscribeUserIpDetailDto>)
    )
)]
pub async fn subscribe_guard_user_ip_detail_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeUserIpDetailQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeUserIpDetailDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_user_ip_detail(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/ban",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeGuardUserIdRequest,
    responses(
        (status = 200, description = "User banned and subscription credentials rotated", body = ApiEnvelope<bool>)
    )
)]
pub async fn subscribe_guard_ban(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SubscribeGuardUserIdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .ban_subscribe_user(req.user_id)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/unban",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeGuardUserIdRequest,
    responses(
        (status = 200, description = "User unbanned and abuse record cleared", body = ApiEnvelope<bool>)
    )
)]
pub async fn subscribe_guard_unban(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SubscribeGuardUserIdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .unban_subscribe_user(req.user_id)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/clean-logs",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeGuardCleanLogsRequest,
    responses(
        (status = 200, description = "Number of deleted log rows", body = ApiEnvelope<Value>)
    )
)]
pub async fn subscribe_guard_clean_logs(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<SubscribeGuardCleanLogsRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let deleted = state
        .admin_service()?
        .clean_subscribe_logs(req.days.unwrap_or(30))
        .await?;
    Ok(ApiEnvelope::success(json!({ "deleted": deleted })))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-guard/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Current guard configuration", body = ApiEnvelope<SubscribeGuardConfigDto>)
    )
)]
pub async fn subscribe_guard_config_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<SubscribeGuardConfigDto>>> {
    let data = state.admin_service()?.get_subscribe_guard_config().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-guard/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeGuardConfigDto,
    responses(
        (status = 200, description = "Guard configuration saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn subscribe_guard_config_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SubscribeGuardConfigDto>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .save_subscribe_guard_config(&req)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(subscribe_guard_dashboard))
        .routes(routes!(subscribe_guard_logs_get, subscribe_guard_logs_post))
        .routes(routes!(
            subscribe_guard_abuse_get,
            subscribe_guard_abuse_post
        ))
        .routes(routes!(
            subscribe_guard_user_stats_get,
            subscribe_guard_user_stats_post
        ))
        .routes(routes!(
            subscribe_guard_user_ip_detail_get,
            subscribe_guard_user_ip_detail_post
        ))
        .routes(routes!(subscribe_guard_ban))
        .routes(routes!(subscribe_guard_unban))
        .routes(routes!(subscribe_guard_clean_logs))
        .routes(routes!(
            subscribe_guard_config_get,
            subscribe_guard_config_post
        ))
}
