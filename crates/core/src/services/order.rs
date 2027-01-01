use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use sqlx::types::Json;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Coupon, Order, Payment, Plan, PlanPeriod, User};
use crate::payments::PaymentPayResult;
use crate::services::coupon::{compute_coupon_discount, validate_coupon_rules};
use crate::services::guest::{PublicPlanDto, format_public_plan, plan_transfer_to_bytes};
use crate::services::payment::{PaymentMethodItemDto, PaymentService, compute_handling_amount};
use crate::services::plan::{occupied_seats, validate_plan_purchase};
use crate::services::traffic_reset::{
    SOURCE_ORDER, add_months_clamped, calculate_next_reset_time, reset_user_traffic_in_tx,
};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// PostgreSQL btrim must use Rust's trim whitespace set, and the SQL candidate ranking
// below folds ASCII letters only, matching currency_matches without locale differences.
const CURRENCY_TRIM_WHITESPACE: &str = "\t\n\u{000B}\u{000C}\r \u{0085}\u{00A0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}";

pub const DEFAULT_ORDER_TIMEOUT_SECS: i64 = 7200; // 2 hours (`OrderHandleJob.php`)

/// R2/P0-2: terminal status for an order whose gateway payment was
/// refunded / charged back and whose entitlements were clawed back.
/// Deliberately NOT `STATUS_DISCOUNTED` (surplus restore flips that back
/// to COMPLETED) and NOT `STATUS_CANCELLED` (the order WAS paid; a late
/// gateway retry must take the duplicate-payment branch, not the
/// late-after-cancel branch). Every `status = COMPLETED` consumer
/// (surplus, gift eligibility, commission) excludes it automatically;
/// `status NOT IN (0, 2)` consumers must add 5 (done across order,
/// statistical, telegram-report/marketing/store and coupon copies).
pub const ORDER_STATUS_CLAWED_BACK: i16 = 5;

/// R2/P1-1 unified balance credit math: a credit first repays
/// `balance_debt` (clawback shortfall), only the remainder becomes
/// spendable balance. Returns `(new_balance, new_balance_debt)`.
/// The SQL form used at atomic single-statement credit points is
/// `balance = balance + GREATEST($amt - balance_debt, 0),
///  balance_debt = GREATEST(balance_debt - $amt, 0)`
/// (Postgres evaluates every RHS against the pre-update row).
pub fn credit_balance_math(balance: i64, balance_debt: i64, amount: i64) -> AppResult<(i64, i64)> {
    let amount = amount.max(0);
    let debt = balance_debt.max(0);
    let offset = debt.min(amount);
    Ok((add_cents(balance.max(0), amount - offset)?, debt - offset))
}

/// Monetary totals must be representable in full or the transaction must fail.
pub(crate) fn add_cents(value: i64, amount: i64) -> AppResult<i64> {
    value
        .checked_add(amount)
        .ok_or_else(|| AppError::business(409, 409, "金额超出可处理范围，请联系管理员"))
}

fn checkout_amounts(total: i64, payment: &Payment) -> AppResult<(Option<i64>, i64)> {
    let fee = compute_handling_amount(
        total,
        payment.handling_fee_fixed,
        payment.handling_fee_percent_bps,
    );
    Ok((fee, add_cents(total, fee.unwrap_or(0))?))
}

/// R2/P1-1: commission money paid INTO balance (commission settlement
/// with `credit_to_balance`, commission→balance transfer) first repays
/// `commission_debt`, then `balance_debt`; only the remainder is
/// spendable. Returns `(balance_credit, new_commission_debt,
/// new_balance_debt)`.
pub fn credit_commission_to_balance_math(
    amount: i64,
    commission_debt: i64,
    balance_debt: i64,
) -> (i64, i64, i64) {
    let amount = amount.max(0);
    let comm_debt = commission_debt.max(0);
    let bal_debt = balance_debt.max(0);
    let after_comm = amount - comm_debt.min(amount);
    let credit = after_comm - bal_debt.min(after_comm);
    (
        credit,
        comm_debt - comm_debt.min(amount),
        bal_debt - bal_debt.min(after_comm),
    )
}

/// R2/P0-4: only a gateway refund/dispute reconciliation row may trigger
/// entitlement clawback. Duplicate-payment / mismatch / late-payment /
/// open-failure rows describe money that never opened THIS order's
/// entitlement (or a second payment), so clawing back from them would
/// strip a legitimately paid entitlement; those rows are handled by
/// registering the refund result on the reconciliation page instead.
/// Round-10 A10-P2-1: surplus source ids only carry value when the
/// priced surplus (discount and/or credit) is positive. A zero-surplus
/// upgrade must neither be blocked by a source clawback nor mark its
/// historical orders DISCOUNTED.
pub fn surplus_value_positive(surplus_amount: Option<i64>, surplus_credit: Option<i64>) -> bool {
    surplus_amount.unwrap_or(0) > 0 || surplus_credit.unwrap_or(0) > 0
}

pub fn clawback_recon_reason_eligible(reason: &str) -> bool {
    reason.starts_with("gateway_refund") || reason.starts_with("gateway_dispute")
}

/// Verified event requiring manual review, without granting or revoking access.
pub struct GatewayReconciliation {
    pub trade_no: Option<String>,
    pub payment_id: i64,
    pub callback_no: String,
    pub amount_cents: i64,
    pub reason: String,
    pub detail: Option<String>,
}

/// R2/D-M7: validate an operator-entered refund amount against what was
/// actually paid externally (`total_amount + handling_amount`). `None`
/// (not recorded) stays legal; a recorded amount must be positive and
/// cannot exceed the external payment. The balance-paid portion is
/// restored internally by clawback and is not gateway money.
pub fn validate_refund_amount(
    refund_amount: Option<i64>,
    total_amount: i64,
    handling_amount: Option<i64>,
) -> Result<(), String> {
    let Some(amount) = refund_amount else {
        return Ok(());
    };
    if amount <= 0 {
        return Err("退款金额必须大于 0（不确定可不填）".to_string());
    }
    let cap = total_amount
        .max(0)
        .saturating_add(handling_amount.unwrap_or(0).max(0));
    if amount > cap {
        return Err(format!(
            "退款金额 {amount} 分超过该订单实际外部支付 {cap} 分（不确定可不填）"
        ));
    }
    Ok(())
}

/// R2/P1-2 (A3): checkout-attempt amount/expiry validation only gates the
/// FIRST settlement of a PENDING order. A late gateway retry on an
/// already completed / discounted / cancelled / clawed-back order must
/// reach the status branch (same-callback dedup, duplicate-payment or
/// late-payment reconciliation) instead of being misrecorded as an
/// amount mismatch awaiting refund.
pub fn attempt_validation_applies(order_status: i16) -> bool {
    order_status == Order::STATUS_PENDING
}

/// Round-5 U2 (A5-M1): how an incoming verified callback relates to
/// the payment already stored on the order. Shared by the PROCESSING
/// and completed branches so both record distinct second payments
/// instead of acking them away. `trade_no` callback fallback mirrors
/// the completed branch (Stripe session-without-PI vs PI event).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackRelation {
    Same,
    PossibleDuplicateAfterFallback,
    Distinct,
}

pub fn classify_callback(
    stored_payment_id: Option<i64>,
    stored_callback_no: Option<&str>,
    trade_no: &str,
    incoming_payment_id: i64,
    incoming_callback_no: &str,
) -> CallbackRelation {
    if stored_payment_id != Some(incoming_payment_id) {
        return CallbackRelation::Distinct;
    }
    let incoming = incoming_callback_no.trim();
    if incoming.is_empty() || stored_callback_no == Some(incoming) || incoming == trade_no {
        return CallbackRelation::Same;
    }
    if stored_callback_no == Some(trade_no) {
        return CallbackRelation::PossibleDuplicateAfterFallback;
    }
    CallbackRelation::Distinct
}

// =============================================================================
// Request & Response DTOs (with utoipa OpenAPI schemas)
// =============================================================================

/// Converts canonical or legacy period string to legacy V2Board period key (`month_price`, etc.).
pub fn to_legacy_period(period: &str) -> &str {
    PlanPeriod::parse_flexible(period)
        .map(|p| p.as_legacy_key())
        .unwrap_or(period)
}

/// Request body for `POST /api/v2/{secure_path}/order/assign` (`V2\Admin\OrderController@assign`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct AdminOrderAssignRequest {
    pub email: String,
    pub plan_id: i64,
    pub period: String,
    pub total_amount: i64,
}

/// Request body for `POST /api/v1/user/order/save`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct OrderSaveRequest {
    pub plan_id: i64,
    pub period: String,
    pub coupon_code: Option<String>,
}

/// Request body for `POST /api/v1/user/order/topup`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct OrderTopupRequest {
    /// Top-up amount in integer cents (分). Converted from yuan by the
    /// frontend with integer math; the backend re-validates (never trusts
    /// the frontend amount).
    pub amount_cents: i64,
}

/// Minimum top-up: ¥1 (100 cents). No minimum-top-up setting exists in
/// configuration (verified by grep); ¥1 is the floor.
pub const MIN_TOPUP_CENTS: i64 = 100;
/// Maximum top-up: ¥10,000 (1,000,000 cents). Fat-finger cap; anything
/// above is rejected so a mistyped amount can never create a huge order.
pub const MAX_TOPUP_CENTS: i64 = 1_000_000;

/// Validates a top-up amount (integer cents). Pure function, unit-tested.
pub fn validate_topup_amount_cents(amount_cents: i64) -> AppResult<i64> {
    if amount_cents < MIN_TOPUP_CENTS {
        return Err(AppError::validation("Top-up amount must be at least ¥1"));
    }
    if amount_cents > MAX_TOPUP_CENTS {
        return Err(AppError::validation(
            "Top-up amount must not exceed ¥10,000",
        ));
    }
    Ok(amount_cents)
}

/// Request body for `POST /api/v1/user/order/checkout`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct OrderCheckoutRequest {
    pub trade_no: String,
    pub method: Option<i64>,
    /// M05: client-generated idempotency key (one per checkout click
    /// intent). Re-sending the same key reuses the recorded attempt
    /// instead of inserting a new one / creating a second gateway
    /// session for the same intent.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    // NOTE (L-8): the legacy `token` (Stripe card token) field was removed
    // 2026-12-06. No gateway read it — the Stripe driver uses Checkout
    // Sessions — so it was dead input. Unknown fields are ignored by serde,
    // so old clients still sending `token` keep working.
}

/// Request body for `POST /api/v1/user/order/cancel`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct OrderCancelRequest {
    pub trade_no: String,
}

/// Query params for `GET /api/v1/user/order/fetch`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct OrderFetchQuery {
    pub status: Option<i16>,
}

/// Query params for `GET /api/v1/user/order/detail` and `GET /api/v1/user/order/check`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct OrderTradeNoQuery {
    pub trade_no: String,
}

/// Embedded payment summary in `OrderResource`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderPaymentBriefDto {
    pub id: i64,
    pub name: String,
    // Gateway driver name deliberately omitted (module fingerprinting).
    pub icon: Option<String>,
}

/// Order response DTO aligned 1:1 with `App\Http\Resources\OrderResource`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct OrderDto {
    pub id: i64,
    pub invite_user_id: Option<i64>,
    pub user_id: i64,
    pub plan_id: i64,
    pub coupon_id: Option<i64>,
    pub payment_id: Option<i64>,
    #[serde(rename = "type")]
    pub order_type: i16,
    /// Legacy period string (`month_price`, `quarter_price`, ...) for frontend compatibility.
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
    pub paid_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Box<PublicPlanDto>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment: Option<OrderPaymentBriefDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub try_out_plan_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(no_recursion)]
    pub surplus_orders: Option<Vec<OrderDto>>,
}

impl OrderDto {
    pub fn from_order(
        order: &Order,
        plan: Option<&Plan>,
        payment: Option<&Payment>,
        system_reset_method: i16,
    ) -> Self {
        let legacy_period = PlanPeriod::parse_flexible(&order.period)
            .map(|p| p.as_legacy_key().to_string())
            .unwrap_or_else(|| order.period.clone());

        Self {
            id: order.id,
            invite_user_id: order.invite_user_id,
            user_id: order.user_id,
            plan_id: order.plan_id,
            coupon_id: order.coupon_id,
            payment_id: order.payment_id,
            order_type: order.order_type,
            period: legacy_period,
            trade_no: order.trade_no.clone(),
            callback_no: order.callback_no.clone(),
            manual_paid: order.manual_paid,
            total_amount: order.total_amount,
            handling_amount: order.handling_amount,
            discount_amount: order.discount_amount,
            surplus_amount: order.surplus_amount,
            surplus_credit: order.surplus_credit,
            balance_amount: order.balance_amount,
            surplus_order_ids: order.surplus_order_ids.as_ref().map(|j| j.0.clone()),
            status: order.status,
            commission_status: order.commission_status,
            commission_balance: order.commission_balance,
            actual_commission_balance: order.actual_commission_balance,
            paid_at: order.paid_at.map(|t| t.timestamp()),
            created_at: order.created_at.timestamp(),
            updated_at: order.updated_at.timestamp(),
            plan: plan.map(|p| Box::new(format_public_plan(p, system_reset_method))),
            payment: payment.map(|p| OrderPaymentBriefDto {
                id: p.id,
                name: p.name.clone(),
                icon: p.icon.clone(),
            }),
            try_out_plan_id: None,
            surplus_orders: None,
        }
    }
}

/// Alert metadata for a newly-created AU-L2
/// `possible_duplicate_after_fallback` reconciliation row.
///
/// This is populated only when the settlement transaction inserted the
/// row. An idempotent PI-event retry refreshes the existing row and
/// leaves this unset, so the caller can push exactly one Telegram admin
/// alert after commit without changing the gateway ack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PossibleDuplicateAfterFallbackAlert {
    pub reason: String,
    pub order_id: i64,
    pub trade_no: String,
    pub reconciliation_id: i64,
    pub paid_amount_cents: i64,
    pub expected_amount_cents: i64,
    pub callback_no: String,
}

/// Outcome of marking an order paid & opening subscription entitlements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaidOutcome {
    /// Order transitioned `Pending -> Processing -> Completed` on this invocation.
    Opened {
        order_id: i64,
        trade_no: String,
        /// Round-6 V3 (A6-M1): a distinct second payment recorded
        /// while PROCESSING; guest alerts admins (inserted only).
        duplicate_alert: Option<Box<PossibleDuplicateAfterFallbackAlert>>,
    },
    /// Order was already paid/completed/discounted by the same payment; no duplicate mutation occurred.
    AlreadyProcessed {
        status: i16,
        fallback_duplicate_alert: Option<Box<PossibleDuplicateAfterFallbackAlert>>,
    },
    /// Verified payment arrived after cancellation (or as a distinct duplicate payment on an
    /// already-completed order); order was NOT opened and a durable reconciliation/refund item was recorded.
    LatePaymentRecorded {
        order_id: i64,
        trade_no: String,
        reconciliation_id: i64,
        paid_amount_cents: i64,
        reason: String,
        /// Alert on insert or when a pending amount increases.
        inserted: bool,
    },
    /// Verified payment whose amount or currency did not match the checkout
    /// snapshot (audit pass 2 H-1 / pass 3 P-1, P-5), or whose stamped
    /// paying user did not match the order owner (F-AT-4, reason
    /// `user_mismatch`); order was NOT opened and a durable
    /// reconciliation/refund item was recorded. The caller acks the
    /// gateway so it stops retrying a callback that can never settle.
    AmountMismatchRecorded {
        order_id: i64,
        trade_no: String,
        reconciliation_id: i64,
        paid_amount_cents: i64,
        expected_amount_cents: i64,
        reason: String,
        inserted: bool,
    },
}

impl PaidOutcome {
    /// Plain already-processed outcome with no newly-created AU-L2 row
    /// to alert on (exact retries, reverse-direction matches, and the
    /// non-completed terminal-status paths).
    pub fn opened(order_id: i64, trade_no: String) -> Self {
        Self::Opened {
            order_id,
            trade_no,
            duplicate_alert: None,
        }
    }

    pub fn already_processed(status: i16) -> Self {
        Self::AlreadyProcessed {
            status,
            fallback_duplicate_alert: None,
        }
    }
}

/// Runtime settings snapshot needed inside an order creation / opening transaction.
#[derive(Debug, Clone)]
pub struct OrderPolicyConfig {
    pub plan_change_enable: bool,
    pub surplus_enable: bool,
    pub change_order_event_id: i64,
    pub new_order_event_id: i64,
    pub renew_order_event_id: i64,
    pub commission_first_time_enable: bool,
    pub invite_commission_pct: i64,
    pub system_reset_method: i16,
}

impl Default for OrderPolicyConfig {
    fn default() -> Self {
        Self {
            plan_change_enable: true,
            surplus_enable: true,
            change_order_event_id: 0,
            new_order_event_id: 0,
            renew_order_event_id: 0,
            commission_first_time_enable: true,
            invite_commission_pct: 10,
            system_reset_method: 1,
        }
    }
}

/// Result of preparing a checkout transaction on a pending order.
#[derive(Debug, Clone)]
pub enum CheckoutPrepareResult {
    /// Order `total_amount == 0`; completed immediately via balance/coupon/surplus.
    FreeCompleted,
    /// Order requires external payment gateway redirect/QR generation.
    RequiresGateway {
        order: Box<Order>,
        payable_total_amount: i64,
        /// Exact PostgreSQL snapshot to receive this gateway response; custom stores may omit it.
        checkout_attempt_id: Option<i64>,
    },
    /// M05: same idempotency key re-sent; return the originally created
    /// gateway pay result instead of creating a second session.
    CachedGateway { pay_result: PaymentPayResult },
}

pub type OrderWithPlanList = Vec<(Order, Option<Plan>)>;

// =============================================================================
// Pure Zero-Float Financial Calculation Functions
// =============================================================================

/// Generates a unique 25-character order trade number (`YYYYMMDDHHMMSS` + 6-digit micro + 5-digit rand).
pub fn generate_order_no(now: DateTime<Utc>) -> String {
    let prefix = now.format("%Y%m%d%H%M%S");
    let micros = now.timestamp_subsec_micros();
    let rnd: u32 = rand::rng().random_range(10_000..=99_999);
    format!("{prefix}{micros:06}{rnd}")
}

/// Applies coupon discount and user VIP percentage discount in pure integer cents (`i64`, 分).
/// Matches PHP `OrderService`: both coupon and VIP discount are computed against `base_amount`
/// and summed, then clamped so `total_amount` can never go negative.
pub fn compute_discounts(
    base_amount: i64,
    coupon: Option<&Coupon>,
    user_discount_pct: Option<i32>,
) -> (Option<i64>, i64) {
    if base_amount <= 0 {
        return (None, 0);
    }
    let coupon_disc = coupon
        .map(|c| compute_coupon_discount(c, base_amount))
        .unwrap_or(0);
    let vip_disc = match user_discount_pct {
        Some(pct) if pct > 0 => ((i128::from(base_amount) * i128::from(pct) + 50) / 100) as i64,
        _ => 0,
    };
    let total_disc = coupon_disc.saturating_add(vip_disc).clamp(0, base_amount);
    let remaining = base_amount - total_disc;
    let stored_disc = if total_disc > 0 {
        Some(total_disc)
    } else {
        None
    };
    (stored_disc, remaining)
}

