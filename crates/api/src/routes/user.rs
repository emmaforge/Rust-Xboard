use axum::Json;
use axum::Router;
use axum::extract::{Multipart, Query, State};
use axum::http::header::{ETAG, IF_NONE_MATCH, USER_AGENT};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use utoipa::openapi::security::SecurityRequirement;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::AppError;
use xboard_core::payments::PaymentPayResult;
use xboard_core::services::coupon::{CouponCheckRequest, CouponDto};
use xboard_core::services::gift_card::{
    GiftCardCheckResponse, GiftCardCodeRequest, GiftCardDetailQuery, GiftCardHistoryQuery,
    GiftCardHistoryResponse, GiftCardRedeemResponse, GiftCardTypesResponse, GiftCardUsageDetailDto,
};
use xboard_core::services::order::{
    OrderCancelRequest, OrderCheckoutRequest, OrderDto, OrderFetchQuery, OrderSaveRequest,
    OrderTopupRequest, OrderTradeNoQuery,
};
use xboard_core::services::payment::PaymentMethodItemDto;
use xboard_core::services::plan::{UserPlanFetchQuery, UserPlanFetchResponse};
use xboard_core::services::ticket::{
    TicketCloseRequest, TicketFetchQuery, TicketFetchResponse, TicketImageUploadResponse,
    TicketReplyRequest, TicketSaveRequest, TicketWithdrawRequest,
};
use xboard_core::services::ticket_image::TICKET_IMAGE_MAX_BYTES;
use xboard_core::services::user::{
    ActiveSessionDto, ChangePasswordRequest, CheckLoginResponse, InviteDetailsQuery,
    InviteDetailsResponse, InviteFetchResponse, KnowledgeFetchQuery, KnowledgeFetchResponse,
    NoticeDto, NoticeFetchQuery, NoticeFetchResponse, RemoveSessionRequest, StripePublicKeyRequest,
    TelegramBotInfoDto, TrafficLogDto, UserCommConfigDto, UserInfoDto, UserQuickLoginRequest,
    UserServerFetchResponse, UserSubscribeDto, UserTransferRequest, UserUpdateRequest,
};

use crate::extractors::{AuthUser, ClientIp, FlexibleBody, RequestHostOrigin, RequestOrigin};
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::TicketImageUploadRequest;
use crate::state::AppState;

// =============================================================================
// 1. User Profile, Security, Sessions & Transfers (`V1\User\UserController`)
// =============================================================================

/// `GET /api/v1/user/info` — Authenticated user profile & balances.
#[utoipa::path(
    get,
    path = "/api/v1/user/info",
    tag = "User",
    responses(
        (status = 200, description = "User profile information", body = ApiEnvelope<UserInfoDto>),
        (status = 403, description = "Unauthenticated or banned")
    )
)]
pub async fn user_info(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<UserInfoDto>>> {
    let info = state.user_center_service()?.get_info(user.id).await?;
    Ok(ApiEnvelope::success(info))
}

/// `GET /api/v1/user/resetSecurity` — Regenerate user UUID & subscription token.
/// An empty URL means the reset succeeded but the subscription URL is unavailable.
#[utoipa::path(
    get,
    path = "/api/v1/user/resetSecurity",
    tag = "User",
    responses(
        (status = 200, description = "Reset completed. Data contains the new subscription URL or an empty string if unavailable.", body = ApiEnvelope<String>)
    )
)]
pub async fn user_reset_security(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    RequestOrigin(origin): RequestOrigin,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let url = state
        .user_center_service()?
        .reset_security(user.id, origin.as_deref())
        .await?;
    // Telegram Suite: security notice (token + UUID reset).
    if let Ok(tg) = state.telegram_service()
        && let Some(suite) = tg.suite_service()
    {
        let suite = suite.clone();
        tokio::spawn(async move {
            suite
                .hook_user_security(
                    user.id,
                    "安全信息已重置",
                    "订阅 token 与节点 UUID 已重置，旧订阅链接立即失效。",
                )
                .await;
        });
    }
    Ok(ApiEnvelope::success(url))
}

