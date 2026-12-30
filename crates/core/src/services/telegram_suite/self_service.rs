//! Self-service (`/start` and the user commands).
//!
//! Original `Features/SelfService.php` (624 lines). Commands:
//! `/start /account /nodes /invite /group /tickets /ticket /ticketnew
//! /reminders /digest` (+ `/traffic` and `/checkin`, which belong to
//! Engagement). The public bot command menu never lists `/admin`.
//!
//! Ticket replies by message reply use the markers
//! `TS-TICKET#id` (admin) / `TS-YOUR-TICKET#id` (user); photos in a
//! ticket reply become `[Telegram图片:<file_id>]`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::AppResult;
use crate::models::User;
use crate::models::{Order, PlanPeriod};
use crate::payments::PaymentPayResult;
use crate::security::origin_url;
use crate::services::order::{OrderCheckoutRequest, OrderSaveRequest, OrderTopupRequest};
use crate::services::random_hex_32;
use crate::services::telegram_suite::notifications;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates::{self, inline_keyboard};

pub const TICKET_SUBJECT_MAX: usize = 150;
pub const TICKET_BODY_MAX: usize = 4000;

/// Self-service subscription reset: at most one reset per user per hour.
pub const SELF_RESET_COOLDOWN_SECS: i64 = 3600;
/// Confirm-nonce action for a self-service reset (see `create_confirm`).
pub const SELF_RESET_ACTION: &str = "self_reset";