/// Computes surplus proration value (in cents) for an existing lifetime (`onetime`) subscription
/// using exact `i128` rational arithmetic (`paid_total * remain_bytes / quota_bytes`), zero floats.
pub fn compute_onetime_surplus(paid_total_cents: i64, quota_bytes: i64, used_bytes: i64) -> i64 {
    if paid_total_cents <= 0 || quota_bytes <= 0 {
        return 0;
    }
    // X-L2: clamp `used_bytes` at 0 first — a negative counter (anomalous DB
    // state; no code path writes one) would otherwise make
    // `remain > quota` and break the paid-total bound asserted at the call
    // site, mirroring the periodic branch's `used_bytes.max(0)`.
    let used_bytes = used_bytes.max(0);
    let remain = quota_bytes.saturating_sub(used_bytes).max(0);
    if remain == 0 {
        return 0;
    }
    // X-L3: saturating conversion — the `i128` product cannot overflow, but a
    // plain `as i64` would wrap a value above `i64::MAX` to a negative one.
    let value =
        ((i128::from(paid_total_cents) * i128::from(remain)) / i128::from(quota_bytes)).max(0);
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Computes surplus proration value (in cents) for an existing periodic subscription
/// using exact `i128` rational arithmetic and cross-multiplied fraction comparison (zero floats).
///
/// R-L2 cap: the formula sums ALL historical COMPLETED periodic orders
/// (anchor = earliest `created_at`, no "current continuous subscription
/// period" filter), so after a plan change the replaced order's full price is
/// still counted and the result can exceed the value of the subscription the
/// user actually still holds. The result is therefore capped at the CURRENT
/// (latest) order's remaining prorated value — its actual net paid amount
/// times its own remaining-time proportion, reusing the same Shanghai
/// wall-clock `add_months_clamped` month math as the formula. The cap is
/// derived from the current order record's paid amount, never from the plan's
/// list price, so a discounted purchase caps at what was actually paid.
/// Money can only go down, never up: `surplus <= formula` and
/// `surplus <=` the true remaining value of the current period.
///
/// Known limitation, deliberately NOT fixed here (cap-only, per user
/// decision): the "gap blind spot" remains — with gaps between historical
/// orders the formula under-calculates (often 0) because it anchors at the
/// earliest `created_at` with no continuous-period filter. Only the
/// over-calculation half is fixed by this cap.
pub fn compute_periodic_surplus(
    completed_periodic_orders: &[Order],
    now: DateTime<Utc>,
    current_plan_transfer_bytes: Option<i64>,
    used_bytes: i64,
    change_order_resets_traffic: bool,
) -> (i64, Vec<i64>) {
    if completed_periodic_orders.is_empty() {
        return (0, Vec::new());
    }

    let mut order_amount_sum: i128 = 0;
    let mut order_month_sum: u32 = 0;
    let mut first_order_at: Option<DateTime<Utc>> = None;
    let mut order_ids = Vec::with_capacity(completed_periodic_orders.len());

    for item in completed_periodic_orders {
        order_ids.push(item.id);
        let net_paid = i128::from(item.total_amount)
            + i128::from(item.balance_amount.unwrap_or(0))
            + i128::from(item.surplus_amount.unwrap_or(0))
            - i128::from(item.surplus_credit.unwrap_or(0));
        order_amount_sum += net_paid;
        if let Some(m) = PlanPeriod::parse_flexible(&item.period).and_then(|p| p.months()) {
            order_month_sum = order_month_sum.saturating_add(m);
        }
        first_order_at = Some(match first_order_at {
            Some(curr) => curr.min(item.created_at),
            None => item.created_at,
        });
    }

    if order_amount_sum <= 0 || order_month_sum == 0 {
        return (0, order_ids);
    }

    let first_at = first_order_at.unwrap_or(now);
    let expired_at = add_months_clamped(first_at, order_month_sum);
    let total_secs = i128::from((expired_at - first_at).num_seconds().max(0));
    let remain_secs = i128::from((expired_at - now).num_seconds().max(0));

    if total_secs <= 0 || remain_secs <= 0 {
        return (0, order_ids);
    }

    let (mut chosen_num, mut chosen_den) = (remain_secs.min(total_secs), total_secs);

    if change_order_resets_traffic
        && let Some(plan_bytes) = current_plan_transfer_bytes
        && plan_bytes > 0
    {
        let total_traffic = i128::from(plan_bytes) * i128::from(order_month_sum);
        let remain_traffic = (total_traffic - i128::from(used_bytes.max(0))).max(0);
        // Compare remain_traffic / total_traffic < chosen_num / chosen_den without floats:
        if remain_traffic * chosen_den < chosen_num * total_traffic {
            chosen_num = remain_traffic;
            chosen_den = total_traffic;
        }
    }

    // X-L3: saturating conversion — the `i128` product cannot overflow, but a
    // plain `as i64` would wrap a value above `i64::MAX` to a negative one,
    // and a negative `calc_surplus` would then *increase* `total_amount`
    // downstream (`total_amount -= calc_surplus`).
    let surplus_value = ((order_amount_sum * chosen_num) / chosen_den).max(0);
    let surplus = i64::try_from(surplus_value).unwrap_or(i64::MAX);
    // R-L2: cap at the current order's remaining prorated value (see
    // `remaining_value_cap`); the uncapped formula double-counts replaced
    // orders after a plan change.
    (
        surplus.min(remaining_value_cap(completed_periodic_orders, now)),
        order_ids,
    )
}

/// R-L2 cap: remaining prorated value of the CURRENT (latest by
/// `created_at`, ties broken by `id`) periodic order — its actual net paid
/// amount (`total_amount + balance_amount + surplus_amount -
/// surplus_credit`) times its own remaining-time proportion, reusing the
/// same Shanghai wall-clock `add_months_clamped` month math as the surplus
/// formula. Derived from the order record, never from the plan's list price.
/// Returns 0 (fail-closed: no surplus) when no order in the list carries a
/// parseable month length. The latest order is picked among months-bearing
/// orders only: a balance top-up (`period = 'topup'`, Rust-only, reaches
/// COMPLETED) has no months, and taking it as "the current order" used to
/// return `i64::MAX` (no cap) while the formula counted its amount — a
/// silent fail-open (Y-M1). The production query excludes top-ups (see the
/// call site), so this is defence in depth; the formula itself already
/// returns 0 when no order contributes months.
fn remaining_value_cap(orders: &[Order], now: DateTime<Utc>) -> i64 {
    let Some((current, months)) = orders
        .iter()
        .filter_map(|o| {
            PlanPeriod::parse_flexible(&o.period)
                .and_then(|p| p.months())
                .map(|m| (o, m))
        })
        .max_by_key(|(o, _)| (o.created_at, o.id))
    else {
        return 0;
    };
    let net_paid = i128::from(current.total_amount)
        + i128::from(current.balance_amount.unwrap_or(0))
        + i128::from(current.surplus_amount.unwrap_or(0))
        - i128::from(current.surplus_credit.unwrap_or(0));
    if net_paid <= 0 {
        return 0;
    }
    let start = current.created_at;
    let end = add_months_clamped(start, months);
    let total_secs = i128::from((end - start).num_seconds().max(0));
    let remain_secs = i128::from((end - now).num_seconds().max(0));
    if total_secs <= 0 {
        return 0;
    }
    // X-L3: saturating conversion — see `compute_onetime_surplus`.
    let value = ((net_paid * remain_secs.min(total_secs)) / total_secs).max(0);
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// Compares a gateway callback currency against the currency snapshotted at
/// checkout (B-L-1). Returns false only when BOTH sides declare a currency
/// and they differ (case-insensitive, trimmed). A missing currency on either
/// side means "not declared by that gateway" and cannot fail the check.
pub fn currency_matches(attempt_currency: Option<&str>, verified_currency: Option<&str>) -> bool {
    match (attempt_currency, verified_currency) {
        (Some(a), Some(b)) => a.trim().eq_ignore_ascii_case(b.trim()),
        _ => true,
    }
}

/// L-3: settlement matches ONLY the latest checkout attempt, by exact amount.
/// `attempts` is ordered newest-first (`ORDER BY created_at DESC, id DESC` in
/// `mark_paid_and_open_tx`). An over-paid callback, or one carrying the amount
/// of a superseded same-channel attempt, matches nothing and is rejected with
/// "Payment amount mismatch" — it must never settle against an earlier
/// attempt's handling/currency snapshot.
pub fn match_latest_attempt_exact(
    attempts: &[(Option<i64>, i64, Option<String>)],
    paid_cents: i64,
) -> Option<&(Option<i64>, i64, Option<String>)> {
    attempts
        .first()
        .filter(|(_, payable, _)| *payable == paid_cents)
}

/// M05 (KK decision 2026-12-28): settlement recognises ANY unexpired
/// checkout attempt on the channel, by exact amount — a user who pays on
/// an older still-open payment page settles instead of landing in manual
/// refund. `attempts` is newest-first; the newest exact+unexpired attempt
/// wins so its handling/currency snapshot is used. Expired attempts
/// (past the order-timeout window) never settle. Exactly-once opening is
/// still enforced by the order row lock + status CAS, and a second
/// distinct payment on the completed order is recorded pending-refund.
/// (handling_amount, payable_amount, currency, expires_at)
pub type CheckoutAttemptSnapshot = (Option<i64>, i64, Option<String>, Option<DateTime<Utc>>);

pub fn match_any_unexpired_attempt_exact(
    attempts: &[CheckoutAttemptSnapshot],
    paid_cents: i64,
    now: DateTime<Utc>,
) -> Option<&CheckoutAttemptSnapshot> {
    match_any_unexpired_attempt_exact_currency(attempts, paid_cents, None, now)
}

/// T4/P1-3: match by amount AND currency together — a newest
/// same-amount attempt in another currency must not shadow an
/// older matching one into a currency_mismatch.
pub fn match_any_unexpired_attempt_exact_currency<'a>(
    attempts: &'a [CheckoutAttemptSnapshot],
    paid_cents: i64,
    verified_currency: Option<&str>,
    now: DateTime<Utc>,
) -> Option<&'a CheckoutAttemptSnapshot> {
    attempts
        .iter()
        .find(|(_, payable, currency, expires_at)| {
            *payable == paid_cents
                && expires_at.is_none_or(|exp| exp > now)
                && currency_matches(currency.as_deref(), verified_currency)
        })
        .or_else(|| {
            // No currency-compatible attempt: fall back to newest
            // exact+unexpired so caller records currency_mismatch
            // against a real snapshot instead of amount_mismatch.
            attempts.iter().find(|(_, payable, _, expires_at)| {
                *payable == paid_cents && expires_at.is_none_or(|exp| exp > now)
            })
        })
}

/// L01: a verified gateway callback with an empty callback_no can never
/// be deduplicated, so it must not settle silently. Returns the
/// reconciliation key to record it under (synthetic, amount-scoped).
/// Round-6 V3 (A6-L4): callback_no columns are VARCHAR(255); an
/// over-long gateway id used to DB-error and retry forever with
/// no record. Normalize deterministically: prefix + FNV-1a hash
/// of the full value, so the same callback dedupes and distinct
/// long ids stay distinct.
pub fn normalize_callback_no(raw: &str) -> String {
    let s = raw.trim();
    // Round-7 A7-P2-1: cap 230, not 240 -- recon keys append
    // `:{reason}` (gateway_dispute_lost = 19 chars) and must stay
    // inside VARCHAR(255) or the insert errors and retries forever.
    // Round-8 A8-P2-4: cap 210 -- a confirmed row met by a larger
    // amount appends `:more{amount}` on top of `:{reason}`
    // (19 + 5 + up to 19 digits), which overflowed 255 at cap 230.
    if s.chars().count() <= 210 {
        return s.to_string();
    }
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let prefix: String = s.chars().take(190).collect();
    format!("{prefix}-longcb{hash:016x}")
}

pub fn empty_callback_recon_key(payment_id: i64, order_id: i64, paid_cents: i64) -> String {
    format!("emptycb-{payment_id}-{order_id}-{paid_cents}")
}

