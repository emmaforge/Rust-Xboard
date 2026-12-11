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
use crate::services::plan::validate_plan_purchase;
use crate::services::traffic_reset::{
    SOURCE_ORDER, add_months_clamped, calculate_next_reset_time, reset_user_traffic_in_tx,
};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const DEFAULT_ORDER_TIMEOUT_SECS: i64 = 7200; // 2 hours (`OrderHandleJob.php`)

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
    Opened { order_id: i64, trade_no: String },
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
    },
}

impl PaidOutcome {
    /// Plain already-processed outcome with no newly-created AU-L2 row
    /// to alert on (exact retries, reverse-direction matches, and the
    /// non-completed terminal-status paths).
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
    },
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
    let existing_id: Option<i64> = sqlx::query_scalar(
        r#"
        SELECT id
        FROM v2_payment_reconciliation
        WHERE order_id = $1 AND payment_id = $2 AND callback_no = $3
        "#,
    )
    .bind(order.id)
    .bind(payment_id)
    .bind(callback_no)
    .fetch_optional(&mut **tx)
    .await?;
    let notes = format!(
        "{reason} for order {} (payment_id={}, callback_no={}, paid_cents={}, expected_cents={}){}",
        order.trade_no, payment_id, callback_no, paid_cents, expected_cents, detail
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
        DO UPDATE SET
            paid_amount = EXCLUDED.paid_amount,
            order_status = EXCLUDED.order_status,
            reason = EXCLUDED.reason,
            notes = EXCLUDED.notes,
            updated_at = EXCLUDED.updated_at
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
    .fetch_one(&mut **tx)
    .await
    .map_err(AppError::from)?;
    Ok((reconciliation_id, existing_id.is_none()))
}

