use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::models::{GiftCardCode, GiftCardTemplate};
use xboard_core::services::admin::dto::{
    AdminCouponDto, AdminCouponQuery, AdminOrderDetailDto, AdminOrderItemDto, AdminOrderQuery,
    AdminPaymentDto, AdminPlanDto, CouponGenerateOutcome, CouponGenerateRequest,
    CouponUpdateRequest, GiftCardBatchGeneratedDto, GiftCardCodeDto, GiftCardCodeQuery,
    GiftCardExportCodesQuery, GiftCardGenerateCodesOutcome, GiftCardGenerateCodesRequest,
    GiftCardStatisticsDto, GiftCardStatisticsQuery, GiftCardTemplateCreateRequest,
    GiftCardTemplateDto, GiftCardTemplateQuery, GiftCardTemplateUpdateRequest,
    GiftCardToggleCodeRequest, GiftCardUpdateCodeRequest, GiftCardUsageDto, GiftCardUsageQuery,
    IdRequest, OrderClawbackRequest, OrderClawbackResultDto, OrderTradeNoRequest,
    OrderUpdateCommissionRequest, PaginatedData, PaymentFormFieldDto, PaymentFormRequest,
    PaymentReconciliationDto, PaymentReconciliationQuery, PaymentReconciliationUpdateRequest,
    PaymentSaveRequest, PlanQuickUpdateRequest, PlanSaveRequest,
};
use xboard_core::services::admin_ops::AdminOrderAssignRequest;

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::{
    OptionalFlexibleBody, SortIdsRequest, csv_attachment_response, txt_attachment_response,
};
use crate::state::AppState;