/// Audit pass 2 H-1 / pass 3 P-1: an amount/currency mismatch must leave a
/// durable reconciliation row (same `v2_payment_reconciliation` shape and
/// dedup key as the late/duplicate-payment branches) instead of rolling
/// back and returning an error the caller cannot act on. The caller commits
/// the transaction after this insert and returns `PaidOutcome::AmountMismatchRecorded`.
/// AU-L2 (decided 2026-12-11, option 2) reuses this writer for the
/// `possible_duplicate_after_fallback` row: same shape and dedup key, but
/// that caller commits and returns `PaidOutcome::AlreadyProcessed` (the
/// gateway is acked normally). BH-L1 additionally uses the returned
/// `inserted` flag to alert admins only when that row is first created;
/// the pre-check runs inside the caller's transaction while the order
/// row lock serializes callbacks for the same order.
#[allow(clippy::too_many_arguments)]
async fn insert_mismatch_reconciliation(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order: &Order,
    payment_id: i64,
    callback_no: &str,
    paid_cents: i64,
    expected_cents: i64,
    reason: &str,
    detail: &str,
    now: DateTime<Utc>,
) -> AppResult<(i64, bool)> {
    let existing: Option<(i64, i64, String)> = sqlx::query_as(
        r#"
        SELECT id, paid_amount, status
        FROM v2_payment_reconciliation
        WHERE order_id = $1 AND payment_id = $2 AND callback_no = $3
        "#,
    )
    .bind(order.id)
    .bind(payment_id)
    .bind(callback_no)
    .fetch_optional(&mut **tx)
    .await?;
    let existing_id = existing.as_ref().map(|(id, _, _)| *id);
    // Round-14 A14-P2-3: callback_no is gateway/importer
    // controlled; strip the legacy superseded marker so it can
    // never masquerade as a closed dead-letter row in notes.
    let safe_callback_no = callback_no.replace("[superseded:", "[superseded-");
    let notes = format!(
        "{reason} for order {} (payment_id={}, callback_no={}, paid_cents={}, expected_cents={}){}",
        order.trade_no, payment_id, safe_callback_no, paid_cents, expected_cents, detail
    );
    let reconciliation_id = sqlx::query_scalar(
        r#"
        INSERT INTO v2_payment_reconciliation (
            order_id, trade_no, user_id, payment_id, callback_no,
            paid_amount, order_status, reason, status, notes, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_refund', $9, $10, $10)
        ON CONFLICT (order_id, payment_id, callback_no)
        -- R-L5: a repeat callback with a DIFFERENT amount is new
        -- information, not a duplicate — refresh the money fields
        -- instead of silently keeping the first amount.
        -- Round-6 V3 (A6-L1): only while still pending; a row the
        -- admin already refunded/confirmed must not be rewritten
        -- by a gateway retry.
        DO UPDATE SET
            -- Each receipt retains its highest reported amount, even
            -- when an older cumulative event arrives out of order.
            paid_amount = GREATEST(v2_payment_reconciliation.paid_amount, EXCLUDED.paid_amount),
            order_status = EXCLUDED.order_status,
            reason = EXCLUDED.reason,
            notes = EXCLUDED.notes,
            updated_at = EXCLUDED.updated_at
        WHERE v2_payment_reconciliation.status = 'pending_refund'
        RETURNING id
        "#,
    )
    .bind(order.id)
    .bind(&order.trade_no)
    .bind(order.user_id)
    .bind(payment_id)
    .bind(callback_no)
    .bind(paid_cents.max(0))
    .bind(order.status)
    .bind(reason)
    .bind(notes)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await
    .map_err(AppError::from)?;
    let reconciliation_id = match reconciliation_id {
        Some(id) => id,
        None => existing_id.unwrap_or(0),
    };
    // Alert semantics (second return value): first insert, OR a
    // pending row whose amount grew (second partial refund /
    // cumulative escalation) -- that is new money news, not a retry.
    let alert_needed = match &existing {
        None => true,
        Some((_, old_amount, status)) => {
            status == "pending_refund" && paid_cents.max(0) > *old_amount
        }
    };
    Ok((reconciliation_id, alert_needed))
}

/// Computes invite commission amount in integer cents (`i64`, 分) using zero floats.
pub fn compute_commission_balance(payable_amount: i64, rate_pct: i64) -> i64 {
    if payable_amount <= 0 || rate_pct <= 0 {
        return 0;
    }
    // Round-6 V3 (D6-M2): never pay out more than 100%.
    let rate_pct = rate_pct.min(100);
    ((i128::from(payable_amount) * i128::from(rate_pct)) / 100) as i64
}

// =============================================================================
// Transactional OrderStore Trait & Production PostgreSQL Implementation
// =============================================================================

pub struct OrderWithRelations {
    pub order: Order,
    pub plan: Option<Plan>,
    pub payment: Option<Payment>,
    pub surplus_orders: Vec<Order>,
}

/// Transactional repository abstraction enforcing PostgreSQL `SELECT ... FOR UPDATE` locks
/// across order creation, balance/coupon deduction, payment callback idempotency, opening, and cancellation.
pub trait OrderStore: Send + Sync {
    fn create_order_tx(
        &self,
        user_id: i64,
        req: OrderSaveRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>>;

    /// Creates a plan-less balance top-up order (`type = 5`, `plan_id = 0`,
    /// `period = "topup"`, `total_amount = amount_cents`). Skips everything
    /// plan-shaped: no plan lookup, no coupon, no surplus, no balance
    /// deduction, no invite commission. The only preconditions are a valid
    /// amount (already validated by the service) and no other unpaid /
    /// processing order for the user (same mutual exclusion as plan orders).
    ///
    /// Default impl rejects: stores that do not implement top-up keep
    /// compiling (the in-memory harnesses that never exercise top-up), while
    /// `PgOrderStore` and the commerce-flow test harness override it.
    fn create_topup_order_tx(
        &self,
        _user_id: i64,
        _amount_cents: i64,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async move {
            Err(AppError::business(
                501,
                501,
                "Balance top-up is not supported by this store",
            ))
        })
    }

    fn prepare_checkout_tx(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        // Currency the gateway will settle in (B-L-1), resolved from the
        // channel's driver at checkout time and snapshotted into
        // `v2_order_payment_attempt` next to the payable amount.
        currency: Option<String>,
    ) -> BoxFuture<'_, AppResult<CheckoutPrepareResult>>;

    /// M05: idempotent checkout preparation. Default ignores the key
    /// (test stores); the PG store reuses the recorded attempt/pay
    /// result for a repeated key.
    fn prepare_checkout_idempotent_tx(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        currency: Option<String>,
        _idempotency_key: Option<String>,
    ) -> BoxFuture<'_, AppResult<CheckoutPrepareResult>> {
        self.prepare_checkout_tx(user_id, trade_no, payment, currency)
    }

    /// Persist the gateway response only on its exact checkout snapshot while it still
    /// owns this idempotency key, so a delayed response cannot fill a replacement session.
    /// Custom stores without snapshot identities retain the default no-op.
    fn record_checkout_pay_result(
        &self,
        _trade_no: String,
        _idempotency_key: Option<String>,
        _checkout_attempt_id: Option<i64>,
        _pay_result: PaymentPayResult,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Existing stores may keep using the original five-argument hook.
    fn record_gateway_event(
        &self,
        event: GatewayReconciliation,
    ) -> BoxFuture<'_, AppResult<Option<(i64, String, bool)>>> {
        self.record_gateway_reconciliation(
            event.trade_no,
            event.payment_id,
            event.callback_no,
            event.amount_cents,
            event.reason,
        )
    }

    /// M03: record a gateway dispute/refund reconciliation row.
    /// Returns `(reconciliation_id, trade_no, inserted)` when the order
    /// was found (by trade_no, else by payment_id+callback_no).
    fn record_gateway_reconciliation(
        &self,
        _trade_no: Option<String>,
        _payment_id: i64,
        _callback_no: String,
        _amount_cents: i64,
        _reason: String,
    ) -> BoxFuture<'_, AppResult<Option<(i64, String, bool)>>> {
        Box::pin(async { Ok(None) })
    }

    // B-L-1 added the 8th argument (`verified_currency`); AQ-L1 added
    // the 9th (`verified_user_id`); the codebase allows this lint on
    // wide settlement/admin signatures (see e.g. services/admin/mod.rs).
    #[allow(clippy::too_many_arguments)]
    fn mark_paid_and_open_tx(
        &self,
        trade_no: String,
        callback_no: String,
        paid_amount_cents: Option<i64>,
        verified_payment_id: Option<i64>,
        // Currency reported by the verified gateway callback (B-L-1),
        // compared against the checkout snapshot; `None` skips the check.
        verified_currency: Option<String>,
        // Paying user id stamped by the gateway at checkout (AQ-L1;
        // Stripe `metadata[user_id]`), verified against the order's
        // owner when present; `None` skips the check.
        verified_user_id: Option<i64>,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<PaidOutcome>>;

    fn open_processing_order_tx(
        &self,
        order_id: i64,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>>;

    fn cancel_order_tx(
        &self,
        trade_no: String,
        user_id_filter: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>>;

    fn cancel_expired_pending_orders_tx(
        &self,
        timeout_secs: i64,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<String>>>;

    fn list_user_orders(
        &self,
        user_id: i64,
        status: Option<i16>,
    ) -> BoxFuture<'_, AppResult<OrderWithPlanList>>;

    fn find_user_order_detail(
        &self,
        user_id: i64,
        trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<OrderWithRelations>>>;

    fn find_user_order_status(
        &self,
        user_id: i64,
        trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<i16>>>;

    fn assign_order_tx(
        &self,
        req: AdminOrderAssignRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<String>>;
}

/// Production PostgreSQL implementation using strict `BEGIN` + `SELECT ... FOR UPDATE`
/// in global deadlock-free lock order (`v2_order` -> `v2_coupon` -> `v2_plan` -> `v2_user`).
pub struct PgOrderStore {
    db: PgPool,
}

impl PgOrderStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }

    async fn open_order_inner(
        &self,
        order_id: i64,
        policy: &OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> AppResult<Option<Order>> {
        // Round-20 A20-P2-1 (`round20_snapshot_old_plan_prelock`):
        // bounded whole-transaction retry when the user's current
        // plan moves under the pre-read (see the once fn). The
        // order stays PROCESSING between attempts, so a retry
        // exhaustion surfaces as a plain conflict and the sweep
        // re-opens it later -- never a half-open.
        for _ in 0..5 {
            if let Some(done) = self.open_order_once_round20(order_id, policy, now).await? {
                return Ok(done);
            }
        }
        Err(AppError::business(
            409,
            409,
            "订单状态异常，请联系管理员处理",
        ))
    }

    /// One open attempt; `Ok(None)` = retry (pre-open plan moved
    /// under the pre-read), `Ok(Some(x))` = final outcome.
    async fn open_order_once_round20(
        &self,
        order_id: i64,
        policy: &OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> AppResult<Option<Option<Order>>> {
        let mut tx = self.db.begin().await?;
        // Round-22 A22-P2-1 (`round22_money_graph_lock`):
        crate::services::money_graph_lock_round22(&mut tx).await?;

        // Top-up dispatch FIRST, before any plan lookup: a top-up order has
        // `plan_id = 0` and no plan row, so the plan path below would fail
        // with "订阅不存在". Top-up settlement credits balance only and must
        // never touch plan entitlements. This dispatch also covers the
        // `OrderHandle` job retry path (`open_processing_order_tx` funnels
        // here), so a top-up stuck in PROCESSING completes the same way.
        #[allow(clippy::type_complexity)]
        let Some((
            order_user_id,
            target_plan_id,
            order_type,
            pre_surplus_amount,
            pre_surplus_credit,
            pre_surplus_ids,
            pre_coupon_id,
        )): Option<(
            i64,
            i64,
            i16,
            Option<i64>,
            Option<i64>,
            Option<sqlx::types::Json<Vec<i64>>>,
            Option<i64>,
        )> = sqlx::query_as(
            "SELECT user_id, plan_id, \"type\", surplus_amount, surplus_credit, surplus_order_ids, coupon_id FROM v2_order WHERE id = $1",
        )
        .bind(order_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            tx.rollback().await?;
            return Ok(Some(None));
        };
        if order_type == Order::TYPE_TOPUP {
            return Ok(
                Self::open_topup_order_inner(tx, order_id, order_user_id, now, || {
                    AppError::business(400, 400, "The user does not exist")
                })
                .await?
                .map(|opened| opened.map(|(order, _)| order)),
            );
        }

        // Round-20 A20-P2-1 (`round20_snapshot_old_plan_prelock`):
        // the open snapshot INSERT below writes the PRE-open plan
        // (`user.plan_id` before this order grants the target);
        // its FK check takes KEY SHARE on that old plan row.
        // Taking it after the user lock ringed with assign/create
        // (plan FOR UPDATE -> user). Pre-read the current plan,
        // lock target (FOR UPDATE) + old plan (KEY SHARE) in id
        // order, pre-lock the target plan's group KEY SHARE (the
        // user UPDATE writes group_id), then verify under the
        // user lock that the current plan did not move; if it
        // did, retry the whole transaction.
        let pre_old_plan: Option<i64> =
            sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
                .bind(order_user_id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        // Round-22 A22-P2-1 (`round22_coupon_prelock_open`):
        // global order starts at coupon (create takes
        // coupon->plan->user); the free-order inline cancel
        // below restores this order's coupon, so pre-lock it
        // BEFORE the plan, verified under the order lock.
        if let Some(cid) = pre_coupon_id {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_coupon WHERE id = $1 FOR UPDATE")
                    .bind(cid)
                    .fetch_optional(&mut *tx)
                    .await?;
        }
        let mut plan_locks: Vec<(i64, bool)> = vec![(target_plan_id, true)];
        if let Some(old) = pre_old_plan
            && old != target_plan_id
        {
            plan_locks.push((old, false));
        }
        plan_locks.sort_unstable();
        let mut plan: Option<Plan> = None;
        for (pid, for_update) in plan_locks {
            if for_update {
                plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1 FOR UPDATE")
                    .bind(pid)
                    .fetch_optional(&mut *tx)
                    .await?;
            } else {
                let _: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                        .bind(pid)
                        .fetch_optional(&mut *tx)
                        .await?;
            }
        }
        let plan: Plan = plan.ok_or_else(|| AppError::business(400, 400, "订阅不存在"))?;
        if let Some(gid) = plan.group_id {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_server_group WHERE id = $1 FOR KEY SHARE")
                    .bind(gid)
                    .fetch_optional(&mut *tx)
                    .await?;
        }

        // Round-21 A21-P2-1 (`round21_surplus_prelock`): the
        // surplus flip below used to UPDATE surplus source
        // rows AFTER the buyer user lock, ringing with a
        // clawback of a surplus source (holds source, waits
        // buyer) -- one surplus row sufficed. Pre-lock main +
        // surplus order rows in id order BEFORE the user lock
        // (global order plan -> order rows id order -> user),
        // then verify the surplus set under the main lock; a
        // moved set retries the whole transaction.
        let pre_surplus_set: Vec<i64> =
            if surplus_value_positive(pre_surplus_amount, pre_surplus_credit) {
                pre_surplus_ids
                    .as_ref()
                    .map(|j| j.0.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
        let mut order_lock_ids: Vec<i64> = pre_surplus_set.clone();
        order_lock_ids.push(order_id);
        order_lock_ids.sort_unstable();
        order_lock_ids.dedup();
        let mut locked_order: Option<Order> = None;
        for oid in order_lock_ids {
            let row: Option<Order> =
                sqlx::query_as("SELECT * FROM v2_order WHERE id = $1 FOR UPDATE")
                    .bind(oid)
                    .fetch_optional(&mut *tx)
                    .await?;
            if oid == order_id {
                locked_order = row;
            }
        }
        let Some(mut order) = locked_order else {
            tx.rollback().await?;
            return Ok(Some(None));
        };
        {
            let mut actual_surplus_set: Vec<i64> =
                if surplus_value_positive(order.surplus_amount, order.surplus_credit) {
                    order
                        .surplus_order_ids
                        .as_ref()
                        .map(|j| j.0.clone())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
            let mut expected_surplus_set = pre_surplus_set.clone();
            actual_surplus_set.sort_unstable();
            actual_surplus_set.dedup();
            expected_surplus_set.sort_unstable();
            expected_surplus_set.dedup();
            if actual_surplus_set != expected_surplus_set
                || order.user_id != order_user_id
                || order.plan_id != target_plan_id
                || order.coupon_id != pre_coupon_id
            {
                tx.rollback().await?;
                return Ok(None);
            }
        }

        if order.status != Order::STATUS_PROCESSING {
            // Round-14 A14-P2-2: status split -- a TERMINAL order
            // (completed/discounted/cancelled) closes any imported
            // pending open_failed row; a still-PENDING order must
            // NOT (it may yet be paid/opened/cancelled, and the
            // cancel paths own the close). Round-13 closed for
            // pending too, pre-confirming the obligation.
            if order.status != Order::STATUS_PENDING {
                crate::services::admin_ops::close_open_failed_recon_tx(
                    &mut tx,
                    order.id,
                    "order already terminal",
                )
                .await?;
            }

            tx.commit().await?;
            return Ok(Some(None));
        }

        let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(order.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
        if user.plan_id != pre_old_plan {
            // Current plan moved under the pre-read: the snapshot
            // would write a plan row we never pre-locked. Retry.
            tx.rollback().await?;
            return Ok(None);
        }

        // Re-verify plan capacity limit before activating a non-renewal / non-reset order
        // for a user who is not already holding this plan.
        if let Some(cap) = plan.capacity_limit
            && order.order_type != Order::TYPE_RENEWAL
            && order.order_type != Order::TYPE_RESET_TRAFFIC
            && user.plan_id != Some(plan.id)
        {
            let active_excluding_self: i64 = sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::bigint
                FROM v2_user
                WHERE plan_id = $1
                  AND id <> $2
                  AND (expired_at IS NULL OR expired_at >= $3)
                "#,
            )
            .bind(plan.id)
            .bind(user.id)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;
            if active_excluding_self >= i64::from(cap) {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "Current product is sold out"));
            }
        }

        // Round-8 A8-P2-8: surplus was priced at creation; if a
        // surplus source order was clawed back while this upgrade
        // sat pending, opening now would double-spend the refunded
        // value (discount + possible surplus_credit). Refuse to
        // open (order stays PROCESSING, visible to admin) instead.
        if surplus_value_positive(order.surplus_amount, order.surplus_credit)
            && let Some(ref ids) = order.surplus_order_ids
            && !ids.0.is_empty()
        {
            let clawed: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order_clawback WHERE order_id = ANY($1))",
            )
            .bind(&ids.0)
            .fetch_one(&mut *tx)
            .await?;
            if clawed {
                tx.rollback().await?;
                tracing::error!(
                    order_id = order.id,
                    surplus_order_ids = ?ids.0,
                    "surplus source order was clawed back after creation; refusing to open upgrade order for manual review"
                );
                return Err(AppError::business(
                    409,
                    409,
                    "订单状态异常，请联系管理员处理",
                ));
            }
        }

        // M03: capture the pre-open entitlement snapshot in the SAME
        // transaction, before any mutation, so a later manual clawback
        // can roll back exactly what this order granted.
        crate::services::admin_ops::insert_open_snapshot_tx(&mut tx, order.id, &user, now).await?;

        // R2/P1-1: surplus credit is a balance credit — it repays
        // balance_debt first instead of bypassing it.
        if let Some(credit) = order.surplus_credit
            && credit > 0
        {
            (user.balance, user.balance_debt) =
                credit_balance_math(user.balance, user.balance_debt, credit)?;
        }

        if surplus_value_positive(order.surplus_amount, order.surplus_credit)
            && let Some(ref ids) = order.surplus_order_ids
            && !ids.0.is_empty()
        {
            // L09: only this user's still-completed orders may be marked
            // discounted by surplus — never another user's / terminal rows.
            // Round-16 A16-P2-2 (`round16_close_actual_flipped`).
            let flipped: Vec<i64> = sqlx::query_scalar(
                "UPDATE v2_order SET status = $1, updated_at = $2 \
                 WHERE id = ANY($3) AND user_id = $4 AND status = $5 \
                 RETURNING id",
            )
            .bind(Order::STATUS_DISCOUNTED)
            .bind(now)
            .bind(&ids.0)
            .bind(order.user_id)
            .bind(Order::STATUS_COMPLETED)
            .fetch_all(&mut *tx)
            .await?;
            crate::services::admin_ops::close_open_failed_recon_many_tx(
                &mut tx,
                &flipped,
                "surplus discounted",
            )
            .await?;
        }

        let period = PlanPeriod::parse_flexible(&order.period)
            .ok_or_else(|| AppError::business(400, 400, "无效的套餐周期"))?;
        let plan_bytes = plan_transfer_to_bytes(plan.transfer_enable);

        let mut already_reset = false;
        match period {
            PlanPeriod::Onetime => {
                reset_user_traffic_in_tx(
                    &mut tx,
                    &mut user,
                    Some(&plan),
                    policy.system_reset_method,
                    SOURCE_ORDER,
                    now,
                )
                .await?;
                already_reset = true;
                user.transfer_enable = plan_bytes;
                user.plan_id = Some(plan.id);
                user.group_id = plan.group_id;
                user.expired_at = None;
                user.next_reset_at = None;
            }
            PlanPeriod::ResetTraffic => {
                // L09: re-verify at open time that the reset pack still
                // belongs to the user's current plan (admin may have
                // moved the user while the order was pending).
                if user.plan_id != Some(plan.id) {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        "Subscription has expired or no active subscription, unable to purchase Data Reset Package",
                    ));
                }
                reset_user_traffic_in_tx(
                    &mut tx,
                    &mut user,
                    Some(&plan),
                    policy.system_reset_method,
                    SOURCE_ORDER,
                    now,
                )
                .await?;
                already_reset = true;
            }
            _ => {
                let months = period
                    .months()
                    .ok_or_else(|| AppError::business(400, 400, "无效的套餐周期"))?;
                // L09 lifetime semantics (recorded, NOT changed): a
                // lifetime user buying a periodic plan is converted to
                // periodic — expired_at becomes now+months and traffic
                // resets. KK has not decided to change this; do not
                // alter without a new decision.
                let was_lifetime = user.expired_at.is_none();
                if order.order_type == Order::TYPE_UPGRADE {
                    user.expired_at = Some(now);
                }
                let base_exp = user
                    .expired_at
                    .map(|exp| if exp < now { now } else { exp })
                    .unwrap_or(now);
                let new_expired_at = add_months_clamped(base_exp, months);

                user.transfer_enable = plan_bytes;
                user.plan_id = Some(plan.id);
                user.group_id = plan.group_id;
                user.expired_at = Some(new_expired_at);

                let event_id = match order.order_type {
                    Order::TYPE_NEW_PURCHASE => policy.new_order_event_id,
                    Order::TYPE_RENEWAL => policy.renew_order_event_id,
                    Order::TYPE_UPGRADE => policy.change_order_event_id,
                    _ => 0,
                };
                if was_lifetime || order.order_type == Order::TYPE_NEW_PURCHASE || event_id == 1 {
                    reset_user_traffic_in_tx(
                        &mut tx,
                        &mut user,
                        Some(&plan),
                        policy.system_reset_method,
                        SOURCE_ORDER,
                        now,
                    )
                    .await?;
                    already_reset = true;
                } else {
                    user.next_reset_at = calculate_next_reset_time(
                        &user,
                        Some(&plan),
                        policy.system_reset_method,
                        now,
                    );
                }
            }
        }
        let _ = already_reset;

        user.speed_limit = plan.speed_limit;
        user.device_limit = plan.device_limit;

        sqlx::query(
            r#"
            UPDATE v2_user
            SET balance = $1,
                balance_debt = $2,
                u = $3,
                d = $4,
                transfer_enable = $5,
                plan_id = $6,
                group_id = $7,
                expired_at = $8,
                speed_limit = $9,
                device_limit = $10,
                next_reset_at = $11,
                last_reset_at = $12,
                reset_count = $13,
                updated_at = $14
            WHERE id = $15
            "#,
        )
        .bind(user.balance)
        .bind(user.balance_debt)
        .bind(user.u)
        .bind(user.d)
        .bind(user.transfer_enable)
        .bind(user.plan_id)
        .bind(user.group_id)
        .bind(user.expired_at)
        .bind(user.speed_limit)
        .bind(user.device_limit)
        .bind(user.next_reset_at)
        .bind(user.last_reset_at)
        .bind(user.reset_count)
        .bind(now)
        .bind(user.id)
        .execute(&mut *tx)
        .await?;

        let updated = sqlx::query(
            "UPDATE v2_order SET status = $1, updated_at = $2 WHERE id = $3 AND status = $4",
        )
        .bind(Order::STATUS_COMPLETED)
        .bind(now)
        .bind(order.id)
        .bind(Order::STATUS_PROCESSING)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() != 1 {
            return Err(AppError::business(
                409,
                409,
                "Order status conflict during open",
            ));
        }

        order.status = Order::STATUS_COMPLETED;
        order.updated_at = now;
        // Round-12 A12-P2-1: opening supersedes any pending
        // dead-letter row for this order.
        crate::services::admin_ops::close_open_failed_recon_tx(&mut tx, order.id, "order opened")
            .await?;
        tx.commit().await?;
        Ok(Some(Some(order)))
    }

    /// Settle only the principal, first paying down debt. Both gateway and
    /// admin callers pass their money-graph transaction and retry on None.
    /// Lock the user's current plan before the order and user: the snapshot
    /// needs a foreign-key lock on that plan. No entitlements are changed.
    pub(super) async fn open_topup_order_inner(
        mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
        order_id: i64,
        order_user_id: i64,
        now: DateTime<Utc>,
        missing_user: fn() -> AppError,
    ) -> AppResult<Option<Option<(Order, User)>>> {
        let pre_old_plan: Option<i64> =
            sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
                .bind(order_user_id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten();
        if let Some(old) = pre_old_plan {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                    .bind(old)
                    .fetch_optional(&mut *tx)
                    .await?;
        }
        let Some(mut order): Option<Order> =
            sqlx::query_as("SELECT * FROM v2_order WHERE id = $1 FOR UPDATE")
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(Some(None));
        };

        if order.status != Order::STATUS_PROCESSING {
            // A15-P2-1 (`round15_close_terminal_paths`): top-up
            // terminal shape closes imported open_failed rows
            // like the plan path; PENDING stays untouched.
            if order.status != Order::STATUS_PENDING {
                crate::services::admin_ops::close_open_failed_recon_tx(
                    &mut tx,
                    order.id,
                    "topup already terminal",
                )
                .await?;
            }
            tx.commit().await?;
            return Ok(Some(None));
        }

        // Defensive: only a top-up order may reach this function (the
        // dispatcher guarantees it). If the type ever disagrees, refuse
        // rather than crediting a plan order through the wrong path.
        if order.order_type != Order::TYPE_TOPUP || order.user_id != order_user_id {
            tx.rollback().await?;
            return Err(AppError::business(
                409,
                409,
                "Order type mismatch during top-up settlement",
            ));
        }

        let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(order.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(missing_user)?;
        if user.plan_id != pre_old_plan {
            tx.rollback().await?;
            return Ok(None);
        }

        // A concurrent credit may have consumed the space since checkout.
        // Keep the paid order retryable without touching debt or its snapshot.
        let (balance, debt) =
            credit_balance_math(user.balance, user.balance_debt, order.total_amount)?;
        crate::services::admin_ops::insert_open_snapshot_tx(&mut tx, order.id, &user, now).await?;
        user.balance = balance;
        user.balance_debt = debt;

        sqlx::query(
            "UPDATE v2_user SET balance = $1, balance_debt = $2, updated_at = $3 WHERE id = $4",
        )
        .bind(user.balance)
        .bind(user.balance_debt)
        .bind(now)
        .bind(user.id)
        .execute(&mut *tx)
        .await?;

        let updated = sqlx::query(
            "UPDATE v2_order SET status = $1, updated_at = $2 WHERE id = $3 AND status = $4",
        )
        .bind(Order::STATUS_COMPLETED)
        .bind(now)
        .bind(order.id)
        .bind(Order::STATUS_PROCESSING)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            tx.rollback().await?;
            return Err(AppError::business(
                409,
                409,
                "Order status conflict during top-up settlement",
            ));
        }

        order.status = Order::STATUS_COMPLETED;
        order.updated_at = now;
        // Round-12 A12-P2-1: opening supersedes any pending
        // dead-letter row for this order.
        crate::services::admin_ops::close_open_failed_recon_tx(&mut tx, order.id, "order opened")
            .await?;
        tx.commit().await?;
        Ok(Some(Some((order, user))))
    }

    /// R2/P1-5: like `prepare_checkout_tx` but also returns the exact
    /// attempt row this checkout resolved to, so the idempotency key is
    /// tagged onto THAT attempt (never a concurrent checkout's attempt).
    async fn prepare_checkout_inner(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        currency: Option<String>,
    ) -> AppResult<(CheckoutPrepareResult, Option<i64>)> {
        let mut tx = self.db.begin().await?;
        // Round-22 A22-P2-1 (`round22_money_graph_lock`):
        crate::services::money_graph_lock_round22(&mut tx).await?;

        let mut order: Order = sqlx::query_as(
            r#"
                SELECT * FROM v2_order
                WHERE trade_no = $1 AND user_id = $2 AND status = 0
                FOR UPDATE
                "#,
        )
        .bind(&trade_no)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::business(400, 400, "Order does not exist or has been paid"))?;

        if order.total_amount < 0 {
            return Err(AppError::business(400, 400, "Order amount is invalid"));
        }
        // Round-7 A7-P1-4: past the order deadline (created+2h)
        // checkout must refuse BEFORE issuing a gateway page --
        // the min-expiry attempt would already be expired, the
        // user would really pay, and settlement would dump it
        // into pending_refund. Vague user prompt; re-order instead.
        if Utc::now() >= order.created_at + chrono::Duration::hours(2) {
            // Round-8 A8-P2-7: cancel inline (mirrors cancel_order_tx)
            // instead of leaving the order + deducted balance +
            // coupon locked until the expiry job catches up -- the
            // user was told to re-order but has_unpaid blocked it.
            sqlx::query(
                "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3",
            )
            .bind(Order::STATUS_CANCELLED)
            .bind(order.id)
            .bind(Order::STATUS_PENDING)
            .execute(&mut *tx)
            .await?;
            if let Some(cid) = order.coupon_id {
                sqlx::query(
                    "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL AND EXISTS (SELECT 1 FROM v2_order WHERE id = $2 AND coupon_limit_deducted)",
                )
                .bind(cid)
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
            }
            if let Some(refund) = order.balance_amount
                && refund > 0
            {
                sqlx::query(
                    "UPDATE v2_user SET balance = balance + GREATEST($1 - balance_debt, 0), \
                     balance_debt = GREATEST(balance_debt - $1, 0), updated_at = NOW() \
                     WHERE id = $2",
                )
                .bind(refund)
                .bind(order.user_id)
                .execute(&mut *tx)
                .await?;
            }
            // Round-13 A附带②: close any imported pending
            // open_failed row with the cancellation.
            crate::services::admin_ops::close_open_failed_recon_tx(
                &mut tx,
                order.id,
                "pending order cancelled",
            )
            .await?;
            tx.commit().await?;
            return Err(AppError::business(400, 400, "订单已过期，请重新下单"));
        }

        // Do not issue a payment page for a credit that cannot be posted.
        // The calculation under the user lock at open is still authoritative.
        let credit = if order.order_type == Order::TYPE_TOPUP {
            order.total_amount
        } else {
            order.surplus_credit.unwrap_or(0)
        };
        if credit > 0 {
            let (balance, debt): (i64, i64) =
                sqlx::query_as("SELECT balance, balance_debt FROM v2_user WHERE id = $1")
                    .bind(user_id)
                    .fetch_one(&mut *tx)
                    .await?;
            credit_balance_math(balance, debt, credit)?;
        }

        // Audit pass I, I-L4 (explicit decision, do not "fix" by
        // charging the fee here): a ¥0 order settles free and never
        // reaches `compute_handling_amount`, so a fixed handling fee
        // configured on the channel is NOT collected on free checkout.
        // ¥0 orders are fee-exempt by design — charging a fee on a
        // zero-price order would make a free plan cost money, and the
        // free path has no gateway payment to collect it through.
        if order.total_amount == 0 {
            // Round-9 A9-P2-2: free upgrade whose surplus source was
            // clawed back can never open; cancel inline + restore
            // balance/coupon instead of locking the user in
            // PROCESSING with no reconciliation row or alert.
            if surplus_value_positive(order.surplus_amount, order.surplus_credit)
                && let Some(ref ids) = order.surplus_order_ids
                && !ids.0.is_empty()
            {
                let clawed: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_order_clawback WHERE order_id = ANY($1))",
                )
                .bind(&ids.0)
                .fetch_one(&mut *tx)
                .await?;
                if clawed {
                    sqlx::query(
                        "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3",
                    )
                    .bind(Order::STATUS_CANCELLED)
                    .bind(order.id)
                    .bind(Order::STATUS_PENDING)
                    .execute(&mut *tx)
                    .await?;
                    if let Some(cid) = order.coupon_id {
                        sqlx::query(
                            "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL AND EXISTS (SELECT 1 FROM v2_order WHERE id = $2 AND coupon_limit_deducted)",
                        )
                        .bind(cid)
                        .bind(order.id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    if let Some(refund) = order.balance_amount
                        && refund > 0
                    {
                        sqlx::query(
                            "UPDATE v2_user SET balance = balance + GREATEST($1 - balance_debt, 0), \
                             balance_debt = GREATEST(balance_debt - $1, 0), updated_at = NOW() \
                             WHERE id = $2",
                        )
                        .bind(refund)
                        .bind(order.user_id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    // Round-13 A附带②: close any imported pending
                    // open_failed row with the cancellation.
                    crate::services::admin_ops::close_open_failed_recon_tx(
                        &mut tx,
                        order.id,
                        "pending order cancelled",
                    )
                    .await?;
                    tx.commit().await?;
                    tracing::error!(
                        order_id = order.id,
                        "free upgrade cancelled: surplus source clawed back"
                    );
                    return Err(AppError::business(409, 409, "订单状态异常，请重新下单"));
                }
            }
            tx.commit().await?;
            return Ok((CheckoutPrepareResult::FreeCompleted, None));
        }

        let payment = payment
            .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;

        let (handling_amount, payable_total_amount) =
            checkout_amounts(order.total_amount, &payment)?;

        // Preserve an immutable snapshot of this checkout attempt's channel & amount so that
        // re-checking out on another channel or disabling the channel later never invalidates
        // callbacks from already-issued payment pages. The currency is
        // snapshotted alongside (B-L-1) for the same reason: live channel
        // config may change between checkout and callback.
        // L12: reuse an identical unexpired attempt (same order +
        // channel + payable, created within 15 minutes) instead of
        // inserting unbounded rows on every checkout click. A changed
        // fee/amount/channel still records a fresh snapshot.
        let reusable_id: Option<i64> = sqlx::query_scalar(
            r#"
                SELECT id FROM v2_order_payment_attempt
                WHERE order_id = $1 AND payment_id = $2 AND payable_amount = $3
                  AND payment_method = $4 AND payment_uuid = $5
                  AND currency IS NOT DISTINCT FROM $6
                  AND total_amount = $7 AND COALESCE(handling_amount, 0) = $8
                  AND created_at > NOW() - INTERVAL '15 minutes'
                  AND (expires_at IS NULL OR expires_at > NOW())
                ORDER BY id DESC LIMIT 1
                "#,
        )
        .bind(order.id)
        .bind(payment.id)
        .bind(payable_total_amount)
        .bind(&payment.payment)
        .bind(&payment.uuid)
        .bind(currency.as_deref())
        .bind(order.total_amount)
        .bind(handling_amount.unwrap_or(0))
        .fetch_optional(&mut *tx)
        .await?;
        let attempt_id: i64 = if let Some(reuse_id) = reusable_id {
            // R2/A11-1: reusing an attempt renews its settlement
            // window — otherwise a reused attempt could expire
            // minutes after the user re-opens the payment page.
            sqlx::query(
                // Round-6 V3 (A6-L2 拍板): attempt expiry is
                // min(checkout+2h, order deadline created+2h) --
                // a payment page must not outlive its order.
                "UPDATE v2_order_payment_attempt \
                     SET expires_at = LEAST(NOW() + INTERVAL '2 hours', $2 + INTERVAL '2 hours') WHERE id = $1",
            )
            .bind(reuse_id)
            .bind(order.created_at)
            .execute(&mut *tx)
            .await?;
            reuse_id
        } else {
            sqlx::query_scalar(
                r#"
                INSERT INTO v2_order_payment_attempt (
                    order_id, trade_no, payment_id, payment_method, payment_uuid,
                    total_amount, handling_amount, payable_amount, currency, created_at, expires_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW(), LEAST(NOW() + INTERVAL '2 hours', $10 + INTERVAL '2 hours'))
                RETURNING id
                "#,
            )
            .bind(order.id)
            .bind(&order.trade_no)
            .bind(payment.id)
            .bind(&payment.payment)
            .bind(&payment.uuid)
            .bind(order.total_amount)
            .bind(handling_amount)
            .bind(payable_total_amount)
            .bind(currency.as_deref())
            .bind(order.created_at)
            .fetch_one(&mut *tx)
            .await?
        };

        sqlx::query(
            r#"
                UPDATE v2_order
                SET handling_amount = $1, payment_id = $2, updated_at = NOW()
                WHERE id = $3 AND status = 0
                "#,
        )
        .bind(handling_amount)
        .bind(payment.id)
        .bind(order.id)
        .execute(&mut *tx)
        .await?;

        order.handling_amount = handling_amount;
        order.payment_id = Some(payment.id);
        tx.commit().await?;

        Ok((
            CheckoutPrepareResult::RequiresGateway {
                order: Box::new(order),
                payable_total_amount,
                checkout_attempt_id: Some(attempt_id),
            },
            Some(attempt_id),
        ))
    }
}

/// Round-19 A19-P2-1: one create-order attempt; `Ok(None)`
/// means the invite relation changed under the pre-read and
/// the caller must retry the whole transaction so
/// buyer+inviter are re-locked in id order.
async fn create_order_once_round19(
    db: &PgPool,
    user_id: i64,
    req: &OrderSaveRequest,
    policy: &OrderPolicyConfig,
    now: DateTime<Utc>,
) -> AppResult<Option<Order>> {
    let mut tx = db.begin().await?;
    // Round-22 A22-P2-1 (`round22_money_graph_lock`):
    crate::services::money_graph_lock_round22(&mut tx).await?;

    // Global lock order: v2_coupon -> v2_plan -> v2_user
    let locked_coupon: Option<Coupon> = if let Some(ref raw_code) = req.coupon_code
        && !raw_code.trim().is_empty()
    {
        let code = raw_code.trim();
        let c: Option<Coupon> =
            sqlx::query_as("SELECT * FROM v2_coupon WHERE code = $1 FOR UPDATE")
                .bind(code)
                .fetch_optional(&mut *tx)
                .await?;
        Some(c.ok_or_else(|| AppError::business(400, 400, "Invalid coupon"))?)
    } else {
        None
    };

    let plan: Plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1 FOR UPDATE")
        .bind(req.plan_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::business(400, 400, "Subscription plan does not exist"))?;

    // Round-19 A19-P2-1 (`round19_create_invite_prelock`):
    // the INSERT writes invite_user_id; its FK KEY SHARE
    // on the inviter must not wait while holding the
    // buyer lock (mutual-invite ring with gift redeem's
    // id-ordered user locks). Pre-read the invite
    // relation, lock buyer + inviter in id order, retry
    // the whole transaction if it moved under the read.
    let pre_invite: Option<i64> =
        sqlx::query_scalar("SELECT invite_user_id FROM v2_user WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let mut lock_ids = vec![user_id];
    if let Some(inv) = pre_invite
        && inv != user_id
    {
        lock_ids.push(inv);
    }
    lock_ids.sort_unstable();
    let mut locked_user: Option<User> = None;
    for lid in lock_ids {
        if lid == user_id {
            locked_user = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(lid)
                .fetch_optional(&mut *tx)
                .await?;
        } else {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                    .bind(lid)
                    .fetch_optional(&mut *tx)
                    .await?;
        }
    }
    let user: User =
        locked_user.ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
    if user.invite_user_id != pre_invite {
        tx.rollback().await?;
        return Ok(None);
    }

    // Reject if user already has an unpaid (0) or processing (1) order
    let has_unpaid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
    )
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    if has_unpaid {
        return Err(AppError::business(
            400,
            400,
            "You have an unpaid or pending order, please try again later or cancel it",
        ));
    }

    let active_user_count: i64 = if plan.capacity_limit.is_some() {
        occupied_seats(&mut *tx, plan.id, Some(now)).await?
    } else {
        0
    };

    let (period, base_amount) =
        validate_plan_purchase(&plan, &user, &req.period, active_user_count, now)?;

    // Validate & decrement coupon inside the same transaction
    let mut coupon_id: Option<i64> = None;
    let mut coupon_limit_deducted = false;
    if let Some(ref coupon) = locked_coupon {
        let user_used: i64 = if coupon.limit_use_with_user.is_some() {
            sqlx::query_scalar(
                    r#"
                    SELECT COUNT(*)::bigint
                    FROM v2_order
                    WHERE coupon_id = $1
                      AND user_id = $2
                      AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                    "#,
                )
                .bind(coupon.id)
                .bind(user.id)
                .fetch_one(&mut *tx)
                .await?
        } else {
            0
        };

        validate_coupon_rules(coupon, Some(plan.id), Some(period.as_key()), user_used, now)?;

        if coupon.limit_use.is_some() {
            let dec = sqlx::query(
                r#"
                    UPDATE v2_coupon
                    SET limit_use = limit_use - 1, updated_at = $1
                    WHERE id = $2 AND limit_use > 0
                    "#,
            )
            .bind(now)
            .bind(coupon.id)
            .execute(&mut *tx)
            .await?;
            if dec.rows_affected() != 1 {
                return Err(AppError::business(
                    400,
                    400,
                    "This coupon is no longer available",
                ));
            }
            coupon_limit_deducted = true;
        }
        coupon_id = Some(coupon.id);
    }

    let (discount_amount, mut total_amount) =
        compute_discounts(base_amount, locked_coupon.as_ref(), user.discount);

    // Determine order type & surplus credit for plan upgrades
    let mut surplus_amount: Option<i64> = None;
    let mut surplus_credit: Option<i64> = None;
    let mut surplus_order_ids: Option<Vec<i64>> = None;

    let is_active_sub = user.expired_at.is_none_or(|exp| exp > now);
    let order_type = if period == PlanPeriod::ResetTraffic {
        Order::TYPE_RESET_TRAFFIC
    } else if user.plan_id.is_some() && user.plan_id != Some(plan.id) && is_active_sub {
        if !policy.plan_change_enable {
            return Err(AppError::business(
                400,
                400,
                "目前不允许更改订阅，请联系客服或提交工单操作",
            ));
        }
        if policy.surplus_enable {
            let (calc_surplus, ids) = if user.expired_at.is_none() {
                let last_onetime: Option<Order> = sqlx::query_as(
                        r#"
                        SELECT * FROM v2_order
                        WHERE user_id = $1 AND period = 'onetime' AND status = $2
                          AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                        ORDER BY id DESC LIMIT 1
                        "#,
                    )
                    .bind(user.id)
                    .bind(Order::STATUS_COMPLETED)
                    .fetch_optional(&mut *tx)
                    .await?;

                if let Some(last) = last_onetime {
                    let paid_total = last
                        .total_amount
                        .saturating_add(last.balance_amount.unwrap_or(0));
                    // R-L2: no extra cap needed here —
                    // `compute_onetime_surplus` is already bounded by
                    // this order's own paid total (`remain_bytes <=
                    // quota_bytes`), so it can never exceed what the
                    // user paid for the lifetime plan.
                    let s = compute_onetime_surplus(
                        paid_total,
                        user.transfer_enable,
                        user.total_used_traffic(),
                    );
                    // Audit #28: the surplus above is computed from
                    // the LAST onetime order only, so only that order
                    // may be marked DISCOUNTED on open. The old query
                    // collected EVERY completed non-reset order id,
                    // which `open_order_inner` then stamped DISCOUNTED
                    // — a lifetime upgrade rewrote the status of
                    // unrelated historical orders.
                    (s, vec![last.id])
                } else {
                    (0, Vec::new())
                }
            } else {
                // Y-M1: exclude balance top-ups (`period = 'topup'`,
                // Rust-only, reaches COMPLETED) — they carry no
                // months, so they must neither inflate the formula
                // sum nor become the "current order" for the cap.
                let completed: Vec<Order> = sqlx::query_as(
                        r#"
                        SELECT * FROM v2_order
                        WHERE user_id = $1
                          AND period NOT IN ('reset_traffic', 'onetime', 'topup')
                          AND status = $2
                          AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                        ORDER BY id ASC
                        "#,
                    )
                    .bind(user.id)
                    .bind(Order::STATUS_COMPLETED)
                    .fetch_all(&mut *tx)
                    .await?;

                let current_plan_bytes = if let Some(curr_pid) = user.plan_id {
                    let cp: Option<i64> =
                        sqlx::query_scalar("SELECT transfer_enable FROM v2_plan WHERE id = $1")
                            .bind(curr_pid)
                            .fetch_optional(&mut *tx)
                            .await?;
                    cp.map(plan_transfer_to_bytes)
                } else {
                    None
                };

                compute_periodic_surplus(
                    &completed,
                    now,
                    current_plan_bytes,
                    user.total_used_traffic(),
                    policy.change_order_event_id == 1,
                )
            };

            if calc_surplus > 0 {
                surplus_amount = Some(calc_surplus);
                if !ids.is_empty() {
                    surplus_order_ids = Some(ids);
                }
            }
            if calc_surplus >= total_amount {
                let credit = calc_surplus - total_amount;
                if credit > 0 {
                    surplus_credit = Some(credit);
                }
                total_amount = 0;
            } else {
                total_amount -= calc_surplus;
            }
        }
        Order::TYPE_UPGRADE
    } else if user.plan_id == Some(plan.id) && is_active_sub {
        Order::TYPE_RENEWAL
    } else {
        Order::TYPE_NEW_PURCHASE
    };

    // Deduct available user balance atomically (`WHERE balance >= $deduct`)
    let mut balance_amount: Option<i64> = None;
    if user.balance > 0 && total_amount > 0 {
        let deduct = user.balance.min(total_amount);
        let updated = sqlx::query(
            r#"
                UPDATE v2_user
                SET balance = balance - $1, updated_at = $2
                WHERE id = $3 AND balance >= $1
                "#,
        )
        .bind(deduct)
        .bind(now)
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(AppError::business(400, 400, "Insufficient balance"));
        }
        balance_amount = Some(deduct);
        total_amount -= deduct;
    }

    // Invite commission calculation
    let mut invite_user_id: Option<i64> = None;
    let mut commission_balance: i64 = 0;
    if let Some(inviter_id) = user.invite_user_id
        && total_amount > 0
    {
        invite_user_id = Some(inviter_id);
        let inviter: Option<(i16, Option<i32>)> =
            sqlx::query_as("SELECT commission_type, commission_rate FROM v2_user WHERE id = $1")
                .bind(inviter_id)
                .fetch_optional(&mut *tx)
                .await?;

        if let Some((raw_type, inviter_rate)) = inviter {
            let effective_type = if raw_type == User::COMMISSION_TYPE_SYSTEM {
                if policy.commission_first_time_enable {
                    User::COMMISSION_TYPE_ONETIME
                } else {
                    User::COMMISSION_TYPE_PERIOD
                }
            } else {
                raw_type
            };

            let eligible = match effective_type {
                User::COMMISSION_TYPE_PERIOD => true,
                User::COMMISSION_TYPE_ONETIME => {
                    let has_valid: bool = sqlx::query_scalar(
                            r#"
                            SELECT EXISTS(
                                SELECT 1 FROM v2_order
                                WHERE user_id = $1 AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                            )
                            "#,
                        )
                        .bind(user.id)
                        .fetch_one(&mut *tx)
                        .await?;
                    !has_valid
                }
                _ => false,
            };

            if eligible {
                let rate = inviter_rate
                    .map(i64::from)
                    .filter(|&r| r > 0)
                    .unwrap_or(policy.invite_commission_pct);
                commission_balance = compute_commission_balance(total_amount, rate);
            }
        }
    }

    let trade_no = generate_order_no(now);
    let order: Order = sqlx::query_as(
        r#"
            INSERT INTO v2_order (
                invite_user_id, user_id, plan_id, coupon_id, payment_id,
                "type", period, trade_no, callback_no,
                total_amount, handling_amount, discount_amount,
                surplus_amount, surplus_credit, balance_amount,
                surplus_order_ids, status, commission_status,
                commission_balance, actual_commission_balance,
                paid_at, created_at, updated_at, coupon_limit_deducted
            )
            VALUES (
                $1, $2, $3, $4, NULL,
                $5, $6, $7, NULL,
                $8, NULL, $9,
                $10, $11, $12,
                $13, $14, 0,
                $15, NULL,
                NULL, $16, $16, $17
            )
            RETURNING *
            "#,
    )
    .bind(invite_user_id)
    .bind(user.id)
    .bind(plan.id)
    .bind(coupon_id)
    .bind(order_type)
    .bind(period.as_key())
    .bind(&trade_no)
    .bind(total_amount)
    .bind(discount_amount)
    .bind(surplus_amount)
    .bind(surplus_credit)
    .bind(balance_amount)
    .bind(surplus_order_ids.map(Json))
    .bind(Order::STATUS_PENDING)
    .bind(commission_balance)
    .bind(now)
    .bind(coupon_limit_deducted)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(order))
}

impl OrderStore for PgOrderStore {
    fn create_order_tx(
        &self,
        user_id: i64,
        req: OrderSaveRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        let db = self.db.clone();
        Box::pin(async move {
            // Round-19 A19-P2-1: bounded whole-transaction
            // retry when the invite relation moves under the
            // pre-read (see create_order_once_round19).
            for _ in 0..5 {
                if let Some(order) =
                    create_order_once_round19(&db, user_id, &req, &policy, now).await?
                {
                    return Ok(order);
                }
            }
            Err(AppError::business(400, 400, "Please try again later"))
        })
    }

    fn create_topup_order_tx(
        &self,
        user_id: i64,
        amount_cents: i64,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async move {
            // Defense in depth: the service validates first, but the store
            // never trusts its caller either — a direct store call with an
            // out-of-range amount must fail here, not create an order.
            let amount_cents = validate_topup_amount_cents(amount_cents)?;
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;

            // Lock order: `v2_user` only (no plan/coupon involved).
            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

            credit_balance_math(user.balance, user.balance_debt, amount_cents)?;

            // Same mutual exclusion as plan orders: one unpaid/processing
            // order per user. A pending top-up blocks a new plan order and
            // vice versa.
            let has_unpaid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
            )
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
            if has_unpaid {
                return Err(AppError::business(
                    400,
                    400,
                    "You have an unpaid or pending order, please try again later or cancel it",
                ));
            }

            let trade_no = generate_order_no(now);
            let order: Order = sqlx::query_as(
                r#"
                INSERT INTO v2_order (
                    invite_user_id, user_id, plan_id, coupon_id, payment_id,
                    "type", period, trade_no, callback_no,
                    total_amount, handling_amount, discount_amount,
                    surplus_amount, surplus_credit, balance_amount,
                    surplus_order_ids, status, commission_status,
                    commission_balance, actual_commission_balance,
                    paid_at, created_at, updated_at
                )
                VALUES (
                    NULL, $1, 0, NULL, NULL,
                    $2, 'topup', $3, NULL,
                    $4, NULL, NULL,
                    NULL, NULL, NULL,
                    NULL, $5, 0,
                    0, NULL,
                    NULL, $6, $6
                )
                RETURNING *
                "#,
            )
            .bind(user.id)
            .bind(Order::TYPE_TOPUP)
            .bind(&trade_no)
            .bind(amount_cents)
            .bind(Order::STATUS_PENDING)
            .bind(now)
            .fetch_one(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(order)
        })
    }

    fn prepare_checkout_tx(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        currency: Option<String>,
    ) -> BoxFuture<'_, AppResult<CheckoutPrepareResult>> {
        Box::pin(async move {
            let (prepared, _attempt_id) = self
                .prepare_checkout_inner(user_id, trade_no, payment, currency)
                .await?;
            Ok(prepared)
        })
    }

    fn prepare_checkout_idempotent_tx(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        currency: Option<String>,
        idempotency_key: Option<String>,
    ) -> BoxFuture<'_, AppResult<CheckoutPrepareResult>> {
        Box::pin(async move {
            let key = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty() && k.len() <= 128)
                .map(str::to_string);
            if let (Some(key), Some(pay)) = (&key, &payment) {
                // R2/P1-5 (A4): the cached pay result is only valid for
                // the SAME channel and payable amount, and only while
                // fresh (15 minutes, matching attempt reuse) — a gateway
                // session cached for the full 2h attempt window is
                // usually a dead link the user cannot refresh. A stale
                // or mismatched cache entry has its key cleared below so
                // the fresh attempt can take the key over.
                let amounts: Option<(i64, i64, i64, i64)> = sqlx::query_as(
                    r#"SELECT o.total_amount,
                              CASE WHEN o."type" = $3 THEN o.total_amount ELSE COALESCE(o.surplus_credit, 0) END,
                              u.balance, u.balance_debt
                       FROM v2_order o JOIN v2_user u ON u.id = o.user_id
                       WHERE o.trade_no = $1 AND o.user_id = $2 AND o.status = 0"#,
                )
                .bind(&trade_no)
                .bind(user_id)
                .bind(Order::TYPE_TOPUP)
                .fetch_optional(&self.db)
                .await?;
                if let Some((total, credit, balance, debt)) = amounts
                    && total > 0
                {
                    credit_balance_math(balance, debt, credit)?;
                    let (fee, payable) = checkout_amounts(total, pay)?;
                    let cached: Option<sqlx::types::Json<serde_json::Value>> = sqlx::query_scalar(
                        r#"
                            SELECT a.pay_result
                            FROM v2_order_payment_attempt a
                            JOIN v2_order o ON o.id = a.order_id
                            WHERE o.trade_no = $1 AND o.user_id = $2 AND o.status = 0
                              AND a.idempotency_key = $3 AND a.pay_result IS NOT NULL
                              AND a.payment_id = $4 AND a.payable_amount = $5
                              AND a.payment_method = $6 AND a.payment_uuid = $7
                              AND a.currency IS NOT DISTINCT FROM $8
                              AND a.total_amount = o.total_amount AND o.total_amount = $9
                              AND COALESCE(a.handling_amount, 0) = $10
                              AND a.created_at > NOW() - INTERVAL '15 minutes'
                              AND (a.expires_at IS NULL OR a.expires_at > NOW())
                            ORDER BY a.id DESC LIMIT 1
                            "#,
                    )
                    .bind(&trade_no)
                    .bind(user_id)
                    .bind(key)
                    .bind(pay.id)
                    .bind(payable)
                    .bind(&pay.payment)
                    .bind(&pay.uuid)
                    .bind(currency.as_deref())
                    .bind(total)
                    .bind(fee.unwrap_or(0))
                    .fetch_optional(&self.db)
                    .await?;
                    if let Some(sqlx::types::Json(v)) = cached
                        && let Ok(mut pay_result) = serde_json::from_value::<PaymentPayResult>(v)
                        && pay_result
                            .payable_cents
                            .is_none_or(|amount| amount == payable)
                    {
                        // Pre-field cache entries still have a validated attempt total.
                        pay_result.payable_cents = Some(payable);
                        return Ok(CheckoutPrepareResult::CachedGateway { pay_result });
                    }
                    // Stale/mismatched: release the key from the old
                    // attempt (unique index is per order+key) so the
                    // fresh attempt below can be tagged with it.
                    if let Err(err) = sqlx::query(
                        r#"
                        UPDATE v2_order_payment_attempt a
                        SET idempotency_key = NULL, pay_result = NULL
                        FROM v2_order o
                        WHERE o.id = a.order_id AND o.trade_no = $1
                          AND o.user_id = $2 AND a.idempotency_key = $3
                        "#,
                    )
                    .bind(&trade_no)
                    .bind(user_id)
                    .bind(key)
                    .execute(&self.db)
                    .await
                    {
                        tracing::error!(error = %err, trade_no = %trade_no, "failed to release stale checkout idempotency key");
                    }
                }
            }
            let (prepared, attempt_id) = self
                .prepare_checkout_inner(user_id, trade_no.clone(), payment, currency)
                .await?;
            if let (Some(key), Some(attempt_id)) = (&key, attempt_id)
                && matches!(prepared, CheckoutPrepareResult::RequiresGateway { .. })
            {
                // Tag the EXACT attempt this checkout resolved to. If a
                // concurrent request already tagged it with another key,
                // leave that tag (its pay result wins the cache race).
                if let Err(err) = sqlx::query(
                    "UPDATE v2_order_payment_attempt SET idempotency_key = $1 \
                     WHERE id = $2 AND idempotency_key IS NULL",
                )
                .bind(key)
                .bind(attempt_id)
                .execute(&self.db)
                .await
                {
                    tracing::error!(error = %err, attempt_id, "failed to tag checkout attempt with idempotency key");
                }
            }
            Ok(prepared)
        })
    }

    fn record_checkout_pay_result(
        &self,
        trade_no: String,
        idempotency_key: Option<String>,
        checkout_attempt_id: Option<i64>,
        pay_result: PaymentPayResult,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            // A browser key may already belong to a different checkout by the time the
            // gateway replies. Never locate the response target through that mutable key alone.
            let Some(attempt_id) = checkout_attempt_id else {
                return Ok(());
            };
            let Some(key) = idempotency_key
                .as_deref()
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
            else {
                return Ok(());
            };
            let encoded = serde_json::to_value(&pay_result).unwrap_or(serde_json::Value::Null);
            sqlx::query(
                r#"
                UPDATE v2_order_payment_attempt a
                SET pay_result = $1
                FROM v2_order o
                WHERE o.id = a.order_id AND o.trade_no = $2
                  AND a.idempotency_key = $3 AND a.pay_result IS NULL
                  AND a.id = $4
                "#,
            )
            .bind(sqlx::types::Json(encoded))
            .bind(&trade_no)
            .bind(&key)
            .bind(attempt_id)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn record_gateway_reconciliation(
        &self,
        trade_no: Option<String>,
        payment_id: i64,
        callback_no: String,
        amount_cents: i64,
        reason: String,
    ) -> BoxFuture<'_, AppResult<Option<(i64, String, bool)>>> {
        self.record_gateway_event(GatewayReconciliation {
            trade_no,
            payment_id,
            callback_no,
            amount_cents,
            reason,
            detail: None,
        })
    }

    fn record_gateway_event(
        &self,
        event: GatewayReconciliation,
    ) -> BoxFuture<'_, AppResult<Option<(i64, String, bool)>>> {
        Box::pin(async move {
            let GatewayReconciliation {
                trade_no,
                payment_id,
                callback_no,
                amount_cents,
                reason,
                detail,
            } = event;
            // Only Stripe's individual refund events use this composite key.
            // Extract before length normalization. Keep the full key for dedup.
            let intent = (reason == "gateway_refund")
                .then(|| callback_no.trim().split_once(":refund:"))
                .flatten()
                .filter(|(pi, rid)| {
                    pi.starts_with("pi_")
                        && pi.len() > 3
                        && rid.starts_with("re_")
                        && rid.len() > 3
                        && !rid.contains(':')
                })
                .map(|(pi, _)| normalize_callback_no(pi));
            let callback_no = normalize_callback_no(&callback_no);
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order: Option<Order> = if let Some(ref tno) = trade_no {
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(tno)
                    .fetch_optional(&mut *tx)
                    .await?
            } else {
                None
            };
            let order =
                match order {
                    Some(o) => Some(o),
                    None if !callback_no.trim().is_empty() => sqlx::query_as(
                        "SELECT * FROM v2_order WHERE payment_id = $1 AND callback_no IN ($2, $3)
                     ORDER BY (callback_no = $2) DESC LIMIT 1 FOR UPDATE",
                    )
                    .bind(payment_id)
                    .bind(callback_no.trim())
                    .bind(intent)
                    .fetch_optional(&mut *tx)
                    .await?,
                    None => None,
                };
            let Some(order) = order else {
                tx.rollback().await?;
                tracing::warn!(
                    payment_id,
                    callback_no = %callback_no,
                    reason = %reason,
                    "gateway reconciliation event matched no order"
                );
                return Ok(None);
            };
            let mut recon_cb = if callback_no.trim().is_empty() {
                format!("gwrecon-{payment_id}-{}", order.id)
            } else {
                // Distinct from the settlement callback_no so the dedup
                // key does not collide with duplicate-payment rows.
                format!("{}:{reason}", callback_no.trim())
            };
            // Round-7 A7-P1-2: an already-confirmed/refunded row
            // must not swallow a LARGER later refund/dispute amount
            // (ON CONFLICT only updates pending rows). Scope a new
            // row by amount so it inserts and alerts afresh.
            if let Some((old_amount, status)) = sqlx::query_as::<_, (i64, String)>(
                "SELECT paid_amount, status FROM v2_payment_reconciliation \
                 WHERE order_id = $1 AND payment_id = $2 AND callback_no = $3",
            )
            .bind(order.id)
            .bind(payment_id)
            .bind(&recon_cb)
            .fetch_optional(&mut *tx)
            .await?
                && status != "pending_refund"
                && amount_cents.max(0) > old_amount
            {
                recon_cb = format!("{recon_cb}:more{}", amount_cents.max(0));
                // Belt-and-braces (A8-P2-4): never exceed VARCHAR(255)
                // whatever the reason/amount shape; keep the tail
                // (reason + :more amount) and hash-truncate the head.
                if recon_cb.chars().count() > 255 {
                    let tail: String = recon_cb
                        .chars()
                        .skip(recon_cb.chars().count() - 60)
                        .collect();
                    let mut hash: u64 = 0xcbf29ce484222325;
                    for b in recon_cb.bytes() {
                        hash ^= u64::from(b);
                        hash = hash.wrapping_mul(0x100000001b3);
                    }
                    recon_cb = format!("longcb{hash:016x}:{tail}");
                }
            }
            let expected = order.amount_with_handling();
            // Round-10 A10-P2-4: a gateway refund/dispute row that
            // arrives AFTER clawback is already handled money --
            // record it refunded (noted with the clawback id) and
            // do not re-alert / demand a repeat clawback.
            let existing_clawback: Option<i64> = if clawback_recon_reason_eligible(&reason) {
                sqlx::query_scalar("SELECT id FROM v2_order_clawback WHERE order_id = $1")
                    .bind(order.id)
                    .fetch_optional(&mut *tx)
                    .await?
            } else {
                None
            };
            let (recon_id, inserted) = insert_mismatch_reconciliation(
                &mut tx,
                &order,
                payment_id,
                &recon_cb,
                amount_cents.max(0),
                expected,
                &reason,
                detail.as_deref().unwrap_or(if clawback_recon_reason_eligible(&reason) {
                    "; gateway dispute/refund event — review at the gateway, then claw back entitlements/commission from the reconciliation page if money was returned"
                } else {
                    "; verify the receipt at the gateway before registering the result"
                }),
                Utc::now(),
            )
            .await?;
            let inserted = if let Some(clawback_id) = existing_clawback {
                sqlx::query(
                    "UPDATE v2_payment_reconciliation SET status = 'refunded', handled_at = NOW(), notes = COALESCE(notes, '') || $2, updated_at = NOW() WHERE id = $1 AND status = 'pending_refund'",
                )
                .bind(recon_id)
                .bind(format!("; closed by existing clawback #{clawback_id}"))
                .execute(&mut *tx)
                .await?;
                false
            } else {
                inserted
            };
            // Round-16 A16-P2-1: gateway registration on a
            // terminal/clawed-back order closes open_failed in
            // the same transaction.
            crate::services::admin_ops::close_open_failed_if_terminal_round16(
                &mut tx,
                order.id,
                order.status,
                "gateway reconciliation on terminal order",
            )
            .await?;
            tx.commit().await?;
            Ok(Some((recon_id, order.trade_no, inserted)))
        })
    }

    fn mark_paid_and_open_tx(
        &self,
        trade_no: String,
        callback_no: String,
        paid_amount_cents: Option<i64>,
        verified_payment_id: Option<i64>,
        verified_currency: Option<String>,
        verified_user_id: Option<i64>,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<PaidOutcome>> {
        Box::pin(async move {
            let callback_no = normalize_callback_no(&callback_no);
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;

            let order: Order =
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(&trade_no)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| AppError::business(400, 400202, "order is not found"))?;

            // AQ-L1: when the gateway stamped the paying user id onto
            // the callback, it must match the order's owner. Sessions
            // created before the stamp existed carry `None` and skip
            // the check — a mismatch fails closed without crediting.
            // F-AT-4: a mismatch is a permanent, non-transient
            // condition (the event's metadata is fixed, so retrying
            // can never change the outcome) — like an amount/currency
            // mismatch it writes a durable `user_mismatch`
            // reconciliation row and acks the gateway, instead of a
            // bare 400 the gateway would retry forever with no
            // panel-side record of the money taken.
            if let Some(uid) = verified_user_id
                && uid != order.user_id
            {
                let Some(recon_pid) = verified_payment_id.or(order.payment_id) else {
                    // No payment channel to attribute the row to
                    // (`payment_id` is NOT NULL) — keep the plain
                    // rejection. Unreachable from the gateway path,
                    // which always passes a payment id.
                    tx.rollback().await?;
                    return Err(AppError::business(400, 400, "Payment user mismatch"));
                };
                let trimmed = callback_no.trim();
                let recon_cb = if trimmed.is_empty() {
                    format!("usermismatch-{recon_pid}-{}-{uid}", order.id)
                } else {
                    trimmed.to_string()
                };
                let detail = format!(
                    "; expected_user_id={}, callback_user_id={}",
                    order.user_id, uid
                );
                let expected_cents = order.amount_with_handling();
                let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                    &mut tx,
                    &order,
                    recon_pid,
                    &recon_cb,
                    paid_cents,
                    expected_cents,
                    "user_mismatch",
                    &detail,
                    now,
                )
                .await?;
                crate::services::admin_ops::close_open_failed_if_terminal_round16(
                    &mut tx,
                    order.id,
                    order.status,
                    "terminal order (user mismatch callback)",
                )
                .await?;
                tx.commit().await?;
                return Ok(PaidOutcome::AmountMismatchRecorded {
                    order_id: order.id,
                    trade_no: order.trade_no,
                    reconciliation_id,
                    paid_amount_cents: paid_cents,
                    expected_amount_cents: expected_cents,
                    reason: "user_mismatch".to_string(),
                    inserted,
                });
            }

            // L01: a verified callback with an empty callback_no cannot
            // be deduplicated — never settle it silently (previously an
            // empty callback on a completed order was treated as the
            // same payment with no reconciliation row). Record it
            // pending-refund and ack so the gateway stops retrying.
            if let Some(vpid) = verified_payment_id
                && callback_no.trim().is_empty()
            {
                let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                let expected_cents = order.amount_with_handling();
                let recon_cb = empty_callback_recon_key(vpid, order.id, paid_cents);
                let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                    &mut tx,
                    &order,
                    vpid,
                    &recon_cb,
                    paid_cents,
                    expected_cents,
                    "empty_callback_no",
                    "; verified gateway callback carried no callback number",
                    now,
                )
                .await?;
                crate::services::admin_ops::close_open_failed_if_terminal_round16(
                    &mut tx,
                    order.id,
                    order.status,
                    "terminal order (empty callback)",
                )
                .await?;
                tx.commit().await?;
                return Ok(PaidOutcome::AmountMismatchRecorded {
                    order_id: order.id,
                    trade_no: order.trade_no,
                    reconciliation_id,
                    paid_amount_cents: paid_cents,
                    expected_amount_cents: expected_cents,
                    reason: "empty_callback_no".to_string(),
                    inserted,
                });
            }

            // C2 + Payment Attempt Snapshots: When settling from a verified gateway callback,
            // validate channel identity & expected payable amount against recorded checkout attempt
            // snapshots (falling back to `order.payment_id` for pre-migration in-flight orders).
            let mut settled_handling_amount: Option<Option<i64>> = None;
            // R2/P1-2: attempt amount/expiry only gates first settlement
            // of a PENDING order; non-pending orders fall through to the
            // status branch below (dedup / duplicate / late-payment).
            if let Some(verified_pid) = verified_payment_id
                && attempt_validation_applies(order.status)
            {
                let paid_cents = paid_amount_cents
                    .filter(|amount| *amount > 0)
                    .ok_or_else(|| AppError::business(400, 400, "Invalid payment amount"))?;
                // Return at most two candidates: the latest diagnostic snapshot and the
                // best exact, unexpired match from the channel's entire checkout history.
                // Limiting history before matching can reject a still-valid older page.
                let attempts: Vec<CheckoutAttemptSnapshot> = sqlx::query_as(
                    r#"
                    WITH latest_attempt AS (
                        SELECT handling_amount, payable_amount, currency, expires_at, 0 AS candidate_order
                        FROM v2_order_payment_attempt
                        WHERE order_id = $1 AND payment_id = $2
                        ORDER BY created_at DESC, id DESC
                        LIMIT 1
                    ), matched_attempt AS (
                        SELECT handling_amount, payable_amount, currency, expires_at, 1 AS candidate_order
                        FROM v2_order_payment_attempt
                        WHERE order_id = $1 AND payment_id = $2
                          AND payable_amount = $3
                          AND total_amount = $7
                          AND payable_amount - total_amount = COALESCE(handling_amount, 0)
                          AND (expires_at IS NULL OR expires_at > $4)
                        ORDER BY CASE WHEN currency IS NULL OR $5::text IS NULL
                            OR translate(btrim(currency, $6), 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
                               = translate(btrim($5, $6), 'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
                            THEN 0 ELSE 1 END,
                            created_at DESC, id DESC
                        LIMIT 1
                    )
                    SELECT handling_amount, payable_amount, currency, expires_at
                    FROM (
                        SELECT * FROM latest_attempt
                        UNION ALL
                        SELECT * FROM matched_attempt
                    ) candidates
                    ORDER BY candidate_order
                    "#,
                )
                .bind(order.id)
                .bind(verified_pid)
                .bind(paid_cents)
                .bind(now)
                .bind(verified_currency.as_deref())
                .bind(CURRENCY_TRIM_WHITESPACE)
                .bind(order.total_amount)
                .fetch_all(&mut *tx)
                .await?;

                if let Some((latest, eligible)) = attempts.split_first() {
                    // M05: settlement recognises ANY unexpired
                    // attempt by exact amount (KK decision); overpay
                    // still never settles, expired attempts never
                    // settle, and exactly-once opening is enforced
                    // by the status CAS below.
                    // Row zero is diagnostic only. It may be expired or have
                    // an inconsistent historical principal/fee breakdown.
                    // A valid latest attempt is also returned by UNION ALL.
                    let matched = match_any_unexpired_attempt_exact_currency(
                        eligible,
                        paid_cents,
                        verified_currency.as_deref(),
                        now,
                    );
                    let Some((
                        attempt_handling,
                        attempt_payable,
                        attempt_currency,
                        _attempt_expires_at,
                    )) = matched
                    else {
                        // Audit pass 2 H-1 / pass 3 P-1: record the mismatch
                        // durably instead of rolling back with nothing to show
                        // for money the gateway already took.
                        let expected_cents =
                            if order.total_amount.checked_add(latest.0.unwrap_or(0))
                                == Some(latest.1)
                            {
                                latest.1
                            } else {
                                order.amount_with_handling()
                            };
                        let trimmed = callback_no.trim();
                        let recon_cb = if trimmed.is_empty() {
                            format!("mismatch-{verified_pid}-{}-{paid_cents}", order.id)
                        } else {
                            trimmed.to_string()
                        };
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                                &mut tx,
                                &order,
                                verified_pid,
                                &recon_cb,
                                paid_cents,
                                expected_cents,
                                "amount_mismatch",
                                "; no unexpired attempt matched the order principal and exact fee total",
                                now,
                            )
                            .await?;
                        crate::services::admin_ops::close_open_failed_if_terminal_round16(
                            &mut tx,
                            order.id,
                            order.status,
                            "terminal order (early callback)",
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected_cents,
                            reason: "amount_mismatch".to_string(),
                            inserted,
                        });
                    };
                    // B-L-1: the callback currency must match the currency
                    // snapshotted at checkout time for the matched attempt.
                    // A missing currency on either side skips the check
                    // (that gateway declares none); see `currency_matches`.
                    if !currency_matches(attempt_currency.as_deref(), verified_currency.as_deref())
                    {
                        // Audit pass 2 H-1: same durable record as an amount
                        // mismatch — the gateway took money in a currency that
                        // can never settle this order.
                        let expected_cents = *attempt_payable;
                        let trimmed = callback_no.trim();
                        let recon_cb = if trimmed.is_empty() {
                            format!("mismatch-{verified_pid}-{}-{paid_cents}", order.id)
                        } else {
                            trimmed.to_string()
                        };
                        let detail = format!(
                            "; expected_currency={:?}, callback_currency={:?}",
                            attempt_currency, verified_currency
                        );
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            verified_pid,
                            &recon_cb,
                            paid_cents,
                            expected_cents,
                            "currency_mismatch",
                            &detail,
                            now,
                        )
                        .await?;
                        crate::services::admin_ops::close_open_failed_if_terminal_round16(
                            &mut tx,
                            order.id,
                            order.status,
                            "terminal order (early callback)",
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected_cents,
                            reason: "currency_mismatch".to_string(),
                            inserted,
                        });
                    }
                    settled_handling_amount = Some(*attempt_handling);
                } else {
                    // No attempt snapshot exists: pre-migration in-flight order
                    // only (the migration backfills snapshots for pending /
                    // processing orders, and pending orders time out after 2 h).
                    // The amount check below still applies; the currency cannot
                    // be verified against checkout time here, so no currency
                    // comparison is possible on this path.
                    match order.payment_id {
                        Some(bound_pid) if bound_pid == verified_pid => {
                            let expected = order.amount_with_handling();
                            // Pass 3 P-5: exact equality, same as the snapshot
                            // path — the old `<` check let over-payments settle
                            // here while the snapshot path rejected them.
                            if order
                                .total_amount
                                .checked_add(order.handling_amount.unwrap_or(0))
                                != Some(paid_cents)
                            {
                                let trimmed = callback_no.trim();
                                let recon_cb = if trimmed.is_empty() {
                                    format!("mismatch-{verified_pid}-{}-{paid_cents}", order.id)
                                } else {
                                    trimmed.to_string()
                                };
                                let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                                        &mut tx,
                                        &order,
                                        verified_pid,
                                        &recon_cb,
                                        paid_cents,
                                        expected,
                                        "amount_mismatch",
                                        &format!("; no checkout attempt snapshot (pre-migration in-flight order); exact total={}",
                                            i128::from(order.total_amount) + i128::from(order.handling_amount.unwrap_or(0))),
                                        now,
                                    )
                                    .await?;
                                crate::services::admin_ops::close_open_failed_if_terminal_round16(
                                    &mut tx,
                                    order.id,
                                    order.status,
                                    "terminal order (early callback)",
                                )
                                .await?;
                                tx.commit().await?;
                                return Ok(PaidOutcome::AmountMismatchRecorded {
                                    order_id: order.id,
                                    trade_no: order.trade_no,
                                    reconciliation_id,
                                    paid_amount_cents: paid_cents,
                                    expected_amount_cents: expected,
                                    reason: "amount_mismatch".to_string(),
                                    inserted,
                                });
                            }
                            settled_handling_amount = Some(order.handling_amount);
                        }
                        Some(_) => {
                            tx.rollback().await?;
                            return Err(AppError::business(400, 400, "Payment channel mismatch"));
                        }
                        None => {
                            tx.rollback().await?;
                            return Err(AppError::business(
                                400,
                                400,
                                "Order has no bound payment channel",
                            ));
                        }
                    }
                }
            } else if let Some(paid_cents) = paid_amount_cents
                && attempt_validation_applies(order.status)
            {
                let expected = order.amount_with_handling();
                // Pass 3 P-5: exact equality, same as the snapshot path.
                if order
                    .total_amount
                    .checked_add(order.handling_amount.unwrap_or(0))
                    != Some(paid_cents)
                {
                    // Record the mismatch when the order has a bound payment
                    // channel to attribute it to; without one the
                    // reconciliation row cannot be written (payment_id is NOT
                    // NULL) and the caller keeps the plain rejection.
                    if let Some(bound_pid) = order.payment_id {
                        let trimmed = callback_no.trim();
                        let recon_cb = if trimmed.is_empty() {
                            format!("mismatch-{bound_pid}-{}-{paid_cents}", order.id)
                        } else {
                            trimmed.to_string()
                        };
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            bound_pid,
                            &recon_cb,
                            paid_cents,
                            expected,
                            "amount_mismatch",
                            &format!(
                                "; no verified payment channel on this settlement; exact total={}",
                                i128::from(order.total_amount)
                                    + i128::from(order.handling_amount.unwrap_or(0))
                            ),
                            now,
                        )
                        .await?;
                        crate::services::admin_ops::close_open_failed_if_terminal_round16(
                            &mut tx,
                            order.id,
                            order.status,
                            "terminal order (early callback)",
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected,
                            reason: "amount_mismatch".to_string(),
                            inserted,
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(400, 400, "Payment amount mismatch"));
                }
            } else if order.status == Order::STATUS_PENDING && order.total_amount != 0 {
                // Only a free order can first settle without a receipt.
                // Recovery of a paid PROCESSING order needs no new payment.
                return Err(AppError::business(400, 400, "Missing payment amount"));
            }

            // M2: Normalize `callback_no` once and check cross-order replay against the actual
            // settling channel (`verified_payment_id` takes precedence over overwritten `order.payment_id`).
            let trimmed_cb = callback_no.trim().to_string();
            let effective_payment_id = verified_payment_id.or(order.payment_id);
            if !trimmed_cb.is_empty() {
                let duplicate_cb: bool = sqlx::query_scalar(
                    r#"
                    SELECT EXISTS(
                        SELECT 1 FROM v2_order
                        WHERE id != $1
                          AND payment_id IS NOT DISTINCT FROM $2
                          AND callback_no = $3
                    )
                    "#,
                )
                .bind(order.id)
                .bind(effective_payment_id)
                .bind(&trimmed_cb)
                .fetch_one(&mut *tx)
                .await?;
                if duplicate_cb {
                    // Round-6 V3 (A6-M5): permanent condition --
                    // record + ack like amount/user mismatch,
                    // instead of a 409 retry loop with no trace.
                    // The unique index still prevents double-open.
                    if let Some(vpid) = effective_payment_id {
                        let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                        let expected = order.amount_with_handling();
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            vpid,
                            &format!("crossorder-{trimmed_cb}"),
                            paid_cents,
                            expected,
                            "duplicate_callback_cross_order",
                            "; callback_no already settled a different order on this channel",
                            now,
                        )
                        .await?;
                        crate::services::admin_ops::close_open_failed_if_terminal_round16(
                            &mut tx,
                            order.id,
                            order.status,
                            "terminal order (cross-order callback)",
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected,
                            reason: "duplicate_callback_cross_order".to_string(),
                            inserted,
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(
                        409,
                        409,
                        "Duplicate payment callback_no",
                    ));
                }
            }

            if order.status != Order::STATUS_PENDING {
                let status = order.status;
                let order_id = order.id;

                // Processing orders idempotently complete opening.
                if status == Order::STATUS_PROCESSING {
                    let mut duplicate_alert = None;
                    // Round-5 U2 (A5-M1): a DISTINCT second verified
                    // payment arriving while the first is still
                    // PROCESSING used to be acked as a retry with no
                    // reconciliation row -- the duplicate-payment
                    // refund evidence was lost. Record it (same shape
                    // as the completed branch), then still complete
                    // opening exactly once.
                    if let Some(vpid) = verified_payment_id {
                        let relation = classify_callback(
                            order.payment_id,
                            order.callback_no.as_deref(),
                            &order.trade_no,
                            vpid,
                            &trimmed_cb,
                        );
                        if relation != CallbackRelation::Same {
                            let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                            let recon_cb = if trimmed_cb.is_empty() {
                                format!("dup-{vpid}-{order_id}-{paid_cents}")
                            } else {
                                trimmed_cb.clone()
                            };
                            let reason =
                                if relation == CallbackRelation::PossibleDuplicateAfterFallback {
                                    "possible_duplicate_after_fallback"
                                } else {
                                    "duplicate_payment_after_complete"
                                };
                            let expected = order.amount_with_handling();
                            let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                                &mut tx,
                                &order,
                                vpid,
                                &recon_cb,
                                paid_cents,
                                expected,
                                reason,
                                "; distinct verified payment received while order PROCESSING",
                                now,
                            )
                            .await?;
                            if inserted {
                                duplicate_alert =
                                    Some(Box::new(PossibleDuplicateAfterFallbackAlert {
                                        reason: reason.to_string(),
                                        order_id: order.id,
                                        trade_no: order.trade_no.clone(),
                                        reconciliation_id,
                                        paid_amount_cents: paid_cents,
                                        expected_amount_cents: expected,
                                        callback_no: recon_cb.clone(),
                                    }));
                            }
                        }
                    }
                    tx.commit().await?;
                    // Round-7 A7-P2-2: the duplicate row already
                    // committed; an open failure must not swallow
                    // its alert (a gateway retry would see
                    // inserted=false and never re-alert). Opening
                    // stays PROCESSING for the first callback's
                    // OrderHandle/dead-letter path.
                    let opened = match self.open_order_inner(order_id, &policy, now).await {
                        Ok(opened) => opened,
                        Err(err) if duplicate_alert.is_some() => {
                            tracing::error!(order_id, error = %err.log_detail(),
                                "open failed after PROCESSING duplicate recorded; alerting duplicate, opening left to OrderHandle");
                            None
                        }
                        Err(err) => return Err(err),
                    };
                    if let Some(opened) = opened {
                        return Ok(PaidOutcome::Opened {
                            order_id: opened.id,
                            trade_no: opened.trade_no,
                            duplicate_alert,
                        });
                    }
                    // Opening was completed by the first callback;
                    // the duplicate still needs its alert.
                    return Ok(PaidOutcome::AlreadyProcessed {
                        status: Order::STATUS_COMPLETED,
                        fallback_duplicate_alert: duplicate_alert,
                    });
                }

                // Cancelled orders must NEVER be acknowledged as success: persist a durable
                // reconciliation/refund item for verified callbacks, or reject manual paid calls.
                if status == Order::STATUS_CANCELLED {
                    if let Some(vpid) = verified_payment_id {
                        let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                        // R2-L1: the synthetic key carries the amount, so a
                        // second verified callback for a DIFFERENT amount
                        // on the same cancelled order is a new row, not a
                        // silent overwrite of the first one (same rule as
                        // the R-L5 mismatch key, which carries `paid_cents`).
                        let recon_cb = if trimmed_cb.is_empty() {
                            format!("late-{vpid}-{order_id}-{paid_cents}")
                        } else {
                            trimmed_cb.clone()
                        };
                        let reason = "late_payment_after_cancel";
                        let expected = order.amount_with_handling();
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            vpid,
                            &recon_cb,
                            paid_cents,
                            expected,
                            reason,
                            "; verified gateway callback received for cancelled order",
                            now,
                        )
                        .await?;
                        // A15-P2-1: cancelled is terminal; close
                        // imported open_failed (late row itself
                        // has a different reason, untouched).
                        crate::services::admin_ops::close_open_failed_recon_tx(
                            &mut tx,
                            order.id,
                            "order cancelled (late callback)",
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::LatePaymentRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            reason: reason.to_string(),
                            inserted,
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(409, 409, "Order has been cancelled"));
                }

                // Completed/Discounted orders: idempotently accept retries of the SAME payment,
                // but record a reconciliation/refund ticket if a DIFFERENT verified payment arrived
                // (e.g., user paid on two open checkout tabs/channels).
                if matches!(
                    status,
                    Order::STATUS_COMPLETED | Order::STATUS_DISCOUNTED | ORDER_STATUS_CLAWED_BACK
                ) {
                    let mut fallback_duplicate_alert = None;
                    if let Some(vpid) = verified_payment_id {
                        let same_channel = order.payment_id == Some(vpid);
                        // F-AT-2 (AO-L2 residual), decided 2026-12-11
                        // (option 2: ack + reconciliation row): a
                        // `trade_no` callback_no is the same payment in
                        // either direction. The session branch settles
                        // with `callback_no = trade_no` when the session
                        // event carries no `payment_intent`, and the PI
                        // branch settles with the PI id — both belong
                        // to this order's one payment. Without this, a
                        // session-without-PI followed by its PI event
                        // (or the reverse order) trips a spurious
                        // `duplicate_payment_after_complete` + 409 retry
                        // loop. A `trade_no` callback_no can only have
                        // been written by this order's own session branch
                        // or the unverified path (free checkout, which
                        // never has a gateway payment), so treating it
                        // as same-payment cannot match a different
                        // order's payment.
                        //
                        // The stored data cannot tell the same session's
                        // PI event apart from a genuinely distinct
                        // second payment when the match relies only on
                        // the stored-side `trade_no` disjunct (stored
                        // `callback_no == trade_no`): both arrive on
                        // the same channel with a fresh PI id. So a
                        // stored-side fallback match is still acked
                        // normally, but it now also writes a
                        // distinct-reason reconciliation row
                        // (`possible_duplicate_after_fallback`, status
                        // `pending_refund`) for the operator to review
                        // — refund if the second payment was genuinely
                        // distinct, confirm if it was the same
                        // payment's PI event. One extra row per true
                        // fallback settlement is the accepted cost. An
                        // exact `callback_no` match — or a plain retry
                        // of the fallback session event, where incoming
                        // == stored == `trade_no` — writes no row.
                        let exact_same_callback = trimmed_cb.is_empty()
                            || order.callback_no.as_deref() == Some(trimmed_cb.as_str());
                        let stored_trade_no_fallback = !exact_same_callback
                            && order.callback_no.as_deref() == Some(order.trade_no.as_str());
                        let same_callback = exact_same_callback
                            || stored_trade_no_fallback
                            || trimmed_cb == order.trade_no;
                        if !(same_channel && same_callback) {
                            let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                            // R2-L1: same rule as the late-payment branch
                            // above — the synthetic key carries the amount.
                            let recon_cb = if trimmed_cb.is_empty() {
                                format!("dup-{vpid}-{order_id}-{paid_cents}")
                            } else {
                                trimmed_cb.clone()
                            };
                            let reason = "duplicate_payment_after_complete";
                            let expected = order.amount_with_handling();
                            let detail = format!(
                                "; distinct verified gateway payment for already-completed order (settled payment_id={:?}, callback_no={:?})",
                                order.payment_id, order.callback_no
                            );
                            let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                                &mut tx, &order, vpid, &recon_cb, paid_cents, expected, reason,
                                &detail, now,
                            )
                            .await?;
                            crate::services::admin_ops::close_open_failed_recon_tx(
                                &mut tx,
                                order.id,
                                "order already terminal (duplicate callback)",
                            )
                            .await?;
                            tx.commit().await?;
                            return Ok(PaidOutcome::LatePaymentRecorded {
                                order_id: order.id,
                                trade_no: order.trade_no,
                                reconciliation_id,
                                paid_amount_cents: paid_cents,
                                reason: reason.to_string(),
                                inserted,
                            });
                        }
                        // AU-L2 (decided 2026-12-11, option 2): the
                        // callback matched only through the stored-side
                        // `trade_no` fallback — ack normally (the
                        // `AlreadyProcessed` return below), but leave a
                        // distinct-reason row so the operator can tell
                        // the same payment's PI event apart from a
                        // genuinely distinct second payment. Reuses the
                        // mismatch-row writer: same shape, same dedup
                        // key, status `pending_refund`, so a retry of
                        // the PI event refreshes the row instead of
                        // adding a second one. `trimmed_cb` is
                        // non-empty here by construction (an empty
                        // callback would have matched exactly). BH-L1:
                        // only the first insert populates the alert
                        // metadata; a refresh on PI-event retry does not,
                        // so the caller pushes one Telegram admin alert
                        // after this transaction commits.
                        if same_channel && stored_trade_no_fallback {
                            let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                            let expected_cents = order.amount_with_handling();
                            let detail = format!(
                                "; matched only via the stored trade_no fallback (stored callback_no == trade_no, settled payment_id={:?}); this may be the same payment's payment_intent event or a genuinely distinct second payment — review in the gateway dashboard: refund if distinct, confirm if the same payment",
                                order.payment_id
                            );
                            let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                                &mut tx,
                                &order,
                                vpid,
                                &trimmed_cb,
                                paid_cents,
                                expected_cents,
                                "possible_duplicate_after_fallback",
                                &detail,
                                now,
                            )
                            .await?;
                            if inserted {
                                fallback_duplicate_alert =
                                    Some(Box::new(PossibleDuplicateAfterFallbackAlert {
                                        reason: "possible_duplicate_after_fallback".to_string(),
                                        order_id: order.id,
                                        trade_no: order.trade_no.clone(),
                                        reconciliation_id,
                                        paid_amount_cents: paid_cents,
                                        expected_amount_cents: expected_cents,
                                        callback_no: trimmed_cb.clone(),
                                    }));
                            }
                        }
                    }
                    // A15-P2-1: terminal ack closes imported
                    // open_failed rows in the same tx.
                    crate::services::admin_ops::close_open_failed_recon_tx(
                        &mut tx,
                        order.id,
                        "order already terminal (callback retry)",
                    )
                    .await?;
                    tx.commit().await?;
                    // R7/R2-residual: a same-payment retry on a
                    // clawed-back order (5) is already-processed; the
                    // notify handler acks 3/4/5, so report the real
                    // status instead of mapping it to COMPLETED.
                    return Ok(PaidOutcome::AlreadyProcessed {
                        status,
                        fallback_duplicate_alert,
                    });
                }

                tx.rollback().await?;
                return Err(AppError::business(
                    409,
                    409,
                    format!("Order cannot be settled in status {status}"),
                ));
            }

            // M04: precheck that opening can succeed BEFORE flipping to
            // PROCESSING, inside the same transaction that marks paid.
            // Previously a paid order whose open then failed (plan
            // deleted, capacity full, reset-pack plan moved) sat in
            // PROCESSING blocking the user for up to the 6h dead-letter.
            // Now a verified payment that cannot open is recorded
            // pending-refund and acked (admin refunds or fixes and
            // manual-pays); the order stays PENDING. Capacity is read
            // without locking the plan row (lock order), so a narrow
            // race remains — the shortened 30-minute dead-letter +
            // admin alert covers it.
            if order.order_type != Order::TYPE_TOPUP {
                let precheck_error: Option<String> = async {
                    let plan: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                        .bind(order.plan_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                    let Some(plan) = plan else {
                        return Ok::<Option<String>, AppError>(Some(
                            "plan no longer exists".to_string(),
                        ));
                    };
                    let period = PlanPeriod::parse_flexible(&order.period);
                    if period.is_none() {
                        return Ok(Some("invalid plan period".to_string()));
                    }
                    let user_row: Option<(Option<i64>,)> =
                        sqlx::query_as("SELECT plan_id FROM v2_user WHERE id = $1")
                            .bind(order.user_id)
                            .fetch_optional(&mut *tx)
                            .await?;
                    let Some((user_plan_id,)) = user_row else {
                        return Ok(Some("user no longer exists".to_string()));
                    };
                    // Round-9 A9-P2-2: surplus source clawed back
                    // while pending -- permanent open failure, so it
                    // belongs in precheck (recon + ack, order stays
                    // PENDING) not after the PROCESSING flip.
                    if surplus_value_positive(order.surplus_amount, order.surplus_credit)
                        && let Some(ref ids) = order.surplus_order_ids
                        && !ids.0.is_empty()
                    {
                        let clawed: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM v2_order_clawback WHERE order_id = ANY($1))",
                        )
                        .bind(&ids.0)
                        .fetch_one(&mut *tx)
                        .await?;
                        if clawed {
                            return Ok(Some(
                                "surplus source order was clawed back".to_string(),
                            ));
                        }
                    }
                    if period == Some(PlanPeriod::ResetTraffic) && user_plan_id != Some(plan.id) {
                        return Ok(Some(
                            "reset pack no longer belongs to current plan".to_string(),
                        ));
                    }
                    if let Some(cap) = plan.capacity_limit
                        && order.order_type != Order::TYPE_RENEWAL
                        && order.order_type != Order::TYPE_RESET_TRAFFIC
                        && user_plan_id != Some(plan.id)
                    {
                        let active: i64 = sqlx::query_scalar(
                            r#"
                            SELECT COUNT(*)::bigint FROM v2_user
                            WHERE plan_id = $1 AND id <> $2
                              AND (expired_at IS NULL OR expired_at >= $3)
                            "#,
                        )
                        .bind(plan.id)
                        .bind(order.user_id)
                        .bind(now)
                        .fetch_one(&mut *tx)
                        .await?;
                        if active >= i64::from(cap) {
                            return Ok(Some("plan capacity full".to_string()));
                        }
                    }
                    Ok(None)
                }
                .await?;
                if let Some(reason_detail) = precheck_error {
                    if let Some(vpid) = verified_payment_id {
                        let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                        let expected_cents = order.amount_with_handling();
                        let detail = format!("; open precheck failed: {reason_detail}");
                        let (reconciliation_id, inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            vpid,
                            trimmed_cb.as_str(),
                            paid_cents,
                            expected_cents,
                            "open_precheck_failed",
                            &detail,
                            now,
                        )
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected_cents,
                            reason: "open_precheck_failed".to_string(),
                            inserted,
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        format!("Order cannot be opened: {reason_detail}"),
                    ));
                }
            }

            let callback_no_db: Option<&str> =
                (!trimmed_cb.is_empty()).then_some(trimmed_cb.as_str());
            let updated = if let Some(vpid) = verified_payment_id {
                let final_handling = settled_handling_amount.unwrap_or(order.handling_amount);
                sqlx::query(
                    r#"
                    UPDATE v2_order
                    SET status = $1,
                        paid_at = $2,
                        callback_no = $3,
                        payment_id = $4,
                        handling_amount = $5,
                        updated_at = $2
                    WHERE id = $6 AND status = $7
                    "#,
                )
                .bind(Order::STATUS_PROCESSING)
                .bind(now)
                .bind(callback_no_db)
                .bind(vpid)
                .bind(final_handling)
                .bind(order.id)
                .bind(Order::STATUS_PENDING)
                .execute(&mut *tx)
                .await?
            } else {
                sqlx::query(
                    r#"
                    UPDATE v2_order
                    SET status = $1, paid_at = $2, callback_no = $3, updated_at = $2
                    WHERE id = $4 AND status = $5
                    "#,
                )
                .bind(Order::STATUS_PROCESSING)
                .bind(now)
                .bind(callback_no_db)
                .bind(order.id)
                .bind(Order::STATUS_PENDING)
                .execute(&mut *tx)
                .await?
            };

            if updated.rows_affected() != 1 {
                tx.rollback().await?;
                return Ok(PaidOutcome::already_processed(Order::STATUS_PROCESSING));
            }

            tx.commit().await?;

            if let Some(opened) = self.open_order_inner(order.id, &policy, now).await? {
                Ok(PaidOutcome::opened(opened.id, opened.trade_no))
            } else {
                Ok(PaidOutcome::already_processed(Order::STATUS_COMPLETED))
            }
        })
    }

    fn open_processing_order_tx(
        &self,
        order_id: i64,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>> {
        Box::pin(async move { self.open_order_inner(order_id, &policy, now).await })
    }

    fn cancel_order_tx(
        &self,
        trade_no: String,
        user_id_filter: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;

            let order: Order =
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(&trade_no)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| AppError::business(400, 400, "Order does not exist"))?;

            if let Some(uid) = user_id_filter
                && order.user_id != uid
            {
                return Err(AppError::business(400, 400, "Order does not exist"));
            }

            if order.status != Order::STATUS_PENDING {
                return Err(AppError::business(
                    400,
                    400,
                    "You can only cancel pending orders",
                ));
            }

            let updated = sqlx::query(
                "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3",
            )
            .bind(Order::STATUS_CANCELLED)
            .bind(order.id)
            .bind(Order::STATUS_PENDING)
            .execute(&mut *tx)
            .await?;

            if updated.rows_affected() != 1 {
                tx.rollback().await?;
                return Ok(false);
            }

            // Restore limited coupon usage count inside the same cancellation transaction
            // before locking `v2_user` (preserves global lock order `v2_coupon -> v2_user`).
            if let Some(cid) = order.coupon_id {
                sqlx::query(
                    "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL AND EXISTS (SELECT 1 FROM v2_order WHERE id = $2 AND coupon_limit_deducted)",
                )
                .bind(cid)
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
            }

            if let Some(refund) = order.balance_amount
                && refund > 0
            {
                let _locked_uid: i64 =
                    sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                        .bind(order.user_id)
                        .fetch_one(&mut *tx)
                        .await?;
                // R2/P1-1: refunded balance repays balance_debt first.
                sqlx::query(
                    "UPDATE v2_user SET balance = balance + GREATEST($1 - balance_debt, 0), \
                     balance_debt = GREATEST(balance_debt - $1, 0), updated_at = NOW() \
                     WHERE id = $2",
                )
                .bind(refund)
                .bind(order.user_id)
                .execute(&mut *tx)
                .await?;
            }

            // Round-14 A14-P2-2: close imported pending open_failed
            // rows inside the user/expired cancel transaction
            // (was missing; round-13 close sat in open instead).
            crate::services::admin_ops::close_open_failed_recon_tx(
                &mut tx,
                order.id,
                "pending order cancelled",
            )
            .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    fn cancel_expired_pending_orders_tx(
        &self,
        timeout_secs: i64,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            let cutoff = now - Duration::seconds(timeout_secs.max(0));
            let candidates: Vec<(i64, String, i64)> = sqlx::query_as(
                r#"
                SELECT id, trade_no, COALESCE(balance_amount, 0)::BIGINT
                FROM v2_order
                WHERE status = 0 AND created_at <= $1
                ORDER BY created_at ASC, id ASC
                LIMIT 200
                "#,
            )
            .bind(cutoff)
            .fetch_all(&self.db)
            .await?;

            let mut zero_balance_ids = Vec::new();
            let mut refund_trade_nos = Vec::new();
            for (id, trade_no, bal) in candidates {
                if bal <= 0 {
                    zero_balance_ids.push(id);
                } else {
                    refund_trade_nos.push(trade_no);
                }
            }

            let mut cancelled = Vec::new();
            // Bulk-cancel all zero-balance expired pending orders and atomically restore
            // any limited coupon counts in a single CTE statement.
            if !zero_balance_ids.is_empty() {
                let mut tx = self.db.begin().await?;
                // Round-22 A22-P2-1 (`round22_money_graph_lock`):
                crate::services::money_graph_lock_round22(&mut tx).await?;
                let bulk_cancelled: Vec<String> = sqlx::query_scalar(
                    r#"
                    WITH cancelled AS (
                        UPDATE v2_order
                        SET status = 2, updated_at = NOW()
                        WHERE id = ANY($1)
                          AND status = 0
                          AND COALESCE(balance_amount, 0) = 0
                        RETURNING id, trade_no, coupon_id, coupon_limit_deducted
                    ),
                    closed AS (
                        -- Round-13 A附带②: imported pending
                        -- open_failed rows close with the cancel.
                        UPDATE v2_payment_reconciliation
                        SET status = 'superseded',
                            notes = COALESCE(notes, '')
                                || ' [superseded: pending order cancelled]',
                            updated_at = NOW()
                        WHERE order_id IN (SELECT id FROM cancelled)
                          AND reason = 'open_failed'
                          AND status = 'pending_refund'
                        RETURNING id
                    ),
                    restored AS (
                        UPDATE v2_coupon c
                        SET limit_use = c.limit_use + agg.cnt,
                            updated_at = NOW()
                        FROM (
                            SELECT coupon_id, COUNT(*)::integer AS cnt
                            FROM cancelled
                            WHERE coupon_id IS NOT NULL AND coupon_limit_deducted
                            GROUP BY coupon_id
                        ) agg
                        WHERE c.id = agg.coupon_id
                          AND c.limit_use IS NOT NULL
                    )
                    SELECT trade_no FROM cancelled
                    "#,
                )
                .bind(&zero_balance_ids)
                .fetch_all(&mut *tx)
                .await?;
                tx.commit().await?;
                cancelled.extend(bulk_cancelled);
            }

            // Orders with deducted user balance stay per-order transactional for isolated row locks
            let mut failed = 0usize;
            for trade_no in refund_trade_nos {
                match self.cancel_order_tx(trade_no.clone(), None).await {
                    Ok(true) => cancelled.push(trade_no),
                    Ok(false) => {
                        // Lost a race: the order left PENDING (paid or
                        // cancelled concurrently). Not an error.
                        tracing::debug!(
                            trade_no,
                            "expired-order cleanup: order no longer pending, skipped"
                        );
                    }
                    Err(err) => {
                        // Audit #26: a failed per-order cancel used to vanish
                        // silently (`if let Ok(true)`); the order stays
                        // PENDING and retries next round, but the failure
                        // must be visible with its trade_no.
                        failed += 1;
                        tracing::warn!(trade_no, error = %err, "expired-order cleanup: per-order cancel failed; order stays pending");
                    }
                }
            }
            if failed > 0 {
                tracing::warn!(
                    failed,
                    cancelled = cancelled.len(),
                    "expired-order cleanup: some expired orders failed to cancel"
                );
            }
            Ok(cancelled)
        })
    }

    fn list_user_orders(
        &self,
        user_id: i64,
        status: Option<i16>,
    ) -> BoxFuture<'_, AppResult<OrderWithPlanList>> {
        Box::pin(async move {
            let orders: Vec<Order> = if let Some(st) = status {
                sqlx::query_as(
                    r#"
                    SELECT * FROM v2_order
                    WHERE user_id = $1 AND status = $2
                    ORDER BY created_at DESC, id DESC
                    LIMIT 500
                    "#,
                )
                .bind(user_id)
                .bind(st)
                .fetch_all(&self.db)
                .await?
            } else {
                sqlx::query_as(
                    r#"
                    SELECT * FROM v2_order
                    WHERE user_id = $1
                    ORDER BY created_at DESC, id DESC
                    LIMIT 500
                    "#,
                )
                .bind(user_id)
                .fetch_all(&self.db)
                .await?
            };

            if orders.is_empty() {
                return Ok(Vec::new());
            }

            let plan_ids: Vec<i64> = orders.iter().map(|o| o.plan_id).collect();
            let plans: Vec<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = ANY($1)")
                .bind(&plan_ids)
                .fetch_all(&self.db)
                .await?;
            let plan_map: HashMap<i64, Plan> = plans.into_iter().map(|p| (p.id, p)).collect();

            Ok(orders
                .into_iter()
                .map(|o| {
                    let plan = plan_map.get(&o.plan_id).cloned();
                    (o, plan)
                })
                .collect())
        })
    }

    fn find_user_order_detail(
        &self,
        user_id: i64,
        trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<OrderWithRelations>>> {
        let trade_no = trade_no.to_string();
        Box::pin(async move {
            let Some(order): Option<Order> =
                sqlx::query_as("SELECT * FROM v2_order WHERE user_id = $1 AND trade_no = $2")
                    .bind(user_id)
                    .bind(&trade_no)
                    .fetch_optional(&self.db)
                    .await?
            else {
                return Ok(None);
            };

            let plan: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(order.plan_id)
                .fetch_optional(&self.db)
                .await?;

            let payment: Option<Payment> = if let Some(pid) = order.payment_id {
                sqlx::query_as("SELECT * FROM v2_payment WHERE id = $1")
                    .bind(pid)
                    .fetch_optional(&self.db)
                    .await?
            } else {
                None
            };

            let surplus_orders: Vec<Order> = if let Some(ref ids) = order.surplus_order_ids
                && !ids.0.is_empty()
            {
                sqlx::query_as("SELECT * FROM v2_order WHERE id = ANY($1) ORDER BY id ASC")
                    .bind(&ids.0)
                    .fetch_all(&self.db)
                    .await?
            } else {
                Vec::new()
            };

            Ok(Some(OrderWithRelations {
                order,
                plan,
                payment,
                surplus_orders,
            }))
        })
    }

    fn find_user_order_status(
        &self,
        user_id: i64,
        trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<i16>>> {
        let trade_no = trade_no.to_string();
        Box::pin(async move {
            let status: Option<i16> = sqlx::query_scalar(
                "SELECT status FROM v2_order WHERE user_id = $1 AND trade_no = $2",
            )
            .bind(user_id)
            .bind(&trade_no)
            .fetch_optional(&self.db)
            .await?;
            Ok(status)
        })
    }

    fn assign_order_tx(
        &self,
        req: AdminOrderAssignRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<String>> {
        Box::pin(async move {
            // AK-L4: reject a negative assignment amount before touching
            // the database. Without this, a negative `total_amount`
            // created a PENDING order that sat until the 2-hour
            // auto-cancel (downstream is fail-closed, so no money risk,
            // but the bogus order should never exist). 0 stays legal —
            // it is a free assignment.
            if req.total_amount < 0 {
                return Err(AppError::validation("分配金额不能为负数"));
            }
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let norm_email = crate::models::normalize_email(&req.email);

            let plan: Plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(req.plan_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(404, 400202, "该订阅不存在"))?;

            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1 FOR UPDATE")
                .bind(&norm_email)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(404, 400202, "该用户不存在"))?;

            let has_unpaid: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
            )
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
            if has_unpaid {
                return Err(AppError::business(
                    400,
                    400,
                    "该用户还有待支付的订单，无法分配",
                ));
            }

            let period = PlanPeriod::parse_flexible(&req.period)
                .ok_or_else(|| AppError::validation("无效的套餐周期"))?;

            let order_type = if period == PlanPeriod::ResetTraffic {
                Order::TYPE_RESET_TRAFFIC
            } else if user.plan_id.is_some() && user.plan_id != Some(plan.id) {
                Order::TYPE_UPGRADE
            } else if user.expired_at.is_some_and(|exp| exp > now) && user.plan_id == Some(plan.id)
            {
                Order::TYPE_RENEWAL
            } else {
                Order::TYPE_NEW_PURCHASE
            };

            let mut invite_user_id: Option<i64> = None;
            let mut commission_balance: i64 = 0;
            if let Some(inviter_id) = user.invite_user_id
                && req.total_amount > 0
            {
                invite_user_id = Some(inviter_id);
                let inviter: Option<(i16, Option<i32>)> = sqlx::query_as(
                    "SELECT commission_type, commission_rate FROM v2_user WHERE id = $1",
                )
                .bind(inviter_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some((raw_type, inviter_rate)) = inviter {
                    let eff_type = if raw_type == User::COMMISSION_TYPE_SYSTEM {
                        if policy.commission_first_time_enable {
                            User::COMMISSION_TYPE_ONETIME
                        } else {
                            User::COMMISSION_TYPE_PERIOD
                        }
                    } else {
                        raw_type
                    };
                    let eligible = match eff_type {
                        User::COMMISSION_TYPE_PERIOD => true,
                        User::COMMISSION_TYPE_ONETIME => {
                            let has_valid: bool = sqlx::query_scalar(
                                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id))",
                            )
                            .bind(user.id)
                            .fetch_one(&mut *tx)
                            .await?;
                            !has_valid
                        }
                        _ => false,
                    };
                    if eligible {
                        let rate = inviter_rate
                            .map(i64::from)
                            .filter(|&r| r > 0)
                            .unwrap_or(policy.invite_commission_pct);
                        commission_balance = compute_commission_balance(req.total_amount, rate);
                    }
                }
            }

            let trade_no = generate_order_no(now);
            sqlx::query(
                r#"
                INSERT INTO v2_order (
                    invite_user_id, user_id, plan_id, coupon_id, payment_id,
                    "type", period, trade_no, callback_no,
                    total_amount, handling_amount, discount_amount,
                    surplus_amount, surplus_credit, balance_amount,
                    surplus_order_ids, status, commission_status,
                    commission_balance, actual_commission_balance,
                    paid_at, created_at, updated_at
                )
                VALUES (
                    $1, $2, $3, NULL, NULL,
                    $4, $5, $6, NULL,
                    $7, NULL, NULL,
                    NULL, NULL, NULL,
                    NULL, 0, 0,
                    $8, NULL,
                    NULL, $9, $9
                )
                "#,
            )
            .bind(invite_user_id)
            .bind(user.id)
            .bind(plan.id)
            .bind(order_type)
            .bind(period.as_key())
            .bind(&trade_no)
            .bind(req.total_amount)
            .bind(commission_balance)
            .bind(now)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(trade_no)
        })
    }
}