/// `POST /api/v1/user/changePassword` — Change password and revoke other active sessions.
#[utoipa::path(
    post,
    path = "/api/v1/user/changePassword",
    tag = "User",
    request_body = ChangePasswordRequest,
    responses(
        (status = 200, description = "Password updated", body = ApiEnvelope<bool>),
        (status = 400, description = "Old password mismatch"),
        (status = 422, description = "Validation failed")
    )
)]
pub async fn user_change_password(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<ChangePasswordRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .user_center_service()?
        .change_password(user.id, user.session_id, &req)
        .await?;
    // Telegram Suite: security notice (password changed).
    if ok
        && let Ok(tg) = state.telegram_service()
        && let Some(suite) = tg.suite_service()
    {
        let suite = suite.clone();
        tokio::spawn(async move {
            suite
                .hook_user_security(
                    user.id,
                    "密码已修改",
                    "账号密码已修改；如非本人操作，请立即联系管理员。",
                )
                .await;
        });
    }
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/user/update` — Update expiration and traffic reminder preferences.
#[utoipa::path(
    post,
    path = "/api/v1/user/update",
    tag = "User",
    request_body = UserUpdateRequest,
    responses(
        (status = 200, description = "Preferences updated", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_update(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<UserUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .user_center_service()?
        .update_preferences(user.id, &req)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// `GET /api/v1/user/getSubscribe` — Subscription traffic stats, plan details & subscribe URL.
#[utoipa::path(
    get,
    path = "/api/v1/user/getSubscribe",
    tag = "User",
    responses(
        (status = 200, description = "Subscription details", body = ApiEnvelope<UserSubscribeDto>)
    )
)]
pub async fn user_get_subscribe(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    RequestOrigin(origin): RequestOrigin,
) -> ApiResult<Json<ApiEnvelope<UserSubscribeDto>>> {
    let sub = state
        .user_center_service()?
        .get_subscribe(user.id, origin.as_deref())
        .await?;
    Ok(ApiEnvelope::success(sub))
}

/// `GET /api/v1/user/getStat` — Dashboard counters `[pending_orders, open_tickets, invited_users]`.
#[utoipa::path(
    get,
    path = "/api/v1/user/getStat",
    tag = "User",
    responses(
        (status = 200, description = "User dashboard counters", body = ApiEnvelope<Vec<i64>>)
    )
)]
pub async fn user_get_stat(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<[i64; 3]>>> {
    let stat = state.user_center_service()?.get_stat(user.id).await?;
    Ok(ApiEnvelope::success(stat))
}

/// `GET /api/v1/user/checkLogin` — Verify current session login & admin status.
#[utoipa::path(
    get,
    path = "/api/v1/user/checkLogin",
    tag = "User",
    responses(
        (status = 200, description = "Login status", body = ApiEnvelope<CheckLoginResponse>)
    )
)]
pub async fn user_check_login(
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<CheckLoginResponse>>> {
    Ok(ApiEnvelope::success(CheckLoginResponse {
        is_login: true,
        is_admin: user.is_admin.then_some(true),
    }))
}

/// `POST /api/v1/user/transfer` — Transfer commission balance into account balance (atomic row lock).
#[utoipa::path(
    post,
    path = "/api/v1/user/transfer",
    tag = "User",
    request_body = UserTransferRequest,
    responses(
        (status = 200, description = "Commission transferred", body = ApiEnvelope<bool>),
        (status = 400, description = "Insufficient commission balance"),
        (status = 422, description = "Invalid transfer amount")
    )
)]
pub async fn user_transfer(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<UserTransferRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .user_center_service()?
        .transfer_commission(user.id, &req)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/user/getQuickLoginUrl` — Generate a 60-second one-time quick login URL.
#[utoipa::path(
    post,
    path = "/api/v1/user/getQuickLoginUrl",
    tag = "User",
    request_body = UserQuickLoginRequest,
    responses(
        (status = 200, description = "Quick login URL", body = ApiEnvelope<String>)
    )
)]
pub async fn user_get_quick_login_url(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<UserQuickLoginRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let url = state
        .user_center_service()?
        .get_quick_login_url(user.id, user.session_id, req.redirect.as_deref())
        .await?;
    Ok(ApiEnvelope::success(url))
}