// =============================================================================
// 1. Plans (`V2\Admin\PlanController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/plan/fetch",
    tag = "AdminPlan",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "All subscription plans with active user counts", body = ApiEnvelope<Vec<AdminPlanDto>>)
    )
)]
pub async fn plan_fetch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<AdminPlanDto>>>> {
    let list = state.admin_service()?.list_plans().await?;
    Ok(ApiEnvelope::success(list))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plan/save",
    tag = "AdminPlan",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PlanSaveRequest,
    responses(
        (status = 200, description = "Plan created or updated (with optional force_update)", body = ApiEnvelope<bool>)
    )
)]
pub async fn plan_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PlanSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_plan(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plan/drop",
    tag = "AdminPlan",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Plan deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn plan_drop(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.drop_plan(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plan/update",
    tag = "AdminPlan",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PlanQuickUpdateRequest,
    responses(
        (status = 200, description = "Plan visibility/sell/renew flags updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn plan_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PlanQuickUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.quick_update_plan(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/plan/sort",
    tag = "AdminPlan",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SortIdsRequest,
    responses(
        (status = 200, description = "Plan sort order saved", body = ApiEnvelope<u64>)
    )
)]
pub async fn plan_sort(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SortIdsRequest>,
) -> ApiResult<Json<ApiEnvelope<u64>>> {
    let affected = state.admin_service()?.sort_plans(&req.ids).await?;
    Ok(ApiEnvelope::success(affected))
}

// =============================================================================
// 2. Orders (`V2\Admin\OrderController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/order/fetch",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("is_commission" = Option<bool>, Query, description = "Filter commission orders only")
    ),
    responses(
        (status = 200, description = "Paginated orders list", body = ApiEnvelope<PaginatedData<AdminOrderItemDto>>)
    )
)]
pub async fn order_fetch_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<AdminOrderQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminOrderItemDto>>>> {
    let page = state.admin_service()?.fetch_orders(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/fetch",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminOrderQuery,
    responses(
        (status = 200, description = "Paginated orders list", body = ApiEnvelope<PaginatedData<AdminOrderItemDto>>)
    )
)]
pub async fn order_fetch_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<AdminOrderQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminOrderItemDto>>>> {
    let page = state.admin_service()?.fetch_orders(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/detail",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Order detail with user, inviter and surplus orders", body = ApiEnvelope<AdminOrderDetailDto>)
    )
)]
pub async fn order_detail(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<AdminOrderDetailDto>>> {
    let data = state.admin_service()?.order_detail(req.id).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/paid",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = OrderTradeNoRequest,
    responses(
        (status = 200, description = "Order manually marked paid and opened", body = ApiEnvelope<bool>)
    )
)]
pub async fn order_paid(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<OrderTradeNoRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .mark_order_paid(&req.trade_no)
        .await?;
    if ok && let Some(ref dispatcher) = state.job_dispatcher {
        let _ = dispatcher.try_dispatch(xboard_jobs::queue::AsyncJob::OrderHandle {
            trade_no: req.trade_no.clone(),
        });
    }
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/cancel",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = OrderTradeNoRequest,
    responses(
        (status = 200, description = "Order cancelled and balance refunded", body = ApiEnvelope<bool>)
    )
)]
pub async fn order_cancel(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<OrderTradeNoRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.cancel_order(&req.trade_no).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/update",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = OrderUpdateCommissionRequest,
    responses(
        (status = 200, description = "Order commission status updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn order_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<OrderUpdateCommissionRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.update_order_commission(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/assign",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminOrderAssignRequest,
    responses(
        (status = 200, description = "Manually assigned order trade_no", body = ApiEnvelope<String>)
    )
)]
pub async fn order_assign(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<AdminOrderAssignRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let trade_no = state.admin_service()?.assign_order(&req).await?;
    Ok(ApiEnvelope::success(trade_no))
}

// =============================================================================
// 2b. Payment reconciliation (`v2_payment_reconciliation`, audit #13) — the
// read/handle side of the durable queue written by #1/#8. Without this,
// mismatched/late/duplicate payments sit in the table with nowhere to act.
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/order/reconciliation/fetch",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size"),
        ("status" = Option<String>, Query, description = "Filter by status (pending_refund, refunded, confirmed)")
    ),
    responses(
        (status = 200, description = "Paginated reconciliation list, newest first", body = ApiEnvelope<PaginatedData<PaymentReconciliationDto>>)
    )
)]
pub async fn reconciliation_fetch_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<PaymentReconciliationQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<PaymentReconciliationDto>>>> {
    let page = state
        .admin_service()?
        .fetch_payment_reconciliations(&query)
        .await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/reconciliation/fetch",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PaymentReconciliationQuery,
    responses(
        (status = 200, description = "Paginated reconciliation list, newest first", body = ApiEnvelope<PaginatedData<PaymentReconciliationDto>>)
    )
)]
pub async fn reconciliation_fetch_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<PaymentReconciliationQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<PaymentReconciliationDto>>>> {
    let page = state
        .admin_service()?
        .fetch_payment_reconciliations(&query)
        .await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/reconciliation/update",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PaymentReconciliationUpdateRequest,
    responses(
        (status = 200, description = "Reconciliation row marked refunded or confirmed", body = ApiEnvelope<bool>)
    )
)]
pub async fn reconciliation_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PaymentReconciliationUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .admin_service()?
        .update_payment_reconciliation_as(&req, Some(admin.user().id))
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// M03: one-click clawback of entitlements + commission after the
/// operator refunded / confirmed a chargeback at the gateway. The
/// panel itself never calls a gateway refund API. Idempotent per order;
/// the admin audit middleware records the POST.
#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/order/reconciliation/clawback",
    tag = "AdminOrder",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = OrderClawbackRequest,
    responses(
        (status = 200, description = "Clawback result (already_done=true on repeat)", body = ApiEnvelope<OrderClawbackResultDto>)
    )
)]
pub async fn reconciliation_clawback(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<OrderClawbackRequest>,
) -> ApiResult<Json<ApiEnvelope<OrderClawbackResultDto>>> {
    let result = state
        .admin_service()?
        .clawback_order(&req, Some(admin.user().id))
        .await?;
    Ok(ApiEnvelope::success(result))
}

