//! Subscription Risk Control admin API (subscription_risk_control
//! v1.0.1 port, admin "订阅风控" page).
//!
//! Endpoints mirror the original plugin's `RiskAdminController`:
//! dashboard / events / burns / cancel-burn / clean-events plus a config
//! get/save pair for the 16 `config.json` keys. List endpoints have both
//! GET (query string) and POST (JSON or form body) variants, matching the
//! admin login-log endpoints.
//!
//! All POST mutations are recorded in `v2_admin_audit_log` automatically
//! by the admin audit middleware (`admin_secure_path_and_audit_middleware`).

use axum::Json;
use axum::extract::{Path, Query, State};
use serde_json::{Value, json};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::services::admin::dto::{
    SubscribeRiskBurnPageDto, SubscribeRiskBurnQuery, SubscribeRiskCancelBurnRequest,
    SubscribeRiskCleanEventsRequest, SubscribeRiskConfigDto, SubscribeRiskDashboardDto,
    SubscribeRiskEventPageDto, SubscribeRiskEventQuery,
};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-risk/dashboard",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Subscription risk control dashboard statistics", body = ApiEnvelope<SubscribeRiskDashboardDto>)
    )
)]
pub async fn subscribe_risk_dashboard(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskDashboardDto>>> {
    let data = state
        .admin_service()?
        .get_subscribe_risk_dashboard()
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-risk/events",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("user_id" = Option<i64>, Query, description = "Filter by user id"),
        ("keyword" = Option<String>, Query, description = "Search user email or event IP"),
        ("decision" = Option<String>, Query, description = "Filter by decision: allow, deny, failed"),
        ("reason" = Option<String>, Query, description = "Filter by reason: ua_blacklist, ip_limit, rate_limit, unknown_ip, evaluation_error, subscription_failed"),
        ("start_ts" = Option<i64>, Query, description = "Unix seconds, earliest created_at"),
        ("end_ts" = Option<i64>, Query, description = "Unix seconds, latest created_at")
    ),
    responses(
        (status = 200, description = "Paginated subscription risk events", body = ApiEnvelope<SubscribeRiskEventPageDto>)
    )
)]
pub async fn subscribe_risk_events_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeRiskEventQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskEventPageDto>>> {
    let data = state
        .admin_service()?
        .query_subscribe_risk_events(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-risk/events",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeRiskEventQuery,
    responses(
        (status = 200, description = "Paginated subscription risk events", body = ApiEnvelope<SubscribeRiskEventPageDto>)
    )
)]
pub async fn subscribe_risk_events_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeRiskEventQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskEventPageDto>>> {
    let data = state
        .admin_service()?
        .query_subscribe_risk_events(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-risk/clean-events",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeRiskCleanEventsRequest,
    responses(
        (status = 200, description = "Number of deleted risk event rows", body = ApiEnvelope<Value>)
    )
)]
pub async fn subscribe_risk_clean_events(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<SubscribeRiskCleanEventsRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let deleted = state
        .admin_service()?
        .clean_subscribe_risk_events(req.start_at, req.end_at)
        .await?;
    Ok(ApiEnvelope::success(json!({ "deleted": deleted })))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-risk/burns",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (max 100)"),
        ("user_id" = Option<i64>, Query, description = "Filter by user id"),
        ("keyword" = Option<String>, Query, description = "Search user email"),
        ("status" = Option<String>, Query, description = "Filter by status: pending, rotated, cancelled")
    ),
    responses(
        (status = 200, description = "Paginated burn countdowns", body = ApiEnvelope<SubscribeRiskBurnPageDto>)
    )
)]
pub async fn subscribe_risk_burns_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<SubscribeRiskBurnQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskBurnPageDto>>> {
    let data = state
        .admin_service()?
        .query_subscribe_risk_burns(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-risk/burns",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeRiskBurnQuery,
    responses(
        (status = 200, description = "Paginated burn countdowns", body = ApiEnvelope<SubscribeRiskBurnPageDto>)
    )
)]
pub async fn subscribe_risk_burns_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<SubscribeRiskBurnQuery>,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskBurnPageDto>>> {
    let data = state
        .admin_service()?
        .query_subscribe_risk_burns(&query)
        .await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-risk/cancel-burn",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeRiskCancelBurnRequest,
    responses(
        (status = 200, description = "true when a pending burn was cancelled; false when nothing was pending (original returns 409)", body = ApiEnvelope<Value>)
    )
)]
pub async fn subscribe_risk_cancel_burn(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SubscribeRiskCancelBurnRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let cancelled = state
        .admin_service()?
        .cancel_subscribe_risk_burn(req.user_id)
        .await?;
    Ok(ApiEnvelope::success(json!({ "cancelled": cancelled })))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/subscribe-risk/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Current risk control configuration", body = ApiEnvelope<SubscribeRiskConfigDto>)
    )
)]
pub async fn subscribe_risk_config_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<SubscribeRiskConfigDto>>> {
    let data = state.admin_service()?.get_subscribe_risk_config().await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/subscribe-risk/config",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SubscribeRiskConfigDto,
    responses(
        (status = 200, description = "Risk control configuration saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn subscribe_risk_config_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SubscribeRiskConfigDto>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .save_subscribe_risk_config(&req)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(subscribe_risk_dashboard))
        .routes(routes!(
            subscribe_risk_events_get,
            subscribe_risk_events_post
        ))
        .routes(routes!(subscribe_risk_burns_get, subscribe_risk_burns_post))
        .routes(routes!(subscribe_risk_cancel_burn))
        .routes(routes!(subscribe_risk_clean_events))
        .routes(routes!(
            subscribe_risk_config_get,
            subscribe_risk_config_post
        ))
}