/// `GET /api/v1/user/getActiveSession` — List active Sanctum sessions for the current user.
#[utoipa::path(
    get,
    path = "/api/v1/user/getActiveSession",
    tag = "User",
    responses(
        (status = 200, description = "Active sessions", body = ApiEnvelope<Vec<ActiveSessionDto>>)
    )
)]
pub async fn user_get_active_session(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<Vec<ActiveSessionDto>>>> {
    let sessions = state
        .user_center_service()?
        .get_active_sessions(user.id)
        .await?;
    Ok(ApiEnvelope::success(sessions))
}

/// `POST /api/v1/user/removeActiveSession` — Revoke a specific session by ID.
#[utoipa::path(
    post,
    path = "/api/v1/user/removeActiveSession",
    tag = "User",
    request_body = RemoveSessionRequest,
    responses(
        (status = 200, description = "Session removed", body = ApiEnvelope<bool>)
    )
)]
pub async fn user_remove_active_session(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<RemoveSessionRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .user_center_service()?
        .remove_active_session(user.id, &req)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 2. Orders & Checkout (`V1\User\OrderController`)
// =============================================================================

/// `POST /api/v1/user/order/save` — Create a new subscription order (transactional balance/coupon lock).
#[utoipa::path(
    post,
    path = "/api/v1/user/order/save",
    tag = "Order",
    request_body = OrderSaveRequest,
    responses(
        (status = 200, description = "Created trade_no", body = ApiEnvelope<String>),
        (status = 400, description = "Pending order exists, plan unavailable, or coupon invalid")
    )
)]
pub async fn order_save(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<OrderSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let trade_no = state.order_service()?.create_order(user.id, req).await?;
    Ok(ApiEnvelope::success(trade_no))
}

/// `POST /api/v1/user/order/topup` — Create a plan-less balance top-up order.
///
/// Amount is integer cents; the backend re-validates the range (¥1–¥10,000).
/// The returned `trade_no` goes through the generic `checkout` → gateway
/// callback → settlement flow; settlement credits exactly `total_amount` to
/// `user.balance` and never opens plan entitlements.
#[utoipa::path(
    post,
    path = "/api/v1/user/order/topup",
    tag = "Order",
    request_body = OrderTopupRequest,
    responses(
        (status = 200, description = "Created trade_no", body = ApiEnvelope<String>),
        (status = 400, description = "Amount out of range or a pending order exists")
    )
)]
pub async fn order_topup(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<OrderTopupRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let trade_no = state
        .order_service()?
        .create_topup_order(user.id, req)
        .await?;
    Ok(ApiEnvelope::success(trade_no))
}

/// `POST /api/v1/user/order/checkout` — Settle free order or initiate payment gateway checkout.
#[utoipa::path(
    post,
    path = "/api/v1/user/order/checkout",
    tag = "Order",
    request_body = OrderCheckoutRequest,
    responses(
        (status = 200, description = "Checkout type and payment URL/QR/result", body = PaymentPayResult),
        (status = 400, description = "Order unavailable or gateway failed")
    )
)]
pub async fn order_checkout(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    // Audit #5: checkout takes its base URL from the request Host only —
    // never from Origin/Referer (see `RequestHostOrigin`).
    RequestHostOrigin(origin): RequestHostOrigin,
    FlexibleBody(req): FlexibleBody<OrderCheckoutRequest>,
) -> ApiResult<Json<PaymentPayResult>> {
    let res = state
        .order_service()?
        .checkout(user.id, &req, origin.as_deref())
        .await?;
    Ok(Json(res))
}

/// `GET /api/v1/user/order/check` — Poll current order status integer (`0..=4`).
#[utoipa::path(
    get,
    path = "/api/v1/user/order/check",
    tag = "Order",
    params(
        ("trade_no" = String, Query, description = "Order trade number")
    ),
    responses(
        (status = 200, description = "Order status code", body = ApiEnvelope<i16>)
    )
)]
pub async fn order_check(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<OrderTradeNoQuery>,
) -> ApiResult<Json<ApiEnvelope<i16>>> {
    let status = state
        .order_service()?
        .check_order_status(user.id, &query.trade_no)
        .await?;
    Ok(ApiEnvelope::success(status))
}

/// `GET /api/v1/user/order/detail` — Fetch full order detail with plan, payment & surplus orders.
#[utoipa::path(
    get,
    path = "/api/v1/user/order/detail",
    tag = "Order",
    params(
        ("trade_no" = String, Query, description = "Order trade number")
    ),
    responses(
        (status = 200, description = "Order detail", body = ApiEnvelope<OrderDto>)
    )
)]
pub async fn order_detail(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<OrderTradeNoQuery>,
) -> ApiResult<Json<ApiEnvelope<OrderDto>>> {
    let detail = state
        .order_service()?
        .get_order_detail(user.id, &query.trade_no)
        .await?;
    Ok(ApiEnvelope::success(detail))
}

/// `GET /api/v1/user/order/fetch` — List all orders of the authenticated user.
#[utoipa::path(
    get,
    path = "/api/v1/user/order/fetch",
    tag = "Order",
    params(
        ("status" = Option<i16>, Query, description = "Optional order status filter (0..=3)")
    ),
    responses(
        (status = 200, description = "Order list", body = ApiEnvelope<Vec<OrderDto>>)
    )
)]
pub async fn order_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<OrderFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<Vec<OrderDto>>>> {
    let orders = state
        .order_service()?
        .list_user_orders(user.id, query.status)
        .await?;
    Ok(ApiEnvelope::success(orders))
}

