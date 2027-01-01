use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Duration, Utc};
use md5::{Digest, Md5};
use serde_json::{Map, Value, json};
use sqlx::types::Json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::build_router_with_openapi;
use xboard_api::state::AppState;
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::error::{AppError, AppResult};
use xboard_core::models::{
    CommissionLog, Coupon, GiftCardCode, GiftCardTemplate, GiftCardUsage, InviteCode, Knowledge,
    Notice, Order, Payment, PersonalAccessToken, Plan, PlanPeriod, Server, ServerMachine,
    ServerType, StatUser, Ticket, TicketMessage, User,
};
use xboard_core::payments::{PaymentGatewayRegistry, hmac_sha256_hex, join_raw_sorted, md5_hex};
use xboard_core::services::coupon::{CouponService, CouponStore, validate_coupon_rules};
use xboard_core::services::gift_card::{
    CARD_TYPE_MYSTERY, CODE_STATUS_USED, GiftCardCheckSnapshot, GiftCardEligibilityContext,
    GiftCardRedeemResponse, GiftCardService, GiftCardStore, GiftCardUsageRow,
    calculate_actual_rewards, check_gift_card_eligibility, gift_traffic_gb_value_to_bytes,
    parse_invite_reward_rate_bps, plan_grant_validity_days, reward_value_as_i64,
    rewards_require_active_plan, rewards_require_any_plan, validate_code_and_template_active,
};
use xboard_core::services::guest::{PlanWithActiveCount, plan_transfer_to_bytes};
use xboard_core::services::order::{
    AdminOrderAssignRequest, CheckoutPrepareResult, DEFAULT_ORDER_TIMEOUT_SECS, OrderPolicyConfig,
    OrderSaveRequest, OrderService, OrderStore, OrderWithRelations, PaidOutcome,
    compute_commission_balance, compute_discounts, compute_onetime_surplus,
    compute_periodic_surplus, currency_matches, generate_order_no, validate_topup_amount_cents,
};
use xboard_core::services::payment::{PaymentService, PaymentStore, compute_handling_amount};
use xboard_core::services::plan::{PlanService, PlanStore, validate_plan_purchase};
use xboard_core::services::ticket::{
    TICKET_REPLY_REPLIED, TICKET_REPLY_WAITING, TICKET_STATUS_CLOSED, TICKET_STATUS_OPEN,
    TicketService, TicketStore,
};
use xboard_core::services::traffic_reset::{add_months_clamped, calculate_next_reset_time};
use xboard_core::services::user::{UserCenterService, UserCenterStore, UserInviteStatsRaw};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const GB: i64 = 1_073_741_824;

// =============================================================================
// Serialized Transactional In-Memory Harness (mirrors PG FOR UPDATE semantics)
// =============================================================================

#[derive(Default)]
struct CommerceDb {
    settings_db: HashMap<String, Option<String>>,
    settings_cache: Option<HashMap<String, String>>,
    kv_cache: HashMap<String, String>,
    users: Vec<User>,
    plans: Vec<Plan>,
    coupons: Vec<Coupon>,
    payments: Vec<Payment>,
    orders: Vec<Order>,
    gift_templates: Vec<GiftCardTemplate>,
    gift_codes: Vec<GiftCardCode>,
    gift_usages: Vec<GiftCardUsage>,
    tickets: Vec<Ticket>,
    ticket_messages: Vec<TicketMessage>,
    invite_codes: Vec<InviteCode>,
    commission_logs: Vec<CommissionLog>,
    notices: Vec<Notice>,
    knowledges: Vec<Knowledge>,
    servers: Vec<Server>,
    stat_users: Vec<StatUser>,
    sessions: Vec<PersonalAccessToken>,
    next_id: i64,
    // F-AT-5: checkout-time currency snapshot per order
    // (`v2_order_payment_attempt.currency` in production), so the
    // harness can enforce the B-L-1 currency check instead of
    // ignoring the callback currency entirely.
    checkout_currency: HashMap<String, Option<String>>,
}

impl CommerceDb {
    fn alloc_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

#[derive(Clone, Default)]
struct TransactionalHarness {
    db: Arc<Mutex<CommerceDb>>,
}

impl SettingStore for TransactionalHarness {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async move { Ok(self.db.lock().await.settings_cache.clone()) })
    }

    fn save_to_cache(&self, raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        let cloned = raw.clone();
        Box::pin(async move {
            self.db.lock().await.settings_cache = Some(cloned);
            Ok(())
        })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.db.lock().await.settings_cache = None;
            Ok(())
        })
    }

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move { Ok(self.db.lock().await.settings_db.clone()) })
    }

    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            let mut db = self.db.lock().await;
            for (k, v) in owned {
                db.settings_db.insert(k, v);
            }
            Ok(())
        })
    }

    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = name.to_ascii_lowercase();
        Box::pin(async move {
            self.db.lock().await.settings_db.remove(&key);
            Ok(())
        })
    }
}

impl AuthRepository for TransactionalHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .users
                .iter()
                .find(|u| u.id == user_id)
                .map(AuthenticatedUser::from))
        })
    }

    fn find_user_by_sanctum_hash(
        &self,
        token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        let hash = token_sha256_hex.to_string();
        Box::pin(async move {
            let db = self.db.lock().await;
            let Some(pat) = db.sessions.iter().find(|s| s.token == hash) else {
                return Ok(None);
            };
            let Some(user) = db.users.iter().find(|u| u.id == pat.tokenable_id) else {
                return Ok(None);
            };
            let mut principal = AuthenticatedUser::from(user);
            principal.session_id = Some(pat.id);
            Ok(Some(principal))
        })
    }

    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_server(
        &self,
        _node_id_or_code: &str,
        _node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_machine(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_machine_node(
        &self,
        _machine_id: i64,
        _node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }

    fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl PlanStore for TransactionalHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned())
        })
    }

    fn find_plan_with_active_count(
        &self,
        plan_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PlanWithActiveCount>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let Some(plan) = db.plans.iter().find(|p| p.id == plan_id).cloned() else {
                return Ok(None);
            };
            let now = Utc::now();
            let active_users = db
                .users
                .iter()
                .filter(|u| u.plan_id == Some(plan.id) && u.expired_at.is_none_or(|e| e >= now))
                .count() as i64;
            Ok(Some(PlanWithActiveCount { plan, active_users }))
        })
    }

    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let now = Utc::now();
            let mut plans: Vec<Plan> = db
                .plans
                .iter()
                .filter(|p| p.show && p.sell)
                .cloned()
                .collect();
            plans.sort_by_key(|p| (p.sort.unwrap_or(i32::MAX), p.id));
            Ok(plans
                .into_iter()
                .map(|plan| {
                    let active_users = db
                        .users
                        .iter()
                        .filter(|u| {
                            u.plan_id == Some(plan.id) && u.expired_at.is_none_or(|e| e >= now)
                        })
                        .count() as i64;
                    PlanWithActiveCount { plan, active_users }
                })
                .collect())
        })
    }
}

impl CouponStore for TransactionalHarness {
    fn find_coupon_by_code(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Coupon>>> {
        let code = code.to_string();
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .coupons
                .iter()
                .find(|c| c.code == code)
                .cloned())
        })
    }

    fn count_user_coupon_usage(
        &self,
        coupon_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<i64>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let cnt = db
                .orders
                .iter()
                .filter(|o| {
                    o.coupon_id == Some(coupon_id)
                        && o.user_id == user_id
                        && o.status != Order::STATUS_PENDING
                        && o.status != Order::STATUS_CANCELLED
                })
                .count() as i64;
            Ok(cnt)
        })
    }
}

impl PaymentStore for TransactionalHarness {
    fn list_enabled_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        Box::pin(async move {
            let mut list: Vec<Payment> = self
                .db
                .lock()
                .await
                .payments
                .iter()
                .filter(|p| p.enable)
                .cloned()
                .collect();
            list.sort_by_key(|p| (p.sort.unwrap_or(i32::MAX), p.id));
            Ok(list)
        })
    }

    fn find_payment_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .payments
                .iter()
                .find(|p| p.id == id)
                .cloned())
        })
    }

    fn find_payment_by_uuid(&self, uuid: &str) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        let u = uuid.to_string();
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .payments
                .iter()
                .find(|p| p.uuid == u)
                .cloned())
        })
    }

    // R-M8 fallout: the behaviour gate treats a missing `v2_plugins` row
    // as disabled, and this harness has no plugin table — it models a
    // fresh install where the Phase 0 migration seeded the builtins as
    // enabled, so every plugin lookup reports enabled.
    fn is_plugin_enabled(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        Box::pin(async { Ok(Some(true)) })
    }
}

