use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::payments::NotifyRequest;
use xboard_core::payments::btcpay::{PAID_OVER, PAID_PARTIAL};
use xboard_core::payments::coinpayments::{COIN_AMOUNT_MISMATCH, mismatch_detail};
use xboard_core::services::guest::{GuestCommConfig, PublicPlanDto};
use xboard_core::services::order::{
    GatewayReconciliation, PossibleDuplicateAfterFallbackAlert, clawback_recon_reason_eligible,
};
use xboard_core::services::payment::PaymentNotifyOutcome;
use xboard_core::services::telegram::{TelegramWebhookQuery, TelegramWebhookUpdate};

use crate::response::{ApiEnvelope, ApiError, ApiResult};
use crate::state::AppState;

/// `GET /api/v1/guest/comm/config` — Public site & auth configuration.
#[utoipa::path(
    get,
    path = "/api/v1/guest/comm/config",
    tag = "Guest",
    responses(
        (status = 200, description = "Public site configuration", body = ApiEnvelope<GuestCommConfig>)
    )
)]
pub async fn guest_comm_config(
    State(state): State<AppState>,
) -> ApiResult<Json<ApiEnvelope<GuestCommConfig>>> {
    let cfg = state.guest_service()?.get_comm_config().await?;
    Ok(ApiEnvelope::success(cfg))
}

/// `GET /api/v1/guest/login-background.css` — Tiny stylesheet that sets
/// the login-page background photo from the current
/// `frontend_background_url` setting, so the browser starts downloading
/// the image while parsing HTML — before JS runs and before the guest
/// config API returns. Without it, the first paint has no background
/// URL at all and the login page flashes its gradient on first visit.
///
/// The rule targets `.login-background`, which exists as a static div
/// in `web-user/index.html` (so the selector matches during parse)
/// and is also rendered by `LoginShell` once React takes over.
///
/// Two URLs: the PC URL (`frontend_background_url`) is the base rule;
/// the mobile URL (`frontend_background_url_mobile`) overrides it
/// inside `@media(max-width:900px)` — the same 900px breakpoint the
/// login layout and `LoginShell`'s `matchMedia` detection use, so the
/// first-paint photo and the React photo always agree. Fallback: each
/// side falls back to the other when empty, so a single configured URL
/// covers both; when both are empty no rule is emitted.
///
/// `Cache-Control: no-store`: the admin may change or clear the URL at
/// any time, so the browser must re-fetch this on every page load (it
/// is a few dozen bytes). The image itself is cached by the browser
/// under its own headers.
///
/// Not part of the OpenAPI document (raw CSS, not a JSON envelope):
/// registered as a plain axum route on the guest router, so
/// `openapi.json` is unaffected.
pub async fn guest_login_background_css(State(state): State<AppState>) -> ApiResult<Response> {
    let cfg = state.guest_service()?.get_comm_config().await?;
    let pc = sanitize_background_url(cfg.frontend_background_url);
    let mobile = sanitize_background_url(cfg.frontend_background_url_mobile);
    let effective_pc = pc.clone().or_else(|| mobile.clone());
    let effective_mobile = mobile.or(pc);
    let css = match (effective_pc, effective_mobile) {
        (None, None) => "/* no custom login background */".to_string(),
        (Some(pc_url), Some(mobile_url)) if pc_url == mobile_url => {
            format!(".login-background{{background-image:url(\"{pc_url}\")}}")
        }
        (Some(pc_url), Some(mobile_url)) => {
            format!(
                ".login-background{{background-image:url(\"{pc_url}\")}}@media(max-width:900px){{.login-background{{background-image:url(\"{mobile_url}\")}}}}"
            )
        }
        (Some(url), None) | (None, Some(url)) => {
            format!(".login-background{{background-image:url(\"{url}\")}}")
        }
    };
    Ok((
        [
            (CONTENT_TYPE, "text/css; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
        ],
        css,
    )
        .into_response())
}

/// Only an http(s) link is accepted. Quotes, backslashes and newlines
/// are stripped so the value cannot break out of the CSS `url("…")`.
fn sanitize_background_url(raw: Option<String>) -> Option<String> {
    let u = raw?.trim().to_string();
    let lower = u.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    Some(u.replace(['"', '\\', '\n', '\r'], ""))
}

/// `GET /api/v1/guest/plan/fetch` — Publicly visible & purchasable subscription plans.
#[utoipa::path(
    get,
    path = "/api/v1/guest/plan/fetch",
    tag = "Guest",
    responses(
        (status = 200, description = "Available subscription plans", body = ApiEnvelope<Vec<PublicPlanDto>>)
    )
)]
pub async fn guest_plan_fetch(
    State(state): State<AppState>,
) -> ApiResult<Json<ApiEnvelope<Vec<PublicPlanDto>>>> {
    let plans = state.guest_service()?.fetch_available_plans().await?;
    Ok(ApiEnvelope::success(plans))
}