/// `GET /api/v1/user/order/getPaymentMethod` — List enabled payment gateways for checkout.
#[utoipa::path(
    get,
    path = "/api/v1/user/order/getPaymentMethod",
    tag = "Order",
    responses(
        (status = 200, description = "Enabled payment methods", body = ApiEnvelope<Vec<PaymentMethodItemDto>>)
    )
)]
pub async fn order_get_payment_method(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<Vec<PaymentMethodItemDto>>>> {
    let methods = state.payment_service()?.list_enabled_methods().await?;
    Ok(ApiEnvelope::success(methods))
}

/// `POST /api/v1/user/order/cancel` — Cancel a pending order and refund deducted balance.
#[utoipa::path(
    post,
    path = "/api/v1/user/order/cancel",
    tag = "Order",
    request_body = OrderCancelRequest,
    responses(
        (status = 200, description = "Order cancelled", body = ApiEnvelope<bool>),
        (status = 400, description = "Only pending orders can be cancelled")
    )
)]
pub async fn order_cancel(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<OrderCancelRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .order_service()?
        .cancel_user_order(user.id, &req.trade_no)
        .await?;
    // `cancel_order_tx` returns `false` only when the order left PENDING
    // between the check and the locked update (paid/cancelled concurrently).
    // A 200 with `data: false` would read as "cancelled" to a caller that
    // does not inspect the flag — fail closed instead.
    if !ok {
        return Err(AppError::business(409, 409, "订单状态已变更，请刷新后重试").into());
    }
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 3. Plans & Nodes (`PlanController` & `ServerController`)
// =============================================================================

/// `GET /api/v1/user/plan/fetch` — List purchasable plans or fetch a specific plan by ID.
#[utoipa::path(
    get,
    path = "/api/v1/user/plan/fetch",
    tag = "Plan",
    params(
        ("id" = Option<i64>, Query, description = "Optional plan ID")
    ),
    responses(
        (status = 200, description = "Available subscription plan(s)", body = ApiEnvelope<UserPlanFetchResponse>)
    )
)]
pub async fn plan_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<UserPlanFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<UserPlanFetchResponse>>> {
    let res = state
        .plan_service()?
        .fetch_for_user(user.id, query.id)
        .await?;
    Ok(ApiEnvelope::success(res))
}

/// `GET /api/v1/user/server/fetch` — List available proxy nodes with online status and SHA-1 ETag.
#[utoipa::path(
    get,
    path = "/api/v1/user/server/fetch",
    tag = "Server",
    responses(
        (status = 200, description = "Available proxy node list", body = UserServerFetchResponse),
        (status = 304, description = "Node list unchanged (ETag matched)")
    )
)]
pub async fn server_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let (nodes, etag) = state
        .user_center_service()?
        .fetch_user_servers(user.id)
        .await?;

    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        && xboard_core::security::if_none_match_matches(inm, &etag)
    {
        return Ok(StatusCode::NOT_MODIFIED.into_response());
    }

    let mut resp = Json(UserServerFetchResponse { data: nodes }).into_response();
    if let Ok(val) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        resp.headers_mut().insert(ETAG, val);
    }
    Ok(resp)
}

// =============================================================================
// 4. Coupons & Gift Cards (`CouponController` & `GiftCardController`)
// =============================================================================

/// `POST /api/v1/user/coupon/check` — Validate coupon code against plan, period & usage limits.
#[utoipa::path(
    post,
    path = "/api/v1/user/coupon/check",
    tag = "Coupon",
    request_body = CouponCheckRequest,
    responses(
        (status = 200, description = "Valid coupon details", body = ApiEnvelope<CouponDto>),
        (status = 400, description = "Coupon invalid, expired, or ineligible")
    )
)]
pub async fn coupon_check(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<CouponCheckRequest>,
) -> ApiResult<Json<ApiEnvelope<CouponDto>>> {
    let dto = state.coupon_service()?.check(user.id, &req).await?;
    Ok(ApiEnvelope::success(dto))
}