impl OrderStore for TransactionalHarness {
    fn create_order_tx(
        &self,
        user_id: i64,
        req: OrderSaveRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async move {
            // Exclusive mutex simulates PostgreSQL transaction + SELECT ... FOR UPDATE serialization
            let mut db = self.db.lock().await;

            let user = db
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

            if db
                .orders
                .iter()
                .any(|o| o.user_id == user.id && (o.status == 0 || o.status == 1))
            {
                return Err(AppError::business(
                    400,
                    400,
                    "You have an unpaid or pending order, please try again later or cancel it",
                ));
            }

            let plan = db
                .plans
                .iter()
                .find(|p| p.id == req.plan_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "Subscription plan does not exist"))?;

            let active_users = db
                .users
                .iter()
                .filter(|u| u.plan_id == Some(plan.id) && u.expired_at.is_none_or(|e| e >= now))
                .count() as i64;

            let (period, base_amount) =
                validate_plan_purchase(&plan, &user, &req.period, active_users, now)?;

            // Validate coupon BEFORE mutating anything (transactional atomicity!)
            let coupon_idx = if let Some(ref raw_code) = req.coupon_code
                && !raw_code.trim().is_empty()
            {
                let code = raw_code.trim();
                let idx = db
                    .coupons
                    .iter()
                    .position(|c| c.code == code)
                    .ok_or_else(|| AppError::business(400, 400, "Invalid coupon"))?;
                let c = &db.coupons[idx];
                let used = db
                    .orders
                    .iter()
                    .filter(|o| {
                        o.coupon_id == Some(c.id)
                            && o.user_id == user.id
                            && o.status != 0
                            && o.status != 2
                    })
                    .count() as i64;
                validate_coupon_rules(c, Some(plan.id), Some(period.as_key()), used, now)?;
                Some(idx)
            } else {
                None
            };

            let coupon_ref = coupon_idx.map(|i| db.coupons[i].clone());
            let (discount_amount, mut total_amount) =
                compute_discounts(base_amount, coupon_ref.as_ref(), user.discount);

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
                        let last_onetime = db
                            .orders
                            .iter()
                            .filter(|o| {
                                o.user_id == user.id
                                    && o.period == "onetime"
                                    && o.status == Order::STATUS_COMPLETED
                            })
                            .max_by_key(|o| o.id)
                            .cloned();
                        if let Some(last) = last_onetime {
                            let paid = last
                                .total_amount
                                .saturating_add(last.balance_amount.unwrap_or(0));
                            let s = compute_onetime_surplus(
                                paid,
                                user.transfer_enable,
                                user.total_used_traffic(),
                            );
                            let ids = db
                                .orders
                                .iter()
                                .filter(|o| {
                                    o.user_id == user.id
                                        && o.period != "reset_traffic"
                                        && o.status == Order::STATUS_COMPLETED
                                })
                                .map(|o| o.id)
                                .collect();
                            (s, ids)
                        } else {
                            (0, Vec::new())
                        }
                    } else {
                        let completed: Vec<Order> = db
                            .orders
                            .iter()
                            .filter(|o| {
                                o.user_id == user.id
                                    && o.period != "reset_traffic"
                                    && o.period != "onetime"
                                    && o.status == Order::STATUS_COMPLETED
                            })
                            .cloned()
                            .collect();
                        let curr_plan_bytes = user.plan_id.and_then(|pid| {
                            db.plans
                                .iter()
                                .find(|p| p.id == pid)
                                .map(|p| plan_transfer_to_bytes(p.transfer_enable))
                        });
                        compute_periodic_surplus(
                            &completed,
                            now,
                            curr_plan_bytes,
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

            // Commit mutations atomically: coupon limit decrement + balance deduction + insert order
            let mut coupon_id = None;
            if let Some(idx) = coupon_idx {
                if let Some(ref mut rem) = db.coupons[idx].limit_use {
                    if *rem <= 0 {
                        return Err(AppError::business(
                            400,
                            400,
                            "This coupon is no longer available",
                        ));
                    }
                    *rem -= 1;
                }
                coupon_id = Some(db.coupons[idx].id);
            }

            let mut balance_amount = None;
            if user.balance > 0 && total_amount > 0 {
                let deduct = user.balance.min(total_amount);
                let u_mut = db.users.iter_mut().find(|u| u.id == user.id).unwrap();
                if u_mut.balance < deduct {
                    return Err(AppError::business(400, 400, "Insufficient balance"));
                }
                u_mut.balance -= deduct;
                balance_amount = Some(deduct);
                total_amount -= deduct;
            }

            let mut invite_user_id = None;
            let mut commission_balance = 0;
            if let Some(inv_id) = user.invite_user_id
                && total_amount > 0
            {
                invite_user_id = Some(inv_id);
                if let Some(inviter) = db.users.iter().find(|u| u.id == inv_id) {
                    let eff_type = if inviter.commission_type == User::COMMISSION_TYPE_SYSTEM {
                        if policy.commission_first_time_enable {
                            User::COMMISSION_TYPE_ONETIME
                        } else {
                            User::COMMISSION_TYPE_PERIOD
                        }
                    } else {
                        inviter.commission_type
                    };
                    let eligible = match eff_type {
                        User::COMMISSION_TYPE_PERIOD => true,
                        User::COMMISSION_TYPE_ONETIME => !db
                            .orders
                            .iter()
                            .any(|o| o.user_id == user.id && o.status != 0 && o.status != 2),
                        _ => false,
                    };
                    if eligible {
                        let rate = inviter
                            .commission_rate
                            .map(i64::from)
                            .filter(|&r| r > 0)
                            .unwrap_or(policy.invite_commission_pct);
                        commission_balance = compute_commission_balance(total_amount, rate);
                    }
                }
            }

            let id = db.alloc_id();
            let order = Order {
                id,
                invite_user_id,
                user_id: user.id,
                plan_id: plan.id,
                coupon_id,
                payment_id: None,
                order_type,
                period: period.as_key().to_string(),
                trade_no: generate_order_no(now),
                callback_no: None,
                manual_paid: false,
                total_amount,
                handling_amount: None,
                discount_amount,
                surplus_amount,
                surplus_credit,
                balance_amount,
                surplus_order_ids: surplus_order_ids.map(Json),
                status: Order::STATUS_PENDING,
                commission_status: 0,
                commission_balance,
                actual_commission_balance: None,
                paid_at: None,
                created_at: now,
                updated_at: now,
            };
            db.orders.push(order.clone());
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
            let amount_cents = validate_topup_amount_cents(amount_cents)?;
            let mut db = self.db.lock().await;
            let user = db
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
            if db
                .orders
                .iter()
                .any(|o| o.user_id == user.id && (o.status == 0 || o.status == 1))
            {
                return Err(AppError::business(
                    400,
                    400,
                    "You have an unpaid or pending order, please try again later or cancel it",
                ));
            }
            let id = db.alloc_id();
            let order = Order {
                id,
                invite_user_id: None,
                user_id: user.id,
                plan_id: 0,
                coupon_id: None,
                payment_id: None,
                order_type: Order::TYPE_TOPUP,
                period: "topup".to_string(),
                trade_no: generate_order_no(now),
                callback_no: None,
                manual_paid: false,
                total_amount: amount_cents,
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                balance_amount: None,
                surplus_order_ids: None,
                status: Order::STATUS_PENDING,
                commission_status: 0,
                commission_balance: 0,
                actual_commission_balance: None,
                paid_at: None,
                created_at: now,
                updated_at: now,
            };
            db.orders.push(order.clone());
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
            let mut db = self.db.lock().await;
            let order = db
                .orders
                .iter_mut()
                .find(|o| o.trade_no == trade_no && o.user_id == user_id && o.status == 0)
                .ok_or_else(|| {
                    AppError::business(400, 400, "Order does not exist or has been paid")
                })?;

            if order.total_amount == 0 {
                return Ok(CheckoutPrepareResult::FreeCompleted);
            }
            let payment = payment
                .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;
            let handling = compute_handling_amount(
                order.total_amount,
                payment.handling_fee_fixed,
                payment.handling_fee_percent_bps,
            );
            order.handling_amount = handling;
            order.payment_id = Some(payment.id);
            let payable = order.total_amount.saturating_add(handling.unwrap_or(0));
            let prepared = CheckoutPrepareResult::RequiresGateway {
                order: Box::new(order.clone()),
                payable_total_amount: payable,
                checkout_attempt_id: None,
            };
            // F-AT-5: snapshot the checkout currency for the
            // settlement-time currency check (B-L-1). Done after
            // the order borrow ends — the map and the order list
            // cannot be borrowed at once through the guard.
            db.checkout_currency.insert(trade_no, currency);
            Ok(prepared)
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
            let trimmed_cb = callback_no.trim().to_string();
            let order_id = {
                let mut db = self.db.lock().await;
                // F-AT-5: read the checkout currency snapshot
                // before the order borrow starts — the map and the
                // order list cannot be borrowed at once.
                let stored_currency = db.checkout_currency.get(&trade_no).cloned().flatten();
                if let Some(vpid) = verified_payment_id {
                    let bound_pid = db
                        .orders
                        .iter()
                        .find(|o| o.trade_no == trade_no)
                        .and_then(|o| o.payment_id);
                    match bound_pid {
                        Some(pid) if pid == vpid => {}
                        Some(_) => {
                            return Err(AppError::business(400, 400, "Payment channel mismatch"));
                        }
                        None => {
                            return Err(AppError::business(
                                400,
                                400,
                                "Order has no bound payment channel",
                            ));
                        }
                    }
                }
                if !trimmed_cb.is_empty() {
                    let existing_pid = db
                        .orders
                        .iter()
                        .find(|o| o.trade_no == trade_no)
                        .and_then(|o| o.payment_id);
                    let dup = db.orders.iter().any(|o| {
                        o.trade_no != trade_no
                            && o.payment_id == existing_pid
                            && o.callback_no.as_deref() == Some(trimmed_cb.as_str())
                    });
                    if dup {
                        return Err(AppError::business(
                            409,
                            409,
                            "Duplicate payment callback_no",
                        ));
                    }
                }
                let order = db
                    .orders
                    .iter_mut()
                    .find(|o| o.trade_no == trade_no)
                    .ok_or_else(|| AppError::business(400, 400202, "order is not found"))?;
                // AQ-L1: same owner check as the PG implementation —
                // a stamped user id must match the order's owner.
                // F-AT-4: like production, a mismatch records
                // `AmountMismatchRecorded` (the caller acks the
                // gateway) instead of a bare 400 — this harness has
                // no reconciliation table, so `reconciliation_id`
                // is 0; the durable row is pinned by the PG test.
                if let Some(uid) = verified_user_id
                    && uid != order.user_id
                {
                    let expected = order.amount_with_handling();
                    return Ok(PaidOutcome::AmountMismatchRecorded {
                        order_id: order.id,
                        trade_no: order.trade_no.clone(),
                        reconciliation_id: 0,
                        paid_amount_cents: paid_amount_cents.unwrap_or(0).max(0),
                        expected_amount_cents: expected,
                        reason: "user_mismatch".to_string(),
                        inserted: true,
                    });
                }
                if order.status != Order::STATUS_PENDING {
                    let st = order.status;
                    let oid = order.id;
                    drop(db);
                    if st == Order::STATUS_PROCESSING
                        && let Some(opened) =
                            self.open_processing_order_tx(oid, policy, now).await?
                    {
                        return Ok(PaidOutcome::Opened {
                            order_id: opened.id,
                            trade_no: opened.trade_no,
                            duplicate_alert: None,
                        });
                    }
                    return Ok(PaidOutcome::already_processed(st));
                }
                // F-AT-5: same exact-amount rule as production —
                // an over-paid callback must not settle either
                // (this harness used to accept `paid >= expected`).
                // A mismatch records `AmountMismatchRecorded` (the
                // caller acks the gateway); the durable row is
                // pinned by the PG tests.
                if let Some(paid_cents) = paid_amount_cents {
                    let expected = order.amount_with_handling();
                    if paid_cents != expected {
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no.clone(),
                            reconciliation_id: 0,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected,
                            reason: "amount_mismatch".to_string(),
                            inserted: true,
                        });
                    }
                    // F-AT-5: the callback currency must match the
                    // currency snapshotted at checkout (B-L-1) —
                    // this harness used to ignore it entirely.
                    if !currency_matches(stored_currency.as_deref(), verified_currency.as_deref()) {
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no.clone(),
                            reconciliation_id: 0,
                            paid_amount_cents: paid_cents,
                            expected_amount_cents: expected,
                            reason: "currency_mismatch".to_string(),
                            inserted: true,
                        });
                    }
                }
                order.status = Order::STATUS_PROCESSING;
                order.paid_at = Some(now);
                order.callback_no = Some(trimmed_cb);
                order.updated_at = now;
                order.id
            };

            if let Some(opened) = self.open_processing_order_tx(order_id, policy, now).await? {
                Ok(PaidOutcome::Opened {
                    order_id: opened.id,
                    trade_no: opened.trade_no,
                    duplicate_alert: None,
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
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let Some(order_idx) = db.orders.iter().position(|o| o.id == order_id) else {
                return Ok(None);
            };
            if db.orders[order_idx].status != Order::STATUS_PROCESSING {
                return Ok(None);
            }
            let order = db.orders[order_idx].clone();
            // Top-up branch (mirrors `PgOrderStore::open_topup_order_inner`):
            // credit `total_amount` to the balance only — never look up a
            // plan, never touch plan entitlements. The plan lookup below
            // would fail for `plan_id = 0`, so this must come first.
            if order.order_type == Order::TYPE_TOPUP {
                let user = db
                    .users
                    .iter_mut()
                    .find(|u| u.id == order.user_id)
                    .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
                user.balance = user.balance.saturating_add(order.total_amount);
                user.updated_at = now;
                db.orders[order_idx].status = Order::STATUS_COMPLETED;
                db.orders[order_idx].updated_at = now;
                return Ok(Some(db.orders[order_idx].clone()));
            }
            let plan = db
                .plans
                .iter()
                .find(|p| p.id == order.plan_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "订阅不存在"))?;

            if let Some(ref ids) = order.surplus_order_ids {
                for o in &mut db.orders {
                    if ids.0.contains(&o.id) {
                        o.status = Order::STATUS_DISCOUNTED;
                        o.updated_at = now;
                    }
                }
            }

            let user = db
                .users
                .iter_mut()
                .find(|u| u.id == order.user_id)
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

            if let Some(credit) = order.surplus_credit
                && credit > 0
            {
                user.balance = user.balance.saturating_add(credit);
            }

            let period = PlanPeriod::parse_flexible(&order.period).unwrap();
            let plan_bytes = plan_transfer_to_bytes(plan.transfer_enable);
            match period {
                PlanPeriod::Onetime => {
                    user.u = 0;
                    user.d = 0;
                    user.reset_count += 1;
                    user.last_reset_at = Some(now);
                    user.transfer_enable = plan_bytes;
                    user.plan_id = Some(plan.id);
                    user.group_id = plan.group_id;
                    user.expired_at = None;
                    user.next_reset_at = None;
                }
                PlanPeriod::ResetTraffic => {
                    user.u = 0;
                    user.d = 0;
                    user.reset_count += 1;
                    user.last_reset_at = Some(now);
                    user.next_reset_at = calculate_next_reset_time(
                        user,
                        Some(&plan),
                        policy.system_reset_method,
                        now,
                    );
                }
                _ => {
                    let months = period.months().unwrap();
                    let was_lifetime = user.expired_at.is_none();
                    if order.order_type == Order::TYPE_UPGRADE {
                        user.expired_at = Some(now);
                    }
                    let base = user.expired_at.map(|e| e.max(now)).unwrap_or(now);
                    user.transfer_enable = plan_bytes;
                    user.plan_id = Some(plan.id);
                    user.group_id = plan.group_id;
                    user.expired_at = Some(add_months_clamped(base, months));
                    if was_lifetime || order.order_type == Order::TYPE_NEW_PURCHASE {
                        user.u = 0;
                        user.d = 0;
                        user.reset_count += 1;
                        user.last_reset_at = Some(now);
                    }
                    user.next_reset_at = calculate_next_reset_time(
                        user,
                        Some(&plan),
                        policy.system_reset_method,
                        now,
                    );
                }
            }
            user.speed_limit = plan.speed_limit;
            user.device_limit = plan.device_limit;
            user.updated_at = now;

            db.orders[order_idx].status = Order::STATUS_COMPLETED;
            db.orders[order_idx].updated_at = now;
            Ok(Some(db.orders[order_idx].clone()))
        })
    }

    fn cancel_order_tx(
        &self,
        trade_no: String,
        user_id_filter: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let idx = db
                .orders
                .iter()
                .position(|o| o.trade_no == trade_no)
                .ok_or_else(|| AppError::business(400, 400, "Order does not exist"))?;

            if let Some(uid) = user_id_filter
                && db.orders[idx].user_id != uid
            {
                return Err(AppError::business(400, 400, "Order does not exist"));
            }
            if db.orders[idx].status != Order::STATUS_PENDING {
                return Err(AppError::business(
                    400,
                    400,
                    "You can only cancel pending orders",
                ));
            }
            db.orders[idx].status = Order::STATUS_CANCELLED;
            let refund = db.orders[idx].balance_amount.unwrap_or(0);
            let uid = db.orders[idx].user_id;
            if refund > 0
                && let Some(u) = db.users.iter_mut().find(|u| u.id == uid)
            {
                u.balance = u.balance.saturating_add(refund);
            }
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
            let trade_nos: Vec<String> = {
                let db = self.db.lock().await;
                db.orders
                    .iter()
                    .filter(|o| o.status == Order::STATUS_PENDING && o.created_at <= cutoff)
                    .map(|o| o.trade_no.clone())
                    .collect()
            };
            let mut cancelled = Vec::new();
            for tn in trade_nos {
                if let Ok(true) = self.cancel_order_tx(tn.clone(), None).await {
                    cancelled.push(tn);
                }
            }
            Ok(cancelled)
        })
    }

    fn list_user_orders(
        &self,
        user_id: i64,
        status: Option<i16>,
    ) -> BoxFuture<'_, AppResult<Vec<(Order, Option<Plan>)>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let mut list: Vec<Order> = db
                .orders
                .iter()
                .filter(|o| o.user_id == user_id && status.is_none_or(|st| o.status == st))
                .cloned()
                .collect();
            list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
            Ok(list
                .into_iter()
                .map(|o| {
                    let p = db.plans.iter().find(|p| p.id == o.plan_id).cloned();
                    (o, p)
                })
                .collect())
        })
    }

    fn find_user_order_detail(
        &self,
        user_id: i64,
        trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<OrderWithRelations>>> {
        let tn = trade_no.to_string();
        Box::pin(async move {
            let db = self.db.lock().await;
            let Some(order) = db
                .orders
                .iter()
                .find(|o| o.user_id == user_id && o.trade_no == tn)
                .cloned()
            else {
                return Ok(None);
            };
            let plan = db.plans.iter().find(|p| p.id == order.plan_id).cloned();
            let payment = order
                .payment_id
                .and_then(|pid| db.payments.iter().find(|p| p.id == pid).cloned());
            let surplus_orders = order
                .surplus_order_ids
                .as_ref()
                .map(|ids| {
                    db.orders
                        .iter()
                        .filter(|o| ids.0.contains(&o.id))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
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
        let tn = trade_no.to_string();
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .orders
                .iter()
                .find(|o| o.user_id == user_id && o.trade_no == tn)
                .map(|o| o.status))
        })
    }

    fn assign_order_tx(
        &self,
        req: AdminOrderAssignRequest,
        _policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<String>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let user = db
                .users
                .iter()
                .find(|u| u.email == req.email)
                .cloned()
                .ok_or_else(|| AppError::business(404, 400202, "该用户不存在"))?;
            let id = db.alloc_id();
            let trade_no = generate_order_no(now);
            db.orders.push(Order {
                id,
                invite_user_id: user.invite_user_id,
                user_id: user.id,
                plan_id: req.plan_id,
                coupon_id: None,
                payment_id: None,
                order_type: Order::TYPE_NEW_PURCHASE,
                period: req.period,
                trade_no: trade_no.clone(),
                callback_no: None,
                manual_paid: false,
                total_amount: req.total_amount,
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                balance_amount: None,
                surplus_order_ids: None,
                status: Order::STATUS_PENDING,
                commission_status: 0,
                commission_balance: 0,
                actual_commission_balance: None,
                paid_at: None,
                created_at: now,
                updated_at: now,
            });
            Ok(trade_no)
        })
    }
}