// =============================================================================
// OrderService (Core Commerce State Machine & Checkout Orchestrator)
// =============================================================================

#[derive(Clone)]
pub struct OrderService {
    settings: SettingService,
    payment: PaymentService,
    store: Arc<dyn OrderStore>,
}

impl OrderService {
    pub fn new(
        settings: SettingService,
        payment: PaymentService,
        store: Arc<dyn OrderStore>,
    ) -> Self {
        Self {
            settings,
            payment,
            store,
        }
    }

    pub fn from_pg(db: PgPool, settings: SettingService, payment: PaymentService) -> Self {
        Self::new(settings, payment, Arc::new(PgOrderStore::new(db)))
    }

    pub async fn load_policy(&self) -> AppResult<OrderPolicyConfig> {
        Ok(OrderPolicyConfig {
            plan_change_enable: self.settings.get_bool("plan_change_enable", true).await?,
            surplus_enable: self.settings.get_bool("surplus_enable", true).await?,
            change_order_event_id: self.settings.get_i64("change_order_event_id", 0).await?,
            new_order_event_id: self.settings.get_i64("new_order_event_id", 0).await?,
            renew_order_event_id: self.settings.get_i64("renew_order_event_id", 0).await?,
            commission_first_time_enable: self
                .settings
                .get_bool("commission_first_time_enable", true)
                .await?,
            invite_commission_pct: self.settings.get_i64("invite_commission", 10).await?,
            system_reset_method: self.settings.get_i64("reset_traffic_method", 1).await? as i16,
        })
    }