/// `POST /api/v1/user/gift-card/check` — Inspect gift card code eligibility and reward preview.
#[utoipa::path(
    post,
    path = "/api/v1/user/gift-card/check",
    tag = "GiftCard",
    request_body = GiftCardCodeRequest,
    responses(
        (status = 200, description = "Gift card preview & eligibility", body = ApiEnvelope<GiftCardCheckResponse>)
    )
)]
pub async fn gift_card_check(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<GiftCardCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<GiftCardCheckResponse>>> {
    let res = state.gift_card_service()?.check(user.id, &req.code).await?;
    Ok(ApiEnvelope::success(res))
}

/// `POST /api/v1/user/gift-card/redeem` — Redeem a gift card inside an atomic locked transaction.
#[utoipa::path(
    post,
    path = "/api/v1/user/gift-card/redeem",
    tag = "GiftCard",
    request_body = GiftCardCodeRequest,
    responses(
        (status = 200, description = "Gift card redeemed", body = ApiEnvelope<GiftCardRedeemResponse>)
    )
)]
pub async fn gift_card_redeem(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<GiftCardCodeRequest>,
) -> ApiResult<Json<ApiEnvelope<GiftCardRedeemResponse>>> {
    let ua = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let res = state
        .gift_card_service()?
        .redeem(user.id, &req.code, ip, ua)
        .await?;
    Ok(ApiEnvelope::success(res))
}

/// `GET /api/v1/user/gift-card/history` — Paginated gift card redemption history.
#[utoipa::path(
    get,
    path = "/api/v1/user/gift-card/history",
    tag = "GiftCard",
    params(
        ("page" = Option<i64>, Query, description = "Page number (1-based)"),
        ("per_page" = Option<i64>, Query, description = "Items per page (1..=100)")
    ),
    responses(
        (status = 200, description = "Redemption history with pagination", body = GiftCardHistoryResponse)
    )
)]
pub async fn gift_card_history(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<GiftCardHistoryQuery>,
) -> ApiResult<Json<GiftCardHistoryResponse>> {
    let res = state
        .gift_card_service()?
        .history(
            user.id,
            query.page.unwrap_or(1),
            query.per_page.unwrap_or(15),
        )
        .await?;
    Ok(Json(res))
}

/// `GET /api/v1/user/gift-card/detail` — Detailed redemption record by usage ID.
#[utoipa::path(
    get,
    path = "/api/v1/user/gift-card/detail",
    tag = "GiftCard",
    params(
        ("id" = i64, Query, description = "Gift card usage record ID")
    ),
    responses(
        (status = 200, description = "Redemption detail", body = ApiEnvelope<GiftCardUsageDetailDto>),
        (status = 404, description = "Usage record not found")
    )
)]
pub async fn gift_card_detail(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<GiftCardDetailQuery>,
) -> ApiResult<Json<ApiEnvelope<GiftCardUsageDetailDto>>> {
    let detail = state.gift_card_service()?.detail(user.id, query.id).await?;
    Ok(ApiEnvelope::success(detail))
}

/// `GET /api/v1/user/gift-card/types` — List supported gift card template types.
#[utoipa::path(
    get,
    path = "/api/v1/user/gift-card/types",
    tag = "GiftCard",
    responses(
        (status = 200, description = "Gift card type map", body = ApiEnvelope<GiftCardTypesResponse>)
    )
)]
pub async fn gift_card_types(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<GiftCardTypesResponse>>> {
    let types = state.gift_card_service()?.types();
    Ok(ApiEnvelope::success(types))
}

// =============================================================================
// 5. Invitations & Commission Logs (`InviteController`)
// =============================================================================

/// `GET /api/v1/user/invite/save` — Generate a new 8-character invitation code.
#[utoipa::path(
    get,
    path = "/api/v1/user/invite/save",
    tag = "Invite",
    responses(
        (status = 200, description = "Invitation code generated", body = ApiEnvelope<bool>),
        (status = 400, description = "Maximum invite codes reached")
    )
)]
pub async fn invite_save(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state
        .user_center_service()?
        .create_invite_code(user.id)
        .await?;
    Ok(ApiEnvelope::success(ok))
}

/// `GET /api/v1/user/invite/fetch` — Fetch user invite codes and 5-element commission statistics.
#[utoipa::path(
    get,
    path = "/api/v1/user/invite/fetch",
    tag = "Invite",
    responses(
        (status = 200, description = "Invite codes and stats", body = ApiEnvelope<InviteFetchResponse>)
    )
)]
pub async fn invite_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<InviteFetchResponse>>> {
    let info = state
        .user_center_service()?
        .fetch_invite_info(user.id)
        .await?;
    Ok(ApiEnvelope::success(info))
}