impl GiftCardStore for TransactionalHarness {
    fn load_check_snapshot(
        &self,
        user_id: i64,
        code_str: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardCheckSnapshot>> {
        let code_str = code_str.to_string();
        Box::pin(async move {
            let db = self.db.lock().await;
            let code = db
                .gift_codes
                .iter()
                .find(|c| c.code == code_str)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "兑换码不存在"))?;
            let template = db
                .gift_templates
                .iter()
                .find(|t| t.id == code.template_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "该礼品卡类型不存在"))?;
            let user = db
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "用户信息未提供"))?;
            let has_completed_order = db
                .orders
                .iter()
                .any(|o| o.user_id == user_id && o.status == Order::STATUS_COMPLETED);
            let usages: Vec<&GiftCardUsage> = db
                .gift_usages
                .iter()
                .filter(|u| u.template_id == template.id && u.user_id == user_id)
                .collect();
            let user_usage_count = usages.len() as i64;
            let last_usage_at = usages.iter().map(|u| u.created_at).max();
            let invitee_count = db
                .users
                .iter()
                .filter(|u| u.invite_user_id == Some(user_id))
                .count() as i64;
            let template_usage_count = db
                .gift_usages
                .iter()
                .filter(|u| u.template_id == template.id)
                .count() as i64;
            let reward_plan = template
                .rewards
                .0
                .get("plan_id")
                .and_then(Value::as_i64)
                .and_then(|pid| db.plans.iter().find(|p| p.id == pid).cloned());

            Ok(GiftCardCheckSnapshot {
                code,
                template,
                user,
                has_completed_order,
                user_usage_count,
                last_usage_at,
                invitee_count,
                template_usage_count,
                reward_plan,
            })
        })
    }

    fn redeem_tx(
        &self,
        user_id: i64,
        code_str: String,
        ip_address: Option<String>,
        user_agent: Option<String>,
        _system_reset_method: i16,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<GiftCardRedeemResponse>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let code_idx = db
                .gift_codes
                .iter()
                .position(|c| c.code == code_str)
                .ok_or_else(|| AppError::business(400, 400, "兑换码不存在"))?;
            let code = db.gift_codes[code_idx].clone();
            let template = db
                .gift_templates
                .iter()
                .find(|t| t.id == code.template_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "该礼品卡类型不存在"))?;
            let user_idx = db
                .users
                .iter()
                .position(|u| u.id == user_id)
                .ok_or_else(|| AppError::business(400, 400, "用户信息未提供"))?;
            let user = db.users[user_idx].clone();

            validate_code_and_template_active(&template, &code, now)?;
            let has_completed = db
                .orders
                .iter()
                .any(|o| o.user_id == user_id && o.status == Order::STATUS_COMPLETED);
            let user_usages: Vec<&GiftCardUsage> = db
                .gift_usages
                .iter()
                .filter(|u| u.template_id == template.id && u.user_id == user_id)
                .collect();
            let (can_redeem, reason) = check_gift_card_eligibility(
                &template,
                &user,
                &GiftCardEligibilityContext {
                    has_completed_order: has_completed,
                    user_usage_count: user_usages.len() as i64,
                    last_usage_at: user_usages.iter().map(|u| u.created_at).max(),
                    invitee_count: db
                        .users
                        .iter()
                        .filter(|u| u.invite_user_id == Some(user_id))
                        .count() as i64,
                    template_usage_count: db
                        .gift_usages
                        .iter()
                        .filter(|u| u.template_id == template.id)
                        .count() as i64,
                },
                now,
            );
            if !can_redeem {
                return Err(AppError::business(
                    400,
                    400,
                    reason.unwrap_or_else(|| "您不满足此礼品卡的使用条件".to_string()),
                ));
            }

            // Post-draw re-check + GB -> bytes conversion (mirrors production
            // `GiftCardService::redeem_tx`).
            let (mut actual_rewards, mult_bps) = calculate_actual_rewards(&template, now);
            if rewards_require_active_plan(&actual_rewards) && !user.is_active(now) {
                return Err(AppError::business(
                    400,
                    400,
                    "此礼品卡需要您拥有有效的订阅套餐",
                ));
            }
            if rewards_require_any_plan(&actual_rewards) && user.plan_id.is_none() {
                return Err(AppError::business(400, 400, "您不满足此礼品卡的使用条件"));
            }
            // O-M5 mirror: fractional GB (2.5) must convert via the f64
            // path — `as_i64` returns None for JSON floats and would
            // silently credit 0.
            if let Some(bytes) = actual_rewards
                .get("transfer_enable")
                .and_then(gift_traffic_gb_value_to_bytes)
            {
                actual_rewards["transfer_enable"] = json!(bytes);
            }
            if let Some(bal) = actual_rewards.get("balance").and_then(Value::as_i64)
                && bal > 0
            {
                db.users[user_idx].balance = db.users[user_idx].balance.saturating_add(bal);
            }
            if let Some(tf) = actual_rewards
                .get("transfer_enable")
                .and_then(reward_value_as_i64)
                && tf > 0
            {
                db.users[user_idx].transfer_enable =
                    db.users[user_idx].transfer_enable.saturating_add(tf);
            }
            // Plan binding (mirrors production; fake plans already store
            // transfer_enable in bytes, so no `plan_transfer_to_bytes` here).
            if let Some(plan_id) = actual_rewards.get("plan_id").and_then(Value::as_i64) {
                let Some(plan) = db.plans.iter().find(|p| p.id == plan_id).cloned() else {
                    return Err(AppError::business(400, 400, "礼品卡套餐不存在，无法兑换"));
                };
                db.users[user_idx].plan_id = Some(plan.id);
                db.users[user_idx].group_id = plan.group_id;
                db.users[user_idx].transfer_enable = plan.transfer_enable;
                db.users[user_idx].speed_limit = plan.speed_limit;
                db.users[user_idx].device_limit = plan.device_limit;
                let validity_days = plan_grant_validity_days(&actual_rewards);
                if validity_days > 0 {
                    let base = db.users[user_idx].expired_at.unwrap_or(now).max(now);
                    db.users[user_idx].expired_at = Some(base + Duration::days(validity_days));
                }
            } else if let Some(days) = actual_rewards.get("expire_days").and_then(Value::as_i64)
                && days > 0
            {
                let base = db.users[user_idx].expired_at.unwrap_or(now).max(now);
                db.users[user_idx].expired_at = Some(base + Duration::days(days));
            }

            let mut invite_rewards = None;
            if let Some(inv_id) = user.invite_user_id
                && inv_id != user.id
                && let Some(rate_bps) = parse_invite_reward_rate_bps(&actual_rewards)
                && rate_bps > 0
                && let Some(inv_idx) = db.users.iter().position(|u| u.id == inv_id)
            {
                let mut map = Map::new();
                if let Some(bal) = actual_rewards.get("balance").and_then(Value::as_i64)
                    && bal > 0
                {
                    let inv_bal = ((i128::from(bal) * i128::from(rate_bps)) / 10_000) as i64;
                    if inv_bal > 0 {
                        db.users[inv_idx].balance += inv_bal;
                        map.insert("balance".to_string(), json!(inv_bal));
                    }
                }
                if !map.is_empty() {
                    invite_rewards = Some(Value::Object(map));
                }
            }

            db.gift_codes[code_idx].status = CODE_STATUS_USED;
            db.gift_codes[code_idx].user_id = Some(user.id);
            db.gift_codes[code_idx].used_at = Some(now);
            db.gift_codes[code_idx].usage_count += 1;
            if template.card_type == CARD_TYPE_MYSTERY {
                db.gift_codes[code_idx].actual_rewards = Some(Json(actual_rewards.clone()));
            }

            let uid_usage = db.alloc_id();
            let plan_id_at_use = db.users[user_idx].plan_id;
            db.gift_usages.push(GiftCardUsage {
                id: uid_usage,
                code_id: code.id,
                template_id: template.id,
                user_id: user.id,
                invite_user_id: user.invite_user_id,
                rewards_given: Json(actual_rewards.clone()),
                invite_rewards: invite_rewards.clone().map(Json),
                user_level_at_use: None,
                plan_id_at_use,
                multiplier_bps: mult_bps,
                ip_address,
                user_agent,
                notes: None,
                created_at: now,
            });

            Ok(GiftCardRedeemResponse {
                message: "兑换成功！".to_string(),
                rewards: actual_rewards,
                invite_rewards,
                template_name: template.name,
            })
        })
    }

    fn list_user_history(
        &self,
        user_id: i64,
        page: i64,
        per_page: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageRow>, i64)>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let mut list: Vec<GiftCardUsage> = db
                .gift_usages
                .iter()
                .filter(|u| u.user_id == user_id)
                .cloned()
                .collect();
            list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
            let total = list.len() as i64;
            let skip = ((page - 1) * per_page) as usize;
            let page_rows = list
                .into_iter()
                .skip(skip)
                .take(per_page as usize)
                .map(|usage| GiftCardUsageRow {
                    code: db
                        .gift_codes
                        .iter()
                        .find(|c| c.id == usage.code_id)
                        .cloned(),
                    template: db
                        .gift_templates
                        .iter()
                        .find(|t| t.id == usage.template_id)
                        .cloned(),
                    invite_user: None,
                    usage,
                })
                .collect();
            Ok((page_rows, total))
        })
    }

    fn find_user_usage_detail(
        &self,
        user_id: i64,
        usage_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<GiftCardUsageRow>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let Some(usage) = db
                .gift_usages
                .iter()
                .find(|u| u.user_id == user_id && u.id == usage_id)
                .cloned()
            else {
                return Ok(None);
            };
            Ok(Some(GiftCardUsageRow {
                code: db
                    .gift_codes
                    .iter()
                    .find(|c| c.id == usage.code_id)
                    .cloned(),
                template: db
                    .gift_templates
                    .iter()
                    .find(|t| t.id == usage.template_id)
                    .cloned(),
                invite_user: usage
                    .invite_user_id
                    .and_then(|id| db.users.iter().find(|u| u.id == id).cloned()),
                usage,
            }))
        })
    }
}

impl TicketStore for TransactionalHarness {
    fn list_user_tickets(&self, user_id: i64) -> BoxFuture<'_, AppResult<Vec<Ticket>>> {
        Box::pin(async move {
            let mut list: Vec<Ticket> = self
                .db
                .lock()
                .await
                .tickets
                .iter()
                .filter(|t| t.user_id == user_id)
                .cloned()
                .collect();
            list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
            Ok(list)
        })
    }

    fn find_user_ticket_with_messages(
        &self,
        user_id: i64,
        ticket_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<(Ticket, Vec<TicketMessage>)>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let Some(t) = db
                .tickets
                .iter()
                .find(|t| t.id == ticket_id && t.user_id == user_id)
                .cloned()
            else {
                return Ok(None);
            };
            let msgs = db
                .ticket_messages
                .iter()
                .filter(|m| m.ticket_id == t.id)
                .cloned()
                .collect();
            Ok(Some((t, msgs)))
        })
    }

    fn create_ticket_tx(
        &self,
        user_id: i64,
        subject: String,
        level: i16,
        message: String,
        images: Vec<String>,
    ) -> BoxFuture<'_, AppResult<Ticket>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if db
                .tickets
                .iter()
                .any(|t| t.user_id == user_id && t.status == TICKET_STATUS_OPEN)
            {
                return Err(AppError::business(400, 400, "存在未关闭的工单"));
            }
            let now = Utc::now();
            let tid = db.alloc_id();
            let ticket = Ticket {
                id: tid,
                user_id,
                subject,
                level,
                status: TICKET_STATUS_OPEN,
                reply_status: TICKET_REPLY_WAITING,
                last_reply_user_id: Some(user_id),
                created_at: now,
                updated_at: now,
            };
            db.tickets.push(ticket.clone());
            let mid = db.alloc_id();
            db.ticket_messages.push(TicketMessage {
                id: mid,
                user_id,
                ticket_id: tid,
                message,
                images: sqlx::types::Json(images),
                created_at: now,
                updated_at: now,
            });
            Ok(ticket)
        })
    }

    fn reply_user_ticket_tx(
        &self,
        user_id: i64,
        ticket_id: i64,
        message: String,
        images: Vec<String>,
        must_wait_reply: bool,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let t_idx = db
                .tickets
                .iter()
                .position(|t| t.id == ticket_id && t.user_id == user_id)
                .ok_or_else(|| AppError::business(400, 400, "Ticket does not exist"))?;
            if db.tickets[t_idx].status != TICKET_STATUS_OPEN {
                return Err(AppError::business(
                    400,
                    400,
                    "The ticket is closed and cannot be replied",
                ));
            }
            if must_wait_reply {
                let last_uid = db
                    .ticket_messages
                    .iter()
                    .filter(|m| m.ticket_id == ticket_id)
                    .max_by_key(|m| m.id)
                    .map(|m| m.user_id);
                if last_uid == Some(user_id) {
                    return Err(AppError::business(
                        400,
                        400,
                        "Please wait for the technical enginneer to reply",
                    ));
                }
            }
            let now = Utc::now();
            let mid = db.alloc_id();
            db.ticket_messages.push(TicketMessage {
                id: mid,
                user_id,
                ticket_id,
                message,
                images: sqlx::types::Json(images),
                created_at: now,
                updated_at: now,
            });
            db.tickets[t_idx].reply_status = TICKET_REPLY_WAITING;
            db.tickets[t_idx].last_reply_user_id = Some(user_id);
            db.tickets[t_idx].updated_at = now;
            Ok(())
        })
    }

    fn reply_admin_ticket_tx(
        &self,
        ticket_id: i64,
        message: String,
        admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let t_idx = db
                .tickets
                .iter()
                .position(|t| t.id == ticket_id)
                .ok_or_else(|| AppError::business(400, 400, "工单不存在"))?;
            let now = Utc::now();
            let mid = db.alloc_id();
            let msg = TicketMessage {
                id: mid,
                user_id: admin_user_id,
                ticket_id,
                message,
                images: sqlx::types::Json(Vec::new()),
                created_at: now,
                updated_at: now,
            };
            db.ticket_messages.push(msg.clone());
            db.tickets[t_idx].reply_status = TICKET_REPLY_REPLIED;
            db.tickets[t_idx].last_reply_user_id = Some(admin_user_id);
            Ok(msg)
        })
    }

    fn close_user_ticket(&self, user_id: i64, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let t = db
                .tickets
                .iter_mut()
                .find(|t| t.id == ticket_id && t.user_id == user_id)
                .ok_or_else(|| AppError::business(400, 400, "Ticket does not exist"))?;
            t.status = TICKET_STATUS_CLOSED;
            Ok(true)
        })
    }

    fn close_ticket_any(&self, ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let t = db
                .tickets
                .iter_mut()
                .find(|t| t.id == ticket_id)
                .ok_or_else(|| AppError::business(400, 400, "工单不存在"))?;
            t.status = TICKET_STATUS_CLOSED;
            Ok(true)
        })
    }

    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned())
        })
    }
}

impl UserCenterStore for TransactionalHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned())
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .plans
                .iter()
                .find(|p| p.id == plan_id)
                .cloned())
        })
    }

    fn update_user_security(
        &self,
        user_id: i64,
        new_uuid: Uuid,
        new_token: String,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.uuid = new_uuid;
                u.token = new_token;
            }
            Ok(())
        })
    }

    fn change_user_password_tx(
        &self,
        user_id: i64,
        new_hash: String,
        keep_session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.password = new_hash;
                u.password_algo = None;
                u.password_salt = None;
            }
            db.sessions
                .retain(|s| s.tokenable_id != user_id || Some(s.id) == keep_session_id);
            Ok(())
        })
    }

    fn update_user_preferences(
        &self,
        user_id: i64,
        remind_expire: Option<bool>,
        remind_traffic: Option<bool>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                if let Some(v) = remind_expire {
                    u.remind_expire = v;
                }
                if let Some(v) = remind_traffic {
                    u.remind_traffic = v;
                }
            }
            Ok(())
        })
    }

    fn get_user_dashboard_stat(&self, user_id: i64) -> BoxFuture<'_, AppResult<[i64; 3]>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let o = db
                .orders
                .iter()
                .filter(|x| x.user_id == user_id && x.status == 0)
                .count() as i64;
            let t = db
                .tickets
                .iter()
                .filter(|x| x.user_id == user_id && x.status == 0)
                .count() as i64;
            let i = db
                .users
                .iter()
                .filter(|x| x.invite_user_id == Some(user_id))
                .count() as i64;
            Ok([o, t, i])
        })
    }

    fn transfer_commission_tx(&self, user_id: i64, amount: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let u = db
                .users
                .iter_mut()
                .find(|u| u.id == user_id)
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
            if amount > u.commission_balance {
                return Err(AppError::business(
                    400,
                    400,
                    "Insufficient commission balance",
                ));
            }
            u.commission_balance -= amount;
            u.balance += amount;
            Ok(())
        })
    }

    fn list_active_sessions(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<PersonalAccessToken>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .sessions
                .iter()
                .filter(|s| s.tokenable_id == user_id)
                .cloned()
                .collect())
        })
    }

    fn remove_active_session(&self, user_id: i64, session_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.db
                .lock()
                .await
                .sessions
                .retain(|s| !(s.tokenable_id == user_id && s.id == session_id));
            Ok(())
        })
    }

    fn cache_set(&self, key: &str, value: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        let (k, v) = (key.to_string(), value.to_string());
        Box::pin(async move {
            self.db.lock().await.kv_cache.insert(k, v);
            Ok(())
        })
    }

    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { Ok(self.db.lock().await.kv_cache.get(&k).cloned()) })
    }

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .servers
                .iter()
                .filter(|s| {
                    s.show
                        && s.group_ids.0.iter().any(|v| {
                            v.as_i64() == Some(group_id)
                                || v.as_str() == Some(&group_id.to_string())
                        })
                        && s.transfer_enable
                            .is_none_or(|cap| cap == 0 || s.u + s.d < cap)
                })
                .cloned()
                .collect())
        })
    }

    fn create_invite_code_tx(
        &self,
        user_id: i64,
        gen_limit: i64,
        code: String,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let count = db
                .invite_codes
                .iter()
                .filter(|c| c.user_id == user_id && !c.status)
                .count() as i64;
            if count >= gen_limit {
                return Err(AppError::business(
                    400,
                    400,
                    "The maximum number of creations has been reached",
                ));
            }
            let now = Utc::now();
            let id = db.alloc_id();
            db.invite_codes.push(InviteCode {
                id,
                user_id,
                code,
                status: false,
                pv: 0,
                created_at: now,
                updated_at: now,
            });
            Ok(())
        })
    }

    fn get_invite_stats(&self, user_id: i64) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let codes = db
                .invite_codes
                .iter()
                .filter(|c| c.user_id == user_id && !c.status)
                .cloned()
                .collect();
            let registered_count = db
                .users
                .iter()
                .filter(|u| u.invite_user_id == Some(user_id))
                .count() as i64;
            let valid_commission = db
                .commission_logs
                .iter()
                .filter(|l| l.invite_user_id == user_id)
                .map(|l| l.get_amount)
                .sum();
            let uncheck_commission = db
                .orders
                .iter()
                .filter(|o| {
                    o.invite_user_id == Some(user_id)
                        && o.status == Order::STATUS_COMPLETED
                        && o.commission_status == 0
                })
                .map(|o| o.commission_balance)
                .sum();
            Ok(UserInviteStatsRaw {
                codes,
                registered_count,
                valid_commission,
                uncheck_commission,
            })
        })
    }

    fn list_commission_logs(
        &self,
        user_id: i64,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<CommissionLog>, i64)>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let mut list: Vec<CommissionLog> = db
                .commission_logs
                .iter()
                .filter(|l| l.invite_user_id == user_id && l.get_amount > 0)
                .cloned()
                .collect();
            list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
            let total = list.len() as i64;
            let skip = ((current - 1) * page_size) as usize;
            Ok((
                list.into_iter()
                    .skip(skip)
                    .take(page_size as usize)
                    .collect(),
                total,
            ))
        })
    }

    fn list_notices(
        &self,
        current: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<Notice>, i64)>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let mut list: Vec<Notice> = db.notices.iter().filter(|n| n.show).cloned().collect();
            list.sort_by_key(|n| (n.sort.unwrap_or(i32::MAX), -n.id));
            let total = list.len() as i64;
            let skip = ((current - 1) * page_size) as usize;
            Ok((
                list.into_iter()
                    .skip(skip)
                    .take(page_size as usize)
                    .collect(),
                total,
            ))
        })
    }

    fn find_visible_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .knowledges
                .iter()
                .find(|k| k.show && k.id == id)
                .cloned())
        })
    }

    fn list_visible_knowledge(
        &self,
        language: Option<&str>,
        keyword: Option<&str>,
    ) -> BoxFuture<'_, AppResult<Vec<Knowledge>>> {
        let lang = language.map(str::to_string);
        let kw = keyword.map(|k| k.to_lowercase());
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .knowledges
                .iter()
                .filter(|k| {
                    k.show
                        && lang.as_deref().is_none_or(|l| k.language == l)
                        && kw.as_deref().is_none_or(|w| {
                            k.title.to_lowercase().contains(w) || k.body.to_lowercase().contains(w)
                        })
                })
                .cloned()
                .collect())
        })
    }

    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            let mut cats: Vec<String> = self
                .db
                .lock()
                .await
                .knowledges
                .iter()
                .map(|k| k.category.clone())
                .collect();
            cats.sort();
            cats.dedup();
            Ok(cats)
        })
    }

    fn list_user_traffic_logs(
        &self,
        user_id: i64,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<StatUser>>> {
        Box::pin(async move {
            let mut list: Vec<StatUser> = self
                .db
                .lock()
                .await
                .stat_users
                .iter()
                .filter(|s| s.user_id == user_id && s.record_at >= since)
                .cloned()
                .collect();
            list.sort_by_key(|a| std::cmp::Reverse(a.record_at));
            Ok(list)
        })
    }
}