    /// Creates a new subscription order inside a locked transaction (`V1\User\OrderController@save`).
    /// Returns the newly created `trade_no`.
    pub async fn create_order(&self, user_id: i64, req: OrderSaveRequest) -> AppResult<String> {
        if req.plan_id <= 0 {
            return Err(AppError::validation("Plan ID cannot be empty"));
        }
        if PlanPeriod::parse_flexible(&req.period).is_none() {
            return Err(AppError::validation("Wrong plan period"));
        }
        let policy = self.load_policy().await?;
        let order = self
            .store
            .create_order_tx(user_id, req, policy, Utc::now())
            .await?;
        Ok(order.trade_no)
    }

    /// Creates a balance top-up order (`POST /api/v1/user/order/topup`).
    ///
    /// Amount is validated here on the backend (`validate_topup_amount_cents`)
    /// and never trusted from the frontend. The order carries no plan, no
    /// coupon, no balance deduction and no commission; checkout and callback
    /// settlement reuse the generic paths (`checkout`, `mark_paid_and_open_*`),
    /// and the credit itself happens in `open_topup_order_inner` (reached
    /// via `open_order_inner`'s type dispatch).
    pub async fn create_topup_order(
        &self,
        user_id: i64,
        req: OrderTopupRequest,
    ) -> AppResult<String> {
        let amount_cents = validate_topup_amount_cents(req.amount_cents)?;
        let order = self
            .store
            .create_topup_order_tx(user_id, amount_cents, Utc::now())
            .await?;
        Ok(order.trade_no)
    }