/// Computes invite commission amount in integer cents (`i64`, 分) using zero floats.
pub fn compute_commission_balance(payable_amount: i64, rate_pct: i64) -> i64 {
    if payable_amount <= 0 || rate_pct <= 0 {
        return 0;
    }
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
        let mut tx = self.db.begin().await?;

        // Top-up dispatch FIRST, before any plan lookup: a top-up order has
        // `plan_id = 0` and no plan row, so the plan path below would fail
        // with "订阅不存在". Top-up settlement credits balance only and must
        // never touch plan entitlements. This dispatch also covers the
        // `OrderHandle` job retry path (`open_processing_order_tx` funnels
        // here), so a top-up stuck in PROCESSING completes the same way.
        let Some(order_type): Option<i16> =
            sqlx::query_scalar("SELECT \"type\" FROM v2_order WHERE id = $1")
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };
        if order_type == Order::TYPE_TOPUP {
            // Nothing written in this tx yet; roll it back and let the
            // top-up opener run in its own transaction.
            tx.rollback().await?;
            return self.open_topup_order_inner(order_id, now).await;
        }

        // Read plan_id first so we always acquire row locks in strict global order:
        // `v2_plan -> v2_order -> v2_user` (matching `create_order_tx`, deadlock-free).
        let Some(target_plan_id): Option<i64> =
            sqlx::query_scalar("SELECT plan_id FROM v2_order WHERE id = $1")
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };

        let plan: Plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(target_plan_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "订阅不存在"))?;

        let Some(mut order): Option<Order> =
            sqlx::query_as("SELECT * FROM v2_order WHERE id = $1 FOR UPDATE")
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };

        if order.status != Order::STATUS_PROCESSING {
            tx.commit().await?;
            return Ok(None);
        }

        let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(order.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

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

        if let Some(credit) = order.surplus_credit
            && credit > 0
        {
            user.balance = user.balance.saturating_add(credit);
        }

        if let Some(ref ids) = order.surplus_order_ids
            && !ids.0.is_empty()
        {
            sqlx::query("UPDATE v2_order SET status = $1, updated_at = $2 WHERE id = ANY($3)")
                .bind(Order::STATUS_DISCOUNTED)
                .bind(now)
                .bind(&ids.0)
                .execute(&mut *tx)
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
                u = $2,
                d = $3,
                transfer_enable = $4,
                plan_id = $5,
                group_id = $6,
                expired_at = $7,
                speed_limit = $8,
                device_limit = $9,
                next_reset_at = $10,
                last_reset_at = $11,
                reset_count = $12,
                updated_at = $13
            WHERE id = $14
            "#,
        )
        .bind(user.balance)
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
        tx.commit().await?;
        Ok(Some(order))
    }

    /// Settles a top-up order: credits `total_amount` to the user's balance
    /// and flips the order to COMPLETED — in ONE transaction, so the credit
    /// and the status flip are atomic (never "money credited but order still
    /// pending", never the reverse).
    ///
    /// Idempotency: only a `PROCESSING` order is settled. Any other status
    /// (already `COMPLETED` on a replayed callback / job retry, `CANCELLED`,
    /// missing order) returns `Ok(None)` with no balance change. The guarded
    /// `UPDATE ... WHERE status = PROCESSING` + `rows_affected == 1` check
    /// makes even a race between two concurrent openers safe: exactly one
    /// wins, the other rolls back with an error and never credits twice.
    ///
    /// Explicitly does NOT: look up a plan, parse the period, reset
    /// traffic, or touch `plan_id / group_id / expired_at / transfer_enable /
    /// speed_limit / device_limit`. A top-up changes nothing but the balance.
    async fn open_topup_order_inner(
        &self,
        order_id: i64,
        now: DateTime<Utc>,
    ) -> AppResult<Option<Order>> {
        let mut tx = self.db.begin().await?;

        // Lock order: `v2_order -> v2_user` (consistent with the global
        // lock order used by the plan path).
        let Some(mut order): Option<Order> =
            sqlx::query_as("SELECT * FROM v2_order WHERE id = $1 FOR UPDATE")
                .bind(order_id)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(None);
        };

        if order.status != Order::STATUS_PROCESSING {
            tx.commit().await?;
            return Ok(None);
        }

        // Defensive: only a top-up order may reach this function (the
        // dispatcher guarantees it). If the type ever disagrees, refuse
        // rather than crediting a plan order through the wrong path.
        if order.order_type != Order::TYPE_TOPUP {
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
            .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

        // Credit exactly `total_amount` (the top-up amount). The gateway
        // handling fee is NOT credited: the user paid `total + handling`,
        // the fee belongs to the gateway.
        // `saturating_add` clamps at `i64::MAX` instead of wrapping.
        user.balance = user.balance.saturating_add(order.total_amount);

        sqlx::query("UPDATE v2_user SET balance = $1, updated_at = $2 WHERE id = $3")
            .bind(user.balance)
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
        tx.commit().await?;
        Ok(Some(order))
    }
}

impl OrderStore for PgOrderStore {
    fn create_order_tx(
        &self,
        user_id: i64,
        req: OrderSaveRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;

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

            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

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
                sqlx::query_scalar(
                    r#"
                    SELECT (
                        (
                            SELECT COUNT(*)::bigint
                            FROM v2_user u
                            WHERE u.plan_id = $1
                              AND (u.expired_at IS NULL OR u.expired_at >= $2)
                        ) + (
                            SELECT COUNT(DISTINCT o.user_id)::bigint
                            FROM v2_order o
                            WHERE o.plan_id = $1
                              AND o.status IN (0, 1)
                              AND NOT EXISTS (
                                  SELECT 1 FROM v2_user u2
                                  WHERE u2.id = o.user_id
                                    AND u2.plan_id = $1
                                    AND (u2.expired_at IS NULL OR u2.expired_at >= $2)
                              )
                        )
                    )::bigint
                    "#,
                )
                .bind(plan.id)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?
            } else {
                0
            };

            let (period, base_amount) =
                validate_plan_purchase(&plan, &user, &req.period, active_user_count, now)?;