/// BH-L1 admin alert for a newly-created AU-L2
/// `possible_duplicate_after_fallback` reconciliation row. Mirrors the
/// LatePayment/AmountMismatch message shape (same separator, same
/// `SendTelegramAdmin` job, `include_staff: true` at the dispatch site);
/// those alerts have no dedicated switch — dispatch is gated only by a
/// configured job dispatcher, and delivery by the Telegram bot token /
/// bound admin ids in `send_message_with_admin`.
fn fallback_duplicate_alert_text(
    alert: &PossibleDuplicateAfterFallbackAlert,
    method: &str,
) -> String {
    let amount_yuan =
        xboard_core::services::telegram::cents_to_yuan_string(alert.paid_amount_cents);
    let expected_yuan =
        xboard_core::services::telegram::cents_to_yuan_string(alert.expected_amount_cents);
    format!(
        "⚠️疑似重复收款待核对（已登记 #{}）\n———————————————\n原因：{}\n实付：{amount_yuan}元 / 应付：{expected_yuan}元\n支付接口：{method}\n本站订单：`{}`（订单 ID：{}）\n回调单号：`{}`\n处理：请到支付网关核对；若确认是第二笔独立付款，请退款；若只是同一笔付款的 payment_intent 事件，在后台对账队列确认即可。",
        alert.reconciliation_id, alert.reason, alert.trade_no, alert.order_id, alert.callback_no
    )
}

// Persist one reason for unknown fiat amounts, keeping the gateway's
// actual evidence in notes. BTCPay reports status in the invoice lookup.
fn coin_discrepancy(reason: &str, req: &NotifyRequest) -> ApiResult<Option<String>> {
    let status = match reason {
        PAID_OVER => "PaidOver",
        PAID_PARTIAL => "PaidPartial",
        COIN_AMOUNT_MISMATCH => return Ok(Some(mismatch_detail(req)?)),
        _ => return Ok(None),
    };
    Ok(Some(format!(
        "; BTCPay additionalStatus={status}, fiat paid unknown"
    )))
}