/// `GET /api/v1/user/invite/details` — Paginated commission payout log.
#[utoipa::path(
    get,
    path = "/api/v1/user/invite/details",
    tag = "Invite",
    params(
        ("current" = Option<i64>, Query, description = "Page number"),
        ("page_size" = Option<i64>, Query, description = "Page size (min 10)")
    ),
    responses(
        (status = 200, description = "Commission log page", body = InviteDetailsResponse)
    )
)]
pub async fn invite_details(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<InviteDetailsQuery>,
) -> ApiResult<Json<InviteDetailsResponse>> {
    let res = state
        .user_center_service()?
        .fetch_invite_details(user.id, &query)
        .await?;
    Ok(Json(res))
}

// =============================================================================
// 6. Support Tickets & Withdrawals (`TicketController`)
// =============================================================================

/// `GET /api/v1/user/ticket/fetch` — List user tickets or fetch single ticket with message thread.
#[utoipa::path(
    get,
    path = "/api/v1/user/ticket/fetch",
    tag = "Ticket",
    params(
        ("id" = Option<i64>, Query, description = "Optional ticket ID for detail view")
    ),
    responses(
        (status = 200, description = "Ticket list or ticket detail", body = ApiEnvelope<TicketFetchResponse>)
    )
)]
pub async fn ticket_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<TicketFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<TicketFetchResponse>>> {
    let res = state.ticket_service()?.fetch(user.id, query.id).await?;
    Ok(ApiEnvelope::success(res))
}

/// `POST /api/v1/user/ticket/upload` — Upload one image for a support ticket.
///
/// Multipart field `file`: PNG/JPEG/GIF/WebP, at most 5 MiB before
/// compression. The image is compressed server-side (long edge > 1600 px
/// scaled down, JPEG q80) before it is stored under a random name; the
/// returned `/uploads/ticket/…` URL is then attached to a ticket
/// create/reply request (validated there: shape + file exists). Gated by
/// the global `ticket_image_upload_enable` setting (default true);
/// disabled → 403 with a clear message.
#[utoipa::path(
    post,
    path = "/api/v1/user/ticket/upload",
    tag = "Ticket",
    request_body(content = TicketImageUploadRequest, content_type = "multipart/form-data"),
    responses(
        (status = 200, description = "Image uploaded", body = ApiEnvelope<TicketImageUploadResponse>),
        (status = 400, description = "Invalid image (type, size, or compression failed)"),
        (status = 403, description = "Ticket image upload is disabled")
    )
)]
pub async fn ticket_upload_image(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    mut multipart: Multipart,
) -> ApiResult<Json<ApiEnvelope<TicketImageUploadResponse>>> {
    if !state.ticket_service()?.image_upload_enabled().await? {
        return Err(AppError::business(403, 403003, "工单图片上传已关闭").into());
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
        Some(user.id),
    )
    .await?;
    Ok(ApiEnvelope::success(TicketImageUploadResponse {
        url,
        size,
    }))
}

/// `POST /api/v1/user/ticket/save` — Open a new support ticket (enforcing single open ticket lock).
#[utoipa::path(
    post,
    path = "/api/v1/user/ticket/save",
    tag = "Ticket",
    request_body = TicketSaveRequest,
    responses(
        (status = 200, description = "Ticket created", body = ApiEnvelope<bool>),
        (status = 400, description = "User already has an open ticket")
    )
)]
pub async fn ticket_save(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<TicketSaveRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ticket_id = state.ticket_service()?.create(user.id, &req).await?;
    // Telegram Suite: notify bound admins about the new ticket.
    if let Ok(tg) = state.telegram_service()
        && let Some(suite) = tg.suite_service()
    {
        let suite = suite.clone();
        tokio::spawn(async move {
            suite.hook_ticket_created(ticket_id).await;
        });
    }
    Ok(ApiEnvelope::success(true))
}