            // Validate & decrement coupon inside the same transaction
            let mut coupon_id: Option<i64> = None;
            if let Some(ref coupon) = locked_coupon {
                let user_used: i64 = if coupon.limit_use_with_user.is_some() {
                    sqlx::query_scalar(
                        r#"
                        SELECT COUNT(*)::bigint
                        FROM v2_order
                        WHERE coupon_id = $1
                          AND user_id = $2
                          AND status NOT IN (0, 2)
                        "#,
                    )
                    .bind(coupon.id)
                    .bind(user.id)
                    .fetch_one(&mut *tx)
                    .await?
                } else {
                    0
                };

                validate_coupon_rules(
                    coupon,
                    Some(plan.id),
                    Some(period.as_key()),
                    user_used,
                    now,
                )?;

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
                            ORDER BY id ASC
                            "#,
                        )
                        .bind(user.id)
                        .bind(Order::STATUS_COMPLETED)
                        .fetch_all(&mut *tx)
                        .await?;

                        let current_plan_bytes = if let Some(curr_pid) = user.plan_id {
                            let cp: Option<i64> = sqlx::query_scalar(
                                "SELECT transfer_enable FROM v2_plan WHERE id = $1",
                            )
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
                    }
                    if !ids.is_empty() {
                        surplus_order_ids = Some(ids);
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
                let inviter: Option<(i16, Option<i32>)> = sqlx::query_as(
                    "SELECT commission_type, commission_rate FROM v2_user WHERE id = $1",
                )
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
                                    WHERE user_id = $1 AND status NOT IN (0, 2)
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
                    paid_at, created_at, updated_at
                )
                VALUES (
                    $1, $2, $3, $4, NULL,
                    $5, $6, $7, NULL,
                    $8, NULL, $9,
                    $10, $11, $12,
                    $13, $14, 0,
                    $15, NULL,
                    NULL, $16, $16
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
            .fetch_one(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(order)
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

            // Lock order: `v2_user` only (no plan/coupon involved).
            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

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
            let mut tx = self.db.begin().await?;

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

            // Audit pass I, I-L4 (explicit decision, do not "fix" by
            // charging the fee here): a ¥0 order settles free and never
            // reaches `compute_handling_amount`, so a fixed handling fee
            // configured on the channel is NOT collected on free checkout.
            // ¥0 orders are fee-exempt by design — charging a fee on a
            // zero-price order would make a free plan cost money, and the
            // free path has no gateway payment to collect it through.
            if order.total_amount == 0 {
                tx.commit().await?;
                return Ok(CheckoutPrepareResult::FreeCompleted);
            }

            let payment = payment
                .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;

            let handling_amount = compute_handling_amount(
                order.total_amount,
                payment.handling_fee_fixed,
                payment.handling_fee_percent_bps,
            );
            let payable_total_amount = order
                .total_amount
                .saturating_add(handling_amount.unwrap_or(0));

            // Preserve an immutable snapshot of this checkout attempt's channel & amount so that
            // re-checking out on another channel or disabling the channel later never invalidates
            // callbacks from already-issued payment pages. The currency is
            // snapshotted alongside (B-L-1) for the same reason: live channel
            // config may change between checkout and callback.
            sqlx::query(
                r#"
                INSERT INTO v2_order_payment_attempt (
                    order_id, trade_no, payment_id, payment_method, payment_uuid,
                    total_amount, handling_amount, payable_amount, currency, created_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NOW())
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
            .execute(&mut *tx)
            .await?;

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

            Ok(CheckoutPrepareResult::RequiresGateway {
                order: Box::new(order),
                payable_total_amount,
            })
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
            let mut tx = self.db.begin().await?;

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
                let expected_cents = order
                    .total_amount
                    .saturating_add(order.handling_amount.unwrap_or(0));
                let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                let (reconciliation_id, _inserted) = insert_mismatch_reconciliation(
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
                tx.commit().await?;
                return Ok(PaidOutcome::AmountMismatchRecorded {
                    order_id: order.id,
                    trade_no: order.trade_no,
                    reconciliation_id,
                    paid_amount_cents: paid_cents,
                    expected_amount_cents: expected_cents,
                    reason: "user_mismatch".to_string(),
                });
            }

            // C2 + Payment Attempt Snapshots: When settling from a verified gateway callback,
            // validate channel identity & expected payable amount against recorded checkout attempt
            // snapshots (falling back to `order.payment_id` for pre-migration in-flight orders).
            let mut settled_handling_amount: Option<Option<i64>> = None;
            if let Some(verified_pid) = verified_payment_id {
                let attempts: Vec<(Option<i64>, i64, Option<String>)> = sqlx::query_as(
                    r#"
                    SELECT handling_amount, payable_amount, currency
                    FROM v2_order_payment_attempt
                    WHERE order_id = $1 AND payment_id = $2
                    ORDER BY created_at DESC, id DESC
                    "#,
                )
                .bind(order.id)
                .bind(verified_pid)
                .fetch_all(&mut *tx)
                .await?;

                if !attempts.is_empty() {
                    if let Some(paid_cents) = paid_amount_cents {
                        // L-3: settlement matches ONLY the latest checkout
                        // attempt, by exact amount. The old `>=` fallback let
                        // an over-paid callback — or one for a superseded
                        // same-channel attempt — settle against any earlier
                        // attempt's snapshot (handling/currency included).
                        let matched = match_latest_attempt_exact(&attempts, paid_cents);
                        let Some((attempt_handling, attempt_payable, attempt_currency)) = matched
                        else {
                            // Audit pass 2 H-1 / pass 3 P-1: record the mismatch
                            // durably instead of rolling back with nothing to show
                            // for money the gateway already took.
                            let expected_cents = attempts[0].1;
                            let trimmed = callback_no.trim();
                            let recon_cb = if trimmed.is_empty() {
                                format!("mismatch-{verified_pid}-{}-{paid_cents}", order.id)
                            } else {
                                trimmed.to_string()
                            };
                            let (reconciliation_id, _inserted) = insert_mismatch_reconciliation(
                                &mut tx,
                                &order,
                                verified_pid,
                                &recon_cb,
                                paid_cents,
                                expected_cents,
                                "amount_mismatch",
                                "",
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
                                reason: "amount_mismatch".to_string(),
                            });
                        };
                        // B-L-1: the callback currency must match the currency
                        // snapshotted at checkout time for the matched attempt.
                        // A missing currency on either side skips the check
                        // (that gateway declares none); see `currency_matches`.
                        if !currency_matches(
                            attempt_currency.as_deref(),
                            verified_currency.as_deref(),
                        ) {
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
                            let (reconciliation_id, _inserted) = insert_mismatch_reconciliation(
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
                            tx.commit().await?;
                            return Ok(PaidOutcome::AmountMismatchRecorded {
                                order_id: order.id,
                                trade_no: order.trade_no,
                                reconciliation_id,
                                paid_amount_cents: paid_cents,
                                expected_amount_cents: expected_cents,
                                reason: "currency_mismatch".to_string(),
                            });
                        }
                        settled_handling_amount = Some(*attempt_handling);
                    } else {
                        settled_handling_amount = Some(attempts[0].0);
                    }
                } else {
                    // No attempt snapshot exists: pre-migration in-flight order
                    // only (the migration backfills snapshots for pending /
                    // processing orders, and pending orders time out after 2 h).
                    // The amount check below still applies; the currency cannot
                    // be verified against checkout time here, so no currency
                    // comparison is possible on this path.
                    match order.payment_id {
                        Some(bound_pid) if bound_pid == verified_pid => {
                            if let Some(paid_cents) = paid_amount_cents {
                                let expected = order
                                    .total_amount
                                    .saturating_add(order.handling_amount.unwrap_or(0));
                                // Pass 3 P-5: exact equality, same as the snapshot
                                // path — the old `<` check let over-payments settle
                                // here while the snapshot path rejected them.
                                if paid_cents != expected {
                                    let trimmed = callback_no.trim();
                                    let recon_cb = if trimmed.is_empty() {
                                        format!("mismatch-{verified_pid}-{}-{paid_cents}", order.id)
                                    } else {
                                        trimmed.to_string()
                                    };
                                    let (reconciliation_id, _inserted) = insert_mismatch_reconciliation(
                                        &mut tx,
                                        &order,
                                        verified_pid,
                                        &recon_cb,
                                        paid_cents,
                                        expected,
                                        "amount_mismatch",
                                        "; no checkout attempt snapshot (pre-migration in-flight order)",
                                        now,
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
                                    });
                                }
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
            } else if let Some(paid_cents) = paid_amount_cents {
                let expected = order
                    .total_amount
                    .saturating_add(order.handling_amount.unwrap_or(0));
                // Pass 3 P-5: exact equality, same as the snapshot path.
                if paid_cents != expected {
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
                        let (reconciliation_id, _inserted) = insert_mismatch_reconciliation(
                            &mut tx,
                            &order,
                            bound_pid,
                            &recon_cb,
                            paid_cents,
                            expected,
                            "amount_mismatch",
                            "; no verified payment channel on this settlement",
                            now,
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
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(400, 400, "Payment amount mismatch"));
                }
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
                    tx.commit().await?;
                    if let Some(opened) = self.open_order_inner(order_id, &policy, now).await? {
                        return Ok(PaidOutcome::Opened {
                            order_id: opened.id,
                            trade_no: opened.trade_no,
                        });
                    }
                    return Ok(PaidOutcome::already_processed(Order::STATUS_COMPLETED));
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
                        let notes = format!(
                            "Verified gateway callback received for cancelled order {} (payment_id={}, callback_no={}, paid_cents={})",
                            order.trade_no, vpid, recon_cb, paid_cents
                        );
                        let reconciliation_id: i64 = sqlx::query_scalar(
                            r#"
                            INSERT INTO v2_payment_reconciliation (
                                order_id, trade_no, user_id, payment_id, callback_no,
                                paid_amount, order_status, reason, status, notes, created_at, updated_at
                            )
                            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_refund', $9, $10, $10)
                            ON CONFLICT (order_id, payment_id, callback_no)
                            -- R2-L1 (same rule as R-L5 above): a repeat
                            -- callback with a DIFFERENT amount is new
                            -- information — refresh the money fields
                            -- instead of silently keeping the first amount.
                            DO UPDATE SET
                                paid_amount = EXCLUDED.paid_amount,
                                order_status = EXCLUDED.order_status,
                                reason = EXCLUDED.reason,
                                notes = EXCLUDED.notes,
                                updated_at = EXCLUDED.updated_at
                            RETURNING id
                            "#,
                        )
                        .bind(order.id)
                        .bind(&order.trade_no)
                        .bind(order.user_id)
                        .bind(vpid)
                        .bind(&recon_cb)
                        .bind(paid_cents)
                        .bind(status)
                        .bind(reason)
                        .bind(&notes)
                        .bind(now)
                        .fetch_one(&mut *tx)
                        .await?;
                        tx.commit().await?;
                        return Ok(PaidOutcome::LatePaymentRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid_cents,
                            reason: reason.to_string(),
                        });
                    }
                    tx.rollback().await?;
                    return Err(AppError::business(409, 409, "Order has been cancelled"));
                }

                // Completed/Discounted orders: idempotently accept retries of the SAME payment,
                // but record a reconciliation/refund ticket if a DIFFERENT verified payment arrived
                // (e.g., user paid on two open checkout tabs/channels).
                if matches!(status, Order::STATUS_COMPLETED | Order::STATUS_DISCOUNTED) {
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
                            let notes = format!(
                                "Distinct verified gateway payment received for already-completed order {} (settled payment_id={:?}, callback_no={:?}; incoming payment_id={}, callback_no={}, paid_cents={})",
                                order.trade_no,
                                order.payment_id,
                                order.callback_no,
                                vpid,
                                recon_cb,
                                paid_cents
                            );
                            let reconciliation_id: i64 = sqlx::query_scalar(
                                r#"
                                INSERT INTO v2_payment_reconciliation (
                                    order_id, trade_no, user_id, payment_id, callback_no,
                                    paid_amount, order_status, reason, status, notes, created_at, updated_at
                                )
                                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending_refund', $9, $10, $10)
                                ON CONFLICT (order_id, payment_id, callback_no)
                                -- R2-L1 (same rule as R-L5): refresh the
                                -- money fields on a repeat callback with a
                                -- different amount instead of keeping the
                                -- first amount silently.
                                DO UPDATE SET
                                    paid_amount = EXCLUDED.paid_amount,
                                    order_status = EXCLUDED.order_status,
                                    reason = EXCLUDED.reason,
                                    notes = EXCLUDED.notes,
                                    updated_at = EXCLUDED.updated_at
                                RETURNING id
                                "#,
                            )
                            .bind(order.id)
                            .bind(&order.trade_no)
                            .bind(order.user_id)
                            .bind(vpid)
                            .bind(&recon_cb)
                            .bind(paid_cents)
                            .bind(status)
                            .bind(reason)
                            .bind(&notes)
                            .bind(now)
                            .fetch_one(&mut *tx)
                            .await?;
                            tx.commit().await?;
                            return Ok(PaidOutcome::LatePaymentRecorded {
                                order_id: order.id,
                                trade_no: order.trade_no,
                                reconciliation_id,
                                paid_amount_cents: paid_cents,
                                reason: reason.to_string(),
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
                            let expected_cents = order
                                .total_amount
                                .saturating_add(order.handling_amount.unwrap_or(0));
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
                    tx.commit().await?;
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
                Ok(PaidOutcome::Opened {
                    order_id: opened.id,
                    trade_no: opened.trade_no,
                })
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
                    "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL",
                )
                .bind(cid)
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
                sqlx::query(
                    "UPDATE v2_user SET balance = balance + $1, updated_at = NOW() WHERE id = $2",
                )
                .bind(refund)
                .bind(order.user_id)
                .execute(&mut *tx)
                .await?;
            }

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
                let bulk_cancelled: Vec<String> = sqlx::query_scalar(
                    r#"
                    WITH cancelled AS (
                        UPDATE v2_order
                        SET status = 2, updated_at = NOW()
                        WHERE id = ANY($1)
                          AND status = 0
                          AND COALESCE(balance_amount, 0) = 0
                        RETURNING trade_no, coupon_id
                    ),
                    restored AS (
                        UPDATE v2_coupon c
                        SET limit_use = c.limit_use + agg.cnt,
                            updated_at = NOW()
                        FROM (
                            SELECT coupon_id, COUNT(*)::integer AS cnt
                            FROM cancelled
                            WHERE coupon_id IS NOT NULL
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
                                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status NOT IN (0, 2))",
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
            .prepare_checkout_tx(user_id, trade_no.to_string(), payment.clone(), currency)
            .await?
        {
            CheckoutPrepareResult::FreeCompleted => {
                self.mark_paid_and_open_unverified(trade_no, trade_no, "free_checkout_zero_amount")
                    .await?;
                Ok(PaymentPayResult {
                    pay_type: -1,
                    data: json!(true),
                })
            }
            CheckoutPrepareResult::RequiresGateway {
                order,
                payable_total_amount,
            } => {
                let pay_cfg = payment.ok_or_else(|| {
                    AppError::business(400, 400, "Payment method is not available")
                })?;
                self.payment
                    .pay(
                        &pay_cfg,
                        &order.trade_no,
                        payable_total_amount,
                        order.user_id,
                        request_host_origin,
                    )
                    .await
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
}