// =============================================================================
// 3. Coupons (`V2\Admin\CouponController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/coupon/fetch",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated coupons list", body = ApiEnvelope<PaginatedData<AdminCouponDto>>)
    )
)]
pub async fn coupon_fetch_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<AdminCouponQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminCouponDto>>>> {
    let page = state.admin_service()?.fetch_coupons(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/coupon/fetch",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = AdminCouponQuery,
    responses(
        (status = 200, description = "Paginated coupons list", body = ApiEnvelope<PaginatedData<AdminCouponDto>>)
    )
)]
pub async fn coupon_fetch_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<AdminCouponQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<AdminCouponDto>>>> {
    let page = state.admin_service()?.fetch_coupons(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/coupon/generate",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = CouponGenerateRequest,
    responses(
        (status = 200, description = "Single coupon saved (JSON) or batch coupons CSV attachment", content((ApiEnvelope<bool> = "application/json"), (String = "text/csv")))
    )
)]
pub async fn coupon_generate(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<CouponGenerateRequest>,
) -> ApiResult<Response> {
    match state.admin_service()?.generate_coupon(&req).await? {
        CouponGenerateOutcome::Saved => Ok(ApiEnvelope::success(true).into_response()),
        CouponGenerateOutcome::BatchCsv(csv) => Ok(csv_attachment_response("coupons.csv", csv)),
    }
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/coupon/drop",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Coupon deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn coupon_drop(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.drop_coupon(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/coupon/show",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Coupon visibility toggled", body = ApiEnvelope<bool>)
    )
)]
pub async fn coupon_show(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.toggle_coupon_show(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/coupon/update",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = CouponUpdateRequest,
    responses(
        (status = 200, description = "Coupon updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn coupon_update(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<CouponUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.update_coupon(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 4. Gift Cards (`V2\Admin\GiftCardController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/templates",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("type" = Option<i16>, Query, description = "Gift card type filter"),
        ("status" = Option<i16>, Query, description = "Template status filter"),
        ("page" = Option<i64>, Query, description = "Page number"),
        ("per_page" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated gift card templates", body = ApiEnvelope<PaginatedData<GiftCardTemplateDto>>)
    )
)]
pub async fn gift_card_templates_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<GiftCardTemplateQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardTemplateDto>>>> {
    let page = state.admin_service()?.fetch_gift_templates(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/templates",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardTemplateQuery,
    responses(
        (status = 200, description = "Paginated gift card templates", body = ApiEnvelope<PaginatedData<GiftCardTemplateDto>>)
    )
)]
pub async fn gift_card_templates_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<GiftCardTemplateQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardTemplateDto>>>> {
    let page = state.admin_service()?.fetch_gift_templates(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/create-template",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardTemplateCreateRequest,
    responses(
        (status = 200, description = "Gift card template created", body = ApiEnvelope<Value>)
    )
)]
pub async fn gift_card_create_template(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    FlexibleBody(req): FlexibleBody<GiftCardTemplateCreateRequest>,
) -> ApiResult<Json<ApiEnvelope<GiftCardTemplate>>> {
    let created = state
        .admin_service()?
        .create_gift_template(&req, admin.user().id)
        .await?;
    Ok(ApiEnvelope::success(created))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/update-template",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardTemplateUpdateRequest,
    responses(
        (status = 200, description = "Gift card template updated", body = ApiEnvelope<Value>)
    )
)]
pub async fn gift_card_update_template(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<GiftCardTemplateUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<GiftCardTemplate>>> {
    let updated = state.admin_service()?.update_gift_template(&req).await?;
    Ok(ApiEnvelope::success(updated))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/delete-template",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Gift card template deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn gift_card_delete_template(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.delete_gift_template(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/generate-codes",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardGenerateCodesRequest,
    responses(
        (status = 200, description = "Generated gift card batch metadata (JSON) or CSV attachment", content((ApiEnvelope<GiftCardBatchGeneratedDto> = "application/json"), (String = "text/csv")))
    )
)]
pub async fn gift_card_generate_codes(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<GiftCardGenerateCodesRequest>,
) -> ApiResult<Response> {
    match state.admin_service()?.generate_gift_codes(&req).await? {
        GiftCardGenerateCodesOutcome::Json(dto) => Ok(ApiEnvelope::success(dto).into_response()),
        GiftCardGenerateCodesOutcome::Csv(csv) => {
            Ok(csv_attachment_response("gift_cards.csv", csv))
        }
    }
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/codes",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("template_id" = Option<i64>, Query, description = "Template ID filter"),
        ("batch_id" = Option<String>, Query, description = "Batch ID filter"),
        ("status" = Option<i16>, Query, description = "Code status filter"),
        ("page" = Option<i64>, Query, description = "Page number"),
        ("per_page" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated gift card codes", body = ApiEnvelope<PaginatedData<GiftCardCodeDto>>)
    )
)]
pub async fn gift_card_codes_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<GiftCardCodeQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardCodeDto>>>> {
    let page = state.admin_service()?.fetch_gift_codes(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/codes",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardCodeQuery,
    responses(
        (status = 200, description = "Paginated gift card codes", body = ApiEnvelope<PaginatedData<GiftCardCodeDto>>)
    )
)]
pub async fn gift_card_codes_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<GiftCardCodeQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardCodeDto>>>> {
    let page = state.admin_service()?.fetch_gift_codes(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/toggle-code",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardToggleCodeRequest,
    responses(
        (status = 200, description = "Gift card code status updated", body = ApiEnvelope<Value>)
    )
)]
pub async fn gift_card_toggle_code(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<GiftCardToggleCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.toggle_gift_code(&req).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/export-codes",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("batch_id" = String, Query, description = "Batch ID to export")
    ),
    responses(
        (status = 200, description = "Plaintext newline-delimited gift card codes", body = String)
    )
)]
pub async fn gift_card_export_codes(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<GiftCardExportCodesQuery>,
) -> ApiResult<Response> {
    let txt = state
        .admin_service()?
        .export_gift_codes_txt(&query.batch_id)
        .await?;
    Ok(txt_attachment_response(
        &format!("gift_cards_{}.txt", query.batch_id),
        txt,
    ))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/update-code",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardUpdateCodeRequest,
    responses(
        (status = 200, description = "Gift card code updated", body = ApiEnvelope<Value>)
    )
)]
pub async fn gift_card_update_code(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<GiftCardUpdateCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<GiftCardCode>>> {
    let updated = state.admin_service()?.update_gift_code(&req).await?;
    Ok(ApiEnvelope::success(updated))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/delete-code",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Gift card code deleted", body = ApiEnvelope<Value>)
    )
)]
pub async fn gift_card_delete_code(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let data = state.admin_service()?.delete_gift_code(req.id).await?;
    Ok(ApiEnvelope::success(data))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/usages",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("template_id" = Option<i64>, Query, description = "Template ID filter"),
        ("user_id" = Option<i64>, Query, description = "User ID filter"),
        ("page" = Option<i64>, Query, description = "Page number"),
        ("per_page" = Option<i64>, Query, description = "Page size")
    ),
    responses(
        (status = 200, description = "Paginated gift card redemption records", body = ApiEnvelope<PaginatedData<GiftCardUsageDto>>)
    )
)]
pub async fn gift_card_usages_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<GiftCardUsageQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardUsageDto>>>> {
    let page = state.admin_service()?.fetch_gift_usages(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/usages",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardUsageQuery,
    responses(
        (status = 200, description = "Paginated gift card redemption records", body = ApiEnvelope<PaginatedData<GiftCardUsageDto>>)
    )
)]
pub async fn gift_card_usages_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<GiftCardUsageQuery>,
) -> ApiResult<Json<ApiEnvelope<PaginatedData<GiftCardUsageDto>>>> {
    let page = state.admin_service()?.fetch_gift_usages(&query).await?;
    Ok(ApiEnvelope::success(page))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/statistics",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("start_date" = Option<String>, Query, description = "Start date YYYY-MM-DD (Shanghai)"),
        ("end_date" = Option<String>, Query, description = "End date YYYY-MM-DD (Shanghai)")
    ),
    responses(
        (status = 200, description = "Gift card redemption summary & daily breakdown", body = ApiEnvelope<GiftCardStatisticsDto>)
    )
)]
pub async fn gift_card_statistics_get(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    Query(query): Query<GiftCardStatisticsQuery>,
) -> ApiResult<Json<ApiEnvelope<GiftCardStatisticsDto>>> {
    let stats = state.admin_service()?.gift_card_statistics(&query).await?;
    Ok(ApiEnvelope::success(stats))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/gift-card/statistics",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = GiftCardStatisticsQuery,
    responses(
        (status = 200, description = "Gift card redemption summary & daily breakdown", body = ApiEnvelope<GiftCardStatisticsDto>)
    )
)]
pub async fn gift_card_statistics_post(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    OptionalFlexibleBody(query): OptionalFlexibleBody<GiftCardStatisticsQuery>,
) -> ApiResult<Json<ApiEnvelope<GiftCardStatisticsDto>>> {
    let stats = state.admin_service()?.gift_card_statistics(&query).await?;
    Ok(ApiEnvelope::success(stats))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/gift-card/types",
    tag = "AdminMarketing",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Supported gift card type dictionary", body = ApiEnvelope<BTreeMap<i16, String>>)
    )
)]
pub async fn gift_card_types(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<BTreeMap<i16, &'static str>>>> {
    let map = state.admin_service()?.gift_card_types();
    Ok(ApiEnvelope::success(map))
}