// =============================================================================
// Fixture Builders
// =============================================================================

fn make_user(id: i64, email: &str, password_plain: &str) -> User {
    let now = Utc::now();
    User {
        id,
        invite_user_id: None,
        parent_id: None,
        telegram_id: None,
        email: email.to_string(),
        password: hex::encode(Md5::digest(password_plain.as_bytes())),
        password_algo: Some("md5".to_string()),
        password_salt: None,
        balance: 0,
        discount: None,
        commission_type: User::COMMISSION_TYPE_SYSTEM,
        commission_rate: None,
        commission_auto_check: true,
        commission_balance: 0,
        commission_debt: 0,
        balance_debt: 0,
        t: None,
        u: 0,
        d: 0,
        transfer_enable: 0,
        banned: false,
        is_admin: false,
        is_staff: false,
        last_login_at: Some(now),
        last_login_ip: None,
        uuid: Uuid::new_v4(),
        group_id: None,
        plan_id: None,
        speed_limit: None,
        device_limit: None,
        online_count: 0,
        last_online_at: None,
        remind_expire: true,
        remind_traffic: true,
        token: format!("tok{id:029}"),
        expired_at: None,
        next_reset_at: None,
        last_reset_at: None,
        reset_count: 0,
        remarks: None,
        created_at: now,
        updated_at: now,
    }
}

fn make_plan(id: i64, name: &str, group_id: i64, gb: i64, monthly_cents: i64) -> Plan {
    let now = Utc::now();
    let mut prices = BTreeMap::new();
    prices.insert("monthly".to_string(), monthly_cents);
    prices.insert("yearly".to_string(), monthly_cents * 10);
    prices.insert("reset_traffic".to_string(), 500);
    Plan {
        id,
        group_id: Some(group_id),
        transfer_enable: gb * GB,
        name: name.to_string(),
        prices: Json(prices),
        sell: true,
        speed_limit: Some(500),
        device_limit: Some(5),
        show: true,
        sort: Some(id as i32),
        renew: true,
        content: Some("Quota: {{transfer}}GB / {{speed}}Mbps".to_string()),
        tags: Json(vec!["Popular".to_string()]),
        reset_traffic_method: Some(1),
        capacity_limit: None,
        force_update: false,
        created_at: now,
        updated_at: now,
    }
}

struct TestEnv {
    harness: Arc<TransactionalHarness>,
    app: Router,
    openapi: utoipa::openapi::OpenApi,
    jwt: JwtManager,
    order_service: OrderService,
    uploads_dir: std::path::PathBuf,
}

async fn setup_env() -> TestEnv {
    let harness = Arc::new(TransactionalHarness::default());
    let now = Utc::now();

    {
        let mut db = harness.db.lock().await;
        db.next_id = 1000;
        db.settings_db
            .insert("app_name".to_string(), Some("XboardRust".to_string()));
        db.settings_db.insert(
            "app_url".to_string(),
            Some("https://panel.example.com".to_string()),
        );
        db.settings_db
            .insert("invite_commission".to_string(), Some("20".to_string()));
        db.settings_db
            .insert("invite_gen_limit".to_string(), Some("2".to_string()));
        db.settings_db
            .insert("currency".to_string(), Some("CNY".to_string()));
        db.settings_db
            .insert("currency_symbol".to_string(), Some("¥".to_string()));
        db.settings_db.insert(
            "commission_withdraw_limit".to_string(),
            Some("10".to_string()),
        );

        // Inviter (id=1) and Buyer (id=2)
        let mut inviter = make_user(1, "inviter@example.com", "Inviter123!");
        inviter.commission_balance = 1500;
        let mut buyer = make_user(2, "buyer@example.com", "OldPass123!");
        buyer.invite_user_id = Some(1);
        buyer.balance = 500; // ¥5.00
        buyer.commission_balance = 1000; // ¥10.00
        db.users.push(inviter);
        db.users.push(buyer);

        // Plans: Basic ¥20/mo (id=10), Pro ¥50/mo (id=20), Lite ¥10/mo (id=30)
        db.plans.push(make_plan(10, "Basic", 1, 100, 2000));
        db.plans.push(make_plan(20, "Pro", 2, 500, 5000));
        db.plans.push(make_plan(30, "Lite", 1, 50, 1000));

        // Limited coupon: ¥5.00 off, limit_use = 1
        db.coupons.push(Coupon {
            id: 1,
            code: "SAVE500".to_string(),
            name: "¥5 Off".to_string(),
            coupon_type: 1,
            value: 500,
            show: true,
            limit_use: Some(1),
            limit_use_with_user: Some(1),
            limit_plan_ids: Some(Json(vec![10, 20])),
            limit_period: Some(Json(vec!["monthly".to_string()])),
            started_at: now - Duration::hours(1),
            ended_at: now + Duration::days(7),
            created_at: now,
            updated_at: now,
        });

        // Enabled EPay + Stripe payments
        db.payments.push(Payment {
            id: 1,
            uuid: "epay-uuid-001".to_string(),
            payment: "EPay".to_string(),
            name: "易支付".to_string(),
            icon: Some("💳".to_string()),
            config: Json(json!({
                "url": "https://epay.example.com",
                "pid": "1001",
                "key": "epay_test_secret",
                "type": "alipay"
            })),
            notify_domain: None,
            handling_fee_fixed: Some(50),
            handling_fee_percent_bps: Some(200), // 2.00%
            enable: true,
            sort: Some(1),
            created_at: now,
            updated_at: now,
        });
        db.payments.push(Payment {
            id: 2,
            uuid: "stripe-uuid-002".to_string(),
            payment: "StripeCredit".to_string(),
            name: "Stripe".to_string(),
            icon: Some("💜".to_string()),
            config: Json(json!({
                "stripe_sk_live": "sk_live_test",
                "stripe_pk_live": "pk_live_12345",
                "stripe_webhook_key": "whsec_test"
            })),
            notify_domain: None,
            handling_fee_fixed: None,
            handling_fee_percent_bps: None,
            enable: true,
            sort: Some(2),
            created_at: now,
            updated_at: now,
        });

        // Server in group 1
        db.servers.push(Server {
            id: 101,
            server_type: "vless".to_string(),
            code: Some("hk-01".to_string()),
            parent_id: None,
            machine_id: None,
            group_ids: Json(vec![json!(1)]),
            route_ids: Json(vec![]),
            name: "HK 01".to_string(),
            rate_bps: 15_000, // 1.5x
            rate_time_enable: false,
            rate_time_ranges: None,
            transfer_enable: None,
            u: 0,
            d: 0,
            tags: Json(vec!["HK".to_string()]),
            excludes: None,
            ips: None,
            host: "hk1.example.com".to_string(),
            port: "443".to_string(),
            server_port: 443,
            protocol_settings: Json(json!({})),
            custom_outbounds: None,
            custom_routes: None,
            cert_config: None,
            show: true,
            enabled: Some(true),
            sort: Some(1),
            config_version: 1,
            created_at: now,
            updated_at: now,
        });
        db.kv_cache.insert(
            "SERVER_VLESS_LAST_CHECK_AT_101".to_string(),
            now.timestamp().to_string(),
        );

        // Notice, Knowledge, Traffic log
        db.notices.push(Notice {
            id: 1,
            sort: Some(1),
            title: "Welcome".to_string(),
            content: "System online".to_string(),
            show: true,
            img_url: None,
            tags: Json(vec!["Announcement".to_string()]),
            created_at: now,
            updated_at: now,
        });
        db.knowledges.push(Knowledge {
            id: 1,
            language: "zh-CN".to_string(),
            category: "QuickStart".to_string(),
            title: "Setup {{siteName}}".to_string(),
            body:
                "Welcome to {{siteName}}! <!--access start-->Sub: {{subscribeUrl}}<!--access end-->"
                    .to_string(),
            sort: Some(1),
            show: true,
            created_at: now,
            updated_at: now,
        });
        db.stat_users.push(StatUser {
            id: 1,
            user_id: 2,
            server_rate_bps: 15_000,
            u: 1024,
            d: 2048,
            record_type: "d".to_string(),
            record_at: now,
            created_at: now,
            updated_at: now,
        });
        db.commission_logs.push(CommissionLog {
            id: 1,
            invite_user_id: 2,
            user_id: 99,
            trade_no: "ORD-HIST-1".to_string(),
            order_amount: 5000,
            get_amount: 1000,
            created_at: now,
            updated_at: now,
        });

        // Gift card template + single-use code (with 20% inviter bonus)
        db.gift_templates.push(GiftCardTemplate {
            id: 1,
            name: "¥20 Balance Card".to_string(),
            description: Some("Adds 2000 cents".to_string()),
            card_type: 1,
            status: true,
            conditions: None,
            rewards: Json(json!({
                "balance": 2000,
                "invite_reward_rate": 0.2
            })),
            limits: Some(Json(json!({"max_use_per_user": 1}))),
            special_config: None,
            icon: Some("🎁".to_string()),
            background_image: None,
            theme_color: "#1890ff".to_string(),
            sort: 1,
            admin_id: 1,
            created_at: now,
            updated_at: now,
        });
        db.gift_codes.push(GiftCardCode {
            id: 1,
            template_id: 1,
            code: "GIFT2026ABCD".to_string(),
            batch_id: Some("batch_1".to_string()),
            status: 0,
            user_id: None,
            used_at: None,
            expires_at: Some(now + Duration::days(30)),
            actual_rewards: None,
            usage_count: 0,
            max_usage: 1,
            metadata: None,
            created_at: now,
            updated_at: now,
        });

        // Active sessions for buyer
        db.sessions.push(PersonalAccessToken {
            id: 501,
            tokenable_type: "App\\Models\\User".to_string(),
            tokenable_id: 2,
            name: "current-device".to_string(),
            ip_address: Some("203.0.113.9".to_string()),
            user_agent: Some("Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1".to_string()),
            token: "hash-current".to_string(),
            abilities: Json(vec!["*".to_string()]),
            last_used_at: Some(now),
            expires_at: Some(now + Duration::days(30)),
            created_at: now,
            updated_at: now,
        });
        db.sessions.push(PersonalAccessToken {
            id: 502,
            tokenable_type: "App\\Models\\User".to_string(),
            tokenable_id: 2,
            name: "old-phone".to_string(),
            ip_address: None,
            user_agent: None,
            token: "hash-old".to_string(),
            abilities: Json(vec!["*".to_string()]),
            last_used_at: Some(now),
            expires_at: Some(now + Duration::days(30)),
            created_at: now,
            updated_at: now,
        });
    }

    let settings = SettingService::with_store(harness.clone(), StdDuration::from_secs(60));
    let jwt = JwtManager::new("test-commerce-secret-key-at-least-32-bytes!", 3600).unwrap();
    let auth = AuthService::new(harness.clone(), jwt.clone());
    let registry = PaymentGatewayRegistry::with_default_client().unwrap();

    // Ticket image uploads go to a fresh temp dir per test env so no test
    // ever writes into the repo's `./data/uploads/ticket`.
    let uploads_dir =
        std::env::temp_dir().join(format!("xboard-ticket-img-test-{}", Uuid::new_v4()));
    let plan_svc = PlanService::new(settings.clone(), harness.clone());
    let coupon_svc = CouponService::new(harness.clone());
    let payment_svc = PaymentService::new(settings.clone(), registry, harness.clone());
    let order_svc = OrderService::new(settings.clone(), payment_svc.clone(), harness.clone());
    let gift_svc = GiftCardService::new(settings.clone(), harness.clone());
    let ticket_svc =
        TicketService::new(settings.clone(), harness.clone()).with_uploads_dir(uploads_dir.clone());
    let user_svc = UserCenterService::with_default_http(settings, harness.clone()).unwrap();

    let state = AppState::from_auth_only(auth)
        .with_uploads_dir(uploads_dir.clone())
        .with_user_commerce(
            plan_svc,
            coupon_svc,
            payment_svc,
            order_svc.clone(),
            gift_svc,
            ticket_svc,
            user_svc,
        );
    let (app, openapi) = build_router_with_openapi(state);

    TestEnv {
        harness,
        app,
        openapi,
        jwt,
        order_service: order_svc,
        uploads_dir,
    }
}