    /// Initiates checkout for a pending order (`V1\User\OrderController@checkout`).
    pub async fn checkout(
        &self,
        user_id: i64,
        req: &OrderCheckoutRequest,
        // Audit #5: host-derived origin only (see `PaymentService::pay`).
        request_host_origin: Option<&str>,
    ) -> AppResult<PaymentPayResult> {
        let trade_no = req.trade_no.trim();
        if trade_no.is_empty() {
            return Err(AppError::validation("trade_no is required"));
        }

        let payment = match req.method {
            Some(pid) => Some(self.payment.require_enabled_payment(pid).await?),
            None => None,
        };

        // B-L-1: snapshot the checkout currency from the channel's driver so
        // settlement compares the callback currency against checkout time.
        let currency = payment
            .as_ref()
            .and_then(|p| self.payment.expected_currency(p));

        match self
            .store
            .prepare_checkout_idempotent_tx(
                user_id,
                trade_no.to_string(),
                payment.clone(),
                currency,
                req.idempotency_key.clone(),
            )
            .await?
        {
            CheckoutPrepareResult::FreeCompleted => {
                self.mark_paid_and_open_unverified(trade_no, trade_no, "free_checkout_zero_amount")
                    .await?;
                Ok(PaymentPayResult {
                    pay_type: -1,
                    data: json!(true),
                    payable_cents: Some(0),
                })
            }
            CheckoutPrepareResult::CachedGateway { pay_result } => Ok(pay_result),
            CheckoutPrepareResult::RequiresGateway {
                order,
                payable_total_amount,
                checkout_attempt_id,
            } => {
                let pay_cfg = payment.ok_or_else(|| {
                    AppError::business(400, 400, "Payment method is not available")
                })?;
                let mut pay_result = self
                    .payment
                    .pay(
                        &pay_cfg,
                        &order.trade_no,
                        payable_total_amount,
                        order.user_id,
                        request_host_origin,
                    )
                    .await?;
                pay_result.payable_cents = Some(payable_total_amount);
                if let Err(err) = self
                    .store
                    .record_checkout_pay_result(
                        order.trade_no.clone(),
                        req.idempotency_key.clone(),
                        checkout_attempt_id,
                        pay_result.clone(),
                    )
                    .await
                {
                    tracing::error!(error = %err, trade_no = %order.trade_no, "failed to record checkout pay result for idempotency cache");
                }
                Ok(pay_result)
            }
        }
    }