/// Handles a self-service command. `args` are the words after the
/// command. Returns `true` when handled.
pub async fn handle_self_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: Option<&User>,
    command: &str,
    args: &[String],
) -> AppResult<bool> {
    match command {
        "start" => {
            // R7/E-M25: /start is a self-service surface too.
            if !svc.config().await.self_service {
                svc.reply(chat_id, &templates::feature_disabled("自助服务"))
                    .await?;
                return Ok(true);
            }
            match user {
                None => {
                    let app_url = svc.app_url().await.unwrap_or_default();
                    let (text, keyboard) = templates::start_unbound(&app_url);
                    svc.send_interactive(chat_id, &text, keyboard).await?;
                }
                Some(user) => {
                    let (text, keyboard) = templates::start_bound(&user.email, user.is_admin);
                    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
                }
            }
            Ok(true)
        }
        "account" | "nodes" | "invite" | "group" | "tickets" | "ticket" | "ticketnew"
        | "reminders" | "digest" | "resetsub" | "topup" | "renew" => {
            let Some(user) = user else {
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(true);
            };
            let cfg = svc.config().await;
            if !cfg.self_service {
                svc.reply(chat_id, &templates::feature_disabled("自助服务"))
                    .await?;
                return Ok(true);
            }
            // R7/E-M25: banned users keep read-only account/ticket
            // views but cannot reset subscription or pay.
            if user.banned && matches!(command, "resetsub" | "topup" | "renew") {
                svc.reply(chat_id, &templates::checkin_banned()).await?;
                return Ok(true);
            }
            match command {
                "account" => cmd_account(svc, chat_id, user).await?,
                "nodes" => cmd_nodes(svc, chat_id, user).await?,
                "invite" => cmd_invite(svc, chat_id, user).await?,
                "group" => cmd_group(svc, chat_id, user).await?,
                "tickets" => cmd_tickets(svc, chat_id, user).await?,
                "ticket" => cmd_ticket(svc, chat_id, user, args).await?,
                "ticketnew" => cmd_ticketnew(svc, chat_id, user, args).await?,
                "reminders" => cmd_reminders(svc, chat_id, user).await?,
                "digest" => cmd_digest(svc, chat_id, user, args).await?,
                "resetsub" => cmd_resetsub(svc, chat_id, user).await?,
                "topup" => cmd_topup(svc, chat_id, user).await?,
                "renew" => cmd_renew(svc, chat_id, user).await?,
                _ => unreachable!(),
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

async fn cmd_account(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let plan_name = match user.plan_id {
        Some(pid) => store::find_plan_by_id(&svc.pool, pid)
            .await?
            .map(|p| p.name)
            .unwrap_or_else(|| "未知套餐".to_string()),
        None => "未订购任何套餐".to_string(),
    };
    let inviter = match user.invite_user_id {
        Some(id) => store::find_user_by_id(&svc.pool, id).await?,
        None => None,
    };
    let show_resetsub = svc.config().await.self_reset_enabled;
    let show_payments = svc.config().await.bot_payment_enabled;
    let (text, keyboard) = templates::account(
        user.id,
        &user.email,
        &plan_name,
        user.banned,
        user.expired_at.map(|d| d.timestamp()).unwrap_or(0),
        user.u.saturating_add(user.d),
        user.transfer_enable,
        user.balance,
        inviter.as_ref().map(|u| u.email.as_str()),
        show_resetsub,
        show_payments,
    );
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

/// Pure subscribe-URL builder, mirroring the legacy
/// `TelegramService::build_subscribe_url`: first non-empty entry of the
/// comma-separated `subscribe_url` setting wins, else `app_url`; the
/// `subscribe_path` (default `s`) is appended, then the token.
pub fn build_subscribe_url_from_parts(
    subscribe_url: &str,
    app_url: &str,
    subscribe_path: &str,
    token: &str,
) -> String {
    let app_origin = origin_url(app_url);
    let base = subscribe_url
        .split(',')
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| app_origin.trim())
        .trim_end_matches('/');
    let clean_path = subscribe_path.trim().trim_matches('/');
    if clean_path.is_empty() {
        format!("{base}/api/v1/client/subscribe?token={token}")
    } else {
        format!("{base}/{clean_path}/{token}")
    }
}

async fn subscribe_url(svc: &TelegramSuiteService, token: &str) -> String {
    let sub_base = svc
        .settings
        .get_string("subscribe_url", "")
        .await
        .unwrap_or_default();
    let app_base = svc
        .settings
        .get_string("app_url", "")
        .await
        .unwrap_or_default();
    let sub_path = svc
        .settings
        .get_string("subscribe_path", "s")
        .await
        .unwrap_or_else(|_| "s".to_string());
    build_subscribe_url_from_parts(&sub_base, &app_base, &sub_path, token)
}

fn self_reset_cooldown_key(user_id: i64) -> String {
    format!("self_reset:{user_id}")
}

async fn self_reset_on_cooldown(svc: &TelegramSuiteService, user_id: i64) -> AppResult<bool> {
    Ok(
        store::kv_get_expiring(&svc.pool, &self_reset_cooldown_key(user_id))
            .await?
            .is_some(),
    )
}

/// Extracts the bound user id from a claimed confirm payload.
/// `create_confirm` stores the caller's args under `"args"`, so the
/// id lives at `payload["args"]["user_id"]`, not at the top level
/// (reading `payload["user_id"]` always yields `None` and would make
/// every confirm look expired).
fn confirm_user_id(payload: &Value) -> Option<i64> {
    payload.get("args")?.get("user_id")?.as_i64()
}

/// `/resetsub`: two-step confirm (5-minute inline confirm card, same
/// nonce machinery as the admin high-risk actions). Only rotates
/// `v2_user.token`; the node UUID is never touched.
async fn cmd_resetsub(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    if !svc.config().await.self_reset_enabled {
        svc.reply(chat_id, &templates::feature_disabled("自助重置订阅"))
            .await?;
        return Ok(());
    }
    if self_reset_on_cooldown(svc, user.id).await? {
        svc.reply(chat_id, &templates::self_reset_too_frequent())
            .await?;
        return Ok(());
    }
    let tg = user.telegram_id.unwrap_or(chat_id);
    let nonce = svc
        .create_confirm(tg, SELF_RESET_ACTION, json!({"user_id": user.id}))
        .await?;
    let (text, keyboard) = templates::self_reset_confirm(&nonce);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

/// Executes a claimed self-reset confirm: rotates only the token,
/// sends the new subscribe link in chat, and notifies admins through
/// the existing security notice (`notify_token_reset`).
async fn execute_self_reset(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    nonce: &str,
) -> AppResult<()> {
    let tg = user.telegram_id.unwrap_or(chat_id);
    let Some(payload) = svc.claim_confirm(nonce, tg).await? else {
        svc.reply(chat_id, &templates::self_reset_expired()).await?;
        return Ok(());
    };
    if payload.get("action").and_then(Value::as_str) != Some(SELF_RESET_ACTION)
        || confirm_user_id(&payload) != Some(user.id)
    {
        svc.reply(chat_id, &templates::self_reset_expired()).await?;
        return Ok(());
    }
    // R7/E-M25: atomically claim the cooldown BEFORE rotating — the
    // old check-then-rotate-then-write let two confirm cards both
    // rotate (first new link instantly dead).
    let claim_value = json!({"at": store::now_unix(), "expires_at": store::now_unix() + SELF_RESET_COOLDOWN_SECS});
    let claimed = sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at)
         VALUES ($1, $2, $3)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at
         WHERE COALESCE((v2_plugin_telegram_suite_kv.value::jsonb->>'expires_at')::bigint, 0) <= $3",
    )
    .bind(self_reset_cooldown_key(user.id))
    .bind(claim_value.to_string())
    .bind(store::now_unix())
    .execute(&svc.pool)
    .await?;
    if claimed.rows_affected() == 0 {
        svc.reply(chat_id, &templates::self_reset_too_frequent())
            .await?;
        return Ok(());
    }
    // Feature switches re-checked at execution (old buttons).
    let cfg = svc.config().await;
    if !cfg.self_service || !cfg.self_reset_enabled || user.banned {
        let _ = store::kv_del(&svc.pool, &self_reset_cooldown_key(user.id)).await;
        svc.reply(chat_id, &templates::feature_disabled("自助重置订阅"))
            .await?;
        return Ok(());
    }
    let new_token = random_hex_32();
    sqlx::query("UPDATE v2_user SET token = $2, updated_at = NOW() WHERE id = $1")
        .bind(user.id)
        .bind(&new_token)
        .execute(&svc.pool)
        .await?;
    svc.audit(Some(tg), "self.reset_token", Some(user.id), json!({}))
        .await;
    let sub_url = subscribe_url(svc, &new_token).await;
    svc.reply(chat_id, &templates::self_reset_done(&sub_url))
        .await?;
    // Admin notice ("订阅已重置") via the existing security path.
    let mut fresh = user.clone();
    fresh.token = new_token;
    notifications::notify_token_reset(svc, &fresh).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Bot payments (/topup /renew)
// ---------------------------------------------------------------------------

/// Quick top-up amounts in yuan (same as the web page).
pub const TOPUP_AMOUNTS_YUAN: [i64; 5] = [10, 50, 100, 200, 500];

const ALL_PERIODS: [PlanPeriod; 8] = [
    PlanPeriod::Monthly,
    PlanPeriod::Quarterly,
    PlanPeriod::HalfYearly,
    PlanPeriod::Yearly,
    PlanPeriod::TwoYearly,
    PlanPeriod::ThreeYearly,
    PlanPeriod::Onetime,
    PlanPeriod::ResetTraffic,
];

/// Chinese label for a billing period (same wording as the web shop).
pub fn period_label(period: PlanPeriod) -> &'static str {
    match period {
        PlanPeriod::Monthly => "月付",
        PlanPeriod::Quarterly => "季付",
        PlanPeriod::HalfYearly => "半年付",
        PlanPeriod::Yearly => "年付",
        PlanPeriod::TwoYearly => "两年付",
        PlanPeriod::ThreeYearly => "三年付",
        PlanPeriod::Onetime => "一次性",
        PlanPeriod::ResetTraffic => "流量重置包",
    }
}

/// How a checkout result is delivered to the user.
pub enum PayDelivery {
    /// QR payload (pay_type 0): render as a PNG document.
    Qr(String),
    /// Redirect URL (pay_type 1 and others): send as a chat link.
    Link(String),
    /// Zero-amount checkout completed immediately (pay_type -1).
    Completed,
}

/// Maps a `PaymentPayResult` to its delivery form. Pure (unit-tested).
pub fn classify_pay_result(result: &PaymentPayResult) -> PayDelivery {
    let payload = result
        .data
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| result.data.to_string());
    match result.pay_type {
        0 => PayDelivery::Qr(payload),
        -1 => PayDelivery::Completed,
        _ => PayDelivery::Link(payload),
    }
}

/// Renders a QR-code PNG for a pay payload (pay_type 0). Pure.
pub fn qr_png(payload: &str) -> AppResult<Vec<u8>> {
    use image::{ImageBuffer, ImageEncoder, Luma};
    use qrcode::QrCode;
    let code = QrCode::new(payload.as_bytes())
        .map_err(|_| crate::error::AppError::business(500, 500, "生成支付二维码失败"))?;
    let img: ImageBuffer<Luma<u8>, Vec<u8>> = code
        .render::<Luma<u8>>()
        .min_dimensions(256, 256)
        .quiet_zone(true)
        .build();
    let mut buf = Vec::new();
    image::codecs::png::PngEncoder::new(&mut buf)
        .write_image(
            &img,
            img.width(),
            img.height(),
            image::ExtendedColorType::L8,
        )
        .map_err(|_| crate::error::AppError::business(500, 500, "生成支付二维码失败"))?;
    Ok(buf)
}

/// Returns the order service, or replies that payments are unavailable.
async fn require_orders(
    svc: &TelegramSuiteService,
    chat_id: i64,
) -> AppResult<Option<Arc<crate::services::order::OrderService>>> {
    if svc.orders.is_none() {
        svc.reply(chat_id, &templates::payments_unavailable())
            .await?;
        return Ok(None);
    }
    Ok(svc.orders.clone())
}

async fn require_bot_payments(svc: &TelegramSuiteService, chat_id: i64) -> AppResult<bool> {
    if !svc.config().await.bot_payment_enabled {
        svc.reply(chat_id, &templates::feature_disabled("Bot 内充值续费"))
            .await?;
        return Ok(false);
    }
    Ok(true)
}

/// `/topup`: pick an amount (quick 10/50/100/200/500 yuan, same as web).
async fn cmd_topup(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    if !require_bot_payments(svc, chat_id).await? {
        return Ok(());
    }
    if require_orders(svc, chat_id).await?.is_none() {
        return Ok(());
    }
    let rows: Vec<Vec<(String, String)>> = TOPUP_AMOUNTS_YUAN
        .chunks(2)
        .map(|c| {
            c.iter()
                .map(|y| (format!("{y} 元"), format!("ts:self:topup:amt:{}", y * 100)))
                .collect()
        })
        .collect();
    let text = templates::topup_choose_amount(user.balance);
    svc.send_interactive(chat_id, &text, Some(inline_keyboard(rows)))
        .await?;
    Ok(())
}

/// `/renew`: list purchasable plans. The user's current plan is listed
/// too when it is renewable, even if it is no longer on sale.
async fn cmd_renew(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    if !require_bot_payments(svc, chat_id).await? {
        return Ok(());
    }
    let mut plans = store::list_purchasable_plans(&svc.pool).await?;
    if let Some(pid) = user.plan_id
        && !plans.iter().any(|p| p.id == pid)
        && let Some(p) = store::find_plan_by_id(&svc.pool, pid).await?
        && p.renew
    {
        plans.push(p);
    }
    if plans.is_empty() {
        svc.reply(chat_id, &templates::no_plans()).await?;
        return Ok(());
    }
    let rows: Vec<Vec<(String, String)>> = plans
        .chunks(2)
        .map(|c| {
            c.iter()
                .map(|p| (p.name.clone(), format!("ts:self:renew:plan:{}", p.id)))
                .collect()
        })
        .collect();
    svc.send_interactive(
        chat_id,
        &templates::renew_choose_plan(),
        Some(inline_keyboard(rows)),
    )
    .await?;
    Ok(())
}

/// Reuses the user's pending top-up order for the same amount, if any —
/// so a second tap does not trip the "unpaid or pending order" rule.
async fn find_pending_topup(
    orders: &crate::services::order::OrderService,
    user_id: i64,
    amount_cents: i64,
) -> AppResult<Option<String>> {
    let pending = orders
        .list_user_orders(user_id, Some(Order::STATUS_PENDING))
        .await?;
    Ok(pending
        .into_iter()
        .find(|o| o.order_type == Order::TYPE_TOPUP && o.total_amount == amount_cents)
        .map(|o| o.trade_no))
}

/// Reuses the user's pending order for the same plan + period, if any.
async fn find_pending_plan_order(
    orders: &crate::services::order::OrderService,
    user_id: i64,
    plan_id: i64,
    period: PlanPeriod,
) -> AppResult<Option<String>> {
    let pending = orders
        .list_user_orders(user_id, Some(Order::STATUS_PENDING))
        .await?;
    Ok(pending
        .into_iter()
        .find(|o| o.plan_id == plan_id && PlanPeriod::parse_flexible(&o.period) == Some(period))
        .map(|o| o.trade_no))
}

/// Shows the payment-method picker for a pending order.
async fn send_method_picker(
    svc: &TelegramSuiteService,
    chat_id: i64,
    kind: &str,
    trade_no: &str,
    amount_cents: i64,
) -> AppResult<()> {
    let Some(orders) = require_orders(svc, chat_id).await? else {
        return Ok(());
    };
    let methods = orders.list_enabled_methods().await?;
    if methods.is_empty() {
        svc.reply(chat_id, &templates::no_payment_methods()).await?;
        return Ok(());
    }
    let rows: Vec<Vec<(String, String)>> = methods
        .iter()
        .map(|m| {
            vec![(
                m.name.clone(),
                format!("ts:self:{kind}:pay:{trade_no}:{}", m.id),
            )]
        })
        .collect();
    let text = templates::pay_choose_method(trade_no, amount_cents);
    svc.send_interactive(chat_id, &text, Some(inline_keyboard(rows)))
        .await?;
    Ok(())
}

/// Amount picked for /topup: create the top-up order (or reuse the
/// pending one for the same amount) and show the method picker.
async fn topup_pick_amount(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    amount_cents: i64,
) -> AppResult<()> {
    let Some(orders) = require_orders(svc, chat_id).await? else {
        return Ok(());
    };
    let trade_no = match find_pending_topup(&orders, user.id, amount_cents).await? {
        Some(t) => t,
        None => match orders
            .create_topup_order(user.id, OrderTopupRequest { amount_cents })
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("suite bot create order failed: {e}");
                svc.reply(
                    chat_id,
                    &format!("创建订单失败：{}", templates::esc(&e.public_message())),
                )
                .await?;
                return Ok(());
            }
        },
    };
    send_method_picker(svc, chat_id, "topup", &trade_no, amount_cents).await
}

