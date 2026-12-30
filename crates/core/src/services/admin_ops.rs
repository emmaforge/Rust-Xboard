use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use crate::db::pg_kv_set_nx;
use crate::error::{AppError, AppResult};
use crate::models::{Order, Plan, PlanPeriod, Ticket, TicketMessage, User};
use crate::redis_pool::RuntimeRedisCache;
use crate::security::frontend_url;
use crate::services::mail::{MailService, SendMailRequest};
use crate::services::plan::validate_plan_purchase;
use crate::services::random_hex_32;
use crate::services::telegram::TelegramTicketReplier;
use crate::services::traffic_reset::{
    SOURCE_ORDER, add_months_clamped, calculate_next_reset_time, reset_user_traffic_in_tx,
};
use crate::services::traffic_reset_admin::TrafficResetService;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const COMMISSION_STATUS_PENDING: i16 = 0;
pub const COMMISSION_STATUS_ISSUING: i16 = 1;
pub const COMMISSION_STATUS_VALID: i16 = 2;
pub const COMMISSION_STATUS_INVALID: i16 = 3;

/// Validates legal admin state transitions for `v2_order.commission_status`.
///
/// Rules:
/// - Only targets `0` (pending), `1` (issuing/approved), and `3` (invalid/rejected) are allowed
///   via admin action; `2` (valid/settled) is reserved exclusively for the settlement transaction.
/// - Once an order has reached `2` (valid/settled), has non-zero `actual_commission_balance`, or
///   already has any `v2_commission_log` row, its commission state is terminal and immutable.
/// - Approving (`0 -> 1`) is restricted to `COMPLETED` orders with an inviter and positive
///   `commission_balance`.
pub fn validate_admin_commission_transition(
    order: &Order,
    target_status: i16,
    has_existing_commission_log: bool,
    has_clawback: bool,
) -> AppResult<()> {
    // Round-8 A8-P2-1 (upgraded P1): a clawed-back order's unpaid
    // commission must never be restored/approved for re-payout.
    // COMPLETED clawback sets status=5 (blocked below), but
    // DISCOUNTED clawback keeps status=4, so without this check an
    // admin could INVALID -> PENDING -> ISSUING -> settle and pay
    // commission on a refunded order.
    if has_clawback
        && matches!(
            target_status,
            COMMISSION_STATUS_PENDING | COMMISSION_STATUS_ISSUING
        )
    {
        return Err(AppError::business(
            409,
            409,
            "该订单已执行退款回收（clawback），佣金不可恢复或批准发放",
        ));
    }
    if !matches!(
        target_status,
        COMMISSION_STATUS_PENDING | COMMISSION_STATUS_ISSUING | COMMISSION_STATUS_INVALID
    ) {
        return Err(AppError::validation(
            "非法的目标佣金状态（仅支持 0=待确认、1=发放中、3=已驳回）",
        ));
    }

    if order.commission_status == COMMISSION_STATUS_VALID
        || has_existing_commission_log
        || order.actual_commission_balance.unwrap_or(0) > 0
    {
        return Err(AppError::business(
            409,
            409,
            "该订单佣金已发放，不可重复修改状态",
        ));
    }

    match (order.commission_status, target_status) {
        (COMMISSION_STATUS_PENDING, COMMISSION_STATUS_ISSUING) => {
            // Round-6 V3 拍板: DISCOUNTED orders pay commission
            // normally (not suspended forever).
            if !matches!(
                order.status,
                Order::STATUS_COMPLETED | Order::STATUS_DISCOUNTED
            ) {
                return Err(AppError::business(400, 400, "仅已完成订单可批准佣金发放"));
            }
            if order.invite_user_id.is_none() || order.commission_balance <= 0 {
                return Err(AppError::business(
                    400,
                    400,
                    "该订单无有效邀请返佣金额，无法批准发放",
                ));
            }
            Ok(())
        }
        (COMMISSION_STATUS_PENDING, COMMISSION_STATUS_INVALID)
        | (COMMISSION_STATUS_ISSUING, COMMISSION_STATUS_INVALID) => Ok(()),
        (COMMISSION_STATUS_INVALID, COMMISSION_STATUS_PENDING) => {
            if !matches!(
                order.status,
                Order::STATUS_COMPLETED | Order::STATUS_DISCOUNTED
            ) {
                return Err(AppError::business(
                    400,
                    400,
                    "仅已完成订单可恢复待确认佣金状态",
                ));
            }
            Ok(())
        }
        _ => Err(AppError::business(409, 409, "非法的佣金状态流转")),
    }
}

pub const TICKET_STATUS_OPEN: i16 = 0;
pub const TICKET_STATUS_CLOSED: i16 = 1;
pub const TICKET_REPLY_WAITING: i16 = 0;
pub const TICKET_REPLY_REPLIED: i16 = 1;

pub fn period_months(period: PlanPeriod) -> Option<u32> {
    match period {
        PlanPeriod::Monthly => Some(1),
        PlanPeriod::Quarterly => Some(3),
        PlanPeriod::HalfYearly => Some(6),
        PlanPeriod::Yearly => Some(12),
        PlanPeriod::TwoYearly => Some(24),
        PlanPeriod::ThreeYearly => Some(36),
        PlanPeriod::Onetime | PlanPeriod::ResetTraffic => None,
    }
}

pub fn compute_percentage_cents(amount_cents: i64, percent: i64) -> i64 {
    if amount_cents <= 0 || percent <= 0 {
        return 0;
    }
    let scaled = (i128::from(amount_cents) * i128::from(percent)) / 100;
    i64::try_from(scaled).unwrap_or(i64::MAX)
}

/// Audit #15: normalize commission distribution levels so their sum never
/// exceeds 100 — total payout can never exceed `commission_balance`, even
/// when stored levels predate the save-time validation (or were written
/// directly). Integer math, floored per level: the normalized sum is always
/// <= 100 (e.g. `[60, 60, 60]` -> `[33, 33, 33]`). Negative levels clamp
/// to 0; levels summing to <= 100 pass through unchanged.
pub fn normalize_commission_levels(levels: &[i64]) -> Vec<i64> {
    let clamped: Vec<i64> = levels.iter().map(|l| (*l).max(0)).collect();
    let total: i64 = clamped.iter().sum();
    if total <= 100 {
        return clamped;
    }
    clamped
        .iter()
        .map(|l| l.saturating_mul(100) / total)
        .collect()
}