/// `POST /api/v1/user/ticket/reply` — Reply to an open support ticket.
#[utoipa::path(
    post,
    path = "/api/v1/user/ticket/reply",
    tag = "Ticket",
    request_body = TicketReplyRequest,
    responses(
        (status = 200, description = "Reply submitted", body = ApiEnvelope<bool>)
    )
)]
pub async fn ticket_reply(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<TicketReplyRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.ticket_service()?.reply(user.id, &req).await?;
    // Telegram Suite: notify bound admins about the user reply.
    if ok
        && let Ok(tg) = state.telegram_service()
        && let Some(suite) = tg.suite_service()
    {
        let suite = suite.clone();
        let ticket_id = req.id;
        tokio::spawn(async move {
            suite.hook_ticket_user_replied(ticket_id).await;
        });
    }
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/user/ticket/close` — Close a support ticket.
#[utoipa::path(
    post,
    path = "/api/v1/user/ticket/close",
    tag = "Ticket",
    request_body = TicketCloseRequest,
    responses(
        (status = 200, description = "Ticket closed", body = ApiEnvelope<bool>)
    )
)]
pub async fn ticket_close(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<TicketCloseRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.ticket_service()?.close_by_user(user.id, &req).await?;
    Ok(ApiEnvelope::success(ok))
}

/// `POST /api/v1/user/ticket/withdraw` — Open a commission withdrawal request ticket.
#[utoipa::path(
    post,
    path = "/api/v1/user/ticket/withdraw",
    tag = "Ticket",
    request_body = TicketWithdrawRequest,
    responses(
        (status = 200, description = "Withdrawal ticket created", body = ApiEnvelope<bool>),
        (status = 422, description = "Method unsupported or balance below threshold")
    )
)]
pub async fn ticket_withdraw(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    FlexibleBody(req): FlexibleBody<TicketWithdrawRequest>,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    let ok = state.ticket_service()?.withdraw(user.id, &req).await?;
    Ok(ApiEnvelope::success(ok))
}

// =============================================================================
// 7. Notices, Knowledge Base, Traffic Log, Comm & Telegram
// =============================================================================

/// `GET /api/v1/user/notice/fetch` — Paginated site announcements (5 per page).
#[utoipa::path(
    get,
    path = "/api/v1/user/notice/fetch",
    tag = "Content",
    params(
        ("current" = Option<i64>, Query, description = "Page number (1-based)")
    ),
    responses(
        (status = 200, description = "Paginated notices", body = NoticeFetchResponse)
    )
)]
pub async fn notice_fetch(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
    Query(query): Query<NoticeFetchQuery>,
) -> ApiResult<Json<NoticeFetchResponse>> {
    let res = state.user_center_service()?.fetch_notices(&query).await?;
    Ok(Json(res))
}

/// `GET /api/v1/user/notice/popup` — Announcement to pop up on login
/// (admin-selected, latest by default, `null` when popup disabled).
#[utoipa::path(
    get,
    path = "/api/v1/user/notice/popup",
    tag = "Content",
    responses(
        (status = 200, description = "Login popup notice or null", body = ApiEnvelope<Option<NoticeDto>>)
    )
)]
pub async fn notice_popup(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<Option<NoticeDto>>>> {
    let notice = state.user_center_service()?.fetch_popup_notice().await?;
    Ok(ApiEnvelope::success(notice))
}

/// `GET /api/v1/user/knowledge/fetch` — Fetch knowledge base articles (grouped or single article).
#[utoipa::path(
    get,
    path = "/api/v1/user/knowledge/fetch",
    tag = "Content",
    params(
        ("id" = Option<i64>, Query, description = "Article ID for single view"),
        ("language" = Option<String>, Query, description = "Language filter (e.g. zh-CN, en-US)"),
        ("keyword" = Option<String>, Query, description = "Optional keyword search")
    ),
    responses(
        (status = 200, description = "Knowledge article or grouped list", body = ApiEnvelope<KnowledgeFetchResponse>)
    )
)]
pub async fn knowledge_fetch(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    RequestOrigin(origin): RequestOrigin,
    Query(query): Query<KnowledgeFetchQuery>,
) -> ApiResult<Json<ApiEnvelope<KnowledgeFetchResponse>>> {
    let res = state
        .user_center_service()?
        .fetch_knowledge(user.id, &query, origin.as_deref())
        .await?;
    Ok(ApiEnvelope::success(res))
}

/// `GET /api/v1/user/knowledge/getCategory` — List distinct knowledge base categories.
#[utoipa::path(
    get,
    path = "/api/v1/user/knowledge/getCategory",
    tag = "Content",
    responses(
        (status = 200, description = "Category list", body = ApiEnvelope<Vec<String>>)
    )
)]
pub async fn knowledge_get_category(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<Vec<String>>>> {
    let cats = state
        .user_center_service()?
        .get_knowledge_categories()
        .await?;
    Ok(ApiEnvelope::success(cats))
}

/// `GET /api/v1/user/stat/getTrafficLog` — Current month per-rate user traffic logs.
#[utoipa::path(
    get,
    path = "/api/v1/user/stat/getTrafficLog",
    tag = "Stat",
    responses(
        (status = 200, description = "User traffic log entries", body = ApiEnvelope<Vec<TrafficLogDto>>)
    )
)]
pub async fn stat_get_traffic_log(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<Vec<TrafficLogDto>>>> {
    let logs = state
        .user_center_service()?
        .get_traffic_log(user.id)
        .await?;
    Ok(ApiEnvelope::success(logs))
}

/// `GET /api/v1/user/comm/config` — Authenticated user panel configuration.
#[utoipa::path(
    get,
    path = "/api/v1/user/comm/config",
    tag = "User",
    responses(
        (status = 200, description = "User panel configuration", body = ApiEnvelope<UserCommConfigDto>)
    )
)]
pub async fn user_comm_config(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<UserCommConfigDto>>> {
    let cfg = state.user_center_service()?.get_comm_config().await?;
    Ok(ApiEnvelope::success(cfg))
}

/// `POST /api/v1/user/comm/getStripePublicKey` — Fetch Stripe publishable key for a payment ID.
#[utoipa::path(
    post,
    path = "/api/v1/user/comm/getStripePublicKey",
    tag = "User",
    request_body = StripePublicKeyRequest,
    responses(
        (status = 200, description = "Stripe publishable key", body = ApiEnvelope<String>)
    )
)]
pub async fn user_get_stripe_public_key(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
    FlexibleBody(req): FlexibleBody<StripePublicKeyRequest>,
) -> ApiResult<Json<ApiEnvelope<String>>> {
    let pk = state
        .payment_service()?
        .get_stripe_public_key(req.id)
        .await?;
    Ok(ApiEnvelope::success(pk))
}

/// `GET /api/v1/user/telegram/getBotInfo` — Fetch configured Telegram Bot username.
#[utoipa::path(
    get,
    path = "/api/v1/user/telegram/getBotInfo",
    tag = "User",
    responses(
        (status = 200, description = "Telegram bot info", body = ApiEnvelope<TelegramBotInfoDto>)
    )
)]
pub async fn user_telegram_get_bot_info(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult<Json<ApiEnvelope<TelegramBotInfoDto>>> {
    let info = state.user_center_service()?.get_telegram_bot_info().await?;
    Ok(ApiEnvelope::success(info))
}

// =============================================================================
// Routers
// =============================================================================

/// V1 User routes all require the `AuthUser` extractor.
pub fn user_v1_openapi_router() -> OpenApiRouter<AppState> {
    let mut router = OpenApiRouter::new()
        // Account & Security
        .routes(routes!(user_info))
        .routes(routes!(user_reset_security))
        .routes(routes!(user_change_password))
        .routes(routes!(user_update))
        .routes(routes!(user_get_subscribe))
        .routes(routes!(user_get_stat))
        .routes(routes!(user_check_login))
        .routes(routes!(user_transfer))
        .routes(routes!(user_get_quick_login_url))
        .routes(routes!(user_get_active_session))
        .routes(routes!(user_remove_active_session))
        // Orders
        .routes(routes!(order_save))
        .routes(routes!(order_topup))
        .routes(routes!(order_checkout))
        .routes(routes!(order_check))
        .routes(routes!(order_detail))
        .routes(routes!(order_fetch))
        .routes(routes!(order_get_payment_method))
        .routes(routes!(order_cancel))
        // Plans & Servers
        .routes(routes!(plan_fetch))
        .routes(routes!(server_fetch))
        // Coupons
        .routes(routes!(coupon_check))
        // Gift Cards
        .routes(routes!(gift_card_check))
        .routes(routes!(gift_card_redeem))
        .routes(routes!(gift_card_history))
        .routes(routes!(gift_card_detail))
        .routes(routes!(gift_card_types))
        // Invites
        .routes(routes!(invite_save))
        .routes(routes!(invite_fetch))
        .routes(routes!(invite_details))
        // Tickets
        .routes(routes!(ticket_fetch))
        .routes(routes!(ticket_upload_image))
        .routes(routes!(ticket_save))
        .routes(routes!(ticket_reply))
        .routes(routes!(ticket_close))
        .routes(routes!(ticket_withdraw))
        // Content, Stats, Comm, Telegram
        .routes(routes!(notice_fetch))
        .routes(routes!(notice_popup))
        .routes(routes!(knowledge_fetch))
        .routes(routes!(knowledge_get_category))
        .routes(routes!(stat_get_traffic_log))
        .routes(routes!(user_comm_config))
        .routes(routes!(user_get_stripe_public_key))
        .routes(routes!(user_telegram_get_bot_info));

    for path in router.get_openapi_mut().paths.paths.values_mut() {
        for operation in path.get.iter_mut().chain(&mut path.post) {
            operation.security = Some(vec![SecurityRequirement::new(
                "bearer_auth",
                [] as [&str; 0],
            )]);
        }
    }
    router
}

/// V2 User compatibility router (`app/Http/Routes/V2/UserRoute.php`).
pub fn user_v2_router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/user/info", get(user_info))
        .route("/api/v2/user/resetSecurity", get(user_reset_security))
}