async fn handle_payment_notify(
    state: AppState,
    method: String,
    uuid: String,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    raw_body: Bytes,
) -> ApiResult<Response> {
    let mut header_map = HashMap::with_capacity(headers.len());
    for (k, v) in &headers {
        if let Ok(val_str) = v.to_str() {
            header_map.insert(k.as_str().to_ascii_lowercase(), val_str.to_string());
        }
    }

    let is_json = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

    let mut form = BTreeMap::new();
    if !raw_body.is_empty() && !is_json {
        for (k, v) in url::form_urlencoded::parse(&raw_body) {
            form.insert(k.into_owned(), v.into_owned());
        }
    }

    let notify_req = NotifyRequest {
        headers: header_map,
        query,
        form,
        raw_body: raw_body.to_vec(),
    };

    let outcome = state
        .payment_service()?
        .verify_notify(&method, &uuid, &notify_req)
        .await?;

    match outcome {
        PaymentNotifyOutcome::Ignored { custom_result } => Ok(custom_result.into_response()),
        // Record only. A discrepancy cannot grant or revoke entitlements.
        PaymentNotifyOutcome::Reconciliation {
            payment_id,
            reason,
            trade_no,
            callback_no,
            amount_cents,
            currency: _currency,
            custom_result,
        } => {
            let method = if method.trim().is_empty() {
                format!("渠道ID {payment_id}")
            } else {
                method.clone()
            };
            let detail = coin_discrepancy(&reason, &notify_req)?;
            let coin_mismatch = detail.is_some();
            let reason = if coin_mismatch {
                COIN_AMOUNT_MISMATCH.to_owned()
            } else {
                reason
            };
            let recorded = state
                .order_service()?
                .record_gateway_event(GatewayReconciliation {
                    trade_no: trade_no.clone(),
                    payment_id,
                    callback_no: callback_no.clone(),
                    amount_cents,
                    reason: reason.clone(),
                    detail,
                })
                .await?;
            tracing::error!(
                payment_id,
                reason = %reason,
                trade_no = ?trade_no,
                callback_no = %callback_no,
                amount_cents,
                recorded = ?recorded,
                "gateway event requires reconciliation"
            );
            let alert_worthy = match &recorded {
                Some((_, _, inserted)) => *inserted,
                None => true,
            };
            if alert_worthy && let Some(ref dispatcher) = state.job_dispatcher {
                let amount_yuan =
                    xboard_core::services::telegram::cents_to_yuan_string(amount_cents);
                let recon_text = match &recorded {
                    Some((recon_id, tno, _)) => {
                        format!("已登记对账 #{recon_id}，本站订单：`{tno}`")
                    }
                    None => "未能匹配本站订单，请到支付网关核对".to_string(),
                };
                let text = if clawback_recon_reason_eligible(&reason) {
                    format!(
                        "⚠️支付网关拒付/退款事件待处理\n———————————————\n原因：{reason}\n金额：{amount_yuan}元\n支付接口：{method}\n{recon_text}\n回调单号：`{callback_no}`\n处理：先在支付网关确认钱是否已退/被拒付，再到后台对账页一键收回套餐权益和佣金（登记本身不会向网关退款）。"
                    )
                } else {
                    let amount = if coin_mismatch {
                        "币数不符，法币实付待核".to_string()
                    } else {
                        format!("{amount_yuan}元")
                    };
                    format!(
                        "⚠️收款待核对\n原因：{reason}\n金额：{amount}\n支付接口：{method}\n{recon_text}\n回调单号：`{callback_no}`\n本次通知未开通，请核对网关实收后登记处理结果。"
                    )
                };
                // M15: await the real enqueue on the callback path.
                if let Err(err) = dispatcher
                    .dispatch(xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                        text,
                        include_staff: true,
                    })
                    .await
                {
                    tracing::warn!(error = %err, "failed to enqueue reconciliation Telegram alert (non-fatal)");
                }
            }
            if coin_mismatch && recorded.is_none() {
                return Err(xboard_core::error::AppError::business(
                    503,
                    503,
                    "Receipt not recorded",
                )
                .into());
            }
            Ok(custom_result.into_response())
        }
        PaymentNotifyOutcome::Verified {
            payment_id,
            notify: verified,
        } => {
            let method = if method.trim().is_empty() {
                format!("渠道ID {payment_id}")
            } else {
                method.clone()
            };
            let paid_outcome = state
                .order_service()?
                .mark_paid_and_open_verified(
                    &verified.trade_no,
                    &verified.callback_no,
                    verified.paid_amount_cents,
                    payment_id,
                    verified.currency.clone(),
                    verified.user_id,
                )
                .await?;
            match paid_outcome {
                xboard_core::services::order::PaidOutcome::Opened {
                    duplicate_alert, ..
                } => {
                    // Round-7 A7-P2-2: alert BEFORE the fallible OrderHandle
                    // enqueue below -- its failure returns Err and would
                    // otherwise swallow this alert forever (retry sees
                    // inserted=false). Round-6 V3 (A6-M1): distinct second payment
                    // recorded while PROCESSING -- alert admins,
                    // inserted-only so retries do not re-alert.
                    if let Some(alert) = duplicate_alert.as_deref()
                        && let Some(ref dispatcher) = state.job_dispatcher
                        && let Err(err) = dispatcher
                            .dispatch(xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                                text: fallback_duplicate_alert_text(alert, &method),
                                include_staff: true,
                            })
                            .await
                    {
                        tracing::warn!(error = %err, "failed to enqueue PROCESSING duplicate alert (non-fatal)");
                    }
                    if let Some(ref dispatcher) = state.job_dispatcher {
                        // F-23: `OrderHandle` completes the paid order's opening. If the
                        // queue is down and this dispatch is swallowed, the order stays
                        // PROCESSING and a paid user never gets their plan. Fail the
                        // callback (no gateway "success" ack) so the gateway retries the
                        // callback, which re-runs this branch idempotently.
                        // M15: await the REAL enqueue before acking —
                        // try_dispatch spawned and returned Ok even if
                        // the insert later failed, defeating the
                        // no-ack-on-enqueue-failure protection.
                        if let Err(err) = dispatcher
                            .dispatch(xboard_jobs::queue::AsyncJob::OrderHandle {
                                trade_no: verified.trade_no.clone(),
                            })
                            .await
                        {
                            tracing::error!(
                                trade_no = %verified.trade_no,
                                error = %err,
                                "failed to enqueue OrderHandle after verified payment; \
                                 withholding gateway success ack so the callback is retried"
                            );
                            return Err(ApiError(err));
                        }
                        // Telegram Suite owns payment/order notifications when
                        // installed (rich template, dedupe
                        // payment:success:<id> / order:opened:<id>);
                        // otherwise the legacy plain-text admin message.
                        // Best-effort only — never fail a paid callback.
                        let suite_handled = state
                            .telegram_service()
                            .ok()
                            .and_then(|tg| tg.suite_service())
                            .is_some_and(|suite| {
                                let suite = suite.clone();
                                let trade_no = verified.trade_no.clone();
                                tokio::spawn(async move {
                                    suite.hook_payment_opened(&trade_no).await;
                                });
                                true
                            });
                        if !suite_handled {
                            let amount_yuan = xboard_core::services::telegram::cents_to_yuan_string(
                                verified.paid_amount_cents,
                            );
                            if let Err(err) = dispatcher.dispatch(
                                xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                                    text: format!(
                                        "💰成功收款{amount_yuan}元\n———————————————\n支付接口：{method}\n本站订单：`{}`",
                                        verified.trade_no
                                    ),
                                    include_staff: true,
                                },
                            )
                            .await
                            {
                                // Best-effort admin notification only — never fail a paid
                                // callback over it.
                                tracing::warn!(
                                    trade_no = %verified.trade_no,
                                    error = %err,
                                    "failed to enqueue paid-order Telegram notification (non-fatal)"
                                );
                            }
                        }
                    }
                    let reply = verified
                        .custom_result
                        .unwrap_or_else(|| "success".to_string());
                    Ok(reply.into_response())
                }
                xboard_core::services::order::PaidOutcome::AlreadyProcessed {
                    status:
                        xboard_core::models::Order::STATUS_COMPLETED
                        | xboard_core::models::Order::STATUS_DISCOUNTED
                        | xboard_core::services::order::ORDER_STATUS_CLAWED_BACK,
                    fallback_duplicate_alert,
                } => {
                    // BH-L1: the settlement transaction has committed by
                    // the time this outcome returns. Alert admins only
                    // when it newly created the AU-L2 fallback row
                    // (exact retries / reverse matches / PI-event
                    // refreshes carry no alert metadata). Fire-and-forget
                    // exactly like the LatePayment/AmountMismatch alerts:
                    // a dispatch failure is logged, never propagated, so
                    // the gateway ack below is unchanged.
                    if let Some(alert) = fallback_duplicate_alert.as_deref() {
                        tracing::warn!(
                            order_id = alert.order_id,
                            trade_no = %alert.trade_no,
                            reconciliation_id = alert.reconciliation_id,
                            payment_id,
                            callback_no = %alert.callback_no,
                            paid_amount_cents = alert.paid_amount_cents,
                            expected_amount_cents = alert.expected_amount_cents,
                            "AU-L2 fallback reconciliation row created; acking gateway and alerting admins"
                        );
                        if let Some(ref dispatcher) = state.job_dispatcher
                            && let Err(err) = dispatcher
                                .dispatch(xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                                    text: fallback_duplicate_alert_text(alert, &method),
                                    include_staff: true,
                                })
                                .await
                        {
                            tracing::warn!(
                                trade_no = %alert.trade_no,
                                reconciliation_id = alert.reconciliation_id,
                                error = %err,
                                "failed to enqueue AU-L2 fallback Telegram alert (non-fatal)"
                            );
                        }
                    }
                    let reply = verified
                        .custom_result
                        .unwrap_or_else(|| "success".to_string());
                    Ok(reply.into_response())
                }
                xboard_core::services::order::PaidOutcome::LatePaymentRecorded {
                    order_id,
                    trade_no,
                    reconciliation_id,
                    paid_amount_cents,
                    reason,
                    inserted,
                } => {
                    tracing::error!(
                        order_id,
                        trade_no = %trade_no,
                        reconciliation_id,
                        payment_id,
                        callback_no = %verified.callback_no,
                        paid_amount_cents,
                        reason = %reason,
                        "Verified payment callback arrived for non-payable order; recorded reconciliation/refund entry and withheld gateway success ack"
                    );
                    if inserted && let Some(ref dispatcher) = state.job_dispatcher {
                        let amount_yuan = xboard_core::services::telegram::cents_to_yuan_string(
                            paid_amount_cents,
                        );
                        let _ = dispatcher.dispatch(
                            xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                                text: format!(
                                    "⚠️异常收款待对账/退款（已登记 #{reconciliation_id}）\n———————————————\n原因：{reason}\n金额：{amount_yuan}元\n支付接口：{method}\n本站订单：`{trade_no}`\n回调单号：`{}`",
                                    verified.callback_no
                                ),
                                include_staff: true,
                            },
                        )
                        .await;
                    }
                    Err(xboard_core::error::AppError::business(
                        409,
                        409,
                        format!(
                            "Order {trade_no} cannot be opened ({reason}); late payment recorded for reconciliation (#{reconciliation_id})"
                        ),
                    )
                    .into())
                }
                xboard_core::services::order::PaidOutcome::AmountMismatchRecorded {
                    order_id,
                    trade_no,
                    reconciliation_id,
                    paid_amount_cents,
                    expected_amount_cents,
                    reason,
                    inserted,
                } => {
                    // Audit pass 2 H-1: the gateway took money that cannot
                    // settle this order. Ack success so the gateway stops
                    // retrying (no amount will ever match), and alert admins
                    // — the reconciliation row is where the money is tracked.
                    tracing::error!(
                        order_id,
                        trade_no = %trade_no,
                        reconciliation_id,
                        payment_id,
                        callback_no = %verified.callback_no,
                        paid_amount_cents,
                        expected_amount_cents,
                        reason = %reason,
                        "Verified payment callback amount/currency mismatched the checkout snapshot; recorded reconciliation/refund entry and acked the gateway"
                    );
                    if inserted && let Some(ref dispatcher) = state.job_dispatcher {
                        let amount_yuan = xboard_core::services::telegram::cents_to_yuan_string(
                            paid_amount_cents,
                        );
                        let expected_yuan = xboard_core::services::telegram::cents_to_yuan_string(
                            expected_amount_cents,
                        );
                        let _ = dispatcher.dispatch(
                            xboard_jobs::queue::AsyncJob::SendTelegramAdmin {
                                text: format!(
                                    "⚠️异常收款待对账/退款（已登记 #{reconciliation_id}）\n———————————————\n原因：{reason}\n实付：{amount_yuan}元 / 应付：{expected_yuan}元\n支付接口：{method}\n本站订单：`{trade_no}`\n回调单号：`{}`",
                                    verified.callback_no
                                ),
                                include_staff: true,
                            },
                        )
                        .await;
                    }
                    let reply = verified
                        .custom_result
                        .unwrap_or_else(|| "success".to_string());
                    Ok(reply.into_response())
                }
                xboard_core::services::order::PaidOutcome::AlreadyProcessed { status, .. } => {
                    tracing::error!(
                        trade_no = %verified.trade_no,
                        payment_id,
                        callback_no = %verified.callback_no,
                        status,
                        "Verified payment callback arrived for order in non-paid terminal status; withholding gateway success ack"
                    );
                    Err(xboard_core::error::AppError::business(
                        409,
                        409,
                        format!(
                            "Order {} cannot be settled in status {status}",
                            verified.trade_no
                        ),
                    )
                    .into())
                }
            }
        }
    }
}