fn bearer_for(jwt: &JwtManager, user_id: i64, email: &str, session_id: Option<i64>) -> String {
    let mut principal = AuthenticatedUser {
        id: user_id,
        email: email.to_string(),
        uuid: Uuid::new_v4(),
        group_id: Some(1),
        plan_id: None,
        is_admin: false,
        is_staff: false,
        banned: false,
        session_id,
    };
    principal.session_id = session_id;
    format!("Bearer {}", jwt.sign_user(&principal).unwrap())
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        builder = builder.header("Authorization", a);
    }
    let req = if let Some(b) = body {
        builder
            .header("Content-Type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, val)
}

fn build_epay_notify_uri(trade_no: &str, callback_no: &str, money: &str) -> String {
    let mut params = BTreeMap::from([
        ("money".to_string(), money.to_string()),
        ("name".to_string(), trade_no.to_string()),
        ("out_trade_no".to_string(), trade_no.to_string()),
        ("pid".to_string(), "1001".to_string()),
        ("trade_no".to_string(), callback_no.to_string()),
        ("trade_status".to_string(), "TRADE_SUCCESS".to_string()),
        ("type".to_string(), "alipay".to_string()),
    ]);
    let sign = md5_hex(format!("{}epay_test_secret", join_raw_sorted(&params)).as_bytes());
    params.insert("sign".to_string(), sign);
    params.insert("sign_type".to_string(), "MD5".to_string());
    let qs: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish();
    format!("/api/v1/guest/payment/notify/EPay/epay-uuid-001?{qs}")
}

// =============================================================================
// Test 1: Full Order Lifecycle (New -> Concurrent Notify -> Upgrade Surplus -> Free Checkout)
// =============================================================================

#[tokio::test]
async fn order_lifecycle_new_concurrent_notify_idempotency_and_upgrade_surplus() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // 1. Check coupon
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/coupon/check",
        Some(&auth),
        Some(json!({"code": "SAVE500", "plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["data"]["value"], 500);

    // 2. Create order: Basic ¥20 (2000) - Coupon ¥5 (500) - Balance ¥5 (500) = Payable ¥10 (1000)
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price", "coupon_code": "SAVE500"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = res["data"].as_str().unwrap().to_string();

    // Duplicate unpaid order must be rejected
    let (st_dup, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st_dup, StatusCode::BAD_REQUEST);

    // Verify coupon decremented to 0, balance deducted to 0, commission_balance = 20% of 1000 = 200
    {
        let db = env.harness.db.lock().await;
        assert_eq!(db.coupons[0].limit_use, Some(0));
        assert_eq!(db.users[1].balance, 0);
        let ord = db.orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(ord.total_amount, 1000);
        assert_eq!(ord.discount_amount, Some(500));
        assert_eq!(ord.balance_amount, Some(500));
        assert_eq!(ord.commission_balance, 200);
        assert_eq!(ord.status, Order::STATUS_PENDING);
    }

    // 3. Checkout with EPay (handling fee = round(1000 * 2%) + 50 = 70 -> payable 1070 = 10.7)
    let (st, checkout_res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth),
        Some(json!({"trade_no": trade_no, "method": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(checkout_res["type"], 1);
    assert!(
        checkout_res["data"]
            .as_str()
            .unwrap()
            .contains("money=10.7")
    );

    // 4. Fire 20 CONCURRENT EPay payment notify callbacks!
    let notify_uri = build_epay_notify_uri(&trade_no, "EPAY_TX_100", "10.7");
    let mut handles = Vec::new();
    for _ in 0..20 {
        let app = env.app.clone();
        let uri = notify_uri.clone();
        handles.push(tokio::spawn(async move {
            send_json(&app, "GET", &uri, None, None).await
        }));
    }
    for h in handles {
        let (code, body) = h.await.unwrap();
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body.as_str().unwrap(), "success");
    }

    // Verify order is Completed (3) and subscription opened EXACTLY ONCE!
    let (st, check_res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/check?trade_no={trade_no}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(check_res["data"], 3);

    let first_exp = {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 2).unwrap();
        assert_eq!(u.plan_id, Some(10));
        assert_eq!(u.group_id, Some(1));
        assert_eq!(u.transfer_enable, 100 * GB);
        assert_eq!(u.reset_count, 1);
        assert!(u.expired_at.is_some());
        u.expired_at.unwrap()
    };

    // 5. Downgrade/Change to Lite plan (¥10 = 1000 cents):
    // Previous Basic order paid total = 1000 + 500 = 1500 cents, ~100% time remaining -> surplus ~1499 > 1000!
    // Expect: TYPE_UPGRADE (3), total_amount = 0, surplus_credit > 0, surplus_order_ids contains Basic order!
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 30, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let upgrade_trade_no = res["data"].as_str().unwrap().to_string();

    let (st, detail_res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/detail?trade_no={upgrade_trade_no}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail_res["data"]["type"], Order::TYPE_UPGRADE);
    assert_eq!(detail_res["data"]["total_amount"], 0);
    let expected_credit = detail_res["data"]["surplus_credit"].as_i64().unwrap();
    assert!((490..=500).contains(&expected_credit));
    assert_eq!(
        detail_res["data"]["surplus_orders"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Checkout free upgrade order (`total_amount == 0`) -> completes immediately (`type: -1, data: true`)
    let (st, free_checkout) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth),
        Some(json!({"trade_no": upgrade_trade_no})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(free_checkout["type"], -1);
    assert_eq!(free_checkout["data"], true);

    // Verify: Lite plan active, surplus_credit credited to balance, old Basic order marked Discounted (4)!
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 2).unwrap();
        assert_eq!(u.plan_id, Some(30));
        assert_eq!(u.transfer_enable, 50 * GB);
        assert_eq!(u.balance, expected_credit);
        assert!(u.expired_at.unwrap() >= first_exp - Duration::seconds(5));

        let old_ord = db.orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(old_ord.status, Order::STATUS_DISCOUNTED);
        let new_ord = db
            .orders
            .iter()
            .find(|o| o.trade_no == upgrade_trade_no)
            .unwrap();
        assert_eq!(new_ord.status, Order::STATUS_COMPLETED);
    }
}

// =============================================================================
// Test 2: Order Manual Cancel & Timeout Cancel Refund Balance Safely (No Double Refund)
// =============================================================================

#[tokio::test]
async fn order_manual_cancel_and_timeout_cancel_refund_balance_exactly_once() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Buyer starts with 500 cents balance -> create ¥20 Basic order -> deducts 500 cents -> balance = 0
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = res["data"].as_str().unwrap().to_string();
    assert_eq!(env.harness.db.lock().await.users[1].balance, 0);

    // Manual cancel -> status = 2, balance refunded to 500
    let (st, cancel_res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/cancel",
        Some(&auth),
        Some(json!({"trade_no": trade_no})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cancel_res["data"], true);
    assert_eq!(env.harness.db.lock().await.users[1].balance, 500);

    // Second cancel MUST fail and NEVER double-refund balance!
    let (st2, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/cancel",
        Some(&auth),
        Some(json!({"trade_no": trade_no})),
    )
    .await;
    assert_eq!(st2, StatusCode::BAD_REQUEST);
    assert_eq!(env.harness.db.lock().await.users[1].balance, 500);

    // Now test Timeout Cancellation (> 2 hours old)
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let timeout_trade_no = res["data"].as_str().unwrap().to_string();
    assert_eq!(env.harness.db.lock().await.users[1].balance, 0);

    // Backdate order created_at by 3 hours
    {
        let mut db = env.harness.db.lock().await;
        let ord = db
            .orders
            .iter_mut()
            .find(|o| o.trade_no == timeout_trade_no)
            .unwrap();
        ord.created_at = Utc::now() - Duration::hours(3);
    }

    let cancelled = env
        .order_service
        .cancel_expired_orders(DEFAULT_ORDER_TIMEOUT_SECS, Utc::now())
        .await
        .unwrap();
    assert_eq!(cancelled, vec![timeout_trade_no.clone()]);

    // Balance restored to 500 and order status is Cancelled (2)
    let db = env.harness.db.lock().await;
    assert_eq!(db.users[1].balance, 500);
    let ord = db
        .orders
        .iter()
        .find(|o| o.trade_no == timeout_trade_no)
        .unwrap();
    assert_eq!(ord.status, Order::STATUS_CANCELLED);
}

// =============================================================================
// Test 3: Concurrency Safety (Coupon Limit, Commission Transfer, Gift Card Redeem)
// =============================================================================

#[tokio::test]
async fn concurrent_coupon_transfer_and_gift_card_never_oversell_or_go_negative() {
    let env = setup_env().await;

    // Seed 10 racing users + coupon with limit_use = 3
    let now = Utc::now();
    {
        let mut db = env.harness.db.lock().await;
        db.coupons.push(Coupon {
            id: 2,
            code: "RACE3".to_string(),
            name: "Limited 3".to_string(),
            coupon_type: 2,
            value: 50, // 50% off
            show: true,
            limit_use: Some(3),
            limit_use_with_user: Some(1),
            limit_plan_ids: None,
            limit_period: None,
            started_at: now - Duration::hours(1),
            ended_at: now + Duration::days(1),
            created_at: now,
            updated_at: now,
        });
        for uid in 10..20 {
            db.users.push(make_user(
                uid,
                &format!("racer{uid}@example.com"),
                "Pass1234!",
            ));
        }
    }

    // 1. 10 users race concurrently for a 3-use coupon -> EXACTLY 3 succeed!
    let mut coupon_tasks = Vec::new();
    for uid in 10..20 {
        let app = env.app.clone();
        let auth = bearer_for(&env.jwt, uid, &format!("racer{uid}@example.com"), None);
        coupon_tasks.push(tokio::spawn(async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/order/save",
                Some(&auth),
                Some(json!({"plan_id": 10, "period": "month_price", "coupon_code": "RACE3"})),
            )
            .await
            .0
        }));
    }
    let mut coupon_ok = 0;
    for t in coupon_tasks {
        if t.await.unwrap() == StatusCode::OK {
            coupon_ok += 1;
        }
    }
    assert_eq!(coupon_ok, 3);
    {
        let db = env.harness.db.lock().await;
        let c = db.coupons.iter().find(|c| c.code == "RACE3").unwrap();
        assert_eq!(c.limit_use, Some(0));
    }

    // 2. 20 concurrent commission transfers of 600 cents from 1000-cent commission_balance -> ONLY 1 succeeds!
    let buyer_auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let mut transfer_tasks = Vec::new();
    for _ in 0..20 {
        let app = env.app.clone();
        let auth = buyer_auth.clone();
        transfer_tasks.push(tokio::spawn(async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/transfer",
                Some(&auth),
                Some(json!({"transfer_amount": 600})),
            )
            .await
            .0
        }));
    }
    let mut transfer_ok = 0;
    for t in transfer_tasks {
        if t.await.unwrap() == StatusCode::OK {
            transfer_ok += 1;
        }
    }
    assert_eq!(transfer_ok, 1);
    {
        let db = env.harness.db.lock().await;
        let buyer = db.users.iter().find(|u| u.id == 2).unwrap();
        assert_eq!(buyer.commission_balance, 400);
        assert_eq!(buyer.balance, 1100); // initial 500 + 600
    }

    // 3. 10 concurrent gift card redemptions on single-use code -> ONLY 1 succeeds!
    let mut gc_tasks = Vec::new();
    for _ in 0..10 {
        let app = env.app.clone();
        let auth = buyer_auth.clone();
        gc_tasks.push(tokio::spawn(async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/gift-card/redeem",
                Some(&auth),
                Some(json!({"code": "GIFT2026ABCD"})),
            )
            .await
            .0
        }));
    }
    let mut gc_ok = 0;
    for t in gc_tasks {
        if t.await.unwrap() == StatusCode::OK {
            gc_ok += 1;
        }
    }
    assert_eq!(gc_ok, 1);
    {
        let db = env.harness.db.lock().await;
        let buyer = db.users.iter().find(|u| u.id == 2).unwrap();
        let inviter = db.users.iter().find(|u| u.id == 1).unwrap();
        assert_eq!(buyer.balance, 3100); // 1100 + 2000
        assert_eq!(inviter.balance, 400); // 20% of 2000
        assert_eq!(db.gift_usages.len(), 1);
    }
}

// =============================================================================
// Test 3b: Gift card redeem validates the plan and binds trial cards
// =============================================================================

#[tokio::test]
async fn gift_card_redeem_validates_plan_and_binds_trial() {
    let env = setup_env().await;
    let now = Utc::now();

    // Fixture users: 10 = no plan, 11 = expired plan, 12 = active plan,
    // 13 = banned, 14 = no plan (balance control).
    // Templates: 2 = traffic top-up (type 3, "流量加油包", 10 GB),
    // 3 = trial card (type 2, "订阅套餐体验卡", plan 10 + 30 days),
    // 4 = balance card (type 1, no plan needed).
    {
        let mut db = env.harness.db.lock().await;
        db.users
            .push(make_user(10, "gc-noplan@example.com", "Pass1234!"));
        let mut expired = make_user(11, "gc-expired@example.com", "Pass1234!");
        expired.plan_id = Some(10);
        expired.expired_at = Some(now - Duration::days(5));
        db.users.push(expired);
        let mut active = make_user(12, "gc-active@example.com", "Pass1234!");
        active.plan_id = Some(10);
        active.expired_at = Some(now + Duration::days(30));
        active.transfer_enable = 100 * GB;
        db.users.push(active);
        let mut banned = make_user(13, "gc-banned@example.com", "Pass1234!");
        banned.banned = true;
        banned.plan_id = Some(10);
        banned.expired_at = Some(now + Duration::days(30));
        db.users.push(banned);
        db.users
            .push(make_user(14, "gc-bal@example.com", "Pass1234!"));

        for (id, name, card_type, rewards, sort) in [
            (2, "10G Traffic Pack", 3, json!({"transfer_enable": 10}), 2),
            (
                3,
                "30-Day Trial",
                2,
                json!({"plan_id": 10, "expire_days": 30}),
                3,
            ),
            (4, "¥10 Balance", 1, json!({"balance": 1000}), 4),
        ] {
            db.gift_templates.push(GiftCardTemplate {
                id,
                name: name.to_string(),
                description: None,
                card_type,
                status: true,
                conditions: None,
                rewards: Json(rewards),
                limits: None,
                special_config: None,
                icon: None,
                background_image: None,
                theme_color: "#1890ff".to_string(),
                sort,
                admin_id: 1,
                created_at: now,
                updated_at: now,
            });
        }
        for (i, (tpl, code_str)) in [
            (2, "GC-TRAFFIC-NOPLAN"),
            (2, "GC-TRAFFIC-EXPIRED"),
            (2, "GC-TRAFFIC-ACTIVE"),
            (2, "GC-TRAFFIC-BANNED"),
            (3, "GC-TRIAL-NOPLAN"),
            (3, "GC-TRIAL-ACTIVE"),
            (4, "GC-BAL-NOPLAN"),
        ]
        .into_iter()
        .enumerate()
        {
            db.gift_codes.push(GiftCardCode {
                id: 100 + i as i64,
                template_id: tpl,
                code: code_str.to_string(),
                batch_id: None,
                status: 0,
                user_id: None,
                used_at: None,
                expires_at: Some(now + Duration::days(30)),
                actual_rewards: None,
                usage_count: 0,
                max_usage: 1,
                metadata: None,
                created_at: now,
                updated_at: now,
            });
        }
    }

    let app = env.app.clone();
    let redeem = |auth: &str, code: &str| {
        let app = app.clone();
        let auth = auth.to_string();
        let code = code.to_string();
        async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/gift-card/redeem",
                Some(&auth),
                Some(json!({"code": code})),
            )
            .await
        }
    };
    let auth_noplan = bearer_for(&env.jwt, 10, "gc-noplan@example.com", None);
    let auth_expired = bearer_for(&env.jwt, 11, "gc-expired@example.com", None);
    let auth_active = bearer_for(&env.jwt, 12, "gc-active@example.com", None);
    let auth_banned = bearer_for(&env.jwt, 13, "gc-banned@example.com", None);
    let auth_bal = bearer_for(&env.jwt, 14, "gc-bal@example.com", None);

    // 1. Traffic top-up: no-plan user -> 400, nothing credited.
    let (status, _) = redeem(&auth_noplan, "GC-TRAFFIC-NOPLAN").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 10).unwrap();
        assert_eq!(u.transfer_enable, 0);
    }

    // 2. Traffic top-up: expired-plan user -> 400, nothing credited.
    let (status, _) = redeem(&auth_expired, "GC-TRAFFIC-EXPIRED").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 11).unwrap();
        assert_eq!(u.transfer_enable, 0);
    }

    // 3. Traffic top-up: banned user -> 403 at the auth layer.
    let (status, _) = redeem(&auth_banned, "GC-TRAFFIC-BANNED").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // 4. Traffic top-up: active-plan user -> 200, exactly +10 GB (not +10 bytes).
    let (status, body) = redeem(&auth_active, "GC-TRAFFIC-ACTIVE").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["rewards"]["transfer_enable"], 10 * GB);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 12).unwrap();
        assert_eq!(u.transfer_enable, 110 * GB);
    }

    // 5. Same code again -> 400 (already used).
    let (status, _) = redeem(&auth_active, "GC-TRAFFIC-ACTIVE").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 6. Trial card: no-plan user -> 200, plan bound with a real expiry.
    let (status, body) = redeem(&auth_noplan, "GC-TRIAL-NOPLAN").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["rewards"]["plan_id"], 10);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 10).unwrap();
        assert_eq!(u.plan_id, Some(10));
        assert_eq!(u.transfer_enable, 100 * GB);
        let exp = u.expired_at.expect("trial must set an expiry");
        assert!(exp > now + Duration::days(29), "expiry too soon: {exp}");
        assert!(exp < now + Duration::days(31), "expiry too far: {exp}");
        assert!(u.is_active(Utc::now()));
    }

    // 7. Trial card: user who now has an active plan -> 400.
    let (status, _) = redeem(&auth_noplan, "GC-TRIAL-ACTIVE").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 8. Balance card: no-plan user -> 200, +1000 cents, still no plan.
    let (status, _) = redeem(&auth_bal, "GC-BAL-NOPLAN").await;
    assert_eq!(status, StatusCode::OK);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 14).unwrap();
        assert_eq!(u.balance, 1000);
        assert_eq!(u.plan_id, None);
    }
}

// =============================================================================
// O-M1 + O-M5: a mystery pool in special_config draws through redeem, and
// a fractional-GB reward credits exact bytes (not 0) through redeem.
// =============================================================================

#[tokio::test]
async fn gift_card_fractional_gb_and_mystery_pool_redeem() {
    let env = setup_env().await;
    let now = Utc::now();

    {
        let mut db = env.harness.db.lock().await;
        let mut active = make_user(12, "gc-active@example.com", "Pass1234!");
        active.plan_id = Some(10);
        active.expired_at = Some(now + Duration::days(30));
        active.transfer_enable = 100 * GB;
        db.users.push(active);

        db.gift_templates.push(GiftCardTemplate {
            id: 5,
            name: "2.5G Traffic Pack".to_string(),
            description: None,
            card_type: 3,
            status: true,
            conditions: None,
            rewards: Json(json!({"transfer_enable": 2.5})),
            limits: None,
            special_config: None,
            icon: None,
            background_image: None,
            theme_color: "#1890ff".to_string(),
            sort: 5,
            admin_id: 1,
            created_at: now,
            updated_at: now,
        });
        db.gift_templates.push(GiftCardTemplate {
            id: 6,
            name: "Mystery Pool".to_string(),
            description: None,
            card_type: 3,
            status: true,
            conditions: None,
            rewards: Json(json!({"transfer_enable": 1})),
            limits: None,
            special_config: Some(Json(
                json!({"random_rewards": [{"weight": 1, "transfer_enable": 2.5}]}),
            )),
            icon: None,
            background_image: None,
            theme_color: "#1890ff".to_string(),
            sort: 6,
            admin_id: 1,
            created_at: now,
            updated_at: now,
        });
        for (i, (tpl, code_str)) in [(5, "GC-FRAC-25"), (6, "GC-MYSTERY-POOL")]
            .into_iter()
            .enumerate()
        {
            db.gift_codes.push(GiftCardCode {
                id: 200 + i as i64,
                template_id: tpl,
                code: code_str.to_string(),
                batch_id: None,
                status: 0,
                user_id: None,
                used_at: None,
                expires_at: Some(now + Duration::days(30)),
                actual_rewards: None,
                usage_count: 0,
                max_usage: 1,
                metadata: None,
                created_at: now,
                updated_at: now,
            });
        }
    }

    let app = env.app.clone();
    let redeem = |auth: &str, code: &str| {
        let app = app.clone();
        let auth = auth.to_string();
        let code = code.to_string();
        async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/gift-card/redeem",
                Some(&auth),
                Some(json!({"code": code})),
            )
            .await
        }
    };
    let auth_active = bearer_for(&env.jwt, 12, "gc-active@example.com", None);

    // 1. Fractional base reward: 2.5 GB credits exactly 2,684,354,560 bytes.
    let (status, body) = redeem(&auth_active, "GC-FRAC-25").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["rewards"]["transfer_enable"], 2_684_354_560i64);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 12).unwrap();
        assert_eq!(u.transfer_enable, 100 * GB + 2_684_354_560);
    }

    // 2. Mystery card: the pool lives in special_config, the single-item
    // draw must come from the pool (2.5 GB) — not the 1 GB base reward —
    // and convert to the same exact byte count.
    let (status, body) = redeem(&auth_active, "GC-MYSTERY-POOL").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["rewards"]["transfer_enable"], 2_684_354_560i64);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 12).unwrap();
        assert_eq!(u.transfer_enable, 100 * GB + 2 * 2_684_354_560);
    }
}