/// Plan picked for /renew: show its purchasable periods with prices.
async fn renew_pick_plan(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    plan_id: i64,
) -> AppResult<()> {
    let _ = user;
    let Some(plan) = store::find_plan_by_id(&svc.pool, plan_id).await? else {
        svc.reply(chat_id, &templates::no_plans()).await?;
        return Ok(());
    };
    let periods: Vec<(PlanPeriod, i64)> = ALL_PERIODS
        .iter()
        .filter_map(|p| plan.price_for_period(*p).map(|c| (*p, c)))
        .collect();
    if periods.is_empty() {
        svc.reply(chat_id, &templates::no_plans()).await?;
        return Ok(());
    }
    let rows: Vec<Vec<(String, String)>> = periods
        .chunks(2)
        .map(|c| {
            c.iter()
                .map(|(p, cents)| {
                    (
                        format!("{} {} 元", period_label(*p), templates::fmt_money(*cents)),
                        format!("ts:self:renew:period:{plan_id}:{}", p.as_key()),
                    )
                })
                .collect()
        })
        .collect();
    svc.send_interactive(
        chat_id,
        &templates::renew_choose_period(&plan.name),
        Some(inline_keyboard(rows)),
    )
    .await?;
    Ok(())
}

/// Period picked for /renew: create the plan order (or reuse the pending
/// one for the same plan + period) and show the method picker.
async fn renew_pick_period(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    plan_id: i64,
    period: PlanPeriod,
) -> AppResult<()> {
    let Some(orders) = require_orders(svc, chat_id).await? else {
        return Ok(());
    };
    let trade_no = match find_pending_plan_order(&orders, user.id, plan_id, period).await? {
        Some(t) => t,
        None => match orders
            .create_order(
                user.id,
                OrderSaveRequest {
                    plan_id,
                    period: period.as_key().to_string(),
                    coupon_code: None,
                },
            )
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("suite bot create order failed: {e}");
                svc.reply(
                    chat_id,
                    &format!("创建订单失败：{}", templates::esc(&e.public_message())),
                )
                .await?;
                return Ok(());
            }
        },
    };
    let amount_cents = match orders.get_order_detail(user.id, &trade_no).await {
        Ok(d) => d.total_amount,
        Err(e) => {
            tracing::warn!("suite bot read order failed: {e}");
            svc.reply(
                chat_id,
                &format!("读取订单失败：{}", templates::esc(&e.public_message())),
            )
            .await?;
            return Ok(());
        }
    };
    send_method_picker(svc, chat_id, "renew", &trade_no, amount_cents).await
}