/// `GET /api/v1/guest/payment/notify/{method}/{uuid}` — Asynchronous payment gateway callback (GET).
#[utoipa::path(
    get,
    path = "/api/v1/guest/payment/notify/{method}/{uuid}",
    tag = "Guest",
    params(
        ("method" = String, Path, description = "Payment driver identifier (e.g. EPay, AlipayF2F, StripeCheckout)"),
        ("uuid" = String, Path, description = "Payment instance UUID")
    ),
    responses(
        (status = 200, description = "Gateway acknowledgment string (e.g. success / IPN OK)", body = String),
        (status = 400, description = "Order not found or gateway mismatch"),
        (status = 422, description = "Signature verification failed")
    )
)]
pub async fn guest_payment_notify_get(
    State(state): State<AppState>,
    Path((method, uuid)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Response> {
    handle_payment_notify(state, method, uuid, headers, query, Bytes::new()).await
}

/// `POST /api/v1/guest/payment/notify/{method}/{uuid}` — Asynchronous payment gateway callback / Webhook (POST).
#[utoipa::path(
    post,
    path = "/api/v1/guest/payment/notify/{method}/{uuid}",
    tag = "Guest",
    params(
        ("method" = String, Path, description = "Payment driver identifier (e.g. EPay, AlipayF2F, StripeCheckout, BTCPay, Coinbase, MGate)"),
        ("uuid" = String, Path, description = "Payment instance UUID")
    ),
    request_body(
        description = "Send the gateway's original bytes and required headers. Some channels supply their fields in the query string. Verification uses the raw payload specific to each gateway.",
        content(
            (String = "text/plain"),
            (BTreeMap<String, String> = "application/x-www-form-urlencoded"),
            (serde_json::Value = "application/json")
        )
    ),
    responses(
        (status = 200, description = "Gateway acknowledgment string (e.g. success / IPN OK)", body = String),
        (status = 400, description = "Order not found or gateway mismatch"),
        (status = 422, description = "Signature verification failed")
    )
)]
pub async fn guest_payment_notify_post(
    State(state): State<AppState>,
    Path((method, uuid)): Path<(String, String)>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    raw_body: Bytes,
) -> ApiResult<Response> {
    handle_payment_notify(state, method, uuid, headers, query, raw_body).await
}