    /// Unverified internal settlement + subscription opening (B-L-2).
    ///
    /// This performs NO gateway verification: no signature, no amount, no
    /// channel binding, no currency check. It exists only for the two
    /// callers that establish legitimacy before calling:
    /// - `free_checkout_zero_amount`: zero-amount orders, where there is
    ///   nothing to verify (`prepare_checkout_tx` returns `FreeCompleted`
    ///   only when `total_amount == 0`).
    /// - `job_complete_processing_order`: the jobs queue completing the
    ///   opening of an order already in `STATUS_PROCESSING` — i.e. a payment
    ///   already verified by an earlier `mark_paid_and_open_verified` call,
    ///   or an admin manual settlement (`AdminOpsService::paid_manual`,
    ///   recorded with `manual_paid = true` on the order).
    ///
    /// Every call is audit-logged (trade_no + reason) because this is the
    /// one settlement path that trusts its caller. Admin manual settlement
    /// does NOT use this function: it goes through `paid_manual` instead.
    /// Do not add new callers without recording them here.
    pub async fn mark_paid_and_open_unverified(
        &self,
        trade_no: &str,
        callback_no: &str,
        reason: &'static str,
    ) -> AppResult<PaidOutcome> {
        tracing::warn!(
            trade_no = trade_no,
            callback_no = callback_no,
            reason = reason,
            "unverified settlement: marking order paid without gateway verification"
        );
        let policy = self.load_policy().await?;
        self.store
            .mark_paid_and_open_tx(
                trade_no.to_string(),
                callback_no.to_string(),
                None,
                None,
                None,
                None,
                policy,
                Utc::now(),
            )
            .await
    }

    /// Strictly idempotent gateway callback settlement enforcing paid amount verification (`C2`),
    /// payment channel binding (`payment_id`), callback currency against the
    /// checkout snapshot (B-L-1), and callback uniqueness (`M2`).
    pub async fn mark_paid_and_open_verified(
        &self,
        trade_no: &str,
        callback_no: &str,
        paid_amount_cents: i64,
        verified_payment_id: i64,
        verified_currency: Option<String>,
        verified_user_id: Option<i64>,
    ) -> AppResult<PaidOutcome> {
        if paid_amount_cents <= 0 {
            return Err(AppError::business(400, 400, "Invalid payment amount"));
        }
        let policy = self.load_policy().await?;
        self.store
            .mark_paid_and_open_tx(
                trade_no.to_string(),
                callback_no.to_string(),
                Some(paid_amount_cents),
                Some(verified_payment_id),
                verified_currency,
                verified_user_id,
                policy,
                Utc::now(),
            )
            .await
    }

    pub async fn record_gateway_event(
        &self,
        event: GatewayReconciliation,
    ) -> AppResult<Option<(i64, String, bool)>> {
        self.store.record_gateway_event(event).await
    }

    /// M03: record a gateway dispute/refund event for reconciliation.
    pub async fn record_gateway_reconciliation(
        &self,
        trade_no: Option<String>,
        payment_id: i64,
        callback_no: String,
        amount_cents: i64,
        reason: String,
    ) -> AppResult<Option<(i64, String, bool)>> {
        self.store
            .record_gateway_reconciliation(trade_no, payment_id, callback_no, amount_cents, reason)
            .await
    }