// =============================================================================
// 5. Payment Gateways (`V2\Admin\PaymentController`)
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/payment/fetch",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Configured payment gateways with notify_url", body = ApiEnvelope<Vec<AdminPaymentDto>>)
    )
)]
pub async fn payment_fetch(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<AdminPaymentDto>>>> {
    let list = state.admin_service()?.fetch_payments().await?;
    Ok(ApiEnvelope::success(list))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/payment/getPaymentMethods",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Available payment driver names", body = ApiEnvelope<Vec<String>>)
    )
)]
pub async fn payment_get_methods(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Vec<String>>>> {
    let methods = state.admin_service()?.payment_methods();
    Ok(ApiEnvelope::success(methods))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/payment/getPaymentForm",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PaymentFormRequest,
    responses(
        (status = 200, description = "Dynamic payment driver configuration form schema", body = ApiEnvelope<BTreeMap<String, PaymentFormFieldDto>>)
    )
)]
pub async fn payment_get_form(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PaymentFormRequest>,
) -> ApiResult<Json<ApiEnvelope<BTreeMap<String, PaymentFormFieldDto>>>> {
    let form = state.admin_service()?.get_payment_form(&req).await?;
    Ok(ApiEnvelope::success(form))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/payment/save",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = PaymentSaveRequest,
    responses(
        (status = 200, description = "Payment gateway saved", body = ApiEnvelope<bool>)
    )
)]
pub async fn payment_save(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<PaymentSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.save_payment(&req).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/payment/drop",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Payment gateway deleted", body = ApiEnvelope<bool>)
    )
)]
pub async fn payment_drop(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.drop_payment(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/payment/show",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IdRequest,
    responses(
        (status = 200, description = "Payment gateway enabled flag toggled", body = ApiEnvelope<bool>)
    )
)]
pub async fn payment_show(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IdRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.admin_service()?.toggle_payment(req.id).await?;
    Ok(ApiEnvelope::success(ok))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/payment/sort",
    tag = "AdminPayment",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = SortIdsRequest,
    responses(
        (status = 200, description = "Payment gateway display sort order saved", body = ApiEnvelope<u64>)
    )
)]
pub async fn payment_sort(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<SortIdsRequest>,
) -> ApiResult<Json<ApiEnvelope<u64>>> {
    let affected = state.admin_service()?.sort_payments(&req.ids).await?;
    Ok(ApiEnvelope::success(affected))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(plan_fetch))
        .routes(routes!(plan_save))
        .routes(routes!(plan_drop))
        .routes(routes!(plan_update))
        .routes(routes!(plan_sort))
        .routes(routes!(order_fetch_get, order_fetch_post))
        .routes(routes!(order_detail))
        .routes(routes!(order_paid))
        .routes(routes!(order_cancel))
        .routes(routes!(order_update))
        .routes(routes!(order_assign))
        .routes(routes!(reconciliation_fetch_get, reconciliation_fetch_post))
        .routes(routes!(reconciliation_update))
        .routes(routes!(reconciliation_clawback))
        .routes(routes!(coupon_fetch_get, coupon_fetch_post))
        .routes(routes!(coupon_generate))
        .routes(routes!(coupon_drop))
        .routes(routes!(coupon_show))
        .routes(routes!(coupon_update))
        .routes(routes!(gift_card_templates_get, gift_card_templates_post))
        .routes(routes!(gift_card_create_template))
        .routes(routes!(gift_card_update_template))
        .routes(routes!(gift_card_delete_template))
        .routes(routes!(gift_card_generate_codes))
        .routes(routes!(gift_card_codes_get, gift_card_codes_post))
        .routes(routes!(gift_card_toggle_code))
        .routes(routes!(gift_card_export_codes))
        .routes(routes!(gift_card_update_code))
        .routes(routes!(gift_card_delete_code))
        .routes(routes!(gift_card_usages_get, gift_card_usages_post))
        .routes(routes!(gift_card_statistics_get, gift_card_statistics_post))
        .routes(routes!(gift_card_types))
        .routes(routes!(payment_fetch))
        .routes(routes!(payment_get_methods))
        .routes(routes!(payment_get_form))
        .routes(routes!(payment_save))
        .routes(routes!(payment_drop))
        .routes(routes!(payment_show))
        .routes(routes!(payment_sort))
}