/// `POST /api/v1/guest/telegram/webhook` — Telegram Bot Webhook command & ticket reply handler.
#[utoipa::path(
    post,
    path = "/api/v1/guest/telegram/webhook",
    tag = "Guest",
    params(
        ("access_token" = Option<String>, Query, description = "DEPRECATED legacy MD5 hash of the Telegram Bot token; ignored when a webhook secret is configured (F-26)")
    ),
    request_body = TelegramWebhookUpdate,
    responses(
        (status = 200, description = "Webhook processed", body = ApiEnvelope<bool>),
        (status = 401, description = "Invalid webhook secret token")
    )
)]
pub async fn guest_telegram_webhook(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TelegramWebhookQuery>,
    body: Bytes,
) -> ApiResult<Json<ApiEnvelope<bool>>> {
    // E7-P2-13: 1 MiB cap before JSON parse (Telegram updates are
    // far smaller); secret verification still gates dispatch.
    if body.len() > 1024 * 1024 {
        return Err(ApiError(xboard_core::error::AppError::business(
            413,
            413,
            "Payload too large",
        )));
    }
    let update: TelegramWebhookUpdate = serde_json::from_slice(&body).map_err(|_| {
        ApiError(xboard_core::error::AppError::validation(
            "Invalid webhook payload",
        ))
    })?;
    let secret_header = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok());
    state
        .telegram_service()?
        .handle_webhook_verified(query.access_token.as_deref(), secret_header, &update)
        .await?;
    Ok(ApiEnvelope::success(true))
}