/// Payment method picked: ownership is enforced by `get_order_detail`
/// (it scopes by user, so another user's trade_no errors out), then
/// the existing `checkout` runs and the pay link / QR is delivered.
async fn pay_pick_method(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    trade_no: &str,
    method_id: i64,
) -> AppResult<()> {
    let Some(orders) = require_orders(svc, chat_id).await? else {
        return Ok(());
    };
    let detail = match orders.get_order_detail(user.id, trade_no).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("suite bot order detail failed: {e}");
            svc.reply(
                chat_id,
                &format!(
                    "订单不存在或已支付：{}",
                    templates::esc(&e.public_message())
                ),
            )
            .await?;
            return Ok(());
        }
    };
    if detail.status != Order::STATUS_PENDING {
        svc.reply(chat_id, "订单已不是待支付状态，请重新下单。")
            .await?;
        return Ok(());
    }
    let methods = orders.list_enabled_methods().await?;
    let Some(method) = methods.iter().find(|m| m.id == method_id) else {
        svc.reply(chat_id, &templates::no_payment_methods()).await?;
        return Ok(());
    };
    let result = match orders
        .checkout(
            user.id,
            &OrderCheckoutRequest {
                trade_no: trade_no.to_string(),
                method: Some(method_id),
                // Round-6 V3 (A6-L3): deterministic key so a
                // double-tap reuses the same checkout instead of
                // minting a second gateway session.
                idempotency_key: Some(format!("tg-{trade_no}-{method_id}")),
            },
            None,
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("suite bot checkout failed: {e}");
            svc.reply(
                chat_id,
                &format!("发起支付失败：{}", templates::esc(&e.public_message())),
            )
            .await?;
            return Ok(());
        }
    };
    // Round-7 A7-P2-7: payable snapshot from the attempt itself
    // (cache hits included), never the order's current handling
    // amount which another channel's checkout may have rewritten.
    let payable = result.payable_cents.unwrap_or(detail.total_amount);
    deliver_pay_result(svc, chat_id, trade_no, payable, &method.name, &result).await
}

/// Delivers a checkout result: QR PNG document (pay_type 0), pay link
/// (pay_type 1), or the completed message (pay_type -1). Payment itself
/// happens in the browser; the existing payment-success notification
/// tells the user when it lands.
async fn deliver_pay_result(
    svc: &TelegramSuiteService,
    chat_id: i64,
    trade_no: &str,
    amount_cents: i64,
    method_name: &str,
    result: &PaymentPayResult,
) -> AppResult<()> {
    match classify_pay_result(result) {
        PayDelivery::Completed => {
            svc.reply(chat_id, &templates::pay_completed(trade_no))
                .await?;
        }
        PayDelivery::Link(url) => {
            let mut text = templates::pay_link(trade_no, amount_cents, method_name);
            // R7/E-M25: escape — & or < in the URL would break/inject HTML.
            text.push_str(&format!("\n{}", templates::esc(&url)));
            svc.reply(chat_id, &text).await?;
        }
        PayDelivery::Qr(payload) => {
            if payload.is_empty() {
                svc.reply(
                    chat_id,
                    &templates::pay_link(trade_no, amount_cents, method_name),
                )
                .await?;
                return Ok(());
            }
            match qr_png(&payload) {
                Ok(png) => {
                    let qr_id = svc
                        .bot
                        .send_document(
                            chat_id,
                            "pay-qr.png",
                            &png,
                            &templates::pay_qr_caption(trade_no, amount_cents, method_name),
                        )
                        .await?;
                    svc.cleanup_registrar()
                        .register_bot_message(chat_id, Some(qr_id))
                        .await;
                    // The raw payload too, so the user can tap / copy it.
                    svc.reply(chat_id, &templates::esc(&payload)).await?;
                }
                Err(e) => {
                    tracing::warn!("suite bot qr failed: {e}");
                    svc.reply(
                        chat_id,
                        &format!("生成二维码失败：{}", templates::esc(&e.public_message())),
                    )
                    .await?;
                }
            }
        }
    }
    Ok(())
}