// =============================================================================
// Test 3c: Gift card template conditions filter users + total-use cap
// =============================================================================

#[tokio::test]
async fn gift_card_template_conditions_filter_users() {
    let env = setup_env().await;
    let now = Utc::now();

    // Fixture users:
    // 20 = group 1, active plan 10, 1 invitee (21), balance 1000.
    // 21 = invitee of 20, group 1, no plan.
    // 22 = group 2, active plan 10, 1 invitee (23), balance 1000.
    // 23 = invitee of 22. 24 = group 1, active plan 10, 0 invitees.
    {
        let mut db = env.harness.db.lock().await;
        let mut u20 = make_user(20, "gc-cond20@example.com", "Pass1234!");
        u20.group_id = Some(1);
        u20.plan_id = Some(10);
        u20.expired_at = Some(now + Duration::days(30));
        u20.balance = 1000;
        db.users.push(u20);
        let mut u21 = make_user(21, "gc-cond21@example.com", "Pass1234!");
        u21.invite_user_id = Some(20);
        u21.group_id = Some(1);
        db.users.push(u21);
        let mut u22 = make_user(22, "gc-cond22@example.com", "Pass1234!");
        u22.group_id = Some(2);
        u22.plan_id = Some(10);
        u22.expired_at = Some(now + Duration::days(30));
        u22.balance = 1000;
        db.users.push(u22);
        let mut u23 = make_user(23, "gc-cond23@example.com", "Pass1234!");
        u23.invite_user_id = Some(22);
        u23.group_id = Some(2);
        db.users.push(u23);
        let mut u24 = make_user(24, "gc-cond24@example.com", "Pass1234!");
        u24.group_id = Some(1);
        u24.plan_id = Some(10);
        u24.expired_at = Some(now + Duration::days(30));
        u24.balance = 1000;
        db.users.push(u24);

        // Template 5: balance card, group 1 + at least 1 invitee.
        // Template 6: balance card, total cap 1 redemption.
        // Template 7: balance card, requires an active plan.
        for (id, name, conditions, limits) in [
            (
                5,
                "Cond Group+Invitees",
                Some(json!({"group_ids": [1], "min_invitees": 1})),
                Some(json!({"max_use_per_user": 1})),
            ),
            (
                6,
                "Cond Total Cap 1",
                None,
                Some(json!({"max_total_uses": 1})),
            ),
            (
                7,
                "Cond Active Plan",
                Some(json!({"require_active_plan": true})),
                None,
            ),
        ] {
            db.gift_templates.push(GiftCardTemplate {
                id,
                name: name.to_string(),
                description: None,
                card_type: 1,
                status: true,
                conditions: conditions.map(Json),
                rewards: Json(json!({"balance": 500})),
                limits: limits.map(Json),
                special_config: None,
                icon: None,
                background_image: None,
                theme_color: "#1890ff".to_string(),
                sort: id as i32,
                admin_id: 1,
                created_at: now,
                updated_at: now,
            });
        }
        for (i, (tpl, code_str)) in [
            (5, "COND-GROUP-OK"),
            (5, "COND-GROUP-WRONG"),
            (5, "COND-INVITEE-FAIL"),
            (6, "COND-TOTAL-A"),
            (6, "COND-TOTAL-B"),
            (7, "COND-ACTIVE-OK"),
            (7, "COND-ACTIVE-FAIL"),
        ]
        .into_iter()
        .enumerate()
        {
            db.gift_codes.push(GiftCardCode {
                id: 200 + i as i64,
                template_id: tpl,
                code: code_str.to_string(),
                batch_id: None,
                status: 0,
                user_id: None,
                used_at: None,
                expires_at: Some(now + Duration::days(30)),
                actual_rewards: None,
                usage_count: 0,
                max_usage: 1,
                metadata: None,
                created_at: now,
                updated_at: now,
            });
        }
    }

    let app = env.app.clone();
    let redeem = |auth: &str, code: &str| {
        let app = app.clone();
        let auth = auth.to_string();
        let code = code.to_string();
        async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/gift-card/redeem",
                Some(&auth),
                Some(json!({"code": code})),
            )
            .await
        }
    };
    let check = |auth: &str, code: &str| {
        let app = app.clone();
        let auth = auth.to_string();
        let code = code.to_string();
        async move {
            send_json(
                &app,
                "POST",
                "/api/v1/user/gift-card/check",
                Some(&auth),
                Some(json!({"code": code})),
            )
            .await
        }
    };
    let auth20 = bearer_for(&env.jwt, 20, "gc-cond20@example.com", None);
    let auth21 = bearer_for(&env.jwt, 21, "gc-cond21@example.com", None);
    let auth22 = bearer_for(&env.jwt, 22, "gc-cond22@example.com", None);
    let auth24 = bearer_for(&env.jwt, 24, "gc-cond24@example.com", None);

    // 1. Check preview shows the conditions and the group failure reason.
    let (status, body) = check(&auth22, "COND-GROUP-WRONG").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["can_redeem"], false);
    assert!(
        body["data"]["reason"].as_str().unwrap().contains("权限组"),
        "reason: {}",
        body["data"]["reason"]
    );
    let conds = body["data"]["conditions"].as_array().unwrap();
    assert!(
        conds.iter().any(|c| c.as_str().unwrap().contains("权限组")),
        "conditions: {conds:?}"
    );
    assert!(
        conds.iter().any(|c| c.as_str().unwrap().contains("邀请")),
        "conditions: {conds:?}"
    );

    // 2. Group 1 + 1 invitee -> 200, +500.
    let (status, _) = redeem(&auth20, "COND-GROUP-OK").await;
    assert_eq!(status, StatusCode::OK);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 20).unwrap();
        assert_eq!(u.balance, 1500);
    }

    // 3. Group 2 user -> 400, nothing credited.
    let (status, _) = redeem(&auth22, "COND-GROUP-WRONG").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 22).unwrap();
        assert_eq!(u.balance, 1000);
    }

    // 4. Group 1 but 0 invitees -> 400.
    let (status, body) = redeem(&auth24, "COND-INVITEE-FAIL").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("邀请人数"));

    // 5. Total cap 1: first redeem OK, second (other user) -> 400 "已被兑完".
    let (status, _) = redeem(&auth20, "COND-TOTAL-A").await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = redeem(&auth22, "COND-TOTAL-B").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap().contains("兑完"));

    // 6. require_active_plan as a condition on a balance card.
    let (status, _) = redeem(&auth20, "COND-ACTIVE-OK").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = redeem(&auth21, "COND-ACTIVE-FAIL").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// =============================================================================
// Test 4: Full User Center Endpoints + ETag 304 + Knowledge Redaction + OpenAPI Check
// =============================================================================

#[tokio::test]
async fn user_center_reset_without_base_returns_success_and_empty_string() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let mut previous = {
        let mut db = env.harness.db.lock().await;
        db.settings_db.remove("app_url");
        db.settings_cache = None;
        db.users[1].clone()
    };
    for path in ["/api/v1/user/resetSecurity", "/api/v2/user/resetSecurity"] {
        let (status, body) = send_json(&env.app, "GET", path, Some(&auth), None).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body["status"], "success");
        assert_eq!(body["data"], "");
        let current = env.harness.db.lock().await.users[1].clone();
        assert_ne!(current.uuid, previous.uuid);
        assert_ne!(current.token, previous.token);
        previous = current;
    }
}