/// M01 uuid-only notify handlers (no driver name in the URL). Legacy
/// `notify/{method}/{uuid}` above remains for in-flight checkouts.
pub async fn guest_payment_notify_uuid_get(
    State(state): State<AppState>,
    Path(uuid): Path<String>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> ApiResult<Response> {
    handle_payment_notify(state, String::new(), uuid, headers, query, Bytes::new()).await
}

pub async fn guest_payment_notify_uuid_post(
    State(state): State<AppState>,
    Path(uuid): Path<String>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    raw_body: Bytes,
) -> ApiResult<Response> {
    handle_payment_notify(state, String::new(), uuid, headers, query, raw_body).await
}

pub fn guest_openapi_router() -> OpenApiRouter<AppState> {
    let mut router = OpenApiRouter::new()
        .routes(routes!(guest_comm_config))
        .routes(routes!(guest_plan_fetch))
        .routes(routes!(guest_payment_notify_get))
        .routes(routes!(guest_payment_notify_post))
        .routes(routes!(guest_telegram_webhook))
        // Raw-CSS endpoint (not a JSON API): plain route, intentionally
        // absent from the OpenAPI document.
        .route(
            "/api/v1/guest/payment/notify/{uuid}",
            get(guest_payment_notify_uuid_get).post(guest_payment_notify_uuid_post),
        )
        .route(
            "/api/v1/guest/login-background.css",
            get(guest_login_background_css),
        );

    // Query-only POSTs need no body. Option<T> would also make the
    // text and form values nullable when a body is present.
    if let Some(utoipa::openapi::RefOr::T(body)) = router
        .get_openapi_mut()
        .paths
        .paths
        .get_mut("/api/v1/guest/payment/notify/{method}/{uuid}")
        .and_then(|path| path.post.as_mut())
        .and_then(|operation| operation.request_body.as_mut())
    {
        body.required = None;
    }
    router
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btcpay_discrepancy_uses_invoice_status_only() {
        let req = NotifyRequest::default();
        for (reason, status) in [(PAID_OVER, "PaidOver"), (PAID_PARTIAL, "PaidPartial")] {
            let text = coin_discrepancy(reason, &req).unwrap().unwrap();
            assert!(text.contains(status) && text.contains("fiat paid unknown"));
        }
        assert_eq!(coin_discrepancy("gateway_refund", &req).unwrap(), None);
    }

    #[test]
    fn fallback_duplicate_alert_text_is_detailed() {
        let alert = PossibleDuplicateAfterFallbackAlert {
            reason: "possible_duplicate_after_fallback".to_string(),
            order_id: 20,
            trade_no: "ORD-AXAZ4-20".to_string(),
            reconciliation_id: 7,
            paid_amount_cents: 1000,
            expected_amount_cents: 1000,
            callback_no: "pi_3AXAZ4FALLBACK".to_string(),
        };
        let text = fallback_duplicate_alert_text(&alert, "StripeCheckout");
        assert!(text.contains("已登记 #7"));
        assert!(text.contains("possible_duplicate_after_fallback"));
        assert!(text.contains("实付：10.00元 / 应付：10.00元"));
        assert!(text.contains("支付接口：StripeCheckout"));
        assert!(text.contains("本站订单：`ORD-AXAZ4-20`（订单 ID：20）"));
        assert!(text.contains("回调单号：`pi_3AXAZ4FALLBACK`"));
        assert!(text.contains("第二笔独立付款，请退款"));
        assert!(text.contains("同一笔付款的 payment_intent 事件"));
    }
}