async fn cmd_nodes(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let Some(group_id) = user.group_id else {
        svc.reply(chat_id, &templates::no_nodes()).await?;
        return Ok(());
    };
    let nodes = store::list_group_nodes(&svc.pool, group_id, store::now_unix()).await?;
    if nodes.is_empty() {
        svc.reply(chat_id, &templates::no_nodes()).await?;
        return Ok(());
    }
    let online = nodes.iter().filter(|n| n.3 == "在线").count();
    let total = nodes.len();
    let shown: Vec<(i64, String, String)> = nodes
        .iter()
        .take(20)
        .map(|n| (n.0, n.1.clone(), n.3.clone()))
        .collect();
    let hidden = total.saturating_sub(20);
    let text = templates::nodes_list(online, total, &shown, hidden);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_invite(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let registered = store::count_invited(&svc.pool, user.id).await.unwrap_or(0);
    let pending = store::pending_commission_cents(&svc.pool, user.id)
        .await
        .unwrap_or(0);
    let codes = store::list_unused_invite_codes(&svc.pool, user.id, 3)
        .await
        .unwrap_or_default();
    let text = templates::invite_summary(registered, user.commission_balance, pending, &codes);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_group(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let cfg = svc.config().await;
    let url = if !cfg.group_join_url.trim().is_empty() {
        Some(cfg.group_join_url.clone())
    } else {
        svc.settings
            .get_string("telegram_discuss_link", "")
            .await
            .ok()
            .filter(|s| !s.trim().is_empty())
    };
    let url = url.filter(|u| u.starts_with("http://") || u.starts_with("https://"));
    // R7/E-M28: same availability notion as group verification plus
    // remaining traffic (no plan / exhausted = not available).
    let available = !user.banned
        && user.plan_id.is_some()
        && user
            .expired_at
            .map(|d| d.timestamp() > store::now_unix())
            .unwrap_or(true)
        && user.transfer_enable > user.u.saturating_add(user.d);
    let (text, keyboard) = templates::group_link(available, url.as_deref());
    svc.send_interactive(chat_id, &text, keyboard).await?;
    Ok(())
}

async fn cmd_tickets(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let tickets = store::list_user_tickets(&svc.pool, user.id, 8).await?;
    if tickets.is_empty() {
        svc.reply(chat_id, &templates::no_tickets()).await?;
        return Ok(());
    }
    let rows: Vec<(i64, String, String)> = tickets
        .iter()
        .map(|t| {
            let status = if t.status == 1 {
                "已关闭".to_string()
            } else if t.reply_status == 0 {
                "待回复".to_string()
            } else {
                "已回复".to_string()
            };
            (t.id, status, t.subject.clone())
        })
        .collect();
    let (text, keyboard) = templates::tickets_list(&rows);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_ticket(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    args: &[String],
) -> AppResult<()> {
    let Some(id_arg) = args.first() else {
        svc.reply(chat_id, "用法：/ticket 工单ID [回复内容]")
            .await?;
        return Ok(());
    };
    let Ok(ticket_id) = id_arg.parse::<i64>() else {
        svc.reply(chat_id, "用法：/ticket 工单ID [回复内容]")
            .await?;
        return Ok(());
    };
    let Some(ticket) = store::find_ticket(&svc.pool, ticket_id).await? else {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    };
    if ticket.user_id != user.id {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    }
    if args.len() > 1 {
        let body = args[1..].join(" ");
        reply_to_ticket_as_user(svc, chat_id, user, ticket_id, &body).await?;
        return Ok(());
    }
    send_user_ticket_detail(svc, chat_id, user, ticket_id).await?;
    Ok(())
}

pub async fn send_user_ticket_detail(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    ticket_id: i64,
) -> AppResult<()> {
    let Some(ticket) = store::find_ticket(&svc.pool, ticket_id).await? else {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    };
    // R1/P0-1 (E-H1): ownership check lives HERE, not only in cmd_ticket —
    // the callback entry (ts:self:ticket:{id}) reaches this function with a
    // client-forgeable id, so any bound user could enumerate and read other
    // users' tickets. Reply not_found (not "not yours") to avoid an oracle.
    if ticket.user_id != user.id {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    }
    let messages = store::find_ticket_messages(&svc.pool, ticket_id, 10).await?;
    let mut msg_rows: Vec<(String, String)> = Vec::new();
    for m in messages.iter().rev() {
        let sender = if m.user_id == ticket.user_id {
            user.email.clone()
        } else {
            "管理员".to_string()
        };
        msg_rows.push((sender, m.message.clone()));
    }
    let text = templates::ticket_detail(
        ticket_id,
        &user.email,
        &ticket.subject,
        ticket.status == 1,
        &msg_rows,
        false,
    );
    svc.reply(chat_id, &text).await?;
    Ok(())
}

/// User reply to their own ticket (via `/ticket ID 内容` or replying
/// to the ticket message). Closed tickets refuse the reply.
pub async fn reply_to_ticket_as_user(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    ticket_id: i64,
    body: &str,
) -> AppResult<()> {
    let Some(ticket) = store::find_ticket(&svc.pool, ticket_id).await? else {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    };
    if ticket.user_id != user.id {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    }
    if ticket.status == 1 {
        svc.reply(chat_id, &templates::ticket_reply_failed_closed())
            .await?;
        return Ok(());
    }
    let Some(replier) = &svc.ticket_replier else {
        svc.reply(chat_id, &templates::generic_failure()).await?;
        return Ok(());
    };
    match replier.reply_ticket_as_user(ticket_id, body, user.id).await {
        Ok(()) => {
            svc.reply(chat_id, &templates::ticket_reply_ok(ticket_id))
                .await?;
            notify_ticket_to_admins(svc, ticket_id, user, &ticket.subject, body, false).await?;
        }
        Err(e) => {
            tracing::warn!("suite ticket user reply failed: {e}");
            svc.reply(chat_id, &templates::generic_failure()).await?;
        }
    }
    Ok(())
}

async fn cmd_ticketnew(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    args: &[String],
) -> AppResult<()> {
    let joined = args.join(" ");
    let Some((subject, body)) = joined.split_once('|') else {
        svc.reply(
            chat_id,
            "用法：/ticketnew 主题 | 内容（主题最多 150 字，内容最多 4000 字）",
        )
        .await?;
        return Ok(());
    };
    let subject = subject.trim();
    let body = body.trim();
    if subject.is_empty() || body.is_empty() {
        svc.reply(
            chat_id,
            "用法：/ticketnew 主题 | 内容（主题和内容都不能为空）",
        )
        .await?;
        return Ok(());
    }
    if subject.chars().count() > TICKET_SUBJECT_MAX || body.chars().count() > TICKET_BODY_MAX {
        svc.reply(chat_id, "主题最多 150 字，内容最多 4000 字，请缩短后重试。")
            .await?;
        return Ok(());
    }
    if user.banned {
        svc.reply(chat_id, "账号已被封禁，无法创建工单。").await?;
        return Ok(());
    }
    let Some(replier) = &svc.ticket_replier else {
        svc.reply(chat_id, &templates::generic_failure()).await?;
        return Ok(());
    };
    match replier.create_ticket(user.id, subject, body).await {
        Ok(ticket) => {
            svc.reply(chat_id, &templates::ticket_created(ticket.id))
                .await?;
            notify_ticket_to_admins(svc, ticket.id, user, subject, body, true).await?;
        }
        Err(e) => {
            tracing::warn!("suite ticket create failed: {e}");
            svc.reply(chat_id, &templates::generic_failure()).await?;
        }
    }
    Ok(())
}

/// Notifies bound admins about a ticket create/user-reply, with the
/// `TS-TICKET#id` marker and a "查看工单" button. Admins reply to the
/// notification to handle the ticket. Dedupe key prevents double
/// notifications from Telegram retries.
/// Dedupe key for ticket create/reply admin notifications. The
/// ticket message id makes successive replies on one ticket each
/// notify, while retries of the same message collapse.
pub fn ticket_notify_dedupe_key(is_new: bool, ticket_id: i64, message_id: i64) -> String {
    let kind = if is_new {
        "ticket.create"
    } else {
        "ticket.reply"
    };
    format!("{kind}:{ticket_id}:{message_id}")
}

pub async fn notify_ticket_to_admins(
    svc: &TelegramSuiteService,
    ticket_id: i64,
    user: &User,
    subject: &str,
    body: &str,
    is_new: bool,
) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.ticket_notify {
        return Ok(());
    }
    let (text, keyboard) =
        templates::ticket_notify_admin(ticket_id, &user.email, user.id, subject, body);
    // Include the latest ticket message id so each user reply
    // notifies again, while a retry of the same message still dedupes.
    let message_id = store::latest_ticket_message(&svc.pool, ticket_id)
        .await
        .ok()
        .flatten()
        .map(|m| m.id)
        .unwrap_or(0);
    // E7-P1-5: reply notifications aggregate per minute bucket
    // (create always notifies); the ticket itself has every reply.
    let dedupe = if is_new {
        ticket_notify_dedupe_key(true, ticket_id, message_id)
    } else {
        format!("ticket.reply:{}:{}", ticket_id, store::now_unix() / 60)
    };
    svc.notify_admins(&text, &dedupe, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_reminders(svc: &TelegramSuiteService, chat_id: i64, user: &User) -> AppResult<()> {
    let prefs = store::prefs_get(&svc.pool, user.id).await?;
    let (text, keyboard) =
        templates::reminders_settings(prefs.expire_enabled, prefs.traffic_enabled);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_digest(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
    args: &[String],
) -> AppResult<()> {
    let days: i64 = args
        .first()
        .and_then(|s| s.parse().ok())
        .filter(|d| *d == 7 || *d == 30)
        .unwrap_or(7);
    let since = store::now_unix() - days * 86400;
    let used = store::user_stat_sum(&svc.pool, user.id, since)
        .await
        .unwrap_or(0);
    let remaining = user
        .transfer_enable
        .saturating_sub(user.u.saturating_add(user.d))
        .max(0);
    let pct = if user.transfer_enable > 0 {
        (user.u.saturating_add(user.d)) as f64 / user.transfer_enable as f64 * 100.0
    } else {
        0.0
    };
    let text = templates::digest(days, used, remaining, pct);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// callbacks (ts:self:*)
// ---------------------------------------------------------------------------

pub async fn handle_self_callback(
    svc: &TelegramSuiteService,
    chat_id: i64,
    sender_id: i64,
    private: bool,
    user: Option<&User>,
    callback_query_id: &str,
    data: &str,
) -> AppResult<()> {
    let rest = data.strip_prefix("ts:self:").unwrap_or(data);
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.first().copied() {
        Some("account") | Some("nodes") | Some("invite") | Some("tickets") | Some("digest")
        | Some("reminders") | Some("group") => {
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(());
            };
            let command = parts[0];
            let handled = handle_self_command(svc, chat_id, Some(user), command, &[]).await?;
            if handled {
                svc.answer_callback(callback_query_id, "").await?;
            }
        }
        Some("resetsub") => {
            if !svc.config().await.self_service {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(());
            };
            match parts.get(1).copied() {
                Some("confirm") => {
                    let nonce = parts.get(2).copied().unwrap_or("");
                    execute_self_reset(svc, chat_id, user, nonce).await?;
                    svc.answer_callback(callback_query_id, "").await?;
                }
                Some("cancel") => {
                    let nonce = parts.get(2).copied().unwrap_or("");
                    // R1/P0-8: cancel must check the confirm owner too —
                    // a forged callback must not cancel someone else's card.
                    let tg = user.telegram_id.unwrap_or(chat_id);
                    svc.cancel_confirm(nonce, tg).await?;
                    svc.answer_callback(callback_query_id, "已取消").await?;
                    svc.reply(chat_id, &templates::confirm_cancelled()).await?;
                }
                _ => {
                    // Button from the account menu: show the confirm card.
                    cmd_resetsub(svc, chat_id, user).await?;
                    svc.answer_callback(callback_query_id, "").await?;
                }
            }
        }
        Some("topup") => {
            if !svc.config().await.self_service {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(());
            };
            if user.banned {
                svc.answer_callback(callback_query_id, "账号已被封禁")
                    .await?;
                return Ok(());
            }
            if !require_bot_payments(svc, chat_id).await? {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            match parts.get(1).copied() {
                Some("amt") => {
                    let cents = parts.get(2).and_then(|s| s.parse::<i64>().ok());
                    match cents {
                        Some(c) => {
                            topup_pick_amount(svc, chat_id, user, c).await?;
                            svc.answer_callback(callback_query_id, "").await?;
                        }
                        None => {
                            svc.answer_callback(callback_query_id, "金额无效").await?;
                        }
                    }
                }
                Some("pay") => {
                    let trade_no = parts.get(2).copied().unwrap_or("");
                    let method = parts.get(3).and_then(|s| s.parse::<i64>().ok());
                    match method {
                        Some(m) => {
                            pay_pick_method(svc, chat_id, user, trade_no, m).await?;
                            svc.answer_callback(callback_query_id, "").await?;
                        }
                        None => {
                            svc.answer_callback(callback_query_id, "支付方式无效")
                                .await?;
                        }
                    }
                }
                _ => {
                    cmd_topup(svc, chat_id, user).await?;
                    svc.answer_callback(callback_query_id, "").await?;
                }
            }
        }
        Some("renew") => {
            if !svc.config().await.self_service {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                svc.reply(chat_id, &templates::not_bound()).await?;
                return Ok(());
            };
            if user.banned {
                svc.answer_callback(callback_query_id, "账号已被封禁")
                    .await?;
                return Ok(());
            }
            if !require_bot_payments(svc, chat_id).await? {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            match parts.get(1).copied() {
                Some("plan") => {
                    let plan_id = parts.get(2).and_then(|s| s.parse::<i64>().ok());
                    match plan_id {
                        Some(p) => {
                            renew_pick_plan(svc, chat_id, user, p).await?;
                            svc.answer_callback(callback_query_id, "").await?;
                        }
                        None => {
                            svc.answer_callback(callback_query_id, "套餐无效").await?;
                        }
                    }
                }
                Some("period") => {
                    let plan_id = parts.get(2).and_then(|s| s.parse::<i64>().ok());
                    let period = parts.get(3).and_then(|s| PlanPeriod::parse_flexible(s));
                    match (plan_id, period) {
                        (Some(p), Some(per)) => {
                            renew_pick_period(svc, chat_id, user, p, per).await?;
                            svc.answer_callback(callback_query_id, "").await?;
                        }
                        _ => {
                            svc.answer_callback(callback_query_id, "周期无效").await?;
                        }
                    }
                }
                Some("pay") => {
                    let trade_no = parts.get(2).copied().unwrap_or("");
                    let method = parts.get(3).and_then(|s| s.parse::<i64>().ok());
                    match method {
                        Some(m) => {
                            pay_pick_method(svc, chat_id, user, trade_no, m).await?;
                            svc.answer_callback(callback_query_id, "").await?;
                        }
                        None => {
                            svc.answer_callback(callback_query_id, "支付方式无效")
                                .await?;
                        }
                    }
                }
                _ => {
                    cmd_renew(svc, chat_id, user).await?;
                    svc.answer_callback(callback_query_id, "").await?;
                }
            }
        }
        Some("ticket") => {
            if !svc.config().await.self_service {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                return Ok(());
            };
            if let Some(id) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
                send_user_ticket_detail(svc, chat_id, user, id).await?;
                svc.answer_callback(callback_query_id, "").await?;
            }
        }
        Some("admin_ticket") => {
            // "查看工单" button on the admin ticket notification.
            // E7-P2-1: sender identity + private chat + switch.
            if let Some(id) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
                if !private
                    || !svc.config().await.admin_enabled
                    || svc.admin_user(sender_id).await?.is_none()
                {
                    svc.answer_callback(callback_query_id, "无管理权限").await?;
                    return Ok(());
                }
                // chat_id here is the admin's TG id (private chat).
                crate::services::telegram_suite::admin::send_ticket_detail(svc, chat_id, id)
                    .await?;
                svc.answer_callback(callback_query_id, "").await?;
            }
        }
        Some("remind") => {
            if !svc.config().await.self_service {
                svc.answer_callback(callback_query_id, "功能未开启").await?;
                return Ok(());
            }
            let Some(user) = user else {
                svc.answer_callback(callback_query_id, "请先绑定账号")
                    .await?;
                return Ok(());
            };
            let kind = parts.get(1).copied().unwrap_or("");
            let on = parts.get(2).map(|s| *s == "1").unwrap_or(false);
            let prefs = store::prefs_get(&svc.pool, user.id).await?;
            let (expire, traffic) = match kind {
                "expire" => (on, prefs.traffic_enabled),
                "traffic" => (prefs.expire_enabled, on),
                _ => return Ok(()),
            };
            store::prefs_set(&svc.pool, user.id, expire, traffic).await?;
            // Keep the user row in sync (original toggles the user row).
            let _ = sqlx::query(
                "UPDATE v2_user SET remind_expire = $2, remind_traffic = $3, updated_at = NOW() WHERE id = $1",
            )
            .bind(user.id)
            .bind(expire)
            .bind(traffic)
            .execute(&svc.pool)
            .await;
            let (text, keyboard) = templates::reminders_settings(expire, traffic);
            svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
            svc.answer_callback(callback_query_id, "已更新").await?;
        }
        Some("bind") => {
            svc.answer_callback(callback_query_id, "").await?;
            svc.reply(
                chat_id,
                "请发送 /bind 订阅链接 绑定账号（订阅链接在网站“订阅”页面复制）。",
            )
            .await?;
        }
        Some("admin") => {
            // E7-P2-1: sender_id (not chat_id) + private + switch.
            if private
                && svc.config().await.admin_enabled
                && let Some(admin) = svc.admin_user(sender_id).await?
            {
                crate::services::telegram_suite::admin::handle_admin_command(
                    svc,
                    chat_id,
                    &admin,
                    &[],
                )
                .await?;
                svc.answer_callback(callback_query_id, "").await?;
            } else {
                svc.answer_callback(callback_query_id, "无管理权限").await?;
            }
        }
        _ => {
            svc.answer_callback(callback_query_id, "未知操作").await?;
        }
    }
    Ok(())
}

/// Validates a Telegram photo `file_id` (original rule: 20–512 chars,
/// `[A-Za-z0-9_-]`).
pub fn valid_photo_file_id(file_id: &str) -> bool {
    (20..=512).contains(&file_id.len())
        && file_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn photo_placeholder(file_id: &str) -> String {
    format!("[Telegram图片:{file_id}]")
}

/// Whether an image URL is allowed inside a ticket body: HTTPS, port
/// 443, never an IP/localhost. The host allowlist (the panel's own
/// `app_url` domain or one of `allowed_hosts`) applies only when
/// `hosts_enabled` is true; when it is off, any public host passes and
/// only the safety baseline above applies. Mirrors the original
/// `ticket_image_hosts` rule.
pub fn image_url_allowed(
    url: &str,
    app_url: Option<&str>,
    allowed_hosts: &[String],
    hosts_enabled: bool,
) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    // R7/E-M28: no userinfo (credential/host confusion); DNS
    // rebinding to private IPs is resolved by Telegram's fetcher and
    // cannot be checked here — the allowlist mode is the mitigation.
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if parsed.port().is_some_and(|p| p != 443) {
        return false;
    }
    // E7-P2-12: parsed host kind (IPv6 brackets defeated the
    // string parse); *.localhost / *.local rejected too.
    let host = match parsed.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        _ => return false,
    };
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.parse::<std::net::IpAddr>().is_ok()
    {
        return false;
    }
    if !hosts_enabled {
        return true;
    }
    if let Some(app) = app_url
        && let Ok(app_parsed) = url::Url::parse(app)
        && app_parsed
            .host_str()
            .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
            .as_deref()
            == Some(host.as_str())
    {
        return true;
    }
    allowed_hosts
        .iter()
        .any(|h| h.trim_end_matches('.').eq_ignore_ascii_case(&host))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_notify_dedupe_key_includes_message_id() {
        // Successive replies on one ticket each notify; a retry of
        // the same message collapses to the same key.
        assert_eq!(
            ticket_notify_dedupe_key(true, 7, 100),
            "ticket.create:7:100"
        );
        assert_eq!(
            ticket_notify_dedupe_key(false, 7, 101),
            "ticket.reply:7:101"
        );
        assert_ne!(
            ticket_notify_dedupe_key(false, 7, 101),
            ticket_notify_dedupe_key(false, 7, 102)
        );
    }

    #[test]
    fn photo_file_id_validation() {
        assert!(valid_photo_file_id("AgACAgIAAxkBAAIBAAE1234567890abcdef"));
        assert!(!valid_photo_file_id("short"));
        assert!(!valid_photo_file_id("bad id with spaces 1234567890"));
    }

    #[test]
    fn confirm_payload_user_id_reads_args() {
        // Exact shape `create_confirm` stores (and what staging showed in
        // the kv row): the user id lives under `args`, not at top level.
        // Reading `payload["user_id"]` made every /resetsub confirm look
        // expired, so the token was never rotated.
        let payload = json!({
            "telegram_id": 999000111,
            "action": "self_reset",
            "args": {"user_id": 23},
            "expires_at": 1796713161
        });
        assert_eq!(confirm_user_id(&payload), Some(23));
        assert_eq!(payload.get("user_id").and_then(Value::as_i64), None);
        // Missing args -> None (expired path), not a panic.
        assert_eq!(confirm_user_id(&json!({"action": "self_reset"})), None);
    }

    #[test]
    fn self_reset_subscribe_url_builder() {
        // First non-empty subscribe_url wins; trailing slashes trimmed.
        assert_eq!(
            build_subscribe_url_from_parts(
                "https://sub.example.com/, https://sub2.example.com",
                "https://panel.example.com",
                "s",
                "tok123"
            ),
            "https://sub.example.com/s/tok123"
        );
        // Empty subscribe_url falls back to app_url.
        assert_eq!(
            build_subscribe_url_from_parts("", "https://panel.example.com/", "s", "tok123"),
            "https://panel.example.com/s/tok123"
        );
        // Empty path uses the API fallback form.
        assert_eq!(
            build_subscribe_url_from_parts(
                "https://sub.example.com",
                "https://panel.example.com",
                "",
                "tok123"
            ),
            "https://sub.example.com/api/v1/client/subscribe?token=tok123"
        );
        // Custom path with slashes is normalised.
        assert_eq!(
            build_subscribe_url_from_parts("", "https://panel.example.com", "/sub/", "tok123"),
            "https://panel.example.com/sub/tok123"
        );
    }

    #[test]
    fn self_reset_constants() {
        // One reset per user per hour; the confirm action string must
        // match the payload written by `cmd_resetsub`.
        assert_eq!(SELF_RESET_COOLDOWN_SECS, 3600);
        assert_eq!(SELF_RESET_ACTION, "self_reset");
        assert_eq!(self_reset_cooldown_key(42), "self_reset:42");
    }

    #[test]
    fn topup_amounts_match_web() {
        assert_eq!(TOPUP_AMOUNTS_YUAN, [10, 50, 100, 200, 500]);
        // Amount buttons carry integer cents.
        assert_eq!(TOPUP_AMOUNTS_YUAN[2] * 100, 10_000);
    }

    #[test]
    fn period_labels_cover_all_periods() {
        for p in ALL_PERIODS {
            assert!(!period_label(p).is_empty());
            // Round-trip through the callback key.
            assert_eq!(PlanPeriod::parse_flexible(p.as_key()), Some(p));
        }
        assert_eq!(period_label(PlanPeriod::Monthly), "月付");
        assert_eq!(period_label(PlanPeriod::Yearly), "年付");
        assert_eq!(period_label(PlanPeriod::ResetTraffic), "流量重置包");
    }

    #[test]
    fn pay_result_classification() {
        let qr = PaymentPayResult {
            pay_type: 0,
            data: serde_json::json!("https://qr.alipay.com/abc"),
            payable_cents: None,
        };
        assert!(matches!(
            classify_pay_result(&qr),
            PayDelivery::Qr(ref s) if s == "https://qr.alipay.com/abc"
        ));
        let link = PaymentPayResult {
            pay_type: 1,
            data: serde_json::json!("https://pay.example.com/x"),
            payable_cents: None,
        };
        assert!(matches!(
            classify_pay_result(&link),
            PayDelivery::Link(ref s) if s == "https://pay.example.com/x"
        ));
        let done = PaymentPayResult {
            pay_type: -1,
            data: serde_json::json!(true),
            payable_cents: None,
        };
        assert!(matches!(classify_pay_result(&done), PayDelivery::Completed));
    }

    #[test]
    fn qr_png_renders_valid_png() {
        let png = qr_png("https://qr.alipay.com/test-payload").unwrap();
        // PNG magic bytes + a plausible size for a 256px QR.
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert!(png.len() > 500);
    }

    #[test]
    fn image_url_rules() {
        let allowed = vec!["img.example.com".to_string()];
        // Allowlist ON (default): original rules.
        assert!(image_url_allowed(
            "https://img.example.com/a.jpg",
            None,
            &allowed,
            true
        ));
        assert!(!image_url_allowed(
            "http://img.example.com/a.jpg",
            None,
            &allowed,
            true
        ));
        assert!(!image_url_allowed(
            "https://127.0.0.1/a.jpg",
            None,
            &allowed,
            true
        ));
        assert!(!image_url_allowed(
            "https://img.example.com:8443/a.jpg",
            None,
            &allowed,
            true
        ));
        assert!(image_url_allowed(
            "https://panel.example.com/a.jpg",
            Some("https://panel.example.com"),
            &allowed,
            true
        ));
        assert!(!image_url_allowed(
            "https://evil.example.com/a.jpg",
            None,
            &allowed,
            true
        ));
        // Allowlist OFF: any public HTTPS host passes, but the safety
        // baseline (HTTPS, port 443, no IP/localhost) still applies.
        assert!(image_url_allowed(
            "https://any-public-host.example/a.png",
            None,
            &[],
            false
        ));
        assert!(!image_url_allowed(
            "http://evil.example.com/a.jpg",
            None,
            &allowed,
            false
        ));
        assert!(!image_url_allowed(
            "https://127.0.0.1/a.jpg",
            None,
            &allowed,
            false
        ));
        assert!(!image_url_allowed(
            "https://localhost/a.jpg",
            None,
            &allowed,
            false
        ));
        assert!(!image_url_allowed(
            "https://evil.example.com:8443/a.jpg",
            None,
            &allowed,
            false
        ));
    }
}