pub fn to_legacy_period(period: &str) -> &'static str {
    match PlanPeriod::parse_flexible(period) {
        Some(PlanPeriod::Monthly) => "month_price",
        Some(PlanPeriod::Quarterly) => "quarter_price",
        Some(PlanPeriod::HalfYearly) => "half_year_price",
        Some(PlanPeriod::Yearly) => "year_price",
        Some(PlanPeriod::TwoYearly) => "two_year_price",
        Some(PlanPeriod::ThreeYearly) => "three_year_price",
        Some(PlanPeriod::Onetime) => "onetime_price",
        Some(PlanPeriod::ResetTraffic) => "reset_price",
        None => "month_price",
    }
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct AdminOrderAssignRequest {
    pub email: String,
    pub plan_id: i64,
    pub period: String,
    pub total_amount: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewAssignedOrder {
    pub invite_user_id: Option<i64>,
    pub user_id: i64,
    pub plan_id: i64,
    pub order_type: i16,
    pub period: String,
    pub trade_no: String,
    pub total_amount: i64,
    pub commission_balance: i64,
}

/// Round-17 A17-P2-2 (`round17_assign_user_lock`): outcome of
/// the locked assign insert.
#[derive(Debug, Clone)]
pub enum AssignedOrderInsertRound17 {
    Created(Box<Order>),
    IncompleteExists,
    UserBanned,
    UserMissing,
    // Round-18 A18-P2-1/2: plan deleted between the fast-path
    // precheck and the locked revalidation.
    PlanMissing,
}

/// Round-18 A18-P2-1/2 (`round18_assign_plan_lock`): inputs
/// for the fully-locked assign. Settings-derived commission
/// policy is snapshotted by the service (same shape as
/// `create_order_tx`'s policy); everything DB-backed --
/// plan/user rows, capacity count, purchase validation,
/// order type, ONETIME commission eligibility -- is
/// re-read/recomputed inside the plan -> user lock road.
#[derive(Debug, Clone)]
pub struct AssignOrderLockedRound18 {
    pub user_id: i64,
    pub plan_id: i64,
    pub period: String,
    pub total_amount: i64,
    pub trade_no: String,
    pub commission_first_time_enable: bool,
    pub invite_commission_pct: i64,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrderCheckReport {
    pub cancelled_timeout: usize,
    pub opened_processing: usize,
    pub errors: usize,
    /// PROCESSING orders dead-lettered this round: paid >30min ago, opening
    /// still failing, now recorded in `v2_payment_reconciliation`
    /// (audit pass 2 M-1 / pass 3 P-3).
    pub dead_lettered_processing: usize,
}

/// Audit pass 2 M-1 / pass 3 P-3: a paid order stuck in PROCESSING whose
/// `paid_at` (fallback `created_at`) is older than this is dead-lettered
/// to `v2_payment_reconciliation` instead of being retried forever.
pub const PROCESSING_DEAD_LETTER_AFTER_HOURS: i64 = 6;
/// M04: shortened dead-letter — a paid order that still cannot open
/// after 30 minutes is recorded pending-refund + admin-alerted instead
/// of blocking the user for 6 hours. The 1-minute open retry continues
/// regardless; this only controls when the durable alert row appears.
pub const PROCESSING_DEAD_LETTER_AFTER_MINUTES: i64 = 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CommissionSettlementReport {
    pub auto_checked_orders: u64,
    pub settled_orders: usize,
    pub total_payout_cents: i64,
    pub errors: usize,
}

#[derive(Debug, Clone)]
pub struct CommissionPayoutEntry {
    pub inviter_id: i64,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct AdminOrderOpenPolicy {
    pub system_reset_method: i16,
    pub new_order_event_id: i64,
    pub renew_order_event_id: i64,
    pub change_order_event_id: i64,
}

pub trait AdminOpsStore: Send + Sync {
    // --- Orders & Commissions ---
    fn find_order_by_trade_no(&self, trade_no: &str) -> BoxFuture<'_, AppResult<Option<Order>>>;
    fn find_user_by_email(&self, normalized_email: &str) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_users_by_ids(&self, user_ids: &[i64]) -> BoxFuture<'_, AppResult<HashMap<i64, User>>> {
        let ids = user_ids.to_vec();
        Box::pin(async move {
            let mut out = HashMap::with_capacity(ids.len());
            for uid in ids {
                if let Some(u) = self.find_user_by_id(uid).await? {
                    out.insert(uid, u);
                }
            }
            Ok(out)
        })
    }
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;
    /// Audit #27: active-user count for a plan, same definition as the
    /// checkout path in `create_order_tx` — holders with an active
    /// subscription plus distinct users with a pending/processing order
    /// for the plan. Used by `assign_order` for the capacity check in
    /// `validate_plan_purchase`. The default impl returns 0 so
    /// in-memory/test stores keep compiling; the Postgres store overrides it.
    fn count_active_plan_users(&self, plan_id: i64) -> BoxFuture<'_, AppResult<i64>> {
        let _ = plan_id;
        Box::pin(async { Ok(0) })
    }
    fn has_incomplete_order(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn has_valid_paid_order(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn insert_assigned_order(&self, spec: &NewAssignedOrder) -> BoxFuture<'_, AppResult<Order>>;

    /// Round-17 A17-P2-2 (`round17_assign_user_lock`): insert
    /// an assigned order under the user row lock, rechecking
    /// the one-incomplete-order rule (and banned) inside the
    /// lock -- the same user row `create_order_tx` locks, so
    /// admin assign and user checkout (or two admins) cannot
    /// both pass the check and land two pending orders. The
    /// default impl is the old check-then-insert for
    /// in-memory/test stores; the Postgres store overrides it
    /// with a real transaction. No new migration (lock road
    /// preferred over a partial unique index).
    fn insert_assigned_order_locked_round17(
        &self,
        spec: &NewAssignedOrder,
    ) -> BoxFuture<'_, AppResult<AssignedOrderInsertRound17>> {
        let spec = spec.clone();
        Box::pin(async move {
            if self.has_incomplete_order(spec.user_id).await? {
                return Ok(AssignedOrderInsertRound17::IncompleteExists);
            }
            Ok(AssignedOrderInsertRound17::Created(Box::new(
                self.insert_assigned_order(&spec).await?,
            )))
        })
    }

    /// Round-18 A18-P2-1/2: assign under the global
    /// plan -> user lock order with all validation inside
    /// the lock road. Default (in-memory/test stores) falls
    /// back to the round-17 locked insert with the
    /// service-precomputed spec; Postgres overrides with a
    /// real transaction that revalidates.
    fn assign_order_locked_round18(
        &self,
        _req: &AssignOrderLockedRound18,
        precomputed: &NewAssignedOrder,
    ) -> BoxFuture<'_, AppResult<AssignedOrderInsertRound17>> {
        let spec = precomputed.clone();
        Box::pin(async move { self.insert_assigned_order_locked_round17(&spec).await })
    }

    fn mark_order_processing_tx(
        &self,
        trade_no: &str,
        callback_no: Option<&str>,
        manual_paid: bool,
        paid_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>>;

    // Opens a PROCESSING order: plan orders activate the subscription,
    // top-up orders (`type = 5`, `plan_id = 0`) only credit the balance.
    // The `Plan` is `None` for top-up orders (there is no plan to open).
    #[allow(clippy::type_complexity)]
    fn open_order_tx(
        &self,
        trade_no: &str,
        now: DateTime<Utc>,
        policy: AdminOrderOpenPolicy,
    ) -> BoxFuture<'_, AppResult<Option<(Order, User, Option<Plan>)>>>;

    fn cancel_order_tx(&self, trade_no: &str) -> BoxFuture<'_, AppResult<bool>>;

    /// Audit pass 2 M-1 / pass 3 P-3: record a stuck PROCESSING order in
    /// `v2_payment_reconciliation` (`reason=open_failed`,
    /// `callback_no=open-failed-{order_id}`, `status=pending_refund`) so a
    /// paid order that can never open has a durable refund item. Returns
    /// `Some(id)` only on the first insert (`ON CONFLICT DO NOTHING` —
    /// repeat sweeps do not duplicate the row); `None` when the order has
    /// no bound payment channel to attribute the row to, or the row already
    /// exists. The default impl is a no-op so in-memory/test stores keep
    /// compiling; the Postgres store overrides it.
    fn record_processing_open_failure(
        &self,
        order: &Order,
        error: &str,
    ) -> BoxFuture<'_, AppResult<Option<i64>>> {
        let _ = (order, error);
        Box::pin(async { Ok(None) })
    }

    /// Audit pass 2 M-1 / pass 3 P-3: cancel a PROCESSING (paid) order as a
    /// terminal refund exit — refunds `balance_amount`, restores a limited
    /// coupon, sets CANCELLED, and inserts a reconciliation row when the
    /// order has a bound payment channel. The default impl declines so
    /// in-memory/test stores keep compiling; the Postgres store overrides it.
    fn cancel_processing_order_tx(&self, trade_no: &str) -> BoxFuture<'_, AppResult<bool>> {
        let _ = trade_no;
        Box::pin(async { Ok(false) })
    }
    fn list_open_or_pending_orders(&self, limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>>;
    /// Lists only orders that actually need action right now: `status = 1` (processing)
    /// or `status = 0` with `created_at <= pending_cutoff` (expired pending), preventing
    /// fresh pending orders from starving the batch budget.
    fn list_actionable_orders(
        &self,
        pending_cutoff: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        Box::pin(async move {
            let orders = self.list_open_or_pending_orders(limit).await?;
            Ok(orders
                .into_iter()
                .filter(|o| {
                    o.status == Order::STATUS_PROCESSING
                        || (o.status == Order::STATUS_PENDING && o.created_at <= pending_cutoff)
                })
                .collect())
        })
    }
    fn promote_due_commissions(&self, cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>>;
    fn list_issuing_commission_orders(&self, limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>>;
    /// Round-8 A8-P2-2: bump updated_at after a failed settle so
    /// the order rotates to the back of the issuing queue.
    fn touch_commission_order(&self, order_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let _ = order_id;
        Box::pin(async { Ok(()) })
    }

    fn settle_single_order_commission_tx(
        &self,
        order_id: i64,
        payouts: &[CommissionPayoutEntry],
        credit_to_balance: bool,
    ) -> BoxFuture<'_, AppResult<i64>>;

    // --- Admin Tickets ---
    fn find_ticket(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<Option<Ticket>>>;
    fn add_ticket_reply_tx(
        &self,
        ticket_id: i64,
        replier_user_id: i64,
        message: &str,
        images: Vec<String>,
        is_admin_reply: bool,
    ) -> BoxFuture<'_, AppResult<(Ticket, TicketMessage)>>;
    fn close_ticket_admin(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn close_stale_replied_tickets(&self, cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>>;
    fn acquire_ticket_email_throttle(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>>;
}

/// R2/P0-3: pre-open entitlement snapshot, identical shape to the
/// gateway path in `order.rs` (refresh on conflict: a re-open captures
/// the state immediately before THIS open).
async fn insert_open_snapshot_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_id: i64,
    user: &User,
    now: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(
        r#"
        INSERT INTO v2_order_open_snapshot (
            order_id, user_id, plan_id, group_id, expired_at,
            transfer_enable, u, d, speed_limit, device_limit,
            next_reset_at, balance, created_at
        )
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
        ON CONFLICT (order_id) DO UPDATE SET
            user_id = EXCLUDED.user_id, plan_id = EXCLUDED.plan_id,
            group_id = EXCLUDED.group_id, expired_at = EXCLUDED.expired_at,
            transfer_enable = EXCLUDED.transfer_enable, u = EXCLUDED.u,
            d = EXCLUDED.d, speed_limit = EXCLUDED.speed_limit,
            device_limit = EXCLUDED.device_limit,
            next_reset_at = EXCLUDED.next_reset_at,
            balance = EXCLUDED.balance, created_at = EXCLUDED.created_at
        "#,
    )
    .bind(order_id)
    .bind(user.id)
    .bind(user.plan_id)
    .bind(user.group_id)
    .bind(user.expired_at)
    .bind(user.transfer_enable)
    .bind(user.u)
    .bind(user.d)
    .bind(user.speed_limit)
    .bind(user.device_limit)
    .bind(user.next_reset_at)
    .bind(user.balance)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Round-12 A12-P2-1: a pending dead-letter (`open_failed`) row is
/// an obligation only while the order is stuck PROCESSING. Once the
/// order opens or is cancelled, close it in the same transaction so
/// it cannot double-count against the cancel row / a live order.
pub(crate) async fn close_open_failed_recon_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_id: i64,
    note: &str,
) -> AppResult<()> {
    // Round-14 A14-P2-3: structured terminal status
    // 'superseded' (was status='confirmed' + a notes substring
    // the ledger had to sniff -- forgeable via callback_no and
    // count/sum disagreed). Notes keep the human explanation.
    sqlx::query(
        "UPDATE v2_payment_reconciliation \
         SET status = 'superseded', \
             notes = COALESCE(notes, '') || $2, updated_at = NOW() \
         WHERE order_id = $1 AND reason = 'open_failed' \
           AND status = 'pending_refund'",
    )
    .bind(order_id)
    .bind(format!(" [superseded: {note}]"))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Round-16 A16-P2-1 (`round16_close_terminal_guard`): close
/// open_failed ONLY when the order is terminal or a clawback
/// row exists. Pending/processing orders keep their obligation
/// (closing there was the round-13 mis-close). Used by the
/// early-callback, gateway-registration and admin-registration
/// paths that run before/outside the status branch.
/// Round-17 A17-P2-1 (`round17_close_unknown_status`):
/// terminal means "not pending and not processing" -- the
/// same口径 as the open/callback terminal branches. The old
/// 2..=5 set leaked imported dirty rows with unknown status
/// (6/-1; no DB CHECK on order status): early paths left the
/// phantom open_failed double-counting while the terminal
/// branches closed it.
pub(crate) async fn close_open_failed_if_terminal_round16(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_id: i64,
    order_status: i16,
    note: &str,
) -> AppResult<()> {
    if !matches!(order_status, 0 | 1) {
        return close_open_failed_recon_tx(tx, order_id, note).await;
    }
    let clawed: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_order_clawback WHERE order_id = $1)")
            .bind(order_id)
            .fetch_one(&mut **tx)
            .await?;
    if clawed {
        return close_open_failed_recon_tx(tx, order_id, note).await;
    }
    Ok(())
}

/// Round-15 A15-P2-1 (`round15_close_terminal_paths`): batch
/// form for surplus source orders flipping completed ->
/// discounted; their imported open_failed rows close too.
pub(crate) async fn close_open_failed_recon_many_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    order_ids: &[i64],
    note: &str,
) -> AppResult<()> {
    if order_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE v2_payment_reconciliation \
         SET status = 'superseded', \
             notes = COALESCE(notes, '') || $2, updated_at = NOW() \
         WHERE order_id = ANY($1) AND reason = 'open_failed' \
           AND status = 'pending_refund'",
    )
    .bind(order_ids)
    .bind(format!(" [superseded: {note}]"))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Round-12 A12-P2-2: next reconciliation round suffix from the
/// MAXIMUM existing `:rN` suffix (+1), never from the row count --
/// a gap (deleted/imported rows, e.g. base + `:r3`) made the
/// count-derived key collide with an occupied terminal row and the
/// obligation was silently swallowed. The base key counts as r1.
pub(crate) fn next_recon_round(existing: &[String], base: &str) -> i64 {
    // Round-13 A13-P2-2: an imported `:r9223372036854775807`
    // suffix made `max + 1` panic under overflow-checks,
    // permanently blocking cancel + every sweep round. Suffixes
    // past a sane cap are not real rounds: ignore them for the
    // max, then step past any occupied candidate (an imported
    // `:r1000001` must not make every retry collide).
    const MAX_RECON_ROUND: i64 = 1_000_000;
    let mut max_round: i64 = 1;
    for cb in existing {
        if let Some(suffix) = cb.strip_prefix(base).and_then(|r| r.strip_prefix(":r"))
            && let Ok(n) = suffix.parse::<i64>()
            && (2..=MAX_RECON_ROUND).contains(&n)
        {
            max_round = max_round.max(n);
        }
    }
    // Round-14 A14-P2-6: occupied-step via HashSet (was O(n^2)
    // while+any with a format per probe; an imported continuous
    // :r2..:r100000 set made every sweep burn seconds).
    let occupied: std::collections::HashSet<&str> = existing.iter().map(String::as_str).collect();
    let mut candidate = max_round.checked_add(1).unwrap_or(MAX_RECON_ROUND + 1);
    while occupied.contains(format!("{base}:r{candidate}").as_str()) {
        candidate = candidate.checked_add(1).unwrap_or(MAX_RECON_ROUND + 1);
    }
    candidate
}

pub struct PgRedisAdminOpsStore {
    db: PgPool,
}

impl PgRedisAdminOpsStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

/// Round-19 A19-P2-1: one assign attempt; `Ok(None)` means
/// the invite relation changed under the pre-read and the
/// caller must retry the whole transaction (locks released
/// by rollback) so buyer+inviter are re-locked in id order.
async fn assign_order_locked_once_round19(
    db: &PgPool,
    req: &AssignOrderLockedRound18,
) -> AppResult<Option<AssignedOrderInsertRound17>> {
    let mut tx = db.begin().await?;
    // Round-22 A22-P2-1 (`round22_money_graph_lock`):
    crate::services::money_graph_lock_round22(&mut tx).await?;
    // Round-18 A18-P2-1: global lock order plan -> user
    // (assign has no coupon), same as create_order_tx /
    // open_order_tx. Locking only the user first made
    // the INSERT's plan FK KEY SHARE wait on a
    // checkout/open holding plan FOR UPDATE and waiting
    // on this user row -- a deadlock ring.
    let plan: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1 FOR UPDATE")
        .bind(req.plan_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(plan) = plan else {
        return Ok(Some(AssignedOrderInsertRound17::PlanMissing));
    };
    // Round-19 A19-P2-1 (`round19_assign_invite_prelock`):
    // the INSERT writes invite_user_id; its FK KEY SHARE
    // on the inviter must not wait while holding the
    // buyer lock (mutual-invite ring with gift redeem's
    // id-ordered user locks). Pre-read the invite
    // relation, lock buyer + inviter in id order, and
    // retry the whole transaction if the relation moved
    // under the pre-read.
    let pre_invite: Option<i64> =
        sqlx::query_scalar("SELECT invite_user_id FROM v2_user WHERE id = $1")
            .bind(req.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let mut lock_ids = vec![req.user_id];
    if let Some(inv) = pre_invite
        && inv != req.user_id
    {
        lock_ids.push(inv);
    }
    lock_ids.sort_unstable();
    let mut locked_user: Option<User> = None;
    for lid in lock_ids {
        if lid == req.user_id {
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
    let Some(user) = locked_user else {
        return Ok(Some(AssignedOrderInsertRound17::UserMissing));
    };
    if user.invite_user_id != pre_invite {
        tx.rollback().await?;
        return Ok(None);
    }
    if user.banned {
        return Ok(Some(AssignedOrderInsertRound17::UserBanned));
    }
    let incomplete: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
    )
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;
    if incomplete {
        return Ok(Some(AssignedOrderInsertRound17::IncompleteExists));
    }
    // Round-18 A18-P2-2: capacity count + purchase
    // validation inside the plan lock, so concurrent
    // assign/checkout cannot both pass the last seat.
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
        .bind(req.now)
        .fetch_one(&mut *tx)
        .await?
    } else {
        0
    };
    let (period, _plan_price) =
        validate_plan_purchase(&plan, &user, &req.period, active_user_count, req.now)?;
    // Order type from the LOCKED user snapshot.
    let is_active_sub = user.expired_at.is_none_or(|exp| exp > req.now);
    let order_type = if period == PlanPeriod::ResetTraffic {
        Order::TYPE_RESET_TRAFFIC
    } else if user.plan_id.is_some() && user.plan_id != Some(plan.id) && is_active_sub {
        Order::TYPE_UPGRADE
    } else if user.plan_id == Some(plan.id) && is_active_sub {
        Order::TYPE_RENEWAL
    } else {
        Order::TYPE_NEW_PURCHASE
    };
    // Commission eligibility inside the user lock: an
    // ONETIME first-order check cannot race the user's
    // own first order opening (open takes plan -> order
    // -> user, so it serializes on this user row).
    let (invite_user_id, commission_balance) = match user.invite_user_id {
        Some(inviter_id) if req.total_amount > 0 => {
            let inviter: Option<(i16, Option<i32>)> = sqlx::query_as(
                "SELECT commission_type, commission_rate FROM v2_user WHERE id = $1",
            )
            .bind(inviter_id)
            .fetch_optional(&mut *tx)
            .await?;
            match inviter {
                None => (Some(inviter_id), 0),
                Some((raw_type, inviter_rate)) => {
                    let effective_type = if raw_type == User::COMMISSION_TYPE_SYSTEM {
                        if req.commission_first_time_enable {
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
                        let rate = match inviter_rate {
                            Some(r) if r > 0 => i64::from(r).min(100),
                            _ => req.invite_commission_pct.min(100),
                        };
                        (
                            Some(inviter_id),
                            compute_percentage_cents(req.total_amount, rate),
                        )
                    } else {
                        (Some(inviter_id), 0)
                    }
                }
            }
        }
        other => (other, 0),
    };
    let row: Order = sqlx::query_as(
        r#"
            INSERT INTO v2_order (
                invite_user_id, user_id, plan_id, "type", period, trade_no,
                total_amount, status, commission_status, commission_balance,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, 0, 0, $8, NOW(), NOW())
            RETURNING *
            "#,
    )
    .bind(invite_user_id)
    .bind(user.id)
    .bind(plan.id)
    .bind(order_type)
    .bind(period.as_key())
    .bind(&req.trade_no)
    .bind(req.total_amount)
    .bind(commission_balance)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(AssignedOrderInsertRound17::Created(Box::new(row))))
}

/// Round-20 A20-P2-1 (`round20_snapshot_old_plan_prelock`): one
/// admin open attempt; `Ok(None)` = retry (the user's current
/// plan moved under the pre-read, so the open snapshot would
/// write a plan row never pre-locked), `Ok(Some(x))` = final.
async fn open_order_once_round20(
    db: &PgPool,
    tno: &str,
    now: DateTime<Utc>,
    policy: AdminOrderOpenPolicy,
) -> AppResult<Option<Option<(Order, User, Option<Plan>)>>> {
    let mut tx = db.begin().await?;
    // Round-22 A22-P2-1 (`round22_money_graph_lock`):
    crate::services::money_graph_lock_round22(&mut tx).await?;

    // Read plan_id + type first so row locks follow strict global order:
    // `v2_plan -> v2_order -> v2_user` (matching `PgOrderStore`).
    // The type is read here so top-up orders can branch before the
    // plan lookup below (a top-up has `plan_id = 0`, no plan row).
    #[allow(clippy::type_complexity)]
    let Some((
        main_order_id,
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
        i64,
        i16,
        Option<i64>,
        Option<i64>,
        Option<sqlx::types::Json<Vec<i64>>>,
        Option<i64>,
    )> = sqlx::query_as(
        "SELECT id, user_id, plan_id, \"type\", surplus_amount, surplus_credit, surplus_order_ids, coupon_id FROM v2_order WHERE trade_no = $1 AND status = $2",
    )
    .bind(tno)
    .bind(Order::STATUS_PROCESSING)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.rollback().await?;
        return Ok(Some(None));
    };

    // Round-20 A20-P2-1 (`round20_snapshot_old_plan_prelock`):
    // the open snapshot writes the PRE-open plan (top-up: the
    // current plan); its FK KEY SHARE must be taken before the
    // user lock, not after it (ring with assign/create). The
    // target plan's group KEY SHARE is pre-locked too (the user
    // UPDATE writes group_id). Verified under the user lock;
    // a moved current plan retries the whole transaction.
    let pre_old_plan: Option<i64> = sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
        .bind(order_user_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();

    // Top-up branch (audit finding A-1): admin manual settlement
    // (`paid_manual` -> `open`) and the `admin_ops.open` job
    // fallback both funnel through this function, so without this
    // branch a top-up order could never be settled manually — the
    // plan lookup below would fail with "订阅不存在" for
    // `plan_id = 0`. Credit exactly `total_amount` to the balance
    // and complete the order in this same transaction; no plan
    // entitlement is ever touched.
    if order_type == Order::TYPE_TOPUP {
        if let Some(old) = pre_old_plan {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                    .bind(old)
                    .fetch_optional(&mut *tx)
                    .await?;
        }
        let Some(mut order): Option<Order> =
            sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 AND status = $2 FOR UPDATE")
                .bind(tno)
                .bind(Order::STATUS_PROCESSING)
                .fetch_optional(&mut *tx)
                .await?
        else {
            tx.rollback().await?;
            return Ok(Some(None));
        };
        let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(order.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;
        if user.plan_id != pre_old_plan {
            tx.rollback().await?;
            return Ok(None);
        }
        // R2/P0-3 (D-H1): manual settlement writes the same
        // pre-open snapshot as the gateway path, in this tx.
        insert_open_snapshot_tx(&mut tx, order.id, &user, now).await?;
        // The gateway handling fee is NOT credited. R2/P0-3:
        // manual top-up repays balance_debt first, exactly like
        // gateway top-up settlement.
        let balance_debt: i64 =
            sqlx::query_scalar("SELECT balance_debt FROM v2_user WHERE id = $1")
                .bind(user.id)
                .fetch_one(&mut *tx)
                .await?;
        let (new_balance, new_debt) = crate::services::order::credit_balance_math(
            user.balance,
            balance_debt,
            order.total_amount,
        );
        user.balance = new_balance;
        sqlx::query(
            "UPDATE v2_user SET balance = $1, balance_debt = $2, updated_at = $3 WHERE id = $4",
        )
        .bind(user.balance)
        .bind(new_debt)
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
        close_open_failed_recon_tx(&mut tx, order.id, "order opened").await?;
        tx.commit().await?;
        return Ok(Some(Some((order, user, None))));
    }

    // Round-22 A22-P2-1 (`round22_coupon_prelock_open`):
    // coupon before plan (global order), verified under the
    // order lock below; the free inline cancel restores it.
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
    let plan: Plan = plan.ok_or_else(|| AppError::business(400, 400202, "订阅不存在"))?;
    if let Some(gid) = plan.group_id {
        let _: Option<i64> =
            sqlx::query_scalar("SELECT id FROM v2_server_group WHERE id = $1 FOR KEY SHARE")
                .bind(gid)
                .fetch_optional(&mut *tx)
                .await?;
    }

    // Round-21 A21-P2-1 (`round21_surplus_prelock`): same
    // surplus pre-lock as the gateway opener -- main +
    // surplus order rows in id order before the user lock,
    // surplus set verified under the main lock, moved set
    // retries the whole transaction.
    let pre_surplus_set: Vec<i64> =
        if crate::services::order::surplus_value_positive(pre_surplus_amount, pre_surplus_credit) {
            pre_surplus_ids
                .as_ref()
                .map(|j| j.0.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
    let mut order_lock_ids: Vec<i64> = pre_surplus_set.clone();
    order_lock_ids.push(main_order_id);
    order_lock_ids.sort_unstable();
    order_lock_ids.dedup();
    let mut locked_order: Option<Order> = None;
    for oid in order_lock_ids {
        let row: Option<Order> = sqlx::query_as("SELECT * FROM v2_order WHERE id = $1 FOR UPDATE")
            .bind(oid)
            .fetch_optional(&mut *tx)
            .await?;
        if oid == main_order_id {
            locked_order = row;
        }
    }
    let Some(order) = locked_order.filter(|o| o.status == Order::STATUS_PROCESSING) else {
        tx.rollback().await?;
        return Ok(Some(None));
    };
    {
        let mut actual_surplus_set: Vec<i64> = if crate::services::order::surplus_value_positive(
            order.surplus_amount,
            order.surplus_credit,
        ) {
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

    let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
        .bind(order.user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;
    if user.plan_id != pre_old_plan {
        tx.rollback().await?;
        return Ok(None);
    }

    // Re-verify plan capacity limit before activating a non-renewal / non-reset order
    // for a user not already holding this plan.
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
            return Err(AppError::business(400, 400, "当前套餐已售罄"));
        }
    }

    // Round-10 A10-P1-1: this second open implementation
    // (minute sweep + manual paid) must carry the same
    // surplus-clawback guard as the gateway path
    // (`PgOrderStore::open_order_inner`); without it a
    // PROCESSING upgrade whose source was clawed back after
    // the flip double-spends via the sweep. Zero-surplus
    // orders are exempt (A10-P2-1).
    if crate::services::order::surplus_value_positive(order.surplus_amount, order.surplus_credit)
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
            // Round-11 A附带③: a FREE order can never open
            // and has no external money to reconcile --
            // cancel inline (restore coupon/balance, same
            // as the checkout path) instead of locking the
            // user in PROCESSING until dead-letter + manual
            // cancel. Paid orders stay for manual review.
            if order.total_amount == 0 {
                sqlx::query(
                    "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3",
                )
                .bind(Order::STATUS_CANCELLED)
                .bind(order.id)
                .bind(Order::STATUS_PROCESSING)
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
                close_open_failed_recon_tx(
                    &mut tx,
                    order.id,
                    "free order cancelled inline in open",
                )
                .await?;
                tx.commit().await?;
                tracing::error!(
                    order_id = order.id,
                    surplus_order_ids = ?ids.0,
                    "free upgrade cancelled in open: surplus source clawed back"
                );
                return Err(AppError::business(409, 409, "订单状态异常，请重新下单"));
            }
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

    // R2/P0-3 (D-H1): snapshot BEFORE any mutation, same tx.
    insert_open_snapshot_tx(&mut tx, order.id, &user, now).await?;
    let mut balance_debt: i64 =
        sqlx::query_scalar("SELECT balance_debt FROM v2_user WHERE id = $1")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    if let Some(credit) = order.surplus_credit
        && credit > 0
    {
        (user.balance, balance_debt) =
            crate::services::order::credit_balance_math(user.balance, balance_debt, credit);
    }

    if crate::services::order::surplus_value_positive(order.surplus_amount, order.surplus_credit)
        && let Some(ref surplus_ids) = order.surplus_order_ids
        && !surplus_ids.0.is_empty()
    {
        // Same guard as the gateway path: only this user's
        // still-completed orders may be marked discounted.
        // Round-16 A16-P2-2 (`round16_close_actual_flipped`):
        // close only rows actually flipped (RETURNING),
        // never the whole dirty surplus id set.
        let flipped: Vec<i64> = sqlx::query_scalar(
            "UPDATE v2_order SET status = $1, updated_at = NOW() \
             WHERE id = ANY($2) AND user_id = $3 AND status = $4 \
             RETURNING id",
        )
        .bind(Order::STATUS_DISCOUNTED)
        .bind(&surplus_ids.0)
        .bind(order.user_id)
        .bind(Order::STATUS_COMPLETED)
        .fetch_all(&mut *tx)
        .await?;
        close_open_failed_recon_many_tx(&mut tx, &flipped, "surplus discounted").await?;
    }

    let period = PlanPeriod::parse_flexible(&order.period)
        .ok_or_else(|| AppError::validation("无效的套餐周期"))?;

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
            user.transfer_enable =
                crate::services::guest::plan_transfer_to_bytes(plan.transfer_enable);
            user.plan_id = Some(plan.id);
            user.group_id = plan.group_id;
            user.expired_at = None;
            user.next_reset_at = None;
        }
        PlanPeriod::ResetTraffic => {
            // Round-10 A10-P1-1: same reset-pack plan guard
            // as the gateway path — never clear traffic for
            // a plan the user no longer holds.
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
        }
        recurring => {
            let was_lifetime = user.expired_at.is_none();
            if order.order_type == Order::TYPE_UPGRADE {
                user.expired_at = Some(now);
            }
            let base = match user.expired_at {
                Some(exp) if exp > now => exp,
                _ => now,
            };
            let months =
                period_months(recurring).ok_or_else(|| AppError::validation("无效的套餐周期"))?;
            user.transfer_enable =
                crate::services::guest::plan_transfer_to_bytes(plan.transfer_enable);
            user.plan_id = Some(plan.id);
            user.group_id = plan.group_id;
            user.expired_at = Some(add_months_clamped(base, months));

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
            } else {
                user.next_reset_at =
                    calculate_next_reset_time(&user, Some(&plan), policy.system_reset_method, now);
            }
        }
    }

    user.speed_limit = plan.speed_limit;
    user.device_limit = plan.device_limit;

    let updated_user: User = sqlx::query_as(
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
            updated_at = NOW()
        WHERE id = $14
        RETURNING *
        "#,
    )
    .bind(user.balance)
    .bind(balance_debt)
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
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;

    let completed_order: Order = sqlx::query_as(
        "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3 RETURNING *",
    )
    .bind(Order::STATUS_COMPLETED)
    .bind(order.id)
    .bind(Order::STATUS_PROCESSING)
    .fetch_one(&mut *tx)
    .await?;

    close_open_failed_recon_tx(&mut tx, completed_order.id, "order opened").await?;
    tx.commit().await?;
    Ok(Some(Some((completed_order, updated_user, Some(plan)))))
}

impl AdminOpsStore for PgRedisAdminOpsStore {
    fn find_order_by_trade_no(&self, trade_no: &str) -> BoxFuture<'_, AppResult<Option<Order>>> {
        let tno = trade_no.to_string();
        Box::pin(async move {
            let row: Option<Order> = sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1")
                .bind(&tno)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_user_by_email(&self, normalized_email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let email = normalized_email.to_string();
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1")
                .bind(&email)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_users_by_ids(&self, user_ids: &[i64]) -> BoxFuture<'_, AppResult<HashMap<i64, User>>> {
        let ids = user_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(HashMap::new());
            }
            let rows: Vec<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&self.db)
                .await?;
            Ok(rows.into_iter().map(|u| (u.id, u)).collect())
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async move {
            let row: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(plan_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn count_active_plan_users(&self, plan_id: i64) -> BoxFuture<'_, AppResult<i64>> {
        Box::pin(async move {
            let count: i64 = sqlx::query_scalar(
                r#"
                SELECT (
                    (
                        SELECT COUNT(*)::bigint
                        FROM v2_user u
                        WHERE u.plan_id = $1
                          AND (u.expired_at IS NULL OR u.expired_at >= NOW())
                    ) + (
                        SELECT COUNT(DISTINCT o.user_id)::bigint
                        FROM v2_order o
                        WHERE o.plan_id = $1
                          AND o.status IN (0, 1)
                          AND NOT EXISTS (
                              SELECT 1 FROM v2_user u2
                              WHERE u2.id = o.user_id
                                AND u2.plan_id = $1
                                AND (u2.expired_at IS NULL OR u2.expired_at >= NOW())
                          )
                    )
                )::bigint
                "#,
            )
            .bind(plan_id)
            .fetch_one(&self.db)
            .await?;
            Ok(count)
        })
    }

    fn has_incomplete_order(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;
            Ok(exists)
        })
    }

    fn has_valid_paid_order(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id))",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;
            Ok(exists)
        })
    }

    fn insert_assigned_order(&self, spec: &NewAssignedOrder) -> BoxFuture<'_, AppResult<Order>> {
        let s = spec.clone();
        Box::pin(async move {
            let row: Order = sqlx::query_as(
                r#"
                INSERT INTO v2_order (
                    invite_user_id, user_id, plan_id, "type", period, trade_no,
                    total_amount, status, commission_status, commission_balance,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, 0, 0, $8, NOW(), NOW())
                RETURNING *
                "#,
            )
            .bind(s.invite_user_id)
            .bind(s.user_id)
            .bind(s.plan_id)
            .bind(s.order_type)
            .bind(&s.period)
            .bind(&s.trade_no)
            .bind(s.total_amount)
            .bind(s.commission_balance)
            .fetch_one(&self.db)
            .await?;
            Ok(row)
        })
    }

    fn insert_assigned_order_locked_round17(
        &self,
        spec: &NewAssignedOrder,
    ) -> BoxFuture<'_, AppResult<AssignedOrderInsertRound17>> {
        let s = spec.clone();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // Same user row lock as create_order_tx (order.rs):
            // assign vs checkout / assign vs assign serialize here.
            // Round-19 A19-P2-1: buyer + spec inviter locked in
            // id order so the INSERT's invite_user_id FK KEY
            // SHARE never waits out of order (mutual-invite ring
            // with gift redeem's id-ordered user locks).
            {
                let mut lock_ids = vec![s.user_id];
                if let Some(inv) = s.invite_user_id
                    && inv != s.user_id
                {
                    lock_ids.push(inv);
                }
                lock_ids.sort_unstable();
                for lid in lock_ids {
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                            .bind(lid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
            }
            let user: Option<(i64, bool)> =
                sqlx::query_as("SELECT id, banned FROM v2_user WHERE id = $1 FOR UPDATE")
                    .bind(s.user_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((_id, banned)) = user else {
                return Ok(AssignedOrderInsertRound17::UserMissing);
            };
            if banned {
                return Ok(AssignedOrderInsertRound17::UserBanned);
            }
            let incomplete: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 AND status IN (0, 1))",
            )
            .bind(s.user_id)
            .fetch_one(&mut *tx)
            .await?;
            if incomplete {
                return Ok(AssignedOrderInsertRound17::IncompleteExists);
            }
            let row: Order = sqlx::query_as(
                r#"
                INSERT INTO v2_order (
                    invite_user_id, user_id, plan_id, "type", period, trade_no,
                    total_amount, status, commission_status, commission_balance,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, 0, 0, $8, NOW(), NOW())
                RETURNING *
                "#,
            )
            .bind(s.invite_user_id)
            .bind(s.user_id)
            .bind(s.plan_id)
            .bind(s.order_type)
            .bind(&s.period)
            .bind(&s.trade_no)
            .bind(s.total_amount)
            .bind(s.commission_balance)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(AssignedOrderInsertRound17::Created(Box::new(row)))
        })
    }

    fn assign_order_locked_round18(
        &self,
        req: &AssignOrderLockedRound18,
        _precomputed: &NewAssignedOrder,
    ) -> BoxFuture<'_, AppResult<AssignedOrderInsertRound17>> {
        let req = req.clone();
        let db = self.db.clone();
        Box::pin(async move {
            // Round-19 A19-P2-1: bounded whole-transaction
            // retry when the invite relation moves under the
            // pre-read (see assign_order_locked_once_round19).
            for _ in 0..5 {
                if let Some(done) = assign_order_locked_once_round19(&db, &req).await? {
                    return Ok(done);
                }
            }
            Err(AppError::business(400, 400, "邀请关系刚变更，请重试"))
        })
    }

    fn mark_order_processing_tx(
        &self,
        trade_no: &str,
        callback_no: Option<&str>,
        manual_paid: bool,
        paid_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>> {
        let tno = trade_no.to_string();
        let cb: Option<String> = callback_no
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order: Option<Order> =
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(&tno)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(order) = order else {
                return Err(AppError::business(404, 400202, "订单不存在"));
            };
            if order.status != Order::STATUS_PENDING {
                tx.rollback().await?;
                return Ok(None);
            }
            if let Some(ref cb_no) = cb {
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
                .bind(order.payment_id)
                .bind(cb_no)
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
            let updated: Order = sqlx::query_as(
                r#"
                UPDATE v2_order
                SET status = $1,
                    paid_at = $2,
                    callback_no = $3,
                    manual_paid = $4,
                    updated_at = NOW()
                WHERE id = $5
                RETURNING *
                "#,
            )
            .bind(Order::STATUS_PROCESSING)
            .bind(paid_at)
            .bind(cb.as_deref())
            .bind(manual_paid)
            .bind(order.id)
            .fetch_one(&mut *tx)
            .await?;
            // Round-14 A14-P2-2: NO close here -- mark-paid moves
            // pending -> PROCESSING, the order is not cancelled;
            // an imported pending open_failed row stays pending
            // until open/cancel actually resolves it (the round-13
            // close here was misplaced).
            tx.commit().await?;
            Ok(Some(updated))
        })
    }

    fn open_order_tx(
        &self,
        trade_no: &str,
        now: DateTime<Utc>,
        policy: AdminOrderOpenPolicy,
    ) -> BoxFuture<'_, AppResult<Option<(Order, User, Option<Plan>)>>> {
        let tno = trade_no.to_string();
        let db = self.db.clone();
        Box::pin(async move {
            // Round-20 A20-P2-1: bounded whole-transaction retry
            // when the current plan moves under the pre-read.
            for _ in 0..5 {
                if let Some(done) = open_order_once_round20(&db, &tno, now, policy).await? {
                    return Ok(done);
                }
            }
            Err(AppError::business(
                409,
                409,
                "订单状态异常，请联系管理员处理",
            ))
        })
    }

    fn cancel_order_tx(&self, trade_no: &str) -> BoxFuture<'_, AppResult<bool>> {
        let tno = trade_no.to_string();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order: Option<Order> = sqlx::query_as(
                "SELECT * FROM v2_order WHERE trade_no = $1 AND status = $2 FOR UPDATE",
            )
            .bind(&tno)
            .bind(Order::STATUS_PENDING)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(order) = order else {
                tx.rollback().await?;
                return Ok(false);
            };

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

            // Restore limited coupon usage count inside the same transaction before locking `v2_user`.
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
                // M3: Acquire row lock on `v2_user` following global lock order (`v2_order` -> `v2_coupon` -> `v2_user`)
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
            // rows inside the admin cancel transaction (was missing;
            // the round-13 close landed in mark_processing instead).
            close_open_failed_recon_tx(&mut tx, order.id, "pending order cancelled").await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    fn record_processing_open_failure(
        &self,
        order: &Order,
        error: &str,
    ) -> BoxFuture<'_, AppResult<Option<i64>>> {
        let order = order.clone();
        let error = error.to_string();
        Box::pin(async move {
            // Round-14 A14-P2-1 (dead-letter true landing): the
            // WHOLE record runs in ONE transaction holding the
            // order row lock (SELECT status ... FOR UPDATE, same
            // lock order as open/cancel: v2_order first), so a
            // concurrent open/cancel either commits before us
            // (we see the terminal status and write nothing) or
            // waits for us (its close then sweeps our pending
            // row). Base + re-alert round rows commit together.
            // Round-12 A12-P2-1: the caller's snapshot may be stale;
            // never dead-letter an order no longer PROCESSING.
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let current_status: Option<i16> =
                sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1 FOR UPDATE")
                    .bind(order.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if current_status != Some(Order::STATUS_PROCESSING) {
                tx.rollback().await?;
                return Ok(None);
            }
            // Round-9 A9-P2-2: payment_id is nullable since
            // migration 00004 -- a dead-letter order with no bound
            // channel still leaves a reconciliation record.
            let payment_id = order.payment_id;
            let paid_cents = order
                .total_amount
                .saturating_add(order.handling_amount.unwrap_or(0));
            let callback_no = format!("open-failed-{}", order.id);
            let notes = format!(
                "Paid order stuck in PROCESSING; opening still fails after {}min (paid_at={:?}, last error: {error})",
                PROCESSING_DEAD_LETTER_AFTER_MINUTES, order.paid_at
            );
            let id: Option<i64> = sqlx::query_scalar(
                r#"
                INSERT INTO v2_payment_reconciliation (
                    order_id, trade_no, user_id, payment_id, callback_no,
                    paid_amount, order_status, reason, status, notes, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, 'open_failed', 'pending_refund', $8, NOW(), NOW())
                ON CONFLICT DO NOTHING
                RETURNING id
                "#,
            )
            .bind(order.id)
            .bind(&order.trade_no)
            .bind(order.user_id)
            .bind(payment_id)
            .bind(&callback_no)
            .bind(paid_cents.max(0))
            // Round-14 A14-P2-1 附带③: order_status records the
            // constant PROCESSING, never the caller snapshot.
            .bind(Order::STATUS_PROCESSING)
            .bind(&notes)
            .fetch_optional(&mut *tx)
            .await?;
            if id.is_some() {
                tx.commit().await?;
                return Ok(id);
            }
            // Round-10 A10-P2-6: the base row exists but may already
            // be terminal (admin registered it while the order is
            // still PROCESSING). Then nothing pending remains to
            // surface the stuck order and sweeps stay silent
            // forever. Open a new round row so it re-alerts; while
            // any open_failed row is pending, stay quiet.
            let pending_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_payment_reconciliation WHERE order_id = $1 AND reason = 'open_failed' AND status = 'pending_refund')",
            )
            .bind(order.id)
            .fetch_one(&mut *tx)
            .await?;
            if pending_exists {
                tx.rollback().await?;
                return Ok(None);
            }
            // Round-12 A12-P2-2: max-suffix round key, retrying on
            // collision (concurrent sweep / imported keys) instead
            // of deriving from the row count.
            for _ in 0..16 {
                // Round-14 A14-P2-6: scan narrowed by payment_id
                // (IS NOT DISTINCT FROM), same as the cancel side;
                // foreign-payment imported rows cannot steer rounds.
                let existing: Vec<String> = sqlx::query_scalar(
                    "SELECT callback_no FROM v2_payment_reconciliation WHERE order_id = $1 AND starts_with(callback_no, $2) AND payment_id IS NOT DISTINCT FROM $3",
                )
                .bind(order.id)
                .bind(&callback_no)
                .bind(payment_id)
                .fetch_all(&mut *tx)
                .await?;
                let round = next_recon_round(&existing, &callback_no);
                let round_cb = format!("{callback_no}:r{round}");
                let id: Option<i64> = sqlx::query_scalar(
                    r#"
                    INSERT INTO v2_payment_reconciliation (
                        order_id, trade_no, user_id, payment_id, callback_no,
                        paid_amount, order_status, reason, status, notes, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, 'open_failed', 'pending_refund', $8, NOW(), NOW())
                    ON CONFLICT DO NOTHING
                    RETURNING id
                    "#,
                )
                .bind(order.id)
                .bind(&order.trade_no)
                .bind(order.user_id)
                .bind(payment_id)
                .bind(&round_cb)
                .bind(paid_cents.max(0))
                .bind(Order::STATUS_PROCESSING)
                .bind(format!("{notes} (re-alert round {round}: previous dead-letter row was closed while order still PROCESSING)"))
                .fetch_optional(&mut *tx)
                .await?;
                if id.is_some() {
                    tx.commit().await?;
                    return Ok(id);
                }
                // Collision: someone else may have just written a
                // pending row -- then stay quiet; otherwise loop
                // and recompute the suffix.
                let pending_now: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_payment_reconciliation WHERE order_id = $1 AND reason = 'open_failed' AND status = 'pending_refund')",
                )
                .bind(order.id)
                .fetch_one(&mut *tx)
                .await?;
                if pending_now {
                    tx.rollback().await?;
                    return Ok(None);
                }
            }
            tx.rollback().await?;
            Err(AppError::business(
                409,
                409,
                "dead-letter re-alert round key kept colliding",
            ))
        })
    }

    fn cancel_processing_order_tx(&self, trade_no: &str) -> BoxFuture<'_, AppResult<bool>> {
        let tno = trade_no.to_string();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order: Option<Order> = sqlx::query_as(
                "SELECT * FROM v2_order WHERE trade_no = $1 AND status = $2 FOR UPDATE",
            )
            .bind(&tno)
            .bind(Order::STATUS_PROCESSING)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(order) = order else {
                tx.rollback().await?;
                return Ok(false);
            };

            let updated = sqlx::query(
                "UPDATE v2_order SET status = $1, updated_at = NOW() WHERE id = $2 AND status = $3",
            )
            .bind(Order::STATUS_CANCELLED)
            .bind(order.id)
            .bind(Order::STATUS_PROCESSING)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                tx.rollback().await?;
                return Ok(false);
            }

            // Same refunds as cancelling a pending order: restore limited
            // coupon usage, refund balance paid (lock order `v2_order` ->
            // `v2_coupon` -> `v2_user`).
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

            // Round-12 A12-P2-1: the cancel row below (paid) or the
            // cancellation itself (free) supersedes any pending
            // dead-letter row -- same money, one obligation.
            close_open_failed_recon_tx(&mut tx, order.id, "processing order cancelled").await?;

            // Record the refund item for any paid PROCESSING order.
            // Round-10 A10-P2-6: an assign/manual-paid order with no
            // bound channel (payment_id NULL, nullable since 00004)
            // still took external money -- cancelling it must leave
            // a reconciliation row. Free orders write none.
            // Round-11 A11-P2-3: the callback key is ALWAYS the
            // dedicated cancel-processing-{id}, never the settlement
            // callback_no -- borrowing it merged/swallowed an
            // existing duplicate-payment refund obligation (pending
            // row rewritten, terminal row left terminal with no new
            // pending row), and with payment_id NULL the conflict
            // target could not infer the partial unique index, so
            // the insert errored and the cancel rolled back forever.
            // ON CONFLICT DO NOTHING (no target) covers both the
            // full and partial indexes; a terminal/different-reason
            // existing row opens a new round row, dead-letter style.
            if order.total_amount > 0 {
                let payment_id = order.payment_id;
                let paid_cents = order
                    .total_amount
                    .saturating_add(order.handling_amount.unwrap_or(0));
                let base_cb = format!("cancel-processing-{}", order.id);
                let notes = format!(
                    "Paid PROCESSING order cancelled by admin; gateway payment to refund (paid_cents={paid_cents}, settlement_callback_no={:?})",
                    order.callback_no
                );
                let mut recon_cb = base_cb.clone();
                let mut attempts = 0u32;
                loop {
                    attempts += 1;
                    if attempts > 16 {
                        // Never silently commit without a pending
                        // refund row (A12-P2-2).
                        tx.rollback().await?;
                        return Err(AppError::business(
                            409,
                            409,
                            "cancel reconciliation round key kept colliding",
                        ));
                    }
                    let inserted: Option<i64> = sqlx::query_scalar(
                        r#"
                        INSERT INTO v2_payment_reconciliation (
                            order_id, trade_no, user_id, payment_id, callback_no,
                            paid_amount, order_status, reason, status, notes, created_at, updated_at
                        )
                        VALUES ($1, $2, $3, $4, $5, $6, $7, 'processing_order_cancelled', 'pending_refund', $8, NOW(), NOW())
                        ON CONFLICT DO NOTHING
                        RETURNING id
                        "#,
                    )
                    .bind(order.id)
                    .bind(&order.trade_no)
                    .bind(order.user_id)
                    .bind(payment_id)
                    .bind(&recon_cb)
                    .bind(paid_cents.max(0))
                    .bind(Order::STATUS_CANCELLED)
                    .bind(&notes)
                    .fetch_optional(&mut *tx)
                    .await?;
                    if inserted.is_some() {
                        break;
                    }
                    // Existing row under this key: refresh only a
                    // still-pending row of the same reason (repeat
                    // cancel after re-import); anything else is a
                    // separate obligation already closed -- open a
                    // new round row instead of swallowing this one.
                    let existing: Option<(String, String)> = sqlx::query_as(
                        "SELECT status, reason FROM v2_payment_reconciliation \
                         WHERE order_id = $1 AND callback_no = $2 \
                           AND payment_id IS NOT DISTINCT FROM $3",
                    )
                    .bind(order.id)
                    .bind(&recon_cb)
                    .bind(payment_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                    match existing {
                        Some((status, reason))
                            if status == "pending_refund"
                                && reason == "processing_order_cancelled" =>
                        {
                            let refreshed = sqlx::query(
                                "UPDATE v2_payment_reconciliation SET paid_amount = $1, \
                                 order_status = $2, notes = $3, updated_at = NOW() \
                                 WHERE order_id = $4 AND callback_no = $5 \
                                   AND payment_id IS NOT DISTINCT FROM $6 \
                                   AND status = 'pending_refund'",
                            )
                            .bind(paid_cents.max(0))
                            .bind(Order::STATUS_CANCELLED)
                            .bind(&notes)
                            .bind(order.id)
                            .bind(&recon_cb)
                            .bind(payment_id)
                            .execute(&mut *tx)
                            .await?;
                            if refreshed.rows_affected() == 1 {
                                break;
                            }
                            // A12-P2-2: confirmed concurrently --
                            // fall through and open a new round
                            // instead of committing with no pending
                            // row.
                            let existing_cbs: Vec<String> = sqlx::query_scalar(
                                "SELECT callback_no FROM v2_payment_reconciliation \
                                 WHERE order_id = $1 AND starts_with(callback_no, $2) \
                                   AND payment_id IS NOT DISTINCT FROM $3",
                            )
                            .bind(order.id)
                            .bind(&base_cb)
                            .bind(payment_id)
                            .fetch_all(&mut *tx)
                            .await?;
                            recon_cb =
                                format!("{base_cb}:r{}", next_recon_round(&existing_cbs, &base_cb));
                        }
                        _ => {
                            // A12-P2-2: max existing suffix + 1,
                            // not row count (gaps collide).
                            let existing_cbs: Vec<String> = sqlx::query_scalar(
                                "SELECT callback_no FROM v2_payment_reconciliation \
                                 WHERE order_id = $1 AND starts_with(callback_no, $2) \
                                   AND payment_id IS NOT DISTINCT FROM $3",
                            )
                            .bind(order.id)
                            .bind(&base_cb)
                            .bind(payment_id)
                            .fetch_all(&mut *tx)
                            .await?;
                            recon_cb =
                                format!("{base_cb}:r{}", next_recon_round(&existing_cbs, &base_cb));
                        }
                    }
                }
            }

            tx.commit().await?;
            Ok(true)
        })
    }

    fn list_open_or_pending_orders(&self, limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        Box::pin(async move {
            let rows: Vec<Order> = sqlx::query_as(
                "SELECT * FROM v2_order WHERE status IN (0, 1) ORDER BY created_at ASC, id ASC LIMIT $1",
            )
            .bind(limit)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn list_actionable_orders(
        &self,
        pending_cutoff: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        Box::pin(async move {
            let rows: Vec<Order> = sqlx::query_as(
                r#"
                SELECT * FROM v2_order
                WHERE status = 1 OR (status = 0 AND created_at <= $1)
                ORDER BY created_at ASC, id ASC
                LIMIT $2
                "#,
            )
            .bind(pending_cutoff)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn promote_due_commissions(&self, cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            let res = sqlx::query(
                r#"
                UPDATE v2_order
                SET commission_status = $1, updated_at = NOW()
                WHERE commission_status = $2
                  AND invite_user_id IS NOT NULL
                  AND commission_balance > 0
                  AND status IN ($3, $5)
                  AND updated_at <= $4
                  AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c
                                  WHERE c.order_id = v2_order.id)
                "#,
            )
            .bind(COMMISSION_STATUS_ISSUING)
            .bind(COMMISSION_STATUS_PENDING)
            .bind(Order::STATUS_COMPLETED)
            .bind(cutoff)
            .bind(Order::STATUS_DISCOUNTED)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }

    fn list_issuing_commission_orders(&self, limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>> {
        Box::pin(async move {
            let rows: Vec<Order> = sqlx::query_as(
                // Round-8 A8-P2-2: rotate by updated_at so orders
                // that keep failing settlement (touched on failure)
                // cannot head-of-line block the whole queue.
                "SELECT * FROM v2_order WHERE status IN ($1, $4) AND commission_status = $2 AND invite_user_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id) ORDER BY updated_at ASC, id ASC LIMIT $3",
            )
            .bind(Order::STATUS_COMPLETED)
            .bind(COMMISSION_STATUS_ISSUING)
            .bind(limit)
            .bind(Order::STATUS_DISCOUNTED)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn touch_commission_order(&self, order_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            sqlx::query("UPDATE v2_order SET updated_at = NOW() WHERE id = $1")
                .bind(order_id)
                .execute(&self.db)
                .await?;
            Ok(())
        })
    }

    fn settle_single_order_commission_tx(
        &self,
        order_id: i64,
        payouts: &[CommissionPayoutEntry],
        credit_to_balance: bool,
    ) -> BoxFuture<'_, AppResult<i64>> {
        let entries = payouts.to_vec();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order: Option<Order> = sqlx::query_as(
                r#"
                SELECT * FROM v2_order
                WHERE id = $1
                  AND status IN ($2, $4)
                  AND commission_status = $3
                  AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c
                                  WHERE c.order_id = v2_order.id)
                FOR UPDATE
                "#,
            )
            .bind(order_id)
            .bind(Order::STATUS_COMPLETED)
            .bind(COMMISSION_STATUS_ISSUING)
            .bind(Order::STATUS_DISCOUNTED)
            .fetch_optional(&mut *tx)
            .await?;

            let Some(order) = order else {
                tx.rollback().await?;
                return Ok(0);
            };

            // Independent order-level idempotency check: if any commission log or settled balance
            // already exists for this trade_no, finalize status to VALID without double-crediting.
            let already_logged: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_commission_log WHERE trade_no = $1)",
            )
            .bind(&order.trade_no)
            .fetch_one(&mut *tx)
            .await?;
            if already_logged || order.actual_commission_balance.unwrap_or(0) > 0 {
                sqlx::query(
                    "UPDATE v2_order SET commission_status = $1, updated_at = NOW() WHERE id = $2 AND commission_status = $3",
                )
                .bind(COMMISSION_STATUS_VALID)
                .bind(order.id)
                .bind(COMMISSION_STATUS_ISSUING)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(0);
            }

            // Round-7 A7-P1-5: empty/all-zero payouts with a
            // positive commission_balance (inviter deleted before
            // listing, distribution rates all zero) must NOT be
            // booked VALID with actual=0 -- the money would vanish
            // silently and irreversibly. Stay ISSUING, surface it.
            if order.commission_balance > 0 && !entries.iter().any(|e| e.amount_cents > 0) {
                tx.rollback().await?;
                return Err(AppError::business(
                    409,
                    409,
                    "佣金无可发放对象（邀请人不存在或分成比例为零），结算已中止待人工处理",
                ));
            }
            // Round-20 (`round20_settle_user_id_order`): pre-lock
            // buyer + every payout inviter in id order before the
            // commission_log INSERTs (FK KEY SHARE on both) and
            // inviter UPDATEs, instead of distribution-chain
            // order. Observation-grade hardening, same discipline
            // as clawback's user set.
            {
                let mut lock_ids: Vec<i64> = entries
                    .iter()
                    .filter(|e| e.amount_cents > 0)
                    .map(|e| e.inviter_id)
                    .collect();
                lock_ids.push(order.user_id);
                lock_ids.sort_unstable();
                lock_ids.dedup();
                for uid in lock_ids {
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                            .bind(uid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
            }
            let mut total_paid: i64 = 0;
            for entry in &entries {
                if entry.amount_cents <= 0 {
                    continue;
                }

                // Atomic per-(trade_no, invite_user_id) idempotency guard backed by
                // `uq_v2_commission_log_trade_inviter`: insert ledger row FIRST and only credit
                // the inviter if this row was newly inserted.
                let inserted_log_id: Option<i64> = sqlx::query_scalar(
                    r#"
                    INSERT INTO v2_commission_log (
                        invite_user_id, user_id, trade_no, order_amount, get_amount, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                    ON CONFLICT (trade_no, invite_user_id) WHERE NOT is_legacy_duplicate DO NOTHING
                    RETURNING id
                    "#,
                )
                .bind(entry.inviter_id)
                .bind(order.user_id)
                .bind(&order.trade_no)
                .bind(order.total_amount)
                .bind(entry.amount_cents)
                .fetch_optional(&mut *tx)
                .await?;

                if inserted_log_id.is_none() {
                    continue;
                }

                // M03: clawback debt is offset first — a commission
                // payout to an inviter who owes clawed-back commission
                // repays the debt before increasing spendable balance.
                let credited = if credit_to_balance {
                    // R2/P1-1: commission paid into balance repays
                    // commission_debt first, then balance_debt (all RHS
                    // read the pre-update row). Pure form:
                    // order::credit_commission_to_balance_math.
                    sqlx::query(
                        r#"
                        UPDATE v2_user
                        SET balance = balance
                                + GREATEST($1 - commission_debt - balance_debt, 0),
                            balance_debt = GREATEST(
                                balance_debt - GREATEST($1 - commission_debt, 0), 0),
                            commission_debt = GREATEST(commission_debt - $1, 0),
                            updated_at = NOW()
                        WHERE id = $2
                        "#,
                    )
                    .bind(entry.amount_cents)
                    .bind(entry.inviter_id)
                    .execute(&mut *tx)
                    .await?
                } else {
                    sqlx::query(
                        r#"
                        UPDATE v2_user
                        SET commission_balance = commission_balance + GREATEST($1 - commission_debt, 0),
                            commission_debt = GREATEST(commission_debt - $1, 0),
                            updated_at = NOW()
                        WHERE id = $2
                        "#,
                    )
                    .bind(entry.amount_cents)
                    .bind(entry.inviter_id)
                    .execute(&mut *tx)
                    .await?
                };
                // Round-6 V3 (A6-L5): inviter deleted between
                // listing and settling -- do not book the payout
                // as paid into nowhere. Roll back; order stays
                // ISSUING for operator handling.
                if credited.rows_affected() != 1 {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        409,
                        409,
                        "佣金邀请人不存在，结算已中止待人工处理",
                    ));
                }

                total_paid = total_paid.saturating_add(entry.amount_cents);
            }

            sqlx::query(
                r#"
                UPDATE v2_order
                SET commission_status = $1,
                    actual_commission_balance = COALESCE(actual_commission_balance, 0) + $2,
                    updated_at = NOW()
                WHERE id = $3 AND commission_status = $4
                "#,
            )
            .bind(COMMISSION_STATUS_VALID)
            .bind(total_paid)
            .bind(order.id)
            .bind(COMMISSION_STATUS_ISSUING)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(total_paid)
        })
    }

    fn find_ticket(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<Option<Ticket>>> {
        Box::pin(async move {
            let row: Option<Ticket> = sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1")
                .bind(ticket_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn add_ticket_reply_tx(
        &self,
        ticket_id: i64,
        replier_user_id: i64,
        message: &str,
        images: Vec<String>,
        is_admin_reply: bool,
    ) -> BoxFuture<'_, AppResult<(Ticket, TicketMessage)>> {
        let msg_text = message.to_string();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-24 A24-P2-1 (`round24_ticket_third_reply_advisory`):
            // third live ticket-reply implementation (admin_ops path,
            // chosen over deleting the duplicate to avoid rerouting
            // the admin/Telegram reply entry and its images/is_admin
            // parameters). Same lock set as ticket.rs replies:
            // ticket FOR UPDATE + message INSERT FK KEY SHARE on
            // replier user + UPDATE last_reply_user_id FK KEY SHARE;
            // rings with destroy_user, so take the same advisory
            // lock before any row lock.
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // Round-8 E8-P2-11: lock the ticket row and reject
            // closed tickets / unknown repliers at the store layer
            // (previously inserted blindly).
            let status: Option<i16> =
                sqlx::query_scalar("SELECT status FROM v2_ticket WHERE id = $1 FOR UPDATE")
                    .bind(ticket_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            match status {
                None => return Err(AppError::business(400, 400, "工单不存在")),
                Some(s) if s != crate::services::ticket::TICKET_STATUS_OPEN => {
                    return Err(AppError::business(
                        400,
                        400,
                        "The ticket is closed and cannot be replied",
                    ));
                }
                _ => {}
            }
            let replier_exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE id = $1)")
                    .bind(replier_user_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if !replier_exists {
                return Err(AppError::business(400, 400, "回复用户不存在"));
            }
            let msg: TicketMessage = sqlx::query_as(
                r#"
                INSERT INTO v2_ticket_message (user_id, ticket_id, message, images, is_admin, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                RETURNING *
                "#,
            )
            .bind(replier_user_id)
            .bind(ticket_id)
            .bind(&msg_text)
            .bind(sqlx::types::Json(images))
            .bind(is_admin_reply)
            .fetch_one(&mut *tx)
            .await?;

            let reply_status = if is_admin_reply {
                TICKET_REPLY_REPLIED
            } else {
                TICKET_REPLY_WAITING
            };
            let ticket: Ticket = sqlx::query_as(
                r#"
                UPDATE v2_ticket
                SET reply_status = $1, last_reply_user_id = $2, updated_at = NOW()
                WHERE id = $3
                RETURNING *
                "#,
            )
            .bind(reply_status)
            .bind(replier_user_id)
            .bind(ticket_id)
            .fetch_one(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok((ticket, msg))
        })
    }

    fn close_ticket_admin(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res =
                sqlx::query("UPDATE v2_ticket SET status = $1, updated_at = NOW() WHERE id = $2")
                    .bind(TICKET_STATUS_CLOSED)
                    .bind(ticket_id)
                    .execute(&self.db)
                    .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn close_stale_replied_tickets(&self, cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            let res = sqlx::query(
                r#"
                UPDATE v2_ticket
                SET status = $1, updated_at = NOW()
                WHERE status = $2
                  AND reply_status = $3
                  AND updated_at <= $4
                  AND (last_reply_user_id IS NULL OR last_reply_user_id <> user_id)
                "#,
            )
            .bind(TICKET_STATUS_CLOSED)
            .bind(TICKET_STATUS_OPEN)
            .bind(TICKET_REPLY_REPLIED)
            .bind(cutoff)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }

    fn acquire_ticket_email_throttle(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let key = format!("ticket_sendEmailNotify_{user_id}");
            pg_kv_set_nx(&self.db, &key, "1", 1800).await
        })
    }
}

#[derive(Clone)]
pub struct AdminOpsService {
    store: Arc<dyn AdminOpsStore>,
    settings: SettingService,
    mail: MailService,
    #[allow(dead_code)]
    traffic_reset: TrafficResetService,
}

impl AdminOpsService {
    pub fn new(
        store: Arc<dyn AdminOpsStore>,
        settings: SettingService,
        mail: MailService,
        traffic_reset: TrafficResetService,
    ) -> Self {
        Self {
            store,
            settings,
            mail,
            traffic_reset,
        }
    }

    pub fn from_pg_redis(
        db: PgPool,
        _redis: RuntimeRedisCache,
        settings: SettingService,
        mail: MailService,
        traffic_reset: TrafficResetService,
    ) -> Self {
        Self::new(
            Arc::new(PgRedisAdminOpsStore::new(db)),
            settings,
            mail,
            traffic_reset,
        )
    }

    pub async fn find_order(&self, trade_no: &str) -> AppResult<Option<Order>> {
        self.store.find_order_by_trade_no(trade_no).await
    }

    pub async fn paid(&self, trade_no: &str, callback_no: &str) -> AppResult<bool> {
        let cb = Some(callback_no.trim()).filter(|s| !s.is_empty());
        self.mark_order_paid_internal(trade_no, cb, false).await
    }

    /// Marks an order paid via explicit admin manual settlement, recording `manual_paid = true`
    /// while keeping third-party gateway `callback_no` as `NULL` so multiple manual settlements
    /// on the same payment channel never collide on `uq_v2_order_payment_callback`.
    pub async fn paid_manual(&self, trade_no: &str) -> AppResult<bool> {
        self.mark_order_paid_internal(trade_no, None, true).await
    }

    async fn mark_order_paid_internal(
        &self,
        trade_no: &str,
        callback_no: Option<&str>,
        manual_paid: bool,
    ) -> AppResult<bool> {
        let Some(order) = self.store.find_order_by_trade_no(trade_no).await? else {
            return Err(AppError::business(404, 400202, "订单不存在"));
        };
        if order.status != Order::STATUS_PENDING {
            return Err(AppError::business(400, 400, "只能对待支付的订单进行操作"));
        }

        // `mark_order_processing_tx` returns `None` only when the order left
        // PENDING between the check above and the locked update (a concurrent
        // cancel/complete). That is NOT a successful settlement — fail closed
        // instead of reporting "marked paid" while nothing was settled.
        let transitioned = self
            .store
            .mark_order_processing_tx(trade_no, callback_no, manual_paid, Utc::now())
            .await?;
        let Some(_order) = transitioned else {
            return Err(AppError::business(409, 409, "订单状态已变更，请刷新后重试"));
        };
        // `open()` returns `false` when the order is no longer PROCESSING at
        // open time (a concurrent path moved it). If that path completed it,
        // the settlement genuinely happened; otherwise the order never got
        // its balance/plan and must not be reported as paid.
        let opened = self.open(trade_no).await?;
        if !opened {
            let current = self.store.find_order_by_trade_no(trade_no).await?;
            match current {
                Some(o) if o.status == Order::STATUS_COMPLETED => {}
                _ => {
                    return Err(AppError::business(
                        409,
                        409,
                        "订单结算未完成，请刷新后查看订单状态或检查对账",
                    ));
                }
            }
        }
        Ok(true)
    }

    pub async fn open(&self, trade_no: &str) -> AppResult<bool> {
        let now = Utc::now();
        let policy = AdminOrderOpenPolicy {
            system_reset_method: i16::try_from(
                self.settings.get_i64("reset_traffic_method", 1).await?,
            )
            .unwrap_or(1),
            new_order_event_id: self.settings.get_i64("new_order_event_id", 0).await?,
            renew_order_event_id: self.settings.get_i64("renew_order_event_id", 0).await?,
            change_order_event_id: self.settings.get_i64("change_order_event_id", 0).await?,
        };

        let Some((_order, _user, _plan)) = self.store.open_order_tx(trade_no, now, policy).await?
        else {
            return Ok(false);
        };
        Ok(true)
    }

    pub async fn cancel(&self, trade_no: &str) -> AppResult<bool> {
        let Some(order) = self.store.find_order_by_trade_no(trade_no).await? else {
            return Err(AppError::business(404, 400202, "订单不存在"));
        };
        // Audit pass 2 M-1 / pass 3 P-3: a paid PROCESSING order gets a
        // terminal cancel+refund exit instead of being stuck forever.
        if order.status == Order::STATUS_PROCESSING {
            if !self.store.cancel_processing_order_tx(trade_no).await? {
                return Err(AppError::business(400, 400, "更新失败"));
            }
            return Ok(true);
        }
        if order.status != Order::STATUS_PENDING {
            return Err(AppError::business(
                400,
                400,
                "只能对待支付或处理中的订单进行操作",
            ));
        }
        if !self.store.cancel_order_tx(trade_no).await? {
            return Err(AppError::business(400, 400, "更新失败"));
        }
        Ok(true)
    }

    pub async fn assign_order(&self, req: &AdminOrderAssignRequest) -> AppResult<String> {
        if req.total_amount < 0 {
            return Err(AppError::validation("订单金额不能为负数"));
        }
        let normalized_email = crate::models::normalize_email(&req.email);
        let user = self
            .store
            .find_user_by_email(&normalized_email)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "该用户不存在"))?;
        let plan = self
            .store
            .find_plan_by_id(req.plan_id)
            .await?
            .ok_or_else(|| AppError::business(404, 400202, "该订阅不存在"))?;

        if self.store.has_incomplete_order(user.id).await? {
            return Err(AppError::business(
                400,
                400,
                "该用户还有待支付的订单，无法分配",
            ));
        }

        let now = Utc::now();

        // Audit #27: banned users cannot receive an assigned order.
        if user.banned {
            return Err(AppError::business(400, 400, "该用户已被封禁，无法分配订单"));
        }
        // Audit #27: run the same purchase validation as the checkout path
        // (`create_order_tx`): the period/price must exist, capacity
        // (`plan.capacity_limit`) is enforced via the active-user count,
        // hidden/unsold plans cannot be assigned to new buyers, and a reset
        // package needs an active subscription to the same plan. The
        // returned price is intentionally ignored — the admin sets
        // `total_amount` explicitly (e.g. a free assignment). The
        // `plan_change_enable` policy is NOT enforced here: admin
        // assignment is the manual override that policy tells users to ask
        // for.
        let active_user_count = self.store.count_active_plan_users(plan.id).await?;
        let (period, _plan_price) =
            validate_plan_purchase(&plan, &user, &req.period, active_user_count, now)?;

        // Audit #27: order-type determination aligned with `create_order_tx` —
        // UPGRADE only when the current subscription is still active
        // (`is_active_sub`, lifetime included); RENEWAL likewise covers
        // lifetime holders. Previously an expired holder changing plans was
        // misclassified as UPGRADE and a lifetime holder re-buying the same
        // plan as NEW_PURCHASE.
        let is_active_sub = user.expired_at.is_none_or(|exp| exp > now);
        let order_type = if period == PlanPeriod::ResetTraffic {
            Order::TYPE_RESET_TRAFFIC
        } else if user.plan_id.is_some() && user.plan_id != Some(plan.id) && is_active_sub {
            Order::TYPE_UPGRADE
        } else if user.plan_id == Some(plan.id) && is_active_sub {
            Order::TYPE_RENEWAL
        } else {
            Order::TYPE_NEW_PURCHASE
        };

        let (invite_user_id, commission_balance) = self
            .compute_invite_commission(&user, req.total_amount)
            .await?;

        // Round-17 A17-P2-2 + round-18 A18-P2-1/2: the
        // pre-checks above are only a fast path. The locked
        // assign takes plan -> user (global lock order) and
        // revalidates capacity/purchase/order-type/commission
        // eligibility inside the lock road; the precomputed
        // spec is only the in-memory/test-store fallback.
        let trade_no = random_hex_32();
        let created = match self
            .store
            .assign_order_locked_round18(
                &AssignOrderLockedRound18 {
                    user_id: user.id,
                    plan_id: plan.id,
                    period: req.period.clone(),
                    total_amount: req.total_amount,
                    trade_no: trade_no.clone(),
                    commission_first_time_enable: self
                        .settings
                        .get_bool("commission_first_time_enable", true)
                        .await?,
                    invite_commission_pct: self.settings.get_i64("invite_commission", 10).await?,
                    now,
                },
                &NewAssignedOrder {
                    invite_user_id,
                    user_id: user.id,
                    plan_id: plan.id,
                    order_type,
                    period: period.as_key().to_string(),
                    trade_no,
                    total_amount: req.total_amount,
                    commission_balance,
                },
            )
            .await?
        {
            AssignedOrderInsertRound17::Created(order) => *order,
            AssignedOrderInsertRound17::IncompleteExists => {
                return Err(AppError::business(
                    400,
                    400,
                    "该用户还有待支付的订单，无法分配",
                ));
            }
            AssignedOrderInsertRound17::UserBanned => {
                return Err(AppError::business(400, 400, "该用户已被封禁，无法分配订单"));
            }
            AssignedOrderInsertRound17::UserMissing => {
                return Err(AppError::business(404, 400202, "该用户不存在"));
            }
            AssignedOrderInsertRound17::PlanMissing => {
                return Err(AppError::business(404, 400202, "该订阅不存在"));
            }
        };

        Ok(created.trade_no)
    }

    async fn compute_invite_commission(
        &self,
        user: &User,
        total_amount: i64,
    ) -> AppResult<(Option<i64>, i64)> {
        let Some(inviter_id) = user.invite_user_id else {
            return Ok((None, 0));
        };
        if total_amount <= 0 {
            return Ok((None, 0));
        }
        let Some(inviter) = self.store.find_user_by_id(inviter_id).await? else {
            return Ok((Some(inviter_id), 0));
        };

        let mut commission_type = inviter.commission_type;
        if commission_type == User::COMMISSION_TYPE_SYSTEM {
            let first_only = self
                .settings
                .get_bool("commission_first_time_enable", true)
                .await?;
            commission_type = if first_only {
                User::COMMISSION_TYPE_ONETIME
            } else {
                User::COMMISSION_TYPE_PERIOD
            };
        }

        let eligible = match commission_type {
            User::COMMISSION_TYPE_PERIOD => true,
            User::COMMISSION_TYPE_ONETIME => !self.store.has_valid_paid_order(user.id).await?,
            _ => false,
        };
        if !eligible {
            return Ok((Some(inviter_id), 0));
        }

        // Round-6 V3 (D6-M2): clamp >100% rates (imported dirt).
        let rate = match inviter.commission_rate {
            Some(r) if r > 0 => i64::from(r).min(100),
            _ => self
                .settings
                .get_i64("invite_commission", 10)
                .await?
                .min(100),
        };
        Ok((
            Some(inviter_id),
            compute_percentage_cents(total_amount, rate),
        ))
    }

    pub async fn process_pending_and_processing_orders(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<OrderCheckReport> {
        let mut report = OrderCheckReport::default();
        let timeout_cutoff = now - Duration::hours(2);
        let orders = self
            .store
            .list_actionable_orders(timeout_cutoff, 500)
            .await?;

        for order in orders {
            match order.status {
                Order::STATUS_PENDING if order.created_at <= timeout_cutoff => {
                    match self.store.cancel_order_tx(&order.trade_no).await {
                        Ok(true) => report.cancelled_timeout += 1,
                        Ok(false) => {}
                        Err(err) => {
                            report.errors += 1;
                            error!(trade_no = %order.trade_no, error = %err, detail = %err.log_detail(), "Failed to cancel expired order");
                        }
                    }
                }
                Order::STATUS_PROCESSING => match self.open(&order.trade_no).await {
                    Ok(true) => report.opened_processing += 1,
                    Ok(false) => {}
                    Err(err) => {
                        report.errors += 1;
                        error!(trade_no = %order.trade_no, error = %err, detail = %err.log_detail(), "Failed to open processing order");
                        // Audit pass 2 M-1 / pass 3 P-3: a paid order whose
                        // opening keeps failing must not be retried forever
                        // with no trace. Past the dead-letter age it gets a
                        // durable reconciliation/refund row (once — the
                        // store dedups on repeat sweeps) and stays
                        // PROCESSING until an admin cancels/refunds it.
                        // The 1-minute retry is kept for younger orders.
                        let paid_at = order.paid_at.unwrap_or(order.created_at);
                        if paid_at <= now - Duration::minutes(PROCESSING_DEAD_LETTER_AFTER_MINUTES)
                        {
                            match self
                                .store
                                .record_processing_open_failure(&order, &err.to_string())
                                .await
                            {
                                Ok(Some(reconciliation_id)) => {
                                    report.dead_lettered_processing += 1;
                                    error!(
                                        trade_no = %order.trade_no,
                                        reconciliation_id,
                                        "Paid order stuck in PROCESSING past dead-letter age; recorded reconciliation/refund entry"
                                    );
                                }
                                Ok(None) => {}
                                Err(record_err) => {
                                    report.errors += 1;
                                    error!(
                                        trade_no = %order.trade_no,
                                        error = %record_err,
                                        "Failed to record dead-letter reconciliation for stuck PROCESSING order"
                                    );
                                }
                            }
                        }
                    }
                },
                _ => {}
            }
        }
        if report.cancelled_timeout > 0 || report.opened_processing > 0 {
            info!(
                cancelled = report.cancelled_timeout,
                opened = report.opened_processing,
                "Order sweep completed"
            );
        }
        Ok(report)
    }

    pub async fn settle_commissions(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<CommissionSettlementReport> {
        let mut report = CommissionSettlementReport::default();

        if self
            .settings
            .get_bool("commission_auto_check_enable", true)
            .await?
        {
            let cutoff = now - Duration::days(3);
            report.auto_checked_orders = self.store.promote_due_commissions(cutoff).await?;
        }

        let distribution_enable = self
            .settings
            .get_bool("commission_distribution_enable", false)
            .await?;
        let share_levels: Vec<i64> = if distribution_enable {
            // Audit #15: clamp stored levels so total payout never exceeds
            // `commission_balance` (save-time validation covers new values;
            // this covers levels stored before it).
            normalize_commission_levels(&[
                self.settings
                    .get_i64("commission_distribution_l1", 0)
                    .await?,
                self.settings
                    .get_i64("commission_distribution_l2", 0)
                    .await?,
                self.settings
                    .get_i64("commission_distribution_l3", 0)
                    .await?,
            ])
        } else {
            vec![100]
        };

        let withdraw_close_enable = self
            .settings
            .get_bool("withdraw_close_enable", false)
            .await?;
        let orders = self.store.list_issuing_commission_orders(200).await?;
        if orders.is_empty() {
            return Ok(report);
        }

        // Batch-preload inviter chains across all levels (at most `share_levels.len()` queries
        // instead of up to `orders.len() * 3` sequential `find_user_by_id` N+1 queries).
        let mut users_cache: HashMap<i64, User> = HashMap::new();
        let mut frontier: Vec<i64> = orders.iter().filter_map(|o| o.invite_user_id).collect();
        for _ in 0..share_levels.len() {
            frontier.sort_unstable();
            frontier.dedup();
            frontier.retain(|uid| !users_cache.contains_key(uid));
            if frontier.is_empty() {
                break;
            }
            let fetched = self.store.find_users_by_ids(&frontier).await?;
            let mut next_frontier = Vec::new();
            for (uid, user) in fetched {
                if let Some(parent_id) = user.invite_user_id
                    && !users_cache.contains_key(&parent_id)
                {
                    next_frontier.push(parent_id);
                }
                users_cache.insert(uid, user);
            }
            frontier = next_frontier;
        }

        for order in orders {
            let mut payouts = Vec::new();
            let mut cursor = order.invite_user_id;
            let mut visited = std::collections::HashSet::new();
            // Round-8 A8-P2-2: distinguish "chain legitimately ends"
            // (no parent -- configured shares beyond it simply have
            // nobody to pay) from "chain broken" (a level that SHOULD
            // be paid points at a deleted user or forms a cycle).
            // The broken share must not silently vanish into a
            // partial VALID booking: leave the order ISSUING.
            let mut broken_share_cents: i64 = 0;

            for (level_idx, &level_pct) in share_levels.iter().enumerate() {
                let Some(inviter_id) = cursor else {
                    break;
                };
                let share_cents = compute_percentage_cents(order.commission_balance, level_pct);
                // Round-9 A9-P2-1: broken share = this level AND all
                // later levels (a 0% broken level must not short-
                // circuit the guard and vanish later shares).
                let broken_from_here = |balance: i64| -> i64 {
                    share_levels[level_idx..]
                        .iter()
                        .map(|pct| compute_percentage_cents(balance, *pct))
                        .fold(0i64, i64::saturating_add)
                };
                if !visited.insert(inviter_id) {
                    broken_share_cents = broken_from_here(order.commission_balance);
                    break;
                }
                let Some(inviter) = users_cache.get(&inviter_id) else {
                    broken_share_cents = broken_from_here(order.commission_balance);
                    break;
                };
                if share_cents > 0 {
                    payouts.push(CommissionPayoutEntry {
                        inviter_id,
                        amount_cents: share_cents,
                    });
                }
                cursor = inviter.invite_user_id;
            }
            if broken_share_cents > 0 {
                report.errors += 1;
                warn!(
                    order_id = order.id,
                    broken_share_cents,
                    "Commission chain broken (inviter deleted or cycle); leaving order ISSUING for manual handling instead of partial payout"
                );
                let _ = self.store.touch_commission_order(order.id).await;
                continue;
            }

            match self
                .store
                .settle_single_order_commission_tx(order.id, &payouts, withdraw_close_enable)
                .await
            {
                Ok(paid) => {
                    if paid > 0 {
                        report.settled_orders += 1;
                        report.total_payout_cents = report.total_payout_cents.saturating_add(paid);
                    }
                }
                Err(err) => {
                    report.errors += 1;
                    warn!(order_id = order.id, error = %err, detail = %err.log_detail(), "Commission settlement failed");
                    // Rotate to the back of the queue (A8-P2-2).
                    let _ = self.store.touch_commission_order(order.id).await;
                }
            }
        }
        Ok(report)
    }

    pub async fn reply_ticket_by_admin(
        &self,
        ticket_id: i64,
        message: &str,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> AppResult<(Ticket, TicketMessage, Option<bool>)> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("消息不能为空"));
        }
        // H6: Enforce admin/staff privilege inside the domain service itself (defense in depth)
        if let Some(replier) = self.store.find_user_by_id(admin_user_id).await?
            && !replier.is_admin
            && !replier.is_staff
        {
            return Err(AppError::Forbidden("无权回复工单".to_string()));
        }
        let Some(existing) = self.store.find_ticket(ticket_id).await? else {
            return Err(AppError::business(404, 400202, "工单不存在"));
        };
        let is_admin = admin_user_id != existing.user_id;
        let (ticket, ticket_msg) = self
            .store
            .add_ticket_reply_tx(ticket_id, admin_user_id, trimmed, images, is_admin)
            .await?;

        // The reply is already saved at this point; the notification mail
        // is best-effort, but its outcome is reported to the caller (and
        // logged here with context) instead of swallowed with `let _ =` —
        // the admin must see "reply saved, mail failed", not a plain
        // success. `None` = no mail attempted (throttled, or the owner
        // could not be loaded); `Some(false)` = attempted and failed.
        let mut mail_sent: Option<bool> = None;
        if let Ok(true) = self
            .store
            .acquire_ticket_email_throttle(ticket.user_id)
            .await
            && let Ok(Some(owner)) = self.store.find_user_by_id(ticket.user_id).await
        {
            let app_name = self
                .settings
                .get_string("app_name", "XBoard")
                .await
                .unwrap_or_else(|_| "XBoard".to_string());
            let app_url = self
                .settings
                .get_string("app_url", "")
                .await
                .unwrap_or_default();
            let mut vars = HashMap::new();
            vars.insert("name".to_string(), app_name.clone());
            vars.insert("url".to_string(), frontend_url(&app_url));
            vars.insert(
                "content".to_string(),
                format!(
                    "主题：{}\r\n回复内容：{}",
                    ticket.subject, ticket_msg.message
                ),
            );
            match self
                .mail
                .send_email(SendMailRequest {
                    email: owner.email,
                    subject: format!("您在{app_name}的工单得到了回复"),
                    template_name: "notify".to_string(),
                    template_vars: vars,
                })
                .await
            {
                Ok(None) => mail_sent = Some(true),
                Ok(Some(err_msg)) => {
                    warn!(
                        ticket_id,
                        user_id = ticket.user_id,
                        error = %err_msg,
                        "Ticket-reply notification email failed to send"
                    );
                    mail_sent = Some(false);
                }
                Err(err) => {
                    warn!(
                        ticket_id,
                        user_id = ticket.user_id,
                        error = %err,
                        detail = %err.log_detail(),
                        "Ticket-reply notification email failed to send"
                    );
                    mail_sent = Some(false);
                }
            }
        }
        Ok((ticket, ticket_msg, mail_sent))
    }

    pub async fn close_ticket_admin(&self, ticket_id: i64) -> AppResult<bool> {
        if !self.store.close_ticket_admin(ticket_id).await? {
            return Err(AppError::business(404, 400202, "工单不存在"));
        }
        Ok(true)
    }

    pub async fn close_stale_tickets(&self, now: DateTime<Utc>) -> AppResult<u64> {
        let cutoff = now - Duration::hours(24);
        self.store.close_stale_replied_tickets(cutoff).await
    }
}

impl TelegramTicketReplier for AdminOpsService {
    fn reply_ticket<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        admin_user_id: i64,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + 'a>> {
        Box::pin(async move {
            self.reply_ticket_by_admin(ticket_id, message, Vec::new(), admin_user_id)
                .await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn recon_round_key_uses_max_suffix_not_count_round12() {
        // A12-P2-2: base + :r3 (gap) -> next is r4, not count+1=r3.
        let existing = vec![
            "cancel-processing-7".to_string(),
            "cancel-processing-7:r3".to_string(),
        ];
        assert_eq!(next_recon_round(&existing, "cancel-processing-7"), 4);
        assert_eq!(
            next_recon_round(&["cancel-processing-7".to_string()], "cancel-processing-7"),
            2
        );
        assert_eq!(next_recon_round(&[], "open-failed-7"), 2);
        // Imported high suffix only.
        assert_eq!(
            next_recon_round(&["open-failed-7:r9".to_string()], "open-failed-7"),
            10
        );
        // Round-13 A13-P2-2: i64::MAX / MAX-1 imported suffixes
        // must not panic (overflow-checks) or steer the key.
        for suffix in [i64::MAX, i64::MAX - 1, 1_000_001] {
            assert_eq!(
                next_recon_round(&[format!("open-failed-7:r{suffix}")], "open-failed-7"),
                2,
                "suffix {suffix}"
            );
        }
        // Occupied candidate past the cap is stepped over.
        assert_eq!(
            next_recon_round(
                &[
                    "open-failed-7:r1000000".to_string(),
                    "open-failed-7:r1000001".to_string(),
                ],
                "open-failed-7"
            ),
            1_000_002
        );
    }

    #[test]
    fn dead_letter_record_transaction_shape_round14() {
        // Round-14 A14-P2-1/P2-2/P2-6 concurrency-shape regression:
        // the round-13 report claimed this landing and it was NOT
        // in the source. This shape test fails if the record path
        // loses its transaction / row lock / constant status /
        // payment_id narrowing, or if the close calls drift out
        // of the two cancel_order_tx bodies again. (True
        // concurrent interleaving is staging-asserted; this pins
        // the mechanism that makes the interleaving safe: record
        // holds v2_order FOR UPDATE for the whole write, so
        // open/cancel serialize against it.)
        let src = include_str!("admin_ops.rs");
        let record = src
            .split("fn record_processing_open_failure(")
            .nth(2)
            .expect("record impl present");
        let record = &record[..record.find("fn cancel_processing_order_tx").unwrap()];
        assert!(record.contains("let mut tx = self.db.begin()"), "record tx");
        assert!(
            record.contains("SELECT status FROM v2_order WHERE id = $1 FOR UPDATE"),
            "record row lock"
        );
        assert!(!record.contains("&self.db"), "record must not use pool");
        assert!(!record.contains(".bind(order.status)"), "constant status");
        assert!(record.contains("payment_id IS NOT DISTINCT FROM $3"));
        // Close inside BOTH cancel bodies, absent from mark-paid.
        let admin_cancel = src
            .split("fn cancel_order_tx(&self, trade_no: &str)")
            .nth(2)
            .unwrap();
        let admin_cancel = &admin_cancel[..admin_cancel
            .find("fn record_processing_open_failure")
            .unwrap()];
        assert!(admin_cancel.contains("close_open_failed_recon_tx"));
        let mark = src.split("fn mark_order_processing_tx(").nth(2).unwrap();
        let mark = &mark[..mark.find("fn open_order_tx").unwrap()];
        assert!(!mark.contains("close_open_failed_recon_tx(&mut tx"));
        let order_src = include_str!("order.rs");
        let order_cancel = order_src
            .split("fn cancel_order_tx(")
            .nth(2)
            .expect("order cancel impl");
        let order_cancel = &order_cancel[..order_cancel
            .find("fn cancel_expired_pending_orders_tx")
            .unwrap()];
        assert!(order_cancel.contains("close_open_failed_recon_tx"));
    }

    #[test]
    fn close_terminal_paths_and_coupon_restore_shape_round15() {
        // A15-P2-1/2/3 shape pins (true PG interleaving is
        // staging-asserted): every terminal path closes
        // open_failed, discounted clawback restores the global
        // pool, stock markers backfilled by migration 00007.
        let order_src = include_str!("order.rs");
        for needle in [
            "topup already terminal",
            "order cancelled (late callback)",
            "order already terminal (duplicate callback)",
            "order already terminal (callback retry)",
            "close_open_failed_recon_many_tx",
        ] {
            assert!(order_src.contains(needle), "order.rs missing {needle}");
        }
        let pg_src = include_str!("admin/pg_store.rs");
        assert!(pg_src.matches("round15_close_terminal_paths").count() >= 1);
        assert!(
            pg_src.matches("\"order clawed back\"").count() >= 2,
            "clawback main+repeat close"
        );
        assert!(pg_src.contains("round15_discounted_coupon_restore"));
        assert!(
            !pg_src.contains("if !commission_only && let Some(cid) = order.coupon_id"),
            "discounted must restore global pool too"
        );
        let mig = include_str!(
            "../../../../migrations/20261229000007_round15_coupon_marker_backfill.sql"
        );
        assert!(mig.contains("status IN (3, 4)"));
        assert!(mig.contains("NOT EXISTS"));
        assert!(mig.contains("limit_use IS NOT NULL"));
        let ops_src = include_str!("../ops_cli.rs");
        assert!(ops_src.contains("matches!(status, 0 | 1 | 3 | 4)"));
    }

    #[test]
    fn recon_round_dense_occupied_set_round14() {
        // A14-P2-6: continuous occupied set steps correctly (and
        // via HashSet, not O(n^2) probing).
        let existing: Vec<String> = (2..=5000).map(|n| format!("open-failed-7:r{n}")).collect();
        assert_eq!(next_recon_round(&existing, "open-failed-7"), 5001);
    }

    #[test]
    fn calendar_months_and_commission_percentage_math_are_exact() {
        let jan31 = Utc.with_ymd_and_hms(2026, 1, 31, 12, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(jan31, 1),
            Utc.with_ymd_and_hms(2026, 2, 28, 12, 0, 0).unwrap()
        );
        // R-M1: 00:00-08:00 Beijing month-end case — the old UTC-wall-clock
        // math gave 2026-02-28 20:00 UTC here (one day late in Shanghai).
        // 2026-01-30 20:00 UTC = 2026-01-31 04:00 CST; +1 month clamps to
        // 2026-02-28 04:00 CST = 2026-02-27 20:00 UTC.
        let jan31_early = Utc.with_ymd_and_hms(2026, 1, 30, 20, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(jan31_early, 1),
            Utc.with_ymd_and_hms(2026, 2, 27, 20, 0, 0).unwrap()
        );
        assert_eq!(compute_percentage_cents(1999, 15), 299);
        assert_eq!(compute_percentage_cents(10000, 60), 6000);
    }

    #[test]
    fn normalize_commission_levels_caps_total_at_100() {
        // Audit #15: settlement clamp — total payout never exceeds the
        // commission balance, even for levels stored before validation.
        assert_eq!(normalize_commission_levels(&[50, 30, 20]), vec![50, 30, 20]);
        assert_eq!(normalize_commission_levels(&[100]), vec![100]);
        assert_eq!(normalize_commission_levels(&[60, 60, 60]), vec![33, 33, 33]);
        assert_eq!(normalize_commission_levels(&[100, 100, 0]), vec![50, 50, 0]);
        assert_eq!(normalize_commission_levels(&[0, 0, 0]), vec![0, 0, 0]);
        assert_eq!(normalize_commission_levels(&[-10, 50, 50]), vec![0, 50, 50]);
        assert_eq!(normalize_commission_levels(&[101]), vec![100]);
        let capped = normalize_commission_levels(&[70, 60, 50]);
        assert!(capped.iter().sum::<i64>() <= 100);
        // Floored proportional shares still total <= 100 in aggregate payout.
        let balance = 10_000i64;
        let payout: i64 = capped
            .iter()
            .map(|p| compute_percentage_cents(balance, *p))
            .sum();
        assert!(payout <= balance);
    }

    #[test]
    fn round16_close_terminal_guard_shape() {
        // A16-P2-1/P2-2 shape pins (true PG interleaving is
        // staging-asserted): terminal-only close guard, early /
        // gateway / admin call sites, RETURNING actual-flipped
        // surplus close, admin registration row lock.
        let ops_src = include_str!("admin_ops.rs");
        assert!(ops_src.contains("!matches!(order_status, 0 | 1)"));
        assert!(ops_src.contains("EXISTS(SELECT 1 FROM v2_order_clawback"));
        assert!(ops_src.contains("round16_close_actual_flipped"));
        let order_src = include_str!("order.rs");
        assert!(
            order_src
                .matches("close_open_failed_if_terminal_round16")
                .count()
                >= 8,
            "early/gateway close call sites"
        );
        assert!(order_src.contains("round16_close_actual_flipped"));
        let pg_src = include_str!("admin/pg_store.rs");
        assert!(
            pg_src
                .matches("close_open_failed_if_terminal_round16")
                .count()
                >= 2,
            "admin status/registration close call sites"
        );
        assert!(
            pg_src.matches("FOR UPDATE OF o").count() >= 2,
            "admin registration locks order row in same tx"
        );
        assert!(pg_src.contains("round16_close_actual_flipped"));
    }
    #[test]
    fn round18_assign_plan_user_lock_shape() {
        // A18-P2-1/2 shape pins (true PG concurrency is
        // staging-asserted): the locked assign takes plan
        // FOR UPDATE before user FOR UPDATE, and capacity
        // count / validate / ONETIME eligibility run inside
        // that transaction, not on lock-free snapshots.
        let ops_src = include_str!("admin_ops.rs");
        // Round-19: Pg body lives in the once-attempt fn
        // (retry wrapper keeps the trait name).
        let start = ops_src
            .match_indices("async fn assign_order_locked_once_round19(")
            .next()
            .expect("pg locked assign exists")
            .0;
        let body = &ops_src[start..(start + 12000).min(ops_src.len())];
        let plan_lock = body.find("FROM v2_plan WHERE id = $1 FOR UPDATE").unwrap();
        let user_lock = body.find("FROM v2_user WHERE id = $1 FOR UPDATE").unwrap();
        assert!(plan_lock < user_lock, "plan -> user global lock order");
        assert!(body.contains("validate_plan_purchase(&plan, &user"));
        assert!(body.contains("capacity_limit.is_some()"));
        assert!(body.contains("COMMISSION_TYPE_ONETIME"));
        assert!(body.contains("has_valid"));
        let _ = start;
    }
}