    /// Cancels a pending order and atomically refunds any deducted user balance (`OrderController@cancel`).
    pub async fn cancel_user_order(&self, user_id: i64, trade_no: &str) -> AppResult<bool> {
        let trimmed = trade_no.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("Invalid parameter"));
        }
        self.store
            .cancel_order_tx(trimmed.to_string(), Some(user_id))
            .await
    }

    /// Scans and cancels pending orders older than `timeout_secs` (default 2 hours), refunding deducted balances.
    pub async fn cancel_expired_orders(
        &self,
        timeout_secs: i64,
        now: DateTime<Utc>,
    ) -> AppResult<Vec<String>> {
        self.store
            .cancel_expired_pending_orders_tx(timeout_secs, now)
            .await
    }

    /// Lists enabled payment methods (for the Telegram Suite bot flow:
    /// `/topup` / `/renew` pick a method, then `checkout`).
    pub async fn list_enabled_methods(&self) -> AppResult<Vec<PaymentMethodItemDto>> {
        self.payment.list_enabled_methods().await
    }

    /// Lists orders for the authenticated user (`V1\User\OrderController@fetch`).
    pub async fn list_user_orders(
        &self,
        user_id: i64,
        status: Option<i16>,
    ) -> AppResult<Vec<OrderDto>> {
        if let Some(st) = status
            && !(0..=3).contains(&st)
        {
            return Err(AppError::validation("Invalid order status filter"));
        }
        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        let rows = self.store.list_user_orders(user_id, status).await?;
        Ok(rows
            .iter()
            .map(|(o, p)| OrderDto::from_order(o, p.as_ref(), None, system_reset))
            .collect())
    }

    /// Fetches detailed order info including plan, payment, `try_out_plan_id`, and `surplus_orders` (`OrderController@detail`).
    pub async fn get_order_detail(&self, user_id: i64, trade_no: &str) -> AppResult<OrderDto> {
        let trimmed = trade_no.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("trade_no is required"));
        }
        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        let try_out_plan_id = self.settings.get_i64("try_out_plan_id", 0).await?;

        let rel = self
            .store
            .find_user_order_detail(user_id, trimmed)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "Order does not exist or has been paid"))?;

        // Top-up orders are plan-less by design (`plan_id = 0`): their
        // detail must render with `plan: null` instead of erroring. Any
        // other order type without a plan is still a data error.
        if rel.plan.is_none() && rel.order.order_type != Order::TYPE_TOPUP {
            return Err(AppError::business(
                400,
                400,
                "Subscription plan does not exist",
            ));
        }

        let mut dto = OrderDto::from_order(
            &rel.order,
            rel.plan.as_ref(),
            rel.payment.as_ref(),
            system_reset,
        );
        dto.try_out_plan_id = Some(try_out_plan_id);
        if !rel.surplus_orders.is_empty() {
            dto.surplus_orders = Some(
                rel.surplus_orders
                    .iter()
                    .map(|o| OrderDto::from_order(o, None, None, system_reset))
                    .collect(),
            );
        }
        Ok(dto)
    }

    /// Checks current status integer of an order (`V1\User\OrderController@check`).
    pub async fn check_order_status(&self, user_id: i64, trade_no: &str) -> AppResult<i16> {
        let trimmed = trade_no.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("trade_no is required"));
        }
        self.store
            .find_user_order_status(user_id, trimmed)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "Order does not exist"))
    }

    /// Admin/Jobs alias: cancels any pending order and refunds deducted balance (`V2\Admin\OrderController@cancel`).
    pub async fn cancel(&self, trade_no: &str) -> AppResult<bool> {
        self.store.cancel_order_tx(trade_no.to_string(), None).await
    }

    /// Admin manual order assignment (`V2\Admin\OrderController@assign`).
    /// Round-10 A附带③: NO production route calls this — admin assign
    /// goes through `AdminOpsService::assign_order` (banned/capacity/
    /// sellable checks). Do not wire this weaker path to a route.
    pub async fn assign_order(&self, req: &AdminOrderAssignRequest) -> AppResult<String> {
        let policy = self.load_policy().await?;
        self.store
            .assign_order_tx(req.clone(), policy, Utc::now())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn attempt(handling: Option<i64>, payable: i64) -> (Option<i64>, i64, Option<String>) {
        (handling, payable, Some("CNY".to_string()))
    }

    #[test]
    fn classify_callback_round5_u2() {
        use CallbackRelation::*;
        // Same channel + same callback = retry.
        assert_eq!(
            classify_callback(Some(1), Some("cb1"), "T1", 1, "cb1"),
            Same
        );
        // Distinct callback on same channel = second payment.
        assert_eq!(
            classify_callback(Some(1), Some("cb1"), "T1", 1, "cb2"),
            Distinct
        );
        // Different channel = second payment even with same callback.
        assert_eq!(
            classify_callback(Some(1), Some("cb1"), "T1", 2, "cb1"),
            Distinct
        );
        // trade_no fallback shapes.
        assert_eq!(
            classify_callback(Some(1), Some("pi_1"), "T1", 1, "T1"),
            Same
        );
        assert_eq!(
            classify_callback(Some(1), Some("T1"), "T1", 1, "pi_1"),
            PossibleDuplicateAfterFallback
        );
        assert_eq!(classify_callback(Some(1), Some("T1"), "T1", 1, "T1"), Same);
        // No stored payment yet: any verified callback is distinct
        // evidence, never silently acked.
        assert_eq!(classify_callback(None, None, "T1", 1, "cb1"), Distinct);
    }

    // --- Top-up amount validation --------------------------------------------
    #[test]
    fn validate_topup_amount_cents_accepts_boundaries_and_rejects_the_rest() {
        // Below minimum (¥1 = 100 cents).
        assert!(validate_topup_amount_cents(0).is_err());
        assert!(validate_topup_amount_cents(-500).is_err());
        assert!(validate_topup_amount_cents(99).is_err());
        // Exact boundaries.
        assert_eq!(validate_topup_amount_cents(100).unwrap(), 100);
        assert_eq!(validate_topup_amount_cents(1_000_000).unwrap(), 1_000_000);
        // Above maximum (¥10,000).
        assert!(validate_topup_amount_cents(1_000_001).is_err());
        assert!(validate_topup_amount_cents(i64::MAX).is_err());
        // Ordinary amounts.
        assert_eq!(validate_topup_amount_cents(5_000).unwrap(), 5_000);
    }

    // --- R-L2: surplus cap ---------------------------------------------------
    fn completed_order(id: i64, total_cents: i64, created_at: DateTime<Utc>) -> Order {
        Order {
            id,
            invite_user_id: None,
            user_id: 2,
            plan_id: 10,
            coupon_id: None,
            payment_id: None,
            order_type: Order::TYPE_NEW_PURCHASE,
            period: "month_price".to_string(),
            trade_no: format!("TEST-RL2-{id}"),
            callback_no: None,
            manual_paid: false,
            total_amount: total_cents,
            handling_amount: None,
            discount_amount: None,
            surplus_amount: None,
            surplus_credit: None,
            balance_amount: None,
            surplus_order_ids: None,
            status: Order::STATUS_COMPLETED,
            commission_status: 0,
            commission_balance: 0,
            actual_commission_balance: None,
            paid_at: Some(created_at),
            created_at,
            updated_at: created_at,
        }
    }

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    // A balance top-up order (`period = 'topup'`, Rust-only): reaches
    // COMPLETED on payment, carries no months.
    fn topup_order(id: i64, total_cents: i64, created_at: DateTime<Utc>) -> Order {
        let mut order = completed_order(id, total_cents, created_at);
        order.order_type = Order::TYPE_TOPUP;
        order.period = "topup".to_string();
        order.plan_id = 0;
        order
    }

    #[test]
    fn periodic_surplus_capped_at_current_order_remaining_value_r_l2() {
        // Verified R-L2 case: ¥300/mo, switch to the same price on day 15,
        // switch to ¥100/mo on day 19. Hand-verified on the calendar month
        // math (`add_months_clamped`, Shanghai wall clock):
        //   formula = (30000 + 30000) * 41/60 = 41000 (¥410) — the replaced
        //   order's full price is counted again;
        //   cap = 30000 * 13/15 = 26000 (¥260) — the current order's
        //   remaining prorated value (31-day month, 26d 20h 48m left).
        // The cap must bind, not the formula.
        let orders = vec![
            completed_order(1, 30_000, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, 30_000, utc(2026, 1, 15, 13, 12, 0)),
        ];
        let (surplus, ids) =
            compute_periodic_surplus(&orders, utc(2026, 1, 19, 16, 24, 0), None, 0, false);
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(surplus, 26_000);
    }

    #[test]
    fn periodic_surplus_single_switch_unchanged_by_cap_r_l2() {
        // A single simple switch does NOT over-calculate: ¥300 with exactly
        // half the month left is ¥150, and formula == cap, so `min` changes
        // nothing.
        let orders = vec![completed_order(1, 30_000, utc(2026, 1, 1, 0, 0, 0))];
        let (surplus, _) =
            compute_periodic_surplus(&orders, utc(2026, 1, 16, 12, 0, 0), None, 0, false);
        assert_eq!(surplus, 15_000);
    }

    #[test]
    fn periodic_surplus_cap_uses_actual_paid_price_not_list_price_r_l2() {
        // Current order bought at a discount: list price ¥300, actually paid
        // ¥200. Formula counts both orders: (30000 + 20000) * 41/60 = 34166.
        // The cap must use the ¥200 actually paid: 20000 * 13/15 = 17333 —
        // NOT the ¥260 a list-price cap (30000 * 13/15) would give.
        let orders = vec![
            completed_order(1, 30_000, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, 20_000, utc(2026, 1, 15, 13, 12, 0)),
        ];
        let (surplus, _) =
            compute_periodic_surplus(&orders, utc(2026, 1, 19, 16, 24, 0), None, 0, false);
        assert_eq!(surplus, 17_333);
    }

    #[test]
    fn periodic_surplus_never_exceeds_formula_or_current_remaining_value_r_l2() {
        // Invariant (money can only go down, never up): in every scenario
        // `surplus <= formula` and `surplus <=` the current order's
        // remaining prorated value. Formula/cap values below are
        // hand-computed from the same dates (see the verified-case test).
        let now = utc(2026, 1, 19, 16, 24, 0);
        let history = vec![
            completed_order(1, 30_000, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, 30_000, utc(2026, 1, 15, 13, 12, 0)),
        ];
        // Cap binds: formula 41000, cap 26000.
        let (s, _) = compute_periodic_surplus(&history, now, None, 0, false);
        assert_eq!(s, 26_000);
        assert!(s <= 41_000);
        assert!(s <= 26_000);

        // Cap loose (first order tiny): formula 30100 * 41/60 = 20568 wins
        // over the 26000 cap — `min` picks the formula when it is smaller.
        let tiny_first = vec![
            completed_order(1, 100, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, 30_000, utc(2026, 1, 15, 13, 12, 0)),
        ];
        let (s, _) = compute_periodic_surplus(&tiny_first, now, None, 0, false);
        assert_eq!(s, 20_568);
        assert!(s <= 20_568);
        assert!(s <= 26_000);

        // Traffic fraction binds: 200 GB plan over 2 months, 380 GB used ->
        // formula 60000 * 20/400 = 3000, below the 26000 cap.
        let (s, _) =
            compute_periodic_surplus(&history, now, Some(200_000_000_000), 380_000_000_000, true);
        assert_eq!(s, 3_000);
        assert!(s <= 3_000);
        assert!(s <= 26_000);

        // Expired current period: nothing remains, surplus is 0.
        let (s, _) = compute_periodic_surplus(&history, utc(2026, 3, 2, 0, 0, 0), None, 0, false);
        assert_eq!(s, 0);
    }

    #[test]
    fn onetime_surplus_is_bounded_by_its_own_paid_total_r_l2() {
        // The lifetime branch needs no extra cap: remain <= quota, so the
        // surplus can never exceed the paid total of that order.
        assert_eq!(compute_onetime_surplus(30_000, 100, 0), 30_000);
        assert_eq!(compute_onetime_surplus(30_000, 100, 50), 15_000);
        assert_eq!(compute_onetime_surplus(30_000, 100, 100), 0);
        assert_eq!(compute_onetime_surplus(30_000, 100, 150), 0);
        assert_eq!(compute_onetime_surplus(0, 100, 0), 0);
    }

    #[test]
    fn periodic_surplus_topup_order_does_not_disable_cap_y_m1() {
        // Y-M1: ¥300/mo order + ¥500 balance top-up completed AFTER the
        // current periodic order, half a month left. Before the fix the
        // top-up (latest by `created_at`) made `remaining_value_cap`
        // return `i64::MAX` (no cap) while the formula counted its ¥500:
        // (30000 + 30000 + 50000) * 41/60 = 75166 against a true
        // remaining value of ¥260. The cap must skip the top-up and bind
        // at the latest months-bearing order: 30000 * 13/15 = 26000.
        // (In production the query now excludes top-ups entirely; this
        // test pins the defence-in-depth path in case one ever slips in.)
        let orders = vec![
            completed_order(1, 30_000, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, 30_000, utc(2026, 1, 15, 13, 12, 0)),
            topup_order(3, 50_000, utc(2026, 1, 16, 0, 0, 0)),
        ];
        let (surplus, _) =
            compute_periodic_surplus(&orders, utc(2026, 1, 19, 16, 24, 0), None, 0, false);
        assert_eq!(surplus, 26_000);
        // The cap itself, called directly: must be 26000, not `i64::MAX`.
        assert_eq!(
            remaining_value_cap(&orders, utc(2026, 1, 19, 16, 24, 0)),
            26_000
        );
    }

    #[test]
    fn remaining_value_cap_returns_zero_without_months_bearing_order_y_m1() {
        // Fail-closed: when no order carries a month length (only a
        // top-up), the cap is 0 — never `i64::MAX` (no cap).
        let orders = vec![topup_order(3, 50_000, utc(2026, 1, 16, 0, 0, 0))];
        assert_eq!(remaining_value_cap(&orders, utc(2026, 1, 19, 16, 24, 0)), 0);
    }

    #[test]
    fn periodic_surplus_returns_zero_for_topup_only_orders_aa_l1() {
        // AA-L1: the top-up-only formula result was verified only by code
        // reading (`order_month_sum == 0` early-returns 0); pin it with a
        // test so the cap==0 result cannot silently drift apart from the
        // formula. A top-up contributes no months, so there is nothing to
        // prorate — the surplus is 0, not the top-up amount.
        let orders = vec![topup_order(3, 50_000, utc(2026, 1, 16, 0, 0, 0))];
        let (surplus, _) =
            compute_periodic_surplus(&orders, utc(2026, 1, 19, 16, 24, 0), None, 0, false);
        assert_eq!(surplus, 0);
    }

    #[test]
    fn periodic_surplus_saturates_instead_of_wrapping_x_l3() {
        // X-L3: two astronomically-valued orders make the uncapped formula
        // exceed `i64::MAX` (sum ~1.8e19 cents × 58/59); a plain `as i64`
        // would wrap it negative, and the negative surplus would then
        // *increase* `total_amount` downstream. The saturating conversion
        // keeps the result positive and bounded by the cap (the latest
        // order's remaining value).
        let huge = i64::MAX;
        let orders = vec![
            completed_order(1, huge, utc(2026, 1, 1, 0, 0, 0)),
            completed_order(2, huge, utc(2026, 1, 1, 0, 0, 0)),
        ];
        let now = utc(2026, 1, 2, 0, 0, 0);
        let (surplus, _) = compute_periodic_surplus(&orders, now, None, 0, false);
        assert!(surplus > 0);
        assert!(surplus <= remaining_value_cap(&orders, now));
    }

    #[test]
    fn onetime_surplus_clamps_negative_used_bytes_x_l2() {
        // X-L2: a negative `used_bytes` (anomalous DB state) must not push
        // the result above the paid total — the bound the call-site comment
        // asserts. ¥300 paid, 100 GB quota, −50 GB "used": the result is
        // the full ¥300, not ¥450.
        assert_eq!(compute_onetime_surplus(30_000, 100, -50), 30_000);
    }

    // --- L-3: latest attempt + exact equality only ---------------------------
    #[test]
    fn match_latest_attempt_exact_matches_only_the_latest_exact_amount() {
        // Newest-first: latest 1050, older 1000.
        let attempts = vec![attempt(Some(50), 1050), attempt(None, 1000)];
        // Exact match on the latest attempt settles.
        assert!(match_latest_attempt_exact(&attempts, 1050).is_some());
        // An over-paid callback must NOT settle via the old `>=` fallback.
        assert!(match_latest_attempt_exact(&attempts, 1100).is_none());
        assert!(match_latest_attempt_exact(&attempts, 2000).is_none());
        // A callback for the superseded older attempt must NOT settle either.
        assert!(match_latest_attempt_exact(&attempts, 1000).is_none());
        // Under-payment never settles.
        assert!(match_latest_attempt_exact(&attempts, 999).is_none());
        // A single attempt behaves the same.
        let single = vec![attempt(None, 1000)];
        assert!(match_latest_attempt_exact(&single, 1000).is_some());
        assert!(match_latest_attempt_exact(&single, 1001).is_none());
        // No attempts at all matches nothing.
        let empty: Vec<(Option<i64>, i64, Option<String>)> = vec![];
        assert!(match_latest_attempt_exact(&empty, 1000).is_none());
    }

    // --- M05: any unexpired attempt settles --------------------------------
    #[test]
    fn match_any_unexpired_attempt_exact_recognises_older_open_attempt() {
        let now = Utc::now();
        let future = now + chrono::Duration::hours(1);
        let past = now - chrono::Duration::minutes(1);
        // Newest-first: latest 1050 (open), older 1000 (open), oldest 900 (expired).
        let attempts = vec![
            (Some(50), 1050, None, Some(future)),
            (None, 1000, None, Some(future)),
            (None, 900, None, Some(past)),
        ];
        // Older still-open attempt settles (M05 decision).
        let matched = match_any_unexpired_attempt_exact(&attempts, 1000, now).unwrap();
        assert_eq!(matched.1, 1000);
        // Latest exact wins when amounts repeat.
        let dup = vec![
            (Some(50), 1000, None, Some(future)),
            (None, 1000, None, Some(future)),
        ];
        assert_eq!(
            match_any_unexpired_attempt_exact(&dup, 1000, now)
                .unwrap()
                .0,
            Some(50)
        );
        // Expired attempt never settles; overpay never settles.
        assert!(match_any_unexpired_attempt_exact(&attempts, 900, now).is_none());
        assert!(match_any_unexpired_attempt_exact(&attempts, 1100, now).is_none());
        // Legacy rows without expiry are treated as open.
        let legacy = vec![(None, 1000, None, None)];
        assert!(match_any_unexpired_attempt_exact(&legacy, 1000, now).is_some());
    }

    // --- R2: debt-offset credits / clawback gates -------------------------
    #[test]
    fn credit_balance_math_repays_debt_first() {
        assert_eq!(credit_balance_math(100, 500, 300).unwrap(), (100, 200));
        assert_eq!(credit_balance_math(100, 500, 800).unwrap(), (400, 0));
        assert_eq!(credit_balance_math(100, 0, 50).unwrap(), (150, 0));
        assert_eq!(credit_balance_math(100, 500, 0).unwrap(), (100, 500));
        assert_eq!(credit_balance_math(100, 500, -10).unwrap(), (100, 500));
        assert!(credit_balance_math(i64::MAX, 299, 300).is_err());
        assert_eq!(
            credit_balance_math(i64::MAX, 300, 300).unwrap(),
            (i64::MAX, 0)
        );
        assert_eq!(
            credit_balance_math(i64::MAX - 1, 299, 300).unwrap(),
            (i64::MAX, 0)
        );
    }

    #[test]
    fn credit_commission_to_balance_math_repays_both_debts_in_order() {
        // 1000 commission: 600 commission debt, then 300 balance debt,
        // 100 spendable.
        assert_eq!(
            credit_commission_to_balance_math(1000, 600, 300),
            (100, 0, 0)
        );
        assert_eq!(
            credit_commission_to_balance_math(500, 600, 300),
            (0, 100, 300)
        );
        assert_eq!(credit_commission_to_balance_math(500, 0, 300), (200, 0, 0));
        assert_eq!(credit_commission_to_balance_math(500, 0, 0), (500, 0, 0));
    }

    #[test]
    fn clawback_recon_reason_whitelist() {
        assert!(clawback_recon_reason_eligible(
            "gateway_refund:charge.refunded"
        ));
        assert!(clawback_recon_reason_eligible(
            "gateway_dispute:charge.dispute.created"
        ));
        for reason in [
            "duplicate_payment_after_complete",
            "possible_duplicate_after_fallback",
            "amount_mismatch",
            "currency_mismatch",
            "user_mismatch",
            "empty_callback_no",
            "late_payment_after_cancel",
            "open_precheck_failed",
            "open_failed",
            "processing_order_cancelled",
        ] {
            assert!(!clawback_recon_reason_eligible(reason), "{reason}");
        }
    }

    #[test]
    fn validate_refund_amount_bounds() {
        assert!(validate_refund_amount(None, 1000, Some(50)).is_ok());
        assert!(validate_refund_amount(Some(1050), 1000, Some(50)).is_ok());
        assert!(validate_refund_amount(Some(1051), 1000, Some(50)).is_err());
        assert!(validate_refund_amount(Some(0), 1000, None).is_err());
        assert!(validate_refund_amount(Some(-1), 1000, None).is_err());
        assert!(validate_refund_amount(Some(1), 0, None).is_err());
    }

    #[test]
    fn attempt_validation_only_gates_pending() {
        assert!(attempt_validation_applies(Order::STATUS_PENDING));
        for status in [
            Order::STATUS_PROCESSING,
            Order::STATUS_CANCELLED,
            Order::STATUS_COMPLETED,
            Order::STATUS_DISCOUNTED,
            ORDER_STATUS_CLAWED_BACK,
        ] {
            assert!(!attempt_validation_applies(status), "{status}");
        }
    }

    #[test]
    fn empty_callback_recon_key_is_stable_and_scoped() {
        assert_eq!(empty_callback_recon_key(7, 42, 1000), "emptycb-7-42-1000");
        assert_ne!(
            empty_callback_recon_key(7, 42, 1000),
            empty_callback_recon_key(7, 42, 1001)
        );
    }
}