#[tokio::test]
async fn all_user_center_endpoints_and_openapi_spec_work() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Mock Telegram getMe endpoint
    let tg_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tg_addr = tg_listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = tg_listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"ok":true,"result":{"username":"xboard_rust_bot"}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    {
        let mut db = env.harness.db.lock().await;
        db.settings_db.insert(
            "telegram_bot_token".to_string(),
            Some("123456:TEST".to_string()),
        );
        db.settings_db.insert(
            "telegram_api_base".to_string(),
            Some(format!("http://{tg_addr}")),
        );
        // F-27: getBotInfo enforces SSRF checks; the mock server is on loopback, so
        // this test opts into the explicit private-base carve-out (default OFF).
        db.settings_db.insert(
            "telegram_api_base_allow_private".to_string(),
            Some("true".to_string()),
        );
        db.settings_cache = None;
    }

    // 1. User info (V1 & V2), checkLogin, update, getStat, sessions, quickLogin, changePassword, resetSecurity
    let (st, info) = send_json(&env.app, "GET", "/api/v1/user/info", Some(&auth), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(info["data"]["email"], "buyer@example.com");
    assert!(
        info["data"]["avatar_url"]
            .as_str()
            .unwrap()
            .contains("gravatar")
    );

    let (st, info_v2) = send_json(&env.app, "GET", "/api/v2/user/info", Some(&auth), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(info_v2["data"]["email"], "buyer@example.com");

    let (st, check) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/checkLogin",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(check["data"]["is_login"], true);

    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/update",
        Some(&auth),
        Some(json!({"remind_expire": 0, "remind_traffic": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!env.harness.db.lock().await.users[1].remind_expire);

    // Change password from legacy MD5 -> Argon2id, keeping session 501 and revoking 502!
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/changePassword",
        Some(&auth),
        Some(json!({"old_password": "OldPass123!", "new_password": "NewStrongPass456!"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    {
        let db = env.harness.db.lock().await;
        let u = &db.users[1];
        assert!(u.password.starts_with("$argon2"));
        assert!(u.password_algo.is_none());
        assert_eq!(db.sessions.len(), 1);
        assert_eq!(db.sessions[0].id, 501);
    }

    let (st, sessions) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/getActiveSession",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sessions["data"].as_array().unwrap().len(), 1);
    // Session device/IP: the surviving session carries the recorded login
    // IP + User-Agent, rendered as device label + IP.
    assert_eq!(sessions["data"][0]["ip"], "203.0.113.9");
    assert_eq!(sessions["data"][0]["device"], "iPhone · Safari");

    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/removeActiveSession",
        Some(&auth),
        Some(json!({"session_id": "501"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, quick) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/getQuickLoginUrl",
        Some(&auth),
        Some(json!({"redirect": "order"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(quick["data"].as_str().unwrap().contains("redirect=order"));

    let old_token = env.harness.db.lock().await.users[1].token.clone();
    let (st, new_sub_url) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/resetSecurity",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let new_token = env.harness.db.lock().await.users[1].token.clone();
    assert_ne!(old_token, new_token);
    assert!(new_sub_url["data"].as_str().unwrap().contains(&new_token));

    // 2. Knowledge redaction BEFORE user has active subscription
    let (st, kn_locked) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/knowledge/fetch?id=1",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        kn_locked["data"]["body"]
            .as_str()
            .unwrap()
            .contains("valid subscription to view")
    );
    assert!(
        !kn_locked["data"]["body"].as_str().unwrap().contains("Sub:"),
        "paid block must be redacted"
    );

    // Activate subscription for buyer -> test getSubscribe, server/fetch + ETag 304, unlocked knowledge
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].plan_id = Some(10);
        db.users[1].group_id = Some(1);
        db.users[1].transfer_enable = 100 * GB;
        db.users[1].expired_at = Some(Utc::now() + Duration::days(30));
    }

    let (st, sub) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/getSubscribe",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sub["data"]["plan"]["name"], "Basic");

    let srv_resp = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/user/server/fetch")
                .header("Authorization", &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(srv_resp.status(), StatusCode::OK);
    let etag = srv_resp
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let srv_json: Value =
        serde_json::from_slice(&to_bytes(srv_resp.into_body(), 1024 * 1024).await.unwrap())
            .unwrap();
    assert_eq!(srv_json["data"][0]["name"], "HK 01");
    assert_eq!(srv_json["data"][0]["is_online"], 1);
    assert_eq!(srv_json["data"][0]["rate"], 1.5);

    // Second request with If-None-Match returns 304 Not Modified!
    let srv_304 = env
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/user/server/fetch")
                .header("Authorization", &auth)
                .header("If-None-Match", &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(srv_304.status(), StatusCode::NOT_MODIFIED);

    // Knowledge unlocked after subscription activation
    let (st, kn_open) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/knowledge/fetch?language=zh-CN",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let body = kn_open["data"]["QuickStart"][0]["body"].as_str().unwrap();
    assert!(body.contains("XboardRust"));
    assert!(body.contains(&new_token));
    assert!(!body.contains("valid subscription to view"));

    let (st, cats) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/knowledge/getCategory",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cats["data"][0], "QuickStart");

    // 3. Plans, Payment Methods, Gift Card Check/Types/History/Detail, Invites, Tickets, Notices, Traffic, Comm, Telegram
    let (st, plans) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/plan/fetch",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(plans["data"].as_array().unwrap().len(), 3);

    let (st, pms) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/order/getPaymentMethod",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(pms["data"].as_array().unwrap().len(), 2);

    let (st, gc_check) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/gift-card/check",
        Some(&auth),
        Some(json!({"code": "GIFT2026ABCD"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(gc_check["data"]["can_redeem"], true);

    let (st, gc_types) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/gift-card/types",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(gc_types["data"]["types"].is_object());

    // Invites: gen_limit = 2
    assert_eq!(
        send_json(
            &env.app,
            "GET",
            "/api/v1/user/invite/save",
            Some(&auth),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send_json(
            &env.app,
            "GET",
            "/api/v1/user/invite/save",
            Some(&auth),
            None
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send_json(
            &env.app,
            "GET",
            "/api/v1/user/invite/save",
            Some(&auth),
            None
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (st, inv_fetch) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/invite/fetch",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(inv_fetch["data"]["codes"].as_array().unwrap().len(), 2);

    let (st, inv_details) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/invite/details",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(inv_details["total"], 1);

    // Tickets: create, prevent second open ticket, reply, detail, close, then withdraw ticket!
    assert_eq!(
        send_json(
            &env.app,
            "POST",
            "/api/v1/user/ticket/save",
            Some(&auth),
            Some(json!({"subject": "Node issue", "level": 1, "message": "Help please"})),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send_json(
            &env.app,
            "POST",
            "/api/v1/user/ticket/save",
            Some(&auth),
            Some(json!({"subject": "Dup", "level": 1, "message": "Blocked"})),
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (st, t_list) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/ticket/fetch",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tid = t_list["data"][0]["id"].as_i64().unwrap();

    assert_eq!(
        send_json(
            &env.app,
            "POST",
            "/api/v1/user/ticket/reply",
            Some(&auth),
            Some(json!({"id": tid, "message": "Additional info"})),
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, t_detail) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/ticket/fetch?id={tid}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(t_detail["data"]["message"].as_array().unwrap().len(), 2);
    assert_eq!(
        send_json(
            &env.app,
            "POST",
            "/api/v1/user/ticket/close",
            Some(&auth),
            Some(json!({"id": tid})),
        )
        .await
        .0,
        StatusCode::OK
    );

    // Now commission withdraw ticket succeeds (commission_balance=1000 >= limit 10*100)
    assert_eq!(
        send_json(
            &env.app,
            "POST",
            "/api/v1/user/ticket/withdraw",
            Some(&auth),
            Some(json!({"withdraw_method": "USDT", "withdraw_account": "TRC20-ADDR"})),
        )
        .await
        .0,
        StatusCode::OK
    );

    // Notices, Traffic Log, User Comm Config, Stripe PK, Telegram Bot Info, Stat
    let (st, notices) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/notice/fetch",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(notices["total"], 1);

    let (st, tlogs) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/stat/getTrafficLog",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tlogs["data"][0]["server_rate"], 1.5);

    let (st, comm) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/comm/config",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(comm["data"]["currency"], "CNY");

    let (st, spk) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/comm/getStripePublicKey",
        Some(&auth),
        Some(json!({"id": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(spk["data"], "pk_live_12345");

    let (st, tg) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/telegram/getBotInfo",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(tg["data"]["username"], "xboard_rust_bot");

    let (st, stat) = send_json(&env.app, "GET", "/api/v1/user/getStat", Some(&auth), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(stat["data"], json!([0, 1, 0]));

    // 4. Verify utoipa OpenAPI Spec contains EVERY User + Payment Notify endpoint!
    let spec_json = serde_json::to_value(&env.openapi).unwrap();
    let paths = spec_json["paths"].as_object().unwrap();
    for required_path in [
        "/api/v1/guest/payment/notify/{method}/{uuid}",
        "/api/v1/user/info",
        "/api/v1/user/resetSecurity",
        "/api/v1/user/changePassword",
        "/api/v1/user/update",
        "/api/v1/user/getSubscribe",
        "/api/v1/user/getStat",
        "/api/v1/user/checkLogin",
        "/api/v1/user/transfer",
        "/api/v1/user/getQuickLoginUrl",
        "/api/v1/user/getActiveSession",
        "/api/v1/user/removeActiveSession",
        "/api/v1/user/order/save",
        "/api/v1/user/order/checkout",
        "/api/v1/user/order/check",
        "/api/v1/user/order/detail",
        "/api/v1/user/order/fetch",
        "/api/v1/user/order/getPaymentMethod",
        "/api/v1/user/order/cancel",
        "/api/v1/user/plan/fetch",
        "/api/v1/user/server/fetch",
        "/api/v1/user/coupon/check",
        "/api/v1/user/gift-card/check",
        "/api/v1/user/gift-card/redeem",
        "/api/v1/user/gift-card/history",
        "/api/v1/user/gift-card/detail",
        "/api/v1/user/gift-card/types",
        "/api/v1/user/invite/save",
        "/api/v1/user/invite/fetch",
        "/api/v1/user/invite/details",
        "/api/v1/user/ticket/fetch",
        "/api/v1/user/ticket/save",
        "/api/v1/user/ticket/reply",
        "/api/v1/user/ticket/close",
        "/api/v1/user/ticket/withdraw",
        "/api/v1/user/notice/fetch",
        "/api/v1/user/knowledge/fetch",
        "/api/v1/user/knowledge/getCategory",
        "/api/v1/user/stat/getTrafficLog",
        "/api/v1/user/comm/config",
        "/api/v1/user/comm/getStripePublicKey",
        "/api/v1/user/telegram/getBotInfo",
    ] {
        assert!(
            paths.contains_key(required_path),
            "OpenAPI spec missing required path: {required_path}"
        );
    }
    let notify_item = paths["/api/v1/guest/payment/notify/{method}/{uuid}"]
        .as_object()
        .unwrap();
    assert!(notify_item.contains_key("get"));
    assert!(notify_item.contains_key("post"));
}

#[tokio::test]
async fn underpaid_webhook_is_acked_without_settlement_and_cross_order_callback_replay_is_rejected()
{
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Order A: ¥20 Basic minus 500 cents user balance = 1500 cents (+ 50 + 2% = 1580 cents = ¥15.8)
    let (st, res_a) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_a = res_a["data"].as_str().unwrap().to_string();

    let (st, checkout_a) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth),
        Some(json!({"trade_no": trade_a, "method": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(checkout_a["data"].as_str().unwrap().contains("money=15.8"));

    // C2: Attacker sends validly signed EPay callback for ¥0.01 instead of ¥15.80!
    // F-AT-5: the route acks it (200 "success", same as production)
    // instead of 400 — the amount can never match, so retrying it is
    // pointless; the order stays pending and nothing is credited.
    let underpaid_uri = build_epay_notify_uri(&trade_a, "EPAY_UNDERPAID_001", "0.01");
    let (st_under, body_under) = send_json(&env.app, "GET", &underpaid_uri, None, None).await;
    assert_eq!(
        st_under,
        StatusCode::OK,
        "Underpaid callback must be acked without settlement"
    );
    assert_eq!(body_under.as_str().unwrap(), "success");
    assert_eq!(
        env.harness
            .db
            .lock()
            .await
            .orders
            .iter()
            .find(|o| o.trade_no == trade_a)
            .unwrap()
            .status,
        Order::STATUS_PENDING,
        "Order must remain Pending after underpaid callback"
    );

    // Valid full-amount callback opens Order A cleanly
    let valid_uri_a = build_epay_notify_uri(&trade_a, "EPAY_SHARED_CB_777", "15.80");
    let (st_ok, body_ok) = send_json(&env.app, "GET", &valid_uri_a, None, None).await;
    assert_eq!(st_ok, StatusCode::OK);
    assert_eq!(body_ok.as_str().unwrap(), "success");

    // Create Order B (renewal) and checkout with EPay (¥20 + ¥0.50 + 2% = ¥20.90)
    let (st, res_b) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_b = res_b["data"].as_str().unwrap().to_string();

    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth),
        Some(json!({"trade_no": trade_b, "method": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // M2: Replaying callback_no "EPAY_SHARED_CB_777" from Order A onto Order B must fail with 409 Conflict!
    let replay_uri_b = build_epay_notify_uri(&trade_b, "EPAY_SHARED_CB_777", "20.90");
    let (st_replay, _) = send_json(&env.app, "GET", &replay_uri_b, None, None).await;
    assert_eq!(
        st_replay,
        StatusCode::CONFLICT,
        "Cross-order callback_no replay must be rejected"
    );
    assert_eq!(
        env.harness
            .db
            .lock()
            .await
            .orders
            .iter()
            .find(|o| o.trade_no == trade_b)
            .unwrap()
            .status,
        Order::STATUS_PENDING
    );

    // C2 channel binding: Order B is bound to payment_id=1; callback verified on payment_id=2 MUST fail!
    let wrong_channel_res = env
        .order_service
        .mark_paid_and_open_verified(&trade_b, "CB_WRONG_CHANNEL_1", 2090, 2, None, None)
        .await;
    assert!(
        wrong_channel_res.is_err(),
        "callback verified by another payment channel must be rejected"
    );

    // M2 callback_no trim consistency: whitespace-padded callback_no is trimmed before persisting
    // so replaying the trimmed string later is caught as duplicate.
    let ok_trimmed = env
        .order_service
        .mark_paid_and_open_verified(
            &trade_b,
            "  EPAY_TRIMMED_999  ",
            2090,
            1,
            Some("CNY".to_string()),
            None,
        )
        .await
        .expect("matching payment channel should succeed");
    assert!(matches!(ok_trimmed, PaidOutcome::Opened { .. }));
    assert_eq!(
        env.harness
            .db
            .lock()
            .await
            .orders
            .iter()
            .find(|o| o.trade_no == trade_b)
            .unwrap()
            .callback_no
            .as_deref(),
        Some("EPAY_TRIMMED_999"),
        "persisted callback_no must be trimmed identically to duplicate lookup"
    );
}

// =============================================================================
// Top-up tests: plan-less balance recharge (type 5, plan_id 0, period "topup")
// =============================================================================

/// Creates a ¥50 top-up order for the buyer and checks it out with EPay.
/// Handling: round(5000 * 2%) + 50 = 150 -> payable 5150 cents = ¥51.50.
async fn topup_create_and_checkout(env: &TestEnv, auth: &str) -> String {
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/topup",
        Some(auth),
        Some(json!({"amount_cents": 5000})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = res["data"].as_str().unwrap().to_string();

    let (st, checkout_res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(auth),
        Some(json!({"trade_no": trade_no, "method": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(checkout_res["type"], 1);
    assert!(
        checkout_res["data"]
            .as_str()
            .unwrap()
            .contains("money=51.5"),
        "payable must be ¥51.50 (¥50 + ¥1.50 handling)"
    );
    trade_no
}

#[tokio::test]
async fn topup_create_rejects_invalid_amounts_and_duplicate_pending_orders() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Amount validation: below minimum, negative, zero, above maximum.
    // `AppError::validation` maps to HTTP 422 by design (see
    // `crates/core/src/error.rs`); the pending-order conflict below is a
    // business error and stays 400.
    for bad in [0, -100, 99, 1_000_001] {
        let (st, _) = send_json(
            &env.app,
            "POST",
            "/api/v1/user/order/topup",
            Some(&auth),
            Some(json!({"amount_cents": bad})),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNPROCESSABLE_ENTITY,
            "amount {bad} must be rejected"
        );
    }
    // Minimum boundary (¥1) is accepted.
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/topup",
        Some(&auth),
        Some(json!({"amount_cents": 100})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = res["data"].as_str().unwrap().to_string();

    // Second top-up while one is pending must be rejected.
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/topup",
        Some(&auth),
        Some(json!({"amount_cents": 5000})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // A plan order while a top-up is pending must also be rejected (shared
    // one-unpaid-order mutual exclusion).
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/save",
        Some(&auth),
        Some(json!({"plan_id": 10, "period": "month_price"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Stored order shape: plan-less, no coupon/commission/balance deduction.
    {
        let db = env.harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(ord.order_type, Order::TYPE_TOPUP);
        assert_eq!(ord.plan_id, 0);
        assert_eq!(ord.period, "topup");
        assert_eq!(ord.total_amount, 100);
        assert_eq!(ord.commission_balance, 0);
        assert_eq!(ord.invite_user_id, None);
        assert_eq!(ord.balance_amount, None);
        assert_eq!(ord.coupon_id, None);
        assert_eq!(ord.status, Order::STATUS_PENDING);
        // Creating the order must not touch the buyer's balance.
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 500);
    }
}

/// Server fetch filters by the user's own group only — it never follows
/// the plan group (decided 2026-12-08 22:42: a later plan-group change
/// must not leak nodes; holders are re-synced by the plan force-sync
/// toggle instead). A stale plan group must never surface nodes from
/// another group, and there is no plan-group fallback when the user row
/// has no group at all.
#[tokio::test]
async fn server_fetch_uses_user_group_only() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Buyer always has a valid subscription here (100GB, 30 days left);
    // only plan/group assignment changes between phases.
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].transfer_enable = 100 * GB;
        db.users[1].expired_at = Some(Utc::now() + Duration::days(30));
    }

    let fetch_nodes = || {
        let app = env.app.clone();
        let auth = auth.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri("/api/v1/user/server/fetch")
                        .header("Authorization", &auth)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            serde_json::from_slice::<Value>(&to_bytes(resp.into_body(), 1024 * 1024).await.unwrap())
                .unwrap()
        }
    };

    // 1. Plan 10 is in group 1 (HK 01), the account is manually grouped to
    // 2 (no servers): fetch is empty — the plan group does not win.
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].plan_id = Some(10);
        db.users[1].group_id = Some(2);
    }
    let srv_json = fetch_nodes().await;
    assert_eq!(srv_json["data"].as_array().unwrap().len(), 0);

    // 2. Same when the user row never got its group synced at all.
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].group_id = None;
    }
    let srv_json = fetch_nodes().await;
    assert_eq!(srv_json["data"].as_array().unwrap().len(), 0);

    // 3. No plan: the account's own group applies (admin manual grouping).
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].plan_id = None;
        db.users[1].group_id = Some(1);
    }
    let srv_json = fetch_nodes().await;
    assert_eq!(srv_json["data"][0]["name"], "HK 01");

    // 4. Still empty when neither the user nor the plan has a group.
    {
        let mut db = env.harness.db.lock().await;
        db.users[1].group_id = None;
    }
    let srv_json = fetch_nodes().await;
    assert_eq!(srv_json["data"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn topup_full_flow_credits_balance_once_and_never_opens_plan() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    let (plan_before, traffic_before, expired_before) = {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 2).unwrap();
        (u.plan_id, u.transfer_enable, u.expired_at)
    };

    let trade_no = topup_create_and_checkout(&env, &auth).await;

    // 20 concurrent verified callbacks with the same callback_no.
    let notify_uri = build_epay_notify_uri(&trade_no, "EPAY_TOPUP_100", "51.5");
    let mut handles = Vec::new();
    for _ in 0..20 {
        let app = env.app.clone();
        let uri = notify_uri.clone();
        handles.push(tokio::spawn(async move {
            send_json(&app, "GET", &uri, None, None).await
        }));
    }
    for h in handles {
        let (code, body) = h.await.unwrap();
        assert_eq!(code, StatusCode::OK);
        assert_eq!(body.as_str().unwrap(), "success");
    }

    // Order completed.
    let (st, check_res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/check?trade_no={trade_no}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(check_res["data"], 3);

    // Balance credited EXACTLY ONCE by total_amount (¥50), not by the
    // payable amount (¥51.50): 500 + 5000 = 5500. No plan was opened.
    {
        let db = env.harness.db.lock().await;
        let u = db.users.iter().find(|u| u.id == 2).unwrap();
        assert_eq!(u.balance, 5500);
        assert_eq!(u.plan_id, plan_before);
        assert_eq!(u.transfer_enable, traffic_before);
        assert_eq!(u.expired_at, expired_before);
        let ord = db.orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.total_amount, 5000);
        assert_eq!(ord.handling_amount, Some(150));
    }

    // Order detail renders with plan null and type 5.
    let (st, detail_res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/detail?trade_no={trade_no}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(detail_res["data"]["type"], Order::TYPE_TOPUP);
    assert_eq!(detail_res["data"]["plan_id"], 0);
    assert!(detail_res["data"]["plan"].is_null());
    assert_eq!(detail_res["data"]["total_amount"], 5000);

    // Replaying the exact same callback again must not credit twice.
    let (st, body) = send_json(&env.app, "GET", &notify_uri, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_str().unwrap(), "success");
    {
        let db = env.harness.db.lock().await;
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 5500);
    }
}

/// AQ-M1 helpers: a mock Stripe API server + Stripe webhook
/// builders. The mock answers every Checkout Session create with
/// the same fixed session (`cs_test_aq_m1`), so the test pins
/// settlement behaviour rather than Stripe API behaviour.
async fn spawn_stripe_mock_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let raw = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = raw.lines().next().unwrap_or("").to_string();
                assert!(
                    first_line.starts_with("POST /v1/checkout/sessions"),
                    "unexpected Stripe API call: {first_line}"
                );
                let body = json!({
                    "id": "cs_test_aq_m1",
                    "url": "https://checkout.stripe.com/c/pay/cs_test_aq_m1",
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}")
}

async fn stripe_topup_create_and_checkout(env: &TestEnv, auth: &str) -> String {
    let (st, res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/topup",
        Some(auth),
        Some(json!({"amount_cents": 5000})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let trade_no = res["data"].as_str().unwrap().to_string();

    let (st, checkout_res) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(auth),
        Some(json!({"trade_no": trade_no, "method": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(checkout_res["type"], 1);
    assert_eq!(
        checkout_res["data"].as_str().unwrap(),
        "https://checkout.stripe.com/c/pay/cs_test_aq_m1",
        "checkout must return the mock Stripe Checkout URL"
    );
    trade_no
}

fn stripe_session_event(trade_no: &str, pi_id: &str) -> String {
    json!({
        "id": format!("evt_cs_{pi_id}"),
        "type": "checkout.session.completed",
        "data": { "object": {
            "id": "cs_test_aq_m1",
            "payment_status": "paid",
            "amount_total": 5000,
            "currency": "cny",
            "payment_intent": pi_id,
            "metadata": { "out_trade_no": trade_no, "user_id": "2" }
        }}
    })
    .to_string()
}

fn stripe_pi_event(trade_no: &str, pi_id: &str, amount_received: i64) -> String {
    stripe_pi_event_as_user(trade_no, pi_id, amount_received, "2")
}

fn stripe_session_event_as_user(trade_no: &str, pi_id: &str, user_id: &str) -> String {
    json!({
        "id": format!("evt_cs_{pi_id}"),
        "type": "checkout.session.completed",
        "data": { "object": {
            "id": "cs_test_aq_m1",
            "payment_status": "paid",
            "amount_total": 5000,
            "currency": "cny",
            "payment_intent": pi_id,
            "metadata": { "out_trade_no": trade_no, "user_id": user_id }
        }}
    })
    .to_string()
}

fn stripe_pi_event_as_user(
    trade_no: &str,
    pi_id: &str,
    amount_received: i64,
    user_id: &str,
) -> String {
    json!({
        "id": format!("evt_pi_{pi_id}"),
        "type": "payment_intent.succeeded",
        "data": { "object": {
            "id": pi_id,
            "amount_received": amount_received,
            "currency": "cny",
            "metadata": { "out_trade_no": trade_no, "user_id": user_id }
        }}
    })
    .to_string()
}

fn stripe_pi_event_with_currency(
    trade_no: &str,
    pi_id: &str,
    amount_received: i64,
    currency: &str,
) -> String {
    json!({
        "id": format!("evt_pi_{pi_id}"),
        "type": "payment_intent.succeeded",
        "data": { "object": {
            "id": pi_id,
            "amount_received": amount_received,
            "currency": currency,
            "metadata": { "out_trade_no": trade_no, "user_id": "2" }
        }}
    })
    .to_string()
}

/// Posts a Stripe webhook to the real notify route, signed with the
/// harness webhook key (`whsec_test`) exactly as Stripe would sign
/// it. Returns (status, body).
async fn post_stripe_webhook(app: &Router, body: &str) -> (StatusCode, String) {
    let ts = Utc::now().timestamp();
    let v1 = hmac_sha256_hex(b"whsec_test", format!("{ts}.{body}").as_bytes()).unwrap();
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/guest/payment/notify/StripeCredit/stripe-uuid-002")
        .header("stripe-signature", format!("t={ts},v1={v1}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn buyer_balance(env: &TestEnv) -> i64 {
    env.harness
        .db
        .lock()
        .await
        .users
        .iter()
        .find(|u| u.id == 2)
        .unwrap()
        .balance
}

async fn order_status_of(env: &TestEnv, trade_no: &str) -> i16 {
    env.harness
        .db
        .lock()
        .await
        .orders
        .iter()
        .find(|o| o.trade_no == trade_no)
        .unwrap()
        .status
}

#[tokio::test]
async fn stripe_backup_settler_settles_once_through_http_notify() {
    // AQ-M1: the AK-A1 backup settler (payment_intent.succeeded)
    // needs a settlement-level test, not just the driver-level
    // pins in payment_gateways.rs. Replays a session event
    // followed by duplicate PI events through the real notify
    // route, in both arrival orders, and pins: duplicate-PI
    // idempotency (credits once), wrong-amount PI rejection,
    // session↔PI ordering. NOTE (F-AT-5): this harness's
    // in-memory `mark_paid_and_open_tx` is aligned with the
    // production PG semantics — a wrong amount records
    // `AmountMismatchRecorded` and the route acks 200, exactly
    // like production; only the durable reconciliation row
    // itself has no harness table and is pinned by the PG tests
    // (`PG-AMT-UNDER` / `PG-AMT-OVER` / `PG-CUR-1`).
    let mock_base = spawn_stripe_mock_server().await;
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        let stripe = db.payments.iter_mut().find(|p| p.id == 2).unwrap();
        stripe.config.0["stripe_api_base"] = json!(mock_base);
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    // Order A: session first, then PI, then a duplicate PI.
    let trade_a = stripe_topup_create_and_checkout(&env, &auth).await;
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_session_event(&trade_a, "pi_3AQM1")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 5500);
    assert_eq!(
        order_status_of(&env, &trade_a).await,
        Order::STATUS_COMPLETED
    );
    for _ in 0..2 {
        let (st, body) =
            post_stripe_webhook(&env.app, &stripe_pi_event(&trade_a, "pi_3AQM1", 5000)).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body, "success");
        assert_eq!(
            buyer_balance(&env).await,
            5500,
            "duplicate payment_intent.succeeded must not credit twice"
        );
        assert_eq!(
            order_status_of(&env, &trade_a).await,
            Order::STATUS_COMPLETED
        );
    }

    // Order B: PI first, then session.
    let trade_b = stripe_topup_create_and_checkout(&env, &auth).await;
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_b, "pi_3AQM2", 5000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 10500);
    assert_eq!(
        order_status_of(&env, &trade_b).await,
        Order::STATUS_COMPLETED
    );
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_session_event(&trade_b, "pi_3AQM2")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(
        buyer_balance(&env).await,
        10500,
        "session after PI must not credit twice"
    );

    // Order C: a wrong-amount PI must not settle; the full-amount
    // PI afterwards still settles the order. F-AT-5: the route
    // acks the wrong-amount callback (200 "success", same as
    // production) instead of 400 — the amount can never match,
    // so retrying it is pointless.
    let trade_c = stripe_topup_create_and_checkout(&env, &auth).await;
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_c, "pi_3AQM3", 4999)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(order_status_of(&env, &trade_c).await, Order::STATUS_PENDING);
    assert_eq!(buyer_balance(&env).await, 10500);
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_c, "pi_3AQM3", 5000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 15500);
    assert_eq!(
        order_status_of(&env, &trade_c).await,
        Order::STATUS_COMPLETED
    );
}

#[tokio::test]
async fn stripe_user_mismatch_webhook_is_acked_without_settlement() {
    // F-AT-1 (HTTP level) + F-AT-4: a Stripe callback whose
    // stamped `metadata.user_id` is not the order owner must not
    // credit — and, like an amount mismatch, it is acked (200)
    // with a reconciliation record instead of a bare 400 the
    // gateway would retry forever. The durable row itself has no
    // harness table and is pinned by the PG test.
    let mock_base = spawn_stripe_mock_server().await;
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        let stripe = db.payments.iter_mut().find(|p| p.id == 2).unwrap();
        stripe.config.0["stripe_api_base"] = json!(mock_base);
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    let trade_no = stripe_topup_create_and_checkout(&env, &auth).await;
    // The buyer is user 2; the webhook stamps user 999.
    let (st, body) = post_stripe_webhook(
        &env.app,
        &stripe_session_event_as_user(&trade_no, "pi_3ATUSR", "999"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_PENDING
    );
    assert_eq!(buyer_balance(&env).await, 500);

    // The same payment with the correct owner still settles.
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_no, "pi_3ATUSR", 5000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 5500);
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_COMPLETED
    );
}

#[tokio::test]
async fn stripe_wrong_currency_webhook_is_acked_without_settlement() {
    // AU-L4: the harness currency-mismatch branch (F-AT-5) had no
    // HTTP test driving it — only underpay was pinned at HTTP level.
    // A PI whose currency differs from the checkout snapshot must
    // not settle, must be acked like production, and the correct
    // callback afterwards must still settle the order.
    let mock_base = spawn_stripe_mock_server().await;
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        let stripe = db.payments.iter_mut().find(|p| p.id == 2).unwrap();
        stripe.config.0["stripe_api_base"] = json!(mock_base);
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    let trade_no = stripe_topup_create_and_checkout(&env, &auth).await;
    let (st, body) = post_stripe_webhook(
        &env.app,
        &stripe_pi_event_with_currency(&trade_no, "pi_3AUCUR", 5000, "usd"),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_PENDING
    );
    assert_eq!(buyer_balance(&env).await, 500);

    // The same payment in the checkout currency settles.
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_no, "pi_3AUCUR", 5000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 5500);
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_COMPLETED
    );
}

#[tokio::test]
async fn stripe_overpaid_webhook_is_acked_without_settlement() {
    // AU-L4: the harness overpay-rejection direction of the exact-
    // amount branch (F-AT-5) had no HTTP test driving it — only
    // underpay was pinned at HTTP level. An over-paid PI must not
    // settle (exact equality, same as production), must be acked,
    // and the full-amount callback afterwards must still settle.
    let mock_base = spawn_stripe_mock_server().await;
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        let stripe = db.payments.iter_mut().find(|p| p.id == 2).unwrap();
        stripe.config.0["stripe_api_base"] = json!(mock_base);
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));

    let trade_no = stripe_topup_create_and_checkout(&env, &auth).await;
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_no, "pi_3AUOVER", 6000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_PENDING
    );
    assert_eq!(buyer_balance(&env).await, 500);

    // The full-amount callback afterwards still settles.
    let (st, body) =
        post_stripe_webhook(&env.app, &stripe_pi_event(&trade_no, "pi_3AUOVER", 5000)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    assert_eq!(buyer_balance(&env).await, 5500);
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_COMPLETED
    );
}

#[tokio::test]
async fn concurrent_duplicate_settlements_credit_once_in_harness() {
    // F-AT-8 (harness level): N concurrent identical settlements
    // of the same order must credit exactly once. This harness
    // serialises on one Mutex, so it pins the outcome, not the
    // Postgres row-lock mechanism — the PG test pins the real
    // `FOR UPDATE` + conditional-`UPDATE` mechanism (vacuous
    // without TEST_DATABASE_URL; see the PG test).
    let mock_base = spawn_stripe_mock_server().await;
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        let stripe = db.payments.iter_mut().find(|p| p.id == 2).unwrap();
        stripe.config.0["stripe_api_base"] = json!(mock_base);
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let trade_no = stripe_topup_create_and_checkout(&env, &auth).await;

    let store = env.harness.clone();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let trade_no = trade_no.clone();
        handles.push(tokio::spawn(async move {
            store
                .mark_paid_and_open_tx(
                    trade_no,
                    "pi_3CONC".to_string(),
                    Some(5000),
                    Some(2),
                    Some("CNY".to_string()),
                    None,
                    OrderPolicyConfig::default(),
                    Utc::now(),
                )
                .await
        }));
    }
    let mut opened = 0;
    for handle in handles {
        match handle.await.unwrap() {
            Ok(PaidOutcome::Opened { .. }) => opened += 1,
            Ok(PaidOutcome::AlreadyProcessed { .. }) => {}
            other => panic!("unexpected concurrent settlement outcome: {other:?}"),
        }
    }
    assert_eq!(
        opened, 1,
        "exactly one concurrent settler must open the order"
    );
    assert_eq!(
        buyer_balance(&env).await,
        5500,
        "balance must be credited exactly once"
    );
    assert_eq!(
        order_status_of(&env, &trade_no).await,
        Order::STATUS_COMPLETED
    );
}

#[tokio::test]
async fn topup_underpaid_callback_is_acked_without_settlement_and_order_stays_pending() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let trade_no = topup_create_and_checkout(&env, &auth).await;

    // Paying only ¥50.00 against a ¥51.50 payable must not settle.
    // F-AT-5: the route acks the callback (200 "success", same as
    // production) instead of 400 — the amount can never match, so
    // retrying it is pointless; the order stays pending and no
    // balance is credited.
    let underpaid_uri = build_epay_notify_uri(&trade_no, "EPAY_TOPUP_UNDERPAID", "50.0");
    let (st, body) = send_json(&env.app, "GET", &underpaid_uri, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_str().unwrap(), "success");
    {
        let db = env.harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.trade_no == trade_no).unwrap();
        assert_eq!(ord.status, Order::STATUS_PENDING);
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 500);
    }

    // The full-amount callback afterwards still settles the order.
    let valid_uri = build_epay_notify_uri(&trade_no, "EPAY_TOPUP_OK", "51.5");
    let (st, body) = send_json(&env.app, "GET", &valid_uri, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.as_str().unwrap(), "success");
    {
        let db = env.harness.db.lock().await;
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 5500);
        assert_eq!(
            db.orders
                .iter()
                .find(|o| o.trade_no == trade_no)
                .unwrap()
                .status,
            Order::STATUS_COMPLETED
        );
    }
}

#[tokio::test]
async fn topup_cancelled_order_late_callback_does_not_credit() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let trade_no = topup_create_and_checkout(&env, &auth).await;

    // User cancels mid-payment.
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/cancel",
        Some(&auth),
        Some(json!({"trade_no": trade_no})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    {
        let db = env.harness.db.lock().await;
        assert_eq!(
            db.orders
                .iter()
                .find(|o| o.trade_no == trade_no)
                .unwrap()
                .status,
            Order::STATUS_CANCELLED
        );
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 500);
    }

    // The verified callback arriving after cancellation must be refused
    // (409) and must NOT credit the balance.
    let late_uri = build_epay_notify_uri(&trade_no, "EPAY_TOPUP_LATE", "51.5");
    let (st, _) = send_json(&env.app, "GET", &late_uri, None, None).await;
    assert_eq!(st, StatusCode::CONFLICT);
    {
        let db = env.harness.db.lock().await;
        assert_eq!(db.users.iter().find(|u| u.id == 2).unwrap().balance, 500);
        assert_eq!(
            db.orders
                .iter()
                .find(|o| o.trade_no == trade_no)
                .unwrap()
                .status,
            Order::STATUS_CANCELLED
        );
    }
}

#[tokio::test]
async fn topup_order_is_invisible_to_other_users() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let other = bearer_for(&env.jwt, 1, "inviter@example.com", Some(503));
    let trade_no = topup_create_and_checkout(&env, &auth).await;

    // Another user cannot checkout, check, view, or cancel this order:
    // all of them must behave as if the order does not exist.
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&other),
        Some(json!({"trade_no": trade_no, "method": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/check?trade_no={trade_no}"),
        Some(&other),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/order/detail?trade_no={trade_no}"),
        Some(&other),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/order/cancel",
        Some(&other),
        Some(json!({"trade_no": trade_no})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // The owner can still pay it.
    let valid_uri = build_epay_notify_uri(&trade_no, "EPAY_TOPUP_OWNER", "51.5");
    let (st, _) = send_json(&env.app, "GET", &valid_uri, None, None).await;
    assert_eq!(st, StatusCode::OK);
}

// =============================================================================
// Ticket image upload + attach (direct upload, no image host)
// =============================================================================

/// Minimal 1x1 transparent PNG (67 bytes).
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

async fn send_multipart(
    app: &Router,
    uri: &str,
    auth: &str,
    file_name: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    let boundary = "----xboard-test-boundary";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!("Content-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("Authorization", auth)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    (status, val)
}

async fn get_raw(app: &Router, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let nosniff = resp
        .headers()
        .get("x-content-type-options")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, bytes, nosniff)
}

#[tokio::test]
async fn ticket_image_upload_attach_and_serve() {
    let env = setup_env().await;
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let other_auth = bearer_for(&env.jwt, 1, "inviter@example.com", None);
    let _ = std::fs::remove_dir_all(&env.uploads_dir);

    // 1. Oversize (6 MiB) rejected.
    let big = vec![0xFFu8; 6 * 1024 * 1024];
    let (st, _) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "big.png",
        &big,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Non-image rejected.
    let (st, _) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "note.txt",
        b"hello, not an image",
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 3. Bad magic (PNG header, truncated garbage) rejected — decode fails.
    let mut bad = TINY_PNG[..16].to_vec();
    bad.extend_from_slice(b"garbagegarbage");
    let (st, _) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "bad.png",
        &bad,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // 4. Valid PNG uploads; the response carries the public URL.
    let (st, res) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "shot.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let url = res["data"]["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("/uploads/ticket/"));

    // 5. The stored file is served directly, with no-sniff.
    let (st, _bytes, nosniff) = get_raw(&env.app, &url).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(nosniff.as_deref(), Some("nosniff"));

    // 6. Attach the image to a new ticket; fetch shows it on the message.
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/ticket/save",
        Some(&auth),
        Some(json!({
            "subject": "app crashes on login",
            "level": 1,
            "message": "see screenshot",
            "images": [url],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, res) = send_json(
        &env.app,
        "GET",
        "/api/v1/user/ticket/fetch",
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ticket_id = res["data"][0]["id"].as_i64().unwrap();
    let (st, res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/ticket/fetch?id={ticket_id}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        res["data"]["message"][0]["images"][0].as_str(),
        Some(url.as_str())
    );
    assert_eq!(
        res["data"]["message"][0]["linked_images"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    // 7. A second image on a reply; the other user cannot reply to this
    // ticket at all (ownership), and a missing file cannot be attached.
    let (st, res) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "shot2.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let url2 = res["data"]["url"].as_str().unwrap().to_string();
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/ticket/reply",
        Some(&auth),
        Some(json!({
            "id": ticket_id,
            "message": "another screenshot",
            "images": [url2],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // M53: attaching another user's image is refused (422) before the
    // ticket-ownership check; without images the ownership check itself
    // refuses (400). Either way the reply must not land.
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/ticket/reply",
        Some(&other_auth),
        Some(json!({
            "id": ticket_id,
            "message": "not my ticket",
            "images": [url2],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/ticket/reply",
        Some(&other_auth),
        Some(json!({
            "id": ticket_id,
            "message": "not my ticket",
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = send_json(
        &env.app,
        "POST",
        "/api/v1/user/ticket/reply",
        Some(&auth),
        Some(json!({
            "id": ticket_id,
            "message": "ghost image",
            "images": ["/uploads/ticket/00000000000000000000000000000000.jpg"],
        })),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, res) = send_json(
        &env.app,
        "GET",
        &format!("/api/v1/user/ticket/fetch?id={ticket_id}"),
        Some(&auth),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["data"]["message"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        res["data"]["message"][1]["images"][0].as_str(),
        Some(url2.as_str())
    );

    let _ = std::fs::remove_dir_all(&env.uploads_dir);
}

#[tokio::test]
async fn ticket_image_upload_disabled_by_setting() {
    let env = setup_env().await;
    {
        let mut db = env.harness.db.lock().await;
        db.settings_db.insert(
            "ticket_image_upload_enable".to_string(),
            Some("false".to_string()),
        );
    }
    let auth = bearer_for(&env.jwt, 2, "buyer@example.com", Some(501));
    let (st, _) = send_multipart(
        &env.app,
        "/api/v1/user/ticket/upload",
        &auth,
        "shot.png",
        TINY_PNG,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let _ = std::fs::remove_dir_all(&env.uploads_dir);
}
