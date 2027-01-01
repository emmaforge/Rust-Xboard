use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, IF_NONE_MATCH, USER_AGENT};
use axum::http::{Method, Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64_STD;
use chrono::{DateTime, Duration, TimeZone, Utc};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use sqlx::types::Json;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::build_router;
use xboard_api::state::AppState;
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::crypto::constant_time_eq_str;
use xboard_core::error::{AppError, AppResult};
use xboard_core::models::{
    CommissionLog, Coupon, Knowledge, Notice, Order, Payment, PersonalAccessToken, Plan,
    PlanPeriod, Server, ServerGroup, ServerMachine, ServerType, StatUser, Ticket, TicketMessage,
    User, normalize_email,
};
use xboard_core::ops_cli::{
    InstallAdminOutcome, InstallAdminRequest, InstallOptions, LegacyMigrationBundle,
    MigrateSummary, OpsCliService, OpsCliStore, parse_rate_to_bps,
};
use xboard_core::payments::PaymentGatewayRegistry;
use xboard_core::services::captcha::{CaptchaProvider, CaptchaRemoteResult, CaptchaService};
use xboard_core::services::client::{ClientService, ClientStore};
use xboard_core::services::coupon::{CouponService, CouponStore};
use xboard_core::services::device::{DeviceStateService, InMemoryDeviceStore};
use xboard_core::services::gift_card::{
    GiftCardCheckSnapshot, GiftCardRedeemResponse, GiftCardService, GiftCardStore, GiftCardUsageRow,
};
use xboard_core::services::guest::{
    GuestPlanStore, GuestService, PlanWithActiveCount, plan_transfer_to_bytes,
};
use xboard_core::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::order::{
    AdminOrderAssignRequest, CheckoutPrepareResult, OrderPolicyConfig, OrderSaveRequest,
    OrderService, OrderStore, OrderWithPlanList, OrderWithRelations, PaidOutcome,
    compute_discounts, currency_matches, generate_order_no,
};
use xboard_core::services::passport::{CreateUserSpec, PassportService, PassportStore};
use xboard_core::services::payment::{PaymentService, PaymentStore, compute_handling_amount};
use xboard_core::services::plan::{PlanService, PlanStore};
use xboard_core::services::random_hex_32;
use xboard_core::services::risk::{RiskDecisionKind, RiskEvaluation, RiskEvaluationInput};
use xboard_core::services::server::{
    MachineStatusReport, NodeAvailableUser, NodeRouteItem, ServerNodeService, ServerNodeStore,
    UserTrafficDelta, extract_server_group_ids,
};
use xboard_core::services::telegram::{
    TelegramBotCommand, TelegramBotInfo, TelegramService, TelegramStore, TelegramTransport,
};
use xboard_core::services::ticket::{TicketService, TicketStore};
use xboard_core::services::traffic_reset::calculate_next_reset_time;
use xboard_core::services::user::{UserCenterService, UserCenterStore, UserInviteStatsRaw};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const GB: i64 = 1_073_741_824;

// =============================================================================
// Unified Full-Stack Transactional In-Memory Harness
// =============================================================================

#[derive(Default)]
struct FullStackDb {
    migrations_ran: bool,
    settings_db: HashMap<String, Option<String>>,
    settings_cache: Option<HashMap<String, String>>,
    kv_cache: HashMap<String, String>,
    subscribe_templates: BTreeMap<String, String>,
    server_groups: Vec<ServerGroup>,
    servers: Vec<Server>,
    machines: Vec<ServerMachine>,
    plans: Vec<Plan>,
    users: Vec<User>,
    orders: Vec<Order>,
    checkout_currency: HashMap<String, Option<String>>,
    payments: Vec<Payment>,
    coupons: Vec<Coupon>,
    sessions: Vec<PersonalAccessToken>,
    sent_emails: Vec<(String, String, String)>,
    tg_messages: Vec<(i64, String)>,
    heartbeat_during_alert: Option<(String, String)>,
    traffic_dedup: std::collections::HashSet<(i64, String)>,
    next_id: i64,
}

impl FullStackDb {
    fn alloc_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }
}

#[derive(Clone, Default)]
struct FullStackHarness {
    db: Arc<Mutex<FullStackDb>>,
}

impl SettingStore for FullStackHarness {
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
                db.settings_db.insert(k.to_ascii_lowercase(), v);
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

impl AuthRepository for FullStackHarness {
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
            let Some(sess) = db.sessions.iter().find(|s| s.token == hash) else {
                return Ok(None);
            };
            Ok(db
                .users
                .iter()
                .find(|u| u.id == sess.tokenable_id)
                .map(|u| {
                    let mut au = AuthenticatedUser::from(u);
                    au.session_id = Some(sess.id);
                    au
                }))
        })
    }

    fn find_server(
        &self,
        node_id: &str,
        node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let nid = node_id.to_string();
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .servers
                .iter()
                .find(|s| {
                    let id_match = nid.parse::<i64>().ok() == Some(s.id)
                        || s.code.as_deref() == Some(nid.as_str());
                    let type_match = node_type
                        .map(|nt| s.server_type.eq_ignore_ascii_case(nt.as_str()))
                        .unwrap_or(true);
                    id_match && type_match
                })
                .cloned())
        })
    }

    fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db.machines.iter().find(|m| m.id == machine_id).cloned())
        })
    }

    fn find_machine_node(
        &self,
        machine_id: i64,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .servers
                .iter()
                .find(|s| s.id == node_id && s.machine_id == Some(machine_id))
                .cloned())
        })
    }

    fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db.settings_db.get("server_token").cloned().flatten())
        })
    }
}

impl CaptchaProvider for FullStackHarness {
    fn verify_turnstile<'a>(
        &'a self,
        _secret: &'a str,
        _token: &'a str,
        _remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async {
            Ok(CaptchaRemoteResult {
                success: true,
                score_bps: None,
            })
        })
    }

    fn verify_recaptcha<'a>(
        &'a self,
        _secret: &'a str,
        _token: &'a str,
        _remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async {
            Ok(CaptchaRemoteResult {
                success: true,
                score_bps: Some(9500),
            })
        })
    }
}

impl MailStore for FullStackHarness {
    fn get_custom_template(
        &self,
        _name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
        Box::pin(async { Ok(None) })
    }

    fn record_mail_log<'a>(
        &'a self,
        _recipient: &'a str,
        _subject: &'a str,
        _template_name: &'a str,
        _error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl MailTransport for FullStackHarness {
    fn send_html<'a>(
        &'a self,
        to: &'a str,
        subject: &'a str,
        html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        let entry = (to.to_string(), subject.to_string(), html_body.to_string());
        Box::pin(async move {
            self.db.lock().await.sent_emails.push(entry);
            Ok(())
        })
    }
}

impl GuestPlanStore for FullStackHarness {
    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let now = Utc::now();
            Ok(db
                .plans
                .iter()
                .filter(|p| p.show && p.sell)
                .map(|p| {
                    let active_users = db
                        .users
                        .iter()
                        .filter(|u| u.plan_id == Some(p.id) && u.is_active(now))
                        .count() as i64;
                    PlanWithActiveCount {
                        plan: p.clone(),
                        active_users,
                    }
                })
                .collect())
        })
    }
}

impl PassportStore for FullStackHarness {
    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { Ok(self.db.lock().await.kv_cache.get(&k).cloned()) })
    }

    fn cache_set(&self, key: &str, value: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move {
            self.db.lock().await.kv_cache.insert(k, v);
            Ok(())
        })
    }

    fn cache_del(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        Box::pin(async move {
            self.db.lock().await.kv_cache.remove(&k);
            Ok(())
        })
    }

    fn cache_take(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { Ok(self.db.lock().await.kv_cache.remove(&k)) })
    }

    fn user_exists_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<bool>> {
        let e = normalize_email(email);
        Box::pin(async move { Ok(self.db.lock().await.users.iter().any(|u| u.email == e)) })
    }

    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let e = normalize_email(email);
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.email == e)
                .cloned())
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

    fn increment_invite_pv(&self, _code: &str) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn create_user_transactional(&self, spec: CreateUserSpec) -> BoxFuture<'_, AppResult<User>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let now = Utc::now();
            let id = db.alloc_id();
            let user = User {
                id,
                invite_user_id: None,
                parent_id: None,
                telegram_id: None,
                email: spec.email,
                password: spec.password_hash,
                password_algo: None,
                password_salt: None,
                balance: 0,
                discount: None,
                commission_type: 0,
                commission_rate: None,
                commission_auto_check: false,
                commission_balance: 0,
                commission_debt: 0,
                balance_debt: 0,
                t: None,
                u: 0,
                d: 0,
                transfer_enable: spec.transfer_enable,
                banned: false,
                is_admin: false,
                is_staff: false,
                last_login_at: None,
                last_login_ip: None,
                uuid: spec.uuid,
                group_id: spec.group_id,
                plan_id: spec.plan_id,
                speed_limit: spec.speed_limit,
                device_limit: spec.device_limit,
                online_count: 0,
                last_online_at: None,
                remind_expire: spec.remind_expire,
                remind_traffic: spec.remind_traffic,
                token: spec.subscription_token,
                expired_at: spec.expired_at,
                next_reset_at: None,
                last_reset_at: None,
                reset_count: 0,
                remarks: None,
                created_at: now,
                updated_at: now,
            };
            db.users.push(user.clone());
            Ok(user)
        })
    }

    fn record_login<'a>(
        &'a self,
        user_id: i64,
        upgraded_hash: Option<&'a str>,
        client_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.last_login_at = Some(Utc::now());
                u.last_login_ip = client_ip.map(str::to_string);
                if let Some(new_h) = upgraded_hash {
                    u.password = new_h.to_string();
                    u.password_algo = None;
                    u.password_salt = None;
                }
            }
            Ok(())
        })
    }

    // AM-L3: `update_password_hash` is a required trait method — this
    // harness stores passwords in memory, so the rehash swaps the hash
    // here, exactly like `record_login` does above (no login metadata).
    fn update_password_hash<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.password = new_argon2_hash.to_string();
                u.password_algo = None;
                u.password_salt = None;
            }
            Ok(())
        })
    }

    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.password = new_argon2_hash.to_string();
                u.password_algo = None;
                u.password_salt = None;
            }
            db.sessions.retain(|s| s.tokenable_id != user_id);
            Ok(())
        })
    }

    fn create_session_token<'a>(
        &'a self,
        user_id: i64,
        device_name: &'a str,
        token_sha256_hex: &'a str,
        expires_at: DateTime<Utc>,
        ip_address: Option<&'a str>,
        user_agent: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<i64>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let sid = db.alloc_id();
            let now = Utc::now();
            db.sessions.push(PersonalAccessToken {
                id: sid,
                tokenable_type: "App\\Models\\User".to_string(),
                tokenable_id: user_id,
                name: device_name.to_string(),
                token: token_sha256_hex.to_string(),
                abilities: Json(vec!["*".to_string()]),
                last_used_at: Some(now),
                expires_at: Some(expires_at),
                ip_address: ip_address.map(str::to_string),
                user_agent: user_agent.map(str::to_string),
                created_at: now,
                updated_at: now,
            });
            Ok(sid)
        })
    }
}

impl PlanStore for FullStackHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        PassportStore::find_user_by_id(self, user_id)
    }

    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>> {
        GuestPlanStore::list_visible_sellable_plans(self)
    }

    fn find_plan_with_active_count(
        &self,
        plan_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PlanWithActiveCount>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let now = Utc::now();
            Ok(db.plans.iter().find(|p| p.id == plan_id).map(|p| {
                let active_users = db
                    .users
                    .iter()
                    .filter(|u| u.plan_id == Some(p.id) && u.is_active(now))
                    .count() as i64;
                PlanWithActiveCount {
                    plan: p.clone(),
                    active_users,
                }
            }))
        })
    }
}

impl CouponStore for FullStackHarness {
    fn find_coupon_by_code(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Coupon>>> {
        let c = code.to_string();
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .coupons
                .iter()
                .find(|cp| cp.code == c && cp.show)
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
                    o.user_id == user_id
                        && o.coupon_id == Some(coupon_id)
                        && !matches!(o.status, Order::STATUS_CANCELLED)
                })
                .count() as i64;
            Ok(cnt)
        })
    }
}

impl PaymentStore for FullStackHarness {
    fn list_enabled_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .payments
                .iter()
                .filter(|p| p.enable)
                .cloned()
                .collect())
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
}

impl OrderStore for FullStackHarness {
    fn create_order_tx(
        &self,
        user_id: i64,
        req: OrderSaveRequest,
        policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if db
                .orders
                .iter()
                .any(|o| o.user_id == user_id && o.status == Order::STATUS_PENDING)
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
            let period = PlanPeriod::parse_flexible(&req.period).ok_or_else(|| {
                AppError::business(400, 400, "This payment period cannot be purchased")
            })?;
            let base_price = plan.price_for_period(period).ok_or_else(|| {
                AppError::business(400, 400, "This payment period cannot be purchased")
            })?;
            let user = db
                .users
                .iter()
                .find(|u| u.id == user_id)
                .cloned()
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;

            let (discount_amount, mut total_amount) =
                compute_discounts(base_price, None, user.discount);
            let mut balance_amount = 0i64;

            if user.balance > 0 && total_amount > 0 {
                let deduct = user.balance.min(total_amount);
                balance_amount = deduct;
                total_amount -= deduct;
                if let Some(u_mut) = db.users.iter_mut().find(|u| u.id == user_id) {
                    u_mut.balance -= deduct;
                }
            }

            let order_type = if period == PlanPeriod::ResetTraffic {
                Order::TYPE_RESET_TRAFFIC
            } else if user.plan_id == Some(plan.id) {
                Order::TYPE_RENEWAL
            } else if user.plan_id.is_some() {
                Order::TYPE_UPGRADE
            } else {
                Order::TYPE_NEW_PURCHASE
            };

            let id = db.alloc_id();
            let order = Order {
                id,
                invite_user_id: user.invite_user_id,
                user_id,
                plan_id: plan.id,
                coupon_id: None,
                payment_id: None,
                order_type,
                period: period.as_key().to_string(),
                trade_no: generate_order_no(now),
                callback_no: None,
                manual_paid: false,
                total_amount,
                handling_amount: None,
                discount_amount,
                surplus_amount: None,
                surplus_credit: None,
                balance_amount: (balance_amount > 0).then_some(balance_amount),
                surplus_order_ids: None,
                status: Order::STATUS_PENDING,
                commission_status: 0,
                commission_balance: 0,
                actual_commission_balance: None,
                paid_at: None,
                created_at: now,
                updated_at: now,
            };
            let _ = policy;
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
            let now = Utc::now();
            let idx = db
                .orders
                .iter()
                .position(|o| o.trade_no == trade_no && o.user_id == user_id)
                .ok_or_else(|| {
                    AppError::business(400, 400, "Order does not exist or has been paid")
                })?;

            if db.orders[idx].status != Order::STATUS_PENDING {
                return Err(AppError::business(
                    400,
                    400,
                    "Order does not exist or has been paid",
                ));
            }

            if db.orders[idx].total_amount == 0 {
                let plan_id = db.orders[idx].plan_id;
                let period_str = db.orders[idx].period.clone();
                let plan = db
                    .plans
                    .iter()
                    .find(|p| p.id == plan_id)
                    .cloned()
                    .ok_or_else(|| AppError::business(400, 400, "订阅不存在"))?;

                db.orders[idx].status = Order::STATUS_COMPLETED;
                db.orders[idx].paid_at = Some(now);
                db.orders[idx].updated_at = now;

                if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                    u.plan_id = Some(plan.id);
                    u.group_id = plan.group_id;
                    u.transfer_enable = plan_transfer_to_bytes(plan.transfer_enable);
                    u.speed_limit = plan.speed_limit;
                    u.device_limit = plan.device_limit;
                    u.u = 0;
                    u.d = 0;
                    if let Some(p) = PlanPeriod::parse_flexible(&period_str)
                        && let Some(months) = p.months()
                    {
                        u.expired_at = Some(now + Duration::days(i64::from(months) * 30));
                    }
                    u.next_reset_at = calculate_next_reset_time(u, Some(&plan), 1, now);
                }
                return Ok(CheckoutPrepareResult::FreeCompleted);
            }

            let pay = payment
                .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;
            db.checkout_currency.insert(trade_no, currency);
            let order = &mut db.orders[idx];
            order.payment_id = Some(pay.id);
            order.handling_amount = compute_handling_amount(
                order.total_amount,
                pay.handling_fee_fixed,
                pay.handling_fee_percent_bps,
            );
            Ok(CheckoutPrepareResult::RequiresGateway {
                order: Box::new(order.clone()),
                payable_total_amount: order.amount_with_handling(),
                checkout_attempt_id: None,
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
        _policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<PaidOutcome>> {
        Box::pin(async move {
            let trimmed_cb = callback_no.trim().to_string();
            let mut db = self.db.lock().await;
            let Some(idx) = db.orders.iter().position(|o| o.trade_no == trade_no) else {
                return Err(AppError::NotFound("Order not found".to_string()));
            };
            // This harness models one checkout per order. PG tests cover
            // multiple attempts and durable reconciliation rows.
            let order = &db.orders[idx];
            let expected = order.amount_with_handling();
            let mismatch = |reason: &str| {
                Ok(PaidOutcome::AmountMismatchRecorded {
                    order_id: order.id,
                    trade_no: order.trade_no.clone(),
                    reconciliation_id: 0,
                    paid_amount_cents: paid_amount_cents.unwrap_or(0).max(0),
                    expected_amount_cents: expected,
                    reason: reason.to_owned(),
                    inserted: true,
                })
            };
            if verified_user_id.is_some_and(|uid| uid != order.user_id) {
                return mismatch("user_mismatch");
            }
            if let Some(vpid) = verified_payment_id {
                match db.orders[idx].payment_id {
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
            if db.orders[idx].status != Order::STATUS_PENDING {
                return Ok(PaidOutcome::already_processed(db.orders[idx].status));
            }
            if let Some(paid_cents) = paid_amount_cents {
                if paid_cents != expected {
                    return mismatch("amount_mismatch");
                }
                let currency = db
                    .checkout_currency
                    .get(&trade_no)
                    .and_then(Option::as_deref);
                if !currency_matches(currency, verified_currency.as_deref()) {
                    return mismatch("currency_mismatch");
                }
            }
            let order_id = db.orders[idx].id;
            let uid = db.orders[idx].user_id;
            let pid = db.orders[idx].plan_id;
            db.orders[idx].status = Order::STATUS_COMPLETED;
            db.orders[idx].callback_no = Some(trimmed_cb);
            db.orders[idx].paid_at = Some(now);

            if let Some(plan) = db.plans.iter().find(|p| p.id == pid).cloned()
                && let Some(u) = db.users.iter_mut().find(|u| u.id == uid)
            {
                u.plan_id = Some(plan.id);
                u.group_id = plan.group_id;
                u.transfer_enable = plan_transfer_to_bytes(plan.transfer_enable);
                u.speed_limit = plan.speed_limit;
                u.device_limit = plan.device_limit;
                u.expired_at = Some(now + Duration::days(30));
            }
            Ok(PaidOutcome::opened(order_id, trade_no))
        })
    }

    fn open_processing_order_tx(
        &self,
        _order_id: i64,
        _policy: OrderPolicyConfig,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Option<Order>>> {
        Box::pin(async { Ok(None) })
    }

    fn cancel_order_tx(
        &self,
        trade_no: String,
        user_id_filter: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let Some(idx) = db.orders.iter().position(|o| {
                o.trade_no == trade_no && user_id_filter.is_none_or(|uid| o.user_id == uid)
            }) else {
                return Ok(false);
            };
            if db.orders[idx].status != Order::STATUS_PENDING {
                return Ok(false);
            }
            let refund_bal = db.orders[idx].balance_amount.unwrap_or(0);
            let uid = db.orders[idx].user_id;
            db.orders[idx].status = Order::STATUS_CANCELLED;
            if refund_bal > 0
                && let Some(u) = db.users.iter_mut().find(|u| u.id == uid)
            {
                u.balance += refund_bal;
            }
            Ok(true)
        })
    }

    fn cancel_expired_pending_orders_tx(
        &self,
        _timeout_secs: i64,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_user_orders(
        &self,
        user_id: i64,
        status: Option<i16>,
    ) -> BoxFuture<'_, AppResult<OrderWithPlanList>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .orders
                .iter()
                .filter(|o| o.user_id == user_id && status.is_none_or(|s| o.status == s))
                .map(|o| {
                    let p = db.plans.iter().find(|pl| pl.id == o.plan_id).cloned();
                    (o.clone(), p)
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
            Ok(Some(OrderWithRelations {
                order,
                plan,
                payment,
                surplus_orders: Vec::new(),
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
            let db = self.db.lock().await;
            Ok(db
                .orders
                .iter()
                .find(|o| o.user_id == user_id && o.trade_no == tn)
                .map(|o| o.status))
        })
    }

    fn assign_order_tx(
        &self,
        _req: AdminOrderAssignRequest,
        _policy: OrderPolicyConfig,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<String>> {
        Box::pin(async { Ok(String::new()) })
    }
}

impl GiftCardStore for FullStackHarness {
    fn load_check_snapshot(
        &self,
        _user_id: i64,
        _code: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardCheckSnapshot>> {
        Box::pin(async {
            Err(AppError::business(
                400,
                400,
                "该兑换码不存在，请检查输入是否正确",
            ))
        })
    }

    fn redeem_tx(
        &self,
        _user_id: i64,
        _code: String,
        _user_ip: Option<String>,
        _user_agent: Option<String>,
        _system_reset_method: i16,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<GiftCardRedeemResponse>> {
        Box::pin(async {
            Err(AppError::business(
                400,
                400,
                "该兑换码不存在，请检查输入是否正确",
            ))
        })
    }

    fn list_user_history(
        &self,
        _user_id: i64,
        _page: i64,
        _per_page: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageRow>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }

    fn find_user_usage_detail(
        &self,
        _user_id: i64,
        _usage_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<GiftCardUsageRow>>> {
        Box::pin(async { Ok(None) })
    }
}

impl TicketStore for FullStackHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        PassportStore::find_user_by_id(self, user_id)
    }

    fn list_user_tickets(&self, _user_id: i64) -> BoxFuture<'_, AppResult<Vec<Ticket>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn find_user_ticket_with_messages(
        &self,
        _user_id: i64,
        _ticket_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<(Ticket, Vec<TicketMessage>)>>> {
        Box::pin(async { Ok(None) })
    }

    fn create_ticket_tx(
        &self,
        _user_id: i64,
        _subject: String,
        _level: i16,
        _message: String,
        _images: Vec<String>,
    ) -> BoxFuture<'_, AppResult<Ticket>> {
        Box::pin(async { Err(AppError::Internal(anyhow::anyhow!("not used in this test"))) })
    }

    fn reply_user_ticket_tx(
        &self,
        _user_id: i64,
        _ticket_id: i64,
        _message: String,
        _images: Vec<String>,
        _must_wait_admin_reply: bool,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn reply_admin_ticket_tx(
        &self,
        _ticket_id: i64,
        _message: String,
        _admin_user_id: i64,
    ) -> BoxFuture<'_, AppResult<TicketMessage>> {
        Box::pin(async { Err(AppError::Internal(anyhow::anyhow!("not used in this test"))) })
    }

    fn close_user_ticket(&self, _user_id: i64, _ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }

    fn close_ticket_any(&self, _ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }
}

impl UserCenterStore for FullStackHarness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        PassportStore::find_user_by_id(self, user_id)
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        PassportStore::find_plan_by_id(self, plan_id)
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
        _keep_session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if let Some(u) = db.users.iter_mut().find(|u| u.id == user_id) {
                u.password = new_hash;
                u.password_algo = None;
                u.password_salt = None;
            }
            Ok(())
        })
    }

    fn update_user_preferences(
        &self,
        _user_id: i64,
        _remind_expire: Option<bool>,
        _remind_traffic: Option<bool>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn get_user_dashboard_stat(&self, _user_id: i64) -> BoxFuture<'_, AppResult<[i64; 3]>> {
        Box::pin(async { Ok([0, 0, 0]) })
    }

    fn transfer_commission_tx(&self, _user_id: i64, _amount: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn list_active_sessions(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<PersonalAccessToken>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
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

    fn cache_set(&self, key: &str, value: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        PassportStore::cache_set(self, key, value, ttl_secs)
    }

    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        PassportStore::cache_get(self, key)
    }

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        ClientStore::list_available_servers_for_group(self, group_id)
    }

    fn create_invite_code_tx(
        &self,
        _user_id: i64,
        _gen_limit: i64,
        _code: String,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn get_invite_stats(&self, _user_id: i64) -> BoxFuture<'_, AppResult<UserInviteStatsRaw>> {
        Box::pin(async {
            Ok(UserInviteStatsRaw {
                codes: Vec::new(),
                registered_count: 0,
                valid_commission: 0,
                uncheck_commission: 0,
            })
        })
    }

    fn list_commission_logs(
        &self,
        _user_id: i64,
        _current: i64,
        _page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<CommissionLog>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }

    fn list_notices(
        &self,
        _current: i64,
        _page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<Notice>, i64)>> {
        Box::pin(async { Ok((Vec::new(), 0)) })
    }

    fn find_visible_knowledge(&self, _id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>> {
        Box::pin(async { Ok(None) })
    }

    fn list_visible_knowledge(
        &self,
        _language: Option<&str>,
        _keyword: Option<&str>,
    ) -> BoxFuture<'_, AppResult<Vec<Knowledge>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn list_user_traffic_logs(
        &self,
        _user_id: i64,
        _since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Vec<StatUser>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl ClientStore for FullStackHarness {
    fn find_user_by_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, AppResult<Option<User>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .users
                .iter()
                .find(|u| constant_time_eq_str(&u.token, token))
                .cloned())
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        PassportStore::find_plan_by_id(self, plan_id)
    }

    fn list_available_servers_for_group(
        &self,
        group_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            let mut rows: Vec<Server> = db
                .servers
                .iter()
                .filter(|s| {
                    s.show
                        && extract_server_group_ids(s).contains(&group_id)
                        && s.transfer_enable
                            .is_none_or(|te| te == 0 || (s.u + s.d) < te)
                })
                .cloned()
                .collect();
            rows.sort_by_key(|s| (s.sort.unwrap_or(i32::MAX), s.id));
            Ok(rows)
        })
    }

    fn find_servers_created_at(
        &self,
        server_ids: Vec<i64>,
    ) -> BoxFuture<'_, AppResult<HashMap<i64, i64>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .servers
                .iter()
                .filter(|s| server_ids.contains(&s.id))
                .map(|s| (s.id, s.created_at.timestamp()))
                .collect())
        })
    }

    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<BTreeMap<String, String>>> {
        Box::pin(async move { Ok(self.db.lock().await.subscribe_templates.clone()) })
    }

    /// Audit #14: the risk precheck fails closed when evaluation errors, so
    /// a store used on the subscribe path must implement evaluation. The
    /// in-memory harness has no risk tables; emulate a healthy evaluation
    /// (allow, no event row — finalisation is the default no-op).
    fn evaluate_subscribe_risk(
        &self,
        input: &RiskEvaluationInput,
    ) -> BoxFuture<'_, AppResult<RiskEvaluation>> {
        let input = input.clone();
        Box::pin(async move {
            Ok(RiskEvaluation {
                ip: input.ip,
                decision: RiskDecisionKind::Allow,
                reason: "allow",
                retry_after: None,
                blocked_until: None,
                event_id: 0,
            })
        })
    }
}

impl ServerNodeStore for FullStackHarness {
    fn find_server_by_id(&self, node_id: i64) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .servers
                .iter()
                .find(|s| s.id == node_id)
                .cloned())
        })
    }

    fn list_servers_by_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        ClientStore::list_available_servers_for_group(self, group_id)
    }

    fn list_machine_nodes(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .servers
                .iter()
                .filter(|s| s.machine_id == Some(machine_id) && s.enabled.unwrap_or(true))
                .cloned()
                .collect())
        })
    }

    fn authenticate_machine<'a>(
        &'a self,
        machine_id: i64,
        token: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<ServerMachine>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .machines
                .iter()
                .find(|m| m.id == machine_id && m.is_active && m.token == token)
                .cloned())
        })
    }

    fn fetch_routes(&self, _route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_available_users(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NodeAvailableUser>>> {
        let gids = group_ids.to_vec();
        Box::pin(async move {
            let db = self.db.lock().await;
            let now = Utc::now();
            Ok(db
                .users
                .iter()
                .filter(|u| {
                    !u.banned
                        && u.group_id.is_some_and(|g| gids.contains(&g))
                        && (u.u + u.d) < u.transfer_enable
                        && u.expired_at.is_none_or(|exp| exp >= now)
                })
                .map(|u| NodeAvailableUser {
                    id: u.id,
                    uuid: u.uuid,
                    speed_limit: u.speed_limit,
                    device_limit: u.device_limit,
                    near_quota: xboard_core::services::server::is_near_quota(
                        u.u,
                        u.d,
                        u.transfer_enable,
                    ),
                })
                .collect())
        })
    }

    fn filter_user_ids_in_groups(
        &self,
        group_ids: &[i64],
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let gids = group_ids.to_vec();
        let uids: std::collections::HashSet<i64> = user_ids.iter().copied().collect();
        Box::pin(async move {
            if gids.is_empty() || uids.is_empty() {
                return Ok(Vec::new());
            }
            let db = self.db.lock().await;
            Ok(db
                .users
                .iter()
                .filter(|u| uids.contains(&u.id) && u.group_id.is_some_and(|g| gids.contains(&g)))
                .map(|u| u.id)
                .collect())
        })
    }

    fn commit_traffic_batch<'a>(
        &'a self,
        node: &'a Server,
        _rate_bps: i64,
        _raw_total_u: i64,
        _raw_total_d: i64,
        deltas: &'a [UserTrafficDelta],
        _day_start_utc: DateTime<Utc>,
        batch_id: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async move {
            let node_groups = extract_server_group_ids(node);
            if node_groups.is_empty() || deltas.is_empty() {
                return Ok(false);
            }
            let mut db = self.db.lock().await;
            if let Some(bid) = xboard_core::services::server::normalize_traffic_batch_id(batch_id)
                && !db.traffic_dedup.insert((node.id, bid))
            {
                return Ok(false);
            }
            let mut auth_raw_u: i64 = 0;
            let mut auth_raw_d: i64 = 0;
            for delta in deltas {
                if let Some(u) = db.users.iter_mut().find(|u| {
                    u.id == delta.user_id && u.group_id.is_some_and(|g| node_groups.contains(&g))
                }) {
                    u.u =
                        u.u.saturating_add(delta.charged_u)
                            .min(xboard_core::services::server::MAX_ACCUMULATED_TRAFFIC_BYTES);
                    u.d =
                        u.d.saturating_add(delta.charged_d)
                            .min(xboard_core::services::server::MAX_ACCUMULATED_TRAFFIC_BYTES);
                    u.t = Some(Utc::now());
                    auth_raw_u = auth_raw_u.saturating_add(delta.raw_u);
                    auth_raw_d = auth_raw_d.saturating_add(delta.raw_d);
                }
            }
            if let Some(srv) = db.servers.iter_mut().find(|s| s.id == node.id) {
                srv.u = srv
                    .u
                    .saturating_add(auth_raw_u)
                    .min(xboard_core::services::server::MAX_ACCUMULATED_TRAFFIC_BYTES);
                srv.d = srv
                    .d
                    .saturating_add(auth_raw_d)
                    .min(xboard_core::services::server::MAX_ACCUMULATED_TRAFFIC_BYTES);
            }
            Ok(true)
        })
    }

    fn set_cache_json<'a>(
        &'a self,
        key: &'a str,
        val: &'a Value,
        _ttl_secs: u64,
    ) -> BoxFuture<'a, AppResult<()>> {
        let k = key.to_string();
        let v = val.to_string();
        Box::pin(async move {
            self.db.lock().await.kv_cache.insert(k, v);
            Ok(())
        })
    }

    fn save_machine_status<'a>(
        &'a self,
        _machine_id: i64,
        _load_status: &'a Value,
        _cpu_bps: i32,
        _report: &'a MachineStatusReport,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl TelegramStore for FullStackHarness {
    fn find_user_by_telegram_id(&self, telegram_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.telegram_id == Some(telegram_id))
                .cloned())
        })
    }

    fn find_user_by_token(&self, token: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let tok = token.to_string();
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.token == tok)
                .cloned())
        })
    }

    fn set_user_telegram_id(
        &self,
        user_id: i64,
        telegram_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            if let Some(u) = self
                .db
                .lock()
                .await
                .users
                .iter_mut()
                .find(|u| u.id == user_id)
            {
                u.telegram_id = telegram_id;
            }
            Ok(())
        })
    }

    fn list_admin_telegram_ids(&self, include_staff: bool) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .users
                .iter()
                .filter(|u| u.is_admin || (include_staff && u.is_staff))
                .filter_map(|u| u.telegram_id)
                .collect())
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        PassportStore::find_plan_by_id(self, plan_id)
    }

    fn load_plugin_config(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<Value>>> {
        Box::pin(async { Ok(None) })
    }
}

impl TelegramTransport for FullStackHarness {
    fn get_me<'a>(&'a self, _bot_token: &'a str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
        Box::pin(async {
            Ok(TelegramBotInfo {
                id: 777000,
                username: "xboard_rust_bot".to_string(),
                first_name: Some("XboardBot".to_string()),
            })
        })
    }

    fn set_webhook<'a>(
        &'a self,
        _bot_token: &'a str,
        _webhook_url: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_my_commands<'a>(
        &'a self,
        _bot_token: &'a str,
        _commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_message<'a>(
        &'a self,
        _bot_token: &'a str,
        chat_id: i64,
        text: &'a str,
        _parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        let msg = text.to_string();
        Box::pin(async move {
            let mut db = self.db.lock().await;
            db.tg_messages.push((chat_id, msg));
            if let Some((key, value)) = db.heartbeat_during_alert.take() {
                db.kv_cache.insert(key, value);
            }
            Ok(())
        })
    }

    fn approve_chat_join_request<'a>(
        &'a self,
        _bot_token: &'a str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn decline_chat_join_request<'a>(
        &'a self,
        _bot_token: &'a str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl OpsCliStore for FullStackHarness {
    fn run_db_migrations(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.db.lock().await.migrations_ran = true;
            Ok(())
        })
    }

    fn install_admin<'a>(
        &'a self,
        req: InstallAdminRequest,
    ) -> BoxFuture<'a, AppResult<InstallAdminOutcome>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            // Mirror the Pg store semantics (F-H7): preserve existing
            // credentials unless rotating; promotion needs opt-in;
            // password change revokes sessions; settings written here.
            let current_secure = db
                .settings_db
                .get("secure_path")
                .cloned()
                .flatten()
                .filter(|v| !v.trim().is_empty());
            let current_token = db
                .settings_db
                .get("server_token")
                .cloned()
                .flatten()
                .filter(|v| !v.trim().is_empty());
            let (secure_path, secure_path_preserved) =
                match (req.rotate_credentials, current_secure) {
                    (false, Some(existing)) => (existing, true),
                    _ => (req.secure_path.clone(), false),
                };
            let (server_token, server_token_preserved) =
                match (req.rotate_credentials, current_token) {
                    (false, Some(existing)) => (existing, true),
                    _ => (req.server_token.clone(), false),
                };
            let existing_idx = db.users.iter().position(|u| u.email == req.email);
            let (user_id, created_new_admin, password_changed, promoted_existing) =
                match existing_idx {
                    Some(idx) => {
                        if !db.users[idx].is_admin && !req.promote_existing {
                            return Err(xboard_core::error::AppError::validation(
                                "existing non-admin; --promote-existing required",
                            ));
                        }
                        let promoted = !db.users[idx].is_admin;
                        let change_password = req.rotate_credentials || promoted;
                        if change_password {
                            db.users[idx].password = req.password_hash.clone();
                            db.users[idx].password_algo = None;
                            db.users[idx].password_salt = None;
                            db.users[idx].is_admin = true;
                            db.users[idx].banned = false;
                            let uid = db.users[idx].id;
                            db.sessions.retain(|sess| sess.tokenable_id != uid);
                        }
                        (db.users[idx].id, false, change_password, promoted)
                    }
                    None => {
                        let uid = db.alloc_id();
                        let now = Utc::now();
                        db.users.push(User {
                            id: uid,
                            invite_user_id: None,
                            parent_id: None,
                            telegram_id: Some(900_888),
                            email: req.email.clone(),
                            password: req.password_hash.clone(),
                            password_algo: None,
                            password_salt: None,
                            balance: 0,
                            discount: None,
                            commission_type: 0,
                            commission_rate: None,
                            commission_auto_check: false,
                            commission_balance: 0,
                            commission_debt: 0,
                            balance_debt: 0,
                            t: None,
                            u: 0,
                            d: 0,
                            transfer_enable: 0,
                            banned: false,
                            is_admin: true,
                            is_staff: false,
                            last_login_at: None,
                            last_login_ip: None,
                            uuid: req.uuid,
                            group_id: None,
                            plan_id: None,
                            speed_limit: None,
                            device_limit: None,
                            online_count: 0,
                            last_online_at: None,
                            remind_expire: true,
                            remind_traffic: true,
                            token: req.token.clone(),
                            expired_at: None,
                            next_reset_at: None,
                            last_reset_at: None,
                            reset_count: 0,
                            remarks: None,
                            created_at: now,
                            updated_at: now,
                        });
                        (uid, true, true, false)
                    }
                };
            db.settings_db
                .insert("secure_path".to_string(), Some(secure_path.clone()));
            db.settings_db
                .insert("server_token".to_string(), Some(server_token.clone()));
            Ok(InstallAdminOutcome {
                user_id,
                created_new_admin,
                password_changed,
                promoted_existing,
                secure_path,
                server_token,
                secure_path_preserved,
                server_token_preserved,
            })
        })
    }

    fn find_user_by_email<'a>(&'a self, email: &'a str) -> BoxFuture<'a, AppResult<Option<User>>> {
        PassportStore::find_user_by_email(self, email)
    }

    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        password_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        PassportStore::reset_user_password(self, user_id, password_hash)
    }

    fn rotate_all_user_credentials(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let mut emails = Vec::with_capacity(db.users.len());
            for u in &mut db.users {
                u.uuid = Uuid::new_v4();
                u.token = random_hex_32();
                emails.push(u.email.clone());
            }
            Ok(emails)
        })
    }

    fn clear_inactive_users(&self) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let before = db.users.len();
            let epoch = Utc.timestamp_opt(0, 0).single();
            let order_uids: std::collections::HashSet<i64> =
                db.orders.iter().map(|o| o.user_id).collect();
            let inviter_uids: std::collections::HashSet<i64> =
                db.users.iter().filter_map(|u| u.invite_user_id).collect();
            db.users.retain(|u| {
                let is_inactive = u.plan_id.is_none()
                    && u.transfer_enable == 0
                    && (u.expired_at.is_none() || u.expired_at == epoch)
                    && u.last_login_at.is_none()
                    && !u.is_admin
                    && !u.is_staff
                    && u.balance == 0
                    && u.commission_balance == 0
                    && !order_uids.contains(&u.id)
                    && !inviter_uids.contains(&u.id);
                !is_inactive
            });
            Ok((before - db.users.len()) as u64)
        })
    }

    fn list_all_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move { Ok(self.db.lock().await.servers.clone()) })
    }

    fn get_cache_i64<'a>(&'a self, key: &'a str) -> BoxFuture<'a, AppResult<Option<i64>>> {
        Box::pin(async move {
            let db = self.db.lock().await;
            Ok(db
                .kv_cache
                .get(key)
                .and_then(|s| s.trim().parse::<i64>().ok()))
        })
    }

    fn delete_cache_i64_if_equal<'a>(
        &'a self,
        key: &'a str,
        expected: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            if db.kv_cache.get(key).and_then(|v| v.parse::<i64>().ok()) == Some(expected) {
                db.kv_cache.remove(key);
            }
            Ok(())
        })
    }

    fn import_legacy_bundle(
        &self,
        bundle: LegacyMigrationBundle,
        settings_to_save: Vec<(String, Option<String>, bool)>,
        _force: bool,
    ) -> BoxFuture<'_, AppResult<MigrateSummary>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let now = Utc::now();
            let mut summary = MigrateSummary::default();

            for (k, v, overwrite) in settings_to_save {
                let exists = db
                    .settings_db
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case(&k));
                if exists && !overwrite {
                    summary.settings_skipped_existing += 1;
                    continue;
                }
                db.settings_db.insert(k, v);
                summary.settings_imported += 1;
            }

            for g in bundle.server_groups {
                db.server_groups.push(ServerGroup {
                    id: g.id,
                    name: g.name,
                    created_at: now,
                    updated_at: now,
                });
                summary.groups_imported += 1;
            }

            for p in bundle.plans {
                let prices = p.resolved_prices();
                db.plans.push(Plan {
                    id: p.id,
                    group_id: Some(p.group_id),
                    transfer_enable: plan_transfer_to_bytes(p.transfer_enable),
                    name: p.name,
                    prices: Json(prices),
                    sell: p.sell,
                    speed_limit: p.speed_limit,
                    device_limit: p.device_limit,
                    show: p.show,
                    sort: Some(1),
                    renew: p.renew,
                    content: p.content,
                    tags: Json(Vec::new()),
                    reset_traffic_method: None,
                    capacity_limit: None,
                    force_update: false,
                    created_at: now,
                    updated_at: now,
                });
                summary.plans_imported += 1;
            }

            for s in bundle.servers {
                let rate_bps = s
                    .rate_bps
                    .unwrap_or_else(|| s.rate.as_deref().map_or(10_000, parse_rate_to_bps));
                let port_str = match s.port {
                    Value::String(st) => st,
                    Value::Number(n) => n.to_string(),
                    _ => "443".to_string(),
                };
                let group_ids = match s.group_ids {
                    Value::Array(arr) => arr,
                    Value::String(raw) => serde_json::from_str(&raw).unwrap_or_default(),
                    _ => Vec::new(),
                };
                let tags = match s.tags {
                    Value::Array(arr) => arr
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                };
                let c_at = s
                    .created_at
                    .and_then(|ts| Utc.timestamp_opt(ts, 0).single())
                    .unwrap_or(now);

                db.servers.push(Server {
                    id: s.id,
                    server_type: s.server_type.to_ascii_lowercase(),
                    code: None,
                    parent_id: s.parent_id,
                    machine_id: None,
                    group_ids: Json(group_ids),
                    route_ids: Json(Vec::new()),
                    name: s.name,
                    rate_bps,
                    rate_time_enable: false,
                    rate_time_ranges: None,
                    transfer_enable: None,
                    u: 0,
                    d: 0,
                    tags: Json(tags),
                    excludes: None,
                    ips: None,
                    host: s.host,
                    port: port_str,
                    server_port: s.server_port,
                    protocol_settings: Json(s.protocol_settings),
                    custom_outbounds: None,
                    custom_routes: None,
                    cert_config: None,
                    show: s.show,
                    enabled: Some(true),
                    sort: s.sort,
                    config_version: 1,
                    created_at: c_at,
                    updated_at: now,
                });
                summary.servers_imported += 1;
            }

            for u in bundle.users {
                let id = u.id.unwrap_or_else(|| db.alloc_id());
                let uuid = u
                    .uuid
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok())
                    .unwrap_or_else(Uuid::new_v4);
                let token = u.token.unwrap_or_else(random_hex_32);
                let exp_at = u
                    .expired_at
                    .filter(|&v| v > 0)
                    .and_then(|ts| Utc.timestamp_opt(ts, 0).single());
                db.users.push(User {
                    id,
                    invite_user_id: None,
                    parent_id: None,
                    telegram_id: None,
                    email: normalize_email(&u.email),
                    password: u.password,
                    password_algo: u.password_algo,
                    password_salt: u.password_salt,
                    balance: u.balance,
                    discount: None,
                    commission_type: 0,
                    commission_rate: None,
                    commission_auto_check: false,
                    commission_balance: u.commission_balance,
                    commission_debt: 0,
                    balance_debt: 0,
                    t: None,
                    u: u.u,
                    d: u.d,
                    transfer_enable: u.transfer_enable,
                    banned: u.banned,
                    is_admin: u.is_admin,
                    is_staff: u.is_staff,
                    last_login_at: None,
                    last_login_ip: None,
                    uuid,
                    group_id: u.group_id,
                    plan_id: u.plan_id,
                    speed_limit: None,
                    device_limit: None,
                    online_count: 0,
                    last_online_at: None,
                    remind_expire: true,
                    remind_traffic: true,
                    token,
                    expired_at: exp_at,
                    next_reset_at: None,
                    last_reset_at: None,
                    reset_count: 0,
                    remarks: None,
                    created_at: now,
                    updated_at: now,
                });
                summary.users_imported += 1;
            }

            Ok(summary)
        })
    }
}

// =============================================================================
// Stack Assembly Helper
// =============================================================================

struct AssembledStack {
    harness: FullStackHarness,
    settings: SettingService,
    ops_cli: OpsCliService,
    app: axum::Router,
    spa_tmp: std::path::PathBuf,
}

async fn assemble_full_stack() -> AssembledStack {
    let harness = FullStackHarness::default();
    let store_arc = Arc::new(harness.clone());

    let settings = SettingService::with_store(store_arc.clone(), StdDuration::from_secs(60));
    // R-L13: subscription rendering fails closed (400) when no
    // subscribe-URL base is configured. A real panel always has `app_url`
    // set; seed the same default the other harnesses use so stack-level
    // tests that fetch a subscription without a Host/Origin header still
    // have a base. (The closed-loop test overwrites this with its own
    // `app_url` via `save_batch` below.)
    settings
        .set("app_url", json!("https://panel.example.com"))
        .await
        .unwrap();
    let jwt = JwtManager::new("0123456789abcdef0123456789abcdef_xboard_e2e_jwt", 86400).unwrap();
    let auth = AuthService::new(store_arc.clone(), jwt);
    let captcha = CaptchaService::new(settings.clone(), store_arc.clone());
    let mail = MailService::new(store_arc.clone(), store_arc.clone());
    let guest = GuestService::new(settings.clone(), store_arc.clone());
    let passport = PassportService::new(
        settings.clone(),
        captcha,
        mail,
        auth.clone(),
        store_arc.clone(),
        None,
    );
    let client = ClientService::new(settings.clone(), store_arc.clone());

    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let node_registry = NodeRegistry::new();
    let server_node =
        ServerNodeService::new(settings.clone(), devices, node_registry, store_arc.clone());

    let payment_registry = PaymentGatewayRegistry::with_default_client().unwrap();
    let plan = PlanService::new(settings.clone(), store_arc.clone());
    let coupon = CouponService::new(store_arc.clone());
    let payment = PaymentService::new(settings.clone(), payment_registry, store_arc.clone());
    let order = OrderService::new(settings.clone(), payment.clone(), store_arc.clone());
    let gift_card = GiftCardService::new(settings.clone(), store_arc.clone());
    let ticket = TicketService::new(settings.clone(), store_arc.clone());
    let user_center =
        UserCenterService::with_default_http(settings.clone(), store_arc.clone()).unwrap();
    let telegram =
        TelegramService::new(store_arc.clone(), store_arc.clone(), settings.clone(), None);
    let ops_cli = OpsCliService::new(settings.clone(), telegram.clone(), store_arc);

    // Prepare temporary SPA dist directories (`web-user/dist` & `web-admin/dist`)
    let spa_tmp = std::env::temp_dir().join(format!("xboard_e2e_spa_{}", Uuid::new_v4()));
    let user_dist = spa_tmp.join("web-user/dist");
    let admin_dist = spa_tmp.join("web-admin/dist");
    tokio::fs::create_dir_all(&user_dist).await.unwrap();
    tokio::fs::create_dir_all(&admin_dist).await.unwrap();
    tokio::fs::write(
        user_dist.join("index.html"),
        "<!doctype html><html><head><title>XBoard User</title></head><body><div id=\"root\">USER_PORTAL_READY</div></body></html>",
    )
    .await
    .unwrap();
    tokio::fs::write(
        admin_dist.join("index.html"),
        "<!doctype html><html><head><title>XBoard Admin</title></head><body><div id=\"root\">ADMIN_CONSOLE_READY</div></body></html>",
    )
    .await
    .unwrap();

    let state = AppState::from_services(auth, Some(guest), Some(passport))
        .with_client(client)
        .with_server_node(server_node)
        .with_user_commerce(plan, coupon, payment, order, gift_card, ticket, user_center)
        .with_static_dirs(&user_dist, &admin_dist);

    let app = build_router(state);

    AssembledStack {
        harness,
        settings,
        ops_cli,
        app,
        spa_tmp,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_server(
    id: i64,
    server_type: &str,
    parent_id: Option<i64>,
    name: &str,
    host: &str,
    port: &str,
    rate_bps: i64,
    tags: Vec<&str>,
    created_ts: i64,
    protocol_settings: Value,
) -> Server {
    let created_at = Utc.timestamp_opt(created_ts, 0).single().unwrap();
    Server {
        id,
        server_type: server_type.to_string(),
        code: None,
        parent_id,
        machine_id: None,
        group_ids: Json(vec![json!(1), json!("1")]),
        route_ids: Json(Vec::new()),
        name: name.to_string(),
        rate_bps,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 0,
        d: 0,
        tags: Json(tags.into_iter().map(str::to_string).collect()),
        excludes: None,
        ips: None,
        host: host.to_string(),
        port: port.to_string(),
        server_port: 443,
        protocol_settings: Json(protocol_settings),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(id as i32),
        config_version: 1,
        created_at,
        updated_at: created_at,
    }
}

fn monthly_plan(now: DateTime<Utc>) -> Plan {
    let mut plan_prices = BTreeMap::new();
    plan_prices.insert("monthly".to_string(), 2_900);
    plan_prices.insert("quarterly".to_string(), 7_900);
    plan_prices.insert("yearly".to_string(), 29_900);
    plan_prices.insert("reset_traffic".to_string(), 1_000);

    Plan {
        id: 1,
        group_id: Some(1),
        transfer_enable: 100 * GB,
        name: "Pro Monthly 100G".to_string(),
        prices: Json(plan_prices),
        sell: true,
        speed_limit: Some(500),
        device_limit: Some(3),
        show: true,
        sort: Some(1),
        renew: true,
        content: Some("IPLC Dedicated Lines".to_string()),
        tags: Json(vec!["HOT".to_string()]),
        reset_traffic_method: None,
        capacity_limit: None,
        force_update: false,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn full_stack_gateway_requires_exact_total_and_currency() {
    let harness = FullStackHarness::default();
    let now = Utc::now();
    {
        let mut db = harness.db.lock().await;
        db.users.push(User {
            id: 7,
            ..User::default()
        });
        db.plans.push(monthly_plan(now));
    }
    let order = harness
        .create_order_tx(
            7,
            OrderSaveRequest {
                plan_id: 1,
                period: "month_price".into(),
                coupon_code: None,
            },
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    let payment = Payment {
        id: 5,
        uuid: "local".into(),
        payment: "local".into(),
        name: "Local".into(),
        icon: None,
        config: Json(json!({})),
        notify_domain: None,
        handling_fee_fixed: Some(1),
        handling_fee_percent_bps: Some(100),
        enable: true,
        sort: None,
        created_at: now,
        updated_at: now,
    };
    let prepared = harness
        .prepare_checkout_tx(7, order.trade_no.clone(), Some(payment), Some("CNY".into()))
        .await
        .unwrap();
    let CheckoutPrepareResult::RequiresGateway {
        payable_total_amount,
        ..
    } = prepared
    else {
        panic!("expected gateway checkout");
    };
    // 2,900 cents plus 1% and one cent.
    assert_eq!(payable_total_amount, 2930);
    let settle = |amount, currency: &str| {
        harness.mark_paid_and_open_tx(
            order.trade_no.clone(),
            format!("local-{amount}-{currency}"),
            Some(amount),
            Some(5),
            Some(currency.to_owned()),
            Some(7),
            OrderPolicyConfig::default(),
            now,
        )
    };
    for (amount, currency, expected_reason) in [
        (2929, "CNY", "amount_mismatch"),
        (2931, "CNY", "amount_mismatch"),
        (2930, "USD", "currency_mismatch"),
    ] {
        assert!(matches!(settle(amount, currency).await.unwrap(),
            PaidOutcome::AmountMismatchRecorded {
                paid_amount_cents, expected_amount_cents: 2930, reason, ..
            } if paid_amount_cents == amount && reason == expected_reason
        ));
        let db = harness.db.lock().await;
        assert_eq!(db.orders[0].status, Order::STATUS_PENDING);
        assert!(db.orders[0].callback_no.is_none());
        assert!(db.orders[0].paid_at.is_none());
        assert!(db.users[0].plan_id.is_none());
        assert!(db.users[0].expired_at.is_none());
    }
    assert!(matches!(
        settle(2930, " cny ").await.unwrap(),
        PaidOutcome::Opened { .. }
    ));
    assert!(matches!(
        settle(2930, " cny ").await.unwrap(),
        PaidOutcome::AlreadyProcessed { .. }
    ));
    let db = harness.db.lock().await;
    assert_eq!(db.orders[0].status, Order::STATUS_COMPLETED);
    assert_eq!(db.users[0].plan_id, Some(1));
    assert_eq!(db.users[0].expired_at, Some(now + Duration::days(30)));
}

// =============================================================================
// E2E Test 1: Full Closed-Loop Journey
// =============================================================================

#[tokio::test]
async fn full_stack_closed_loop_e2e() {
    let stack = assemble_full_stack().await;

    // -------------------------------------------------------------------------
    // 1. Bootstrap via `xboard-cli install`
    // -------------------------------------------------------------------------
    let install_res = stack
        .ops_cli
        .install(InstallOptions {
            email: Some("admin@xboard.io".to_string()),
            password: Some("AdminPass#2026".to_string()),
            secure_path: Some("admin".to_string()),
            server_token: Some("node_secret_token_e2e_001".to_string()),
            rotate_credentials: false,
            promote_existing: false,
        })
        .await
        .expect("install succeeds");

    assert!(stack.harness.db.lock().await.migrations_ran);
    assert!(install_res.created_new_admin);
    assert_eq!(install_res.admin_email, "admin@xboard.io");
    assert_eq!(install_res.secure_path, "admin");
    assert_eq!(install_res.server_token, "node_secret_token_e2e_001");

    // Configure global site, subscription & safe-mode settings
    let mut cfg_batch = HashMap::new();
    cfg_batch.insert("app_name".to_string(), json!("XBoardPro"));
    cfg_batch.insert("app_url".to_string(), json!("https://panel.xboard.io"));
    cfg_batch.insert("subscribe_path".to_string(), json!("s"));
    cfg_batch.insert("safe_mode_enable".to_string(), json!("1"));
    cfg_batch.insert("show_info_to_server_enable".to_string(), json!("1"));
    cfg_batch.insert("show_protocol_to_server_enable".to_string(), json!("1"));
    cfg_batch.insert("email_verify".to_string(), json!("0"));
    cfg_batch.insert("captcha_enable".to_string(), json!("0"));
    cfg_batch.insert("windows_version".to_string(), json!("2.5.0"));
    cfg_batch.insert(
        "windows_download_url".to_string(),
        json!("https://cdn.xboard.io/XBoard-2.5.0-win64.exe"),
    );
    cfg_batch.insert("macos_version".to_string(), json!("2.5.0"));
    cfg_batch.insert(
        "macos_download_url".to_string(),
        json!("https://cdn.xboard.io/XBoard-2.5.0.dmg"),
    );
    cfg_batch.insert("android_version".to_string(), json!("2.4.8"));
    cfg_batch.insert(
        "android_download_url".to_string(),
        json!("https://cdn.xboard.io/XBoard-2.4.8.apk"),
    );
    stack.settings.save_batch(&cfg_batch).await.unwrap();

    // Seed group 1, Pro Monthly plan (2900 cents = ¥29.00, 100 GB), and 6 multi-protocol nodes
    let parent_ss_created_ts = 1_700_111_222i64;
    {
        let mut db = stack.harness.db.lock().await;
        let now = Utc::now();
        db.server_groups.push(ServerGroup {
            id: 1,
            name: "VIP Nodes".to_string(),
            created_at: now,
            updated_at: now,
        });
        db.plans.push(monthly_plan(now));

        // 1. VLESS Reality
        db.servers.push(make_server(
            10,
            "vless",
            None,
            "香港 IPLC 01",
            "hk1.xboard.io",
            "443",
            10_000,
            vec!["HK", "IPLC"],
            1_700_000_010,
            json!({
                "tls": 2,
                "flow": "xtls-rprx-vision",
                "network": "tcp",
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "public_key": "mF0R_7vK8jZpL3xY9wQ2nS4tB6cD8eF0gH2iJ4kL6mN",
                    "short_id": "a1b2c3d4"
                },
                "utls": { "enabled": true, "fingerprint": "chrome" }
            }),
        ));

        // 2. Hysteria2 with dynamic port hopping ("20000-20010")
        db.servers.push(make_server(
            11,
            "hysteria",
            None,
            "新加坡 Hy2 高速",
            "sg1.xboard.io",
            "20000-20010",
            10_000,
            vec!["SG"],
            1_700_000_011,
            json!({
                "version": 2,
                "bandwidth": { "up": 200, "down": 500 },
                "obfs": { "open": true, "type": "salamander", "password": "hy2_obfs_secret" },
                "tls": { "server_name": "sg1.xboard.io", "allow_insecure": false }
            }),
        ));

        // 3. Parent Shadowsocks 2022 node (hidden parent) + Child SS2022 node (visible)
        let mut parent_ss = make_server(
            12,
            "shadowsocks",
            None,
            "日本 SS2022 母节点",
            "jp-master.xboard.io",
            "9000",
            10_000,
            vec!["JP"],
            parent_ss_created_ts,
            json!({ "cipher": "2022-blake3-aes-128-gcm" }),
        );
        parent_ss.show = false;
        db.servers.push(parent_ss);

        db.servers.push(make_server(
            13,
            "shadowsocks",
            Some(12),
            "日本 SS2022 中继",
            "jp-relay.xboard.io",
            "9001",
            10_000,
            vec!["JP"],
            1_750_999_999, // Child created_at differs; must use parent_id=12's created_at!
            json!({ "cipher": "2022-blake3-aes-128-gcm" }),
        ));

        // 4. Classic Shadowsocks (aes-256-gcm) for legacy Clash & AppController::getConfig
        db.servers.push(make_server(
            14,
            "shadowsocks",
            None,
            "台湾 SS 经典",
            "tw1.xboard.io",
            "8388",
            10_000,
            vec!["TW"],
            1_700_000_014,
            json!({ "cipher": "aes-256-gcm" }),
        ));

        // 5. VMess WS+TLS (1.5x multiplier = 15000 bps)
        db.servers.push(make_server(
            15,
            "vmess",
            None,
            "美国 GIA 1.5x",
            "us1.xboard.io",
            "443",
            15_000,
            vec!["US"],
            1_700_000_015,
            json!({
                "tls": 1,
                "network": "ws",
                "network_settings": { "path": "/ws", "headers": { "Host": "us1.xboard.io" } },
                "tls_settings": { "server_name": "us1.xboard.io", "allow_insecure": false }
            }),
        ));

        // 6. Trojan TLS
        db.servers.push(make_server(
            16,
            "trojan",
            None,
            "韩国 BGP Trojan",
            "kr1.xboard.io",
            "443",
            10_000,
            vec!["KR"],
            1_700_000_016,
            json!({
                "tls": 1,
                "network": "tcp",
                "server_name": "kr1.xboard.io",
                "allow_insecure": false,
                "tls_settings": { "server_name": "kr1.xboard.io", "allow_insecure": false }
            }),
        ));
    }

    // -------------------------------------------------------------------------
    // 2. Verify `safe_mode_enable` on `GET /` and Admin SPA on `GET /admin`
    // -------------------------------------------------------------------------
    let blocked_root = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(HOST, "evil-scanner.example.org")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(blocked_root.status(), StatusCode::FORBIDDEN);

    let allowed_root = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header(HOST, "panel.xboard.io:443")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed_root.status(), StatusCode::OK);
    let root_html = String::from_utf8(
        to_bytes(allowed_root.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(root_html.contains("USER_PORTAL_READY"));

    let admin_spa = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin")
                .header(HOST, "panel.xboard.io")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_spa.status(), StatusCode::OK);
    let admin_html = String::from_utf8(
        to_bytes(admin_spa.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(admin_html.contains("ADMIN_CONSOLE_READY"));
    assert!(admin_html.contains("<base href=\"/admin/\" />"));

    // -------------------------------------------------------------------------
    // 3. Admin Login & Public Guest Plan Preview
    // -------------------------------------------------------------------------
    let admin_login_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/passport/auth/login")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "admin@xboard.io",
                        "password": "AdminPass#2026"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(admin_login_res.status(), StatusCode::OK);
    let admin_login_json: Value =
        serde_json::from_slice(&to_bytes(admin_login_res.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(admin_login_json["data"]["is_admin"], json!(true));

    let guest_plans_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/guest/plan/fetch")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(guest_plans_res.status(), StatusCode::OK);
    let guest_plans_json: Value =
        serde_json::from_slice(&to_bytes(guest_plans_res.into_body(), 65536).await.unwrap())
            .unwrap();
    assert_eq!(
        guest_plans_json["data"][0]["name"],
        json!("Pro Monthly 100G")
    );
    assert_eq!(guest_plans_json["data"][0]["month_price"], json!(2900));

    // -------------------------------------------------------------------------
    // 4. User Registration -> Inactive 403 Check -> Balance Top-Up & Plan Purchase
    // -------------------------------------------------------------------------
    let reg_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/passport/auth/register")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "alice@gmail.com",
                        "password": "AlicePassword99"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_res.status(), StatusCode::OK);
    let reg_json: Value =
        serde_json::from_slice(&to_bytes(reg_res.into_body(), 65536).await.unwrap()).unwrap();
    let alice_auth_header = reg_json["data"]["auth_data"].as_str().unwrap().to_string();

    let (alice_id, alice_uuid, alice_token) = {
        let mut db = stack.harness.db.lock().await;
        let u = db
            .users
            .iter_mut()
            .find(|u| u.email == "alice@gmail.com")
            .expect("alice created");
        // Credit 50.00 CNY (5000 cents) for balance checkout
        u.balance = 5_000;
        (u.id, u.uuid.to_string(), u.token.clone())
    };
    assert_eq!(alice_token.len(), 32);

    // Before purchasing a plan, `/s/{token}` must return 403 empty text/plain
    let pre_buy_sub = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(pre_buy_sub.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        pre_buy_sub.headers().get(CONTENT_TYPE).unwrap(),
        "text/plain; charset=utf-8"
    );
    assert!(
        to_bytes(pre_buy_sub.into_body(), 4096)
            .await
            .unwrap()
            .is_empty()
    );

    // Alice saves an order for plan_id=1 (`month_price` = 2900 cents)
    let order_save_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/user/order/save")
                .header(AUTHORIZATION, &alice_auth_header)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "plan_id": 1,
                        "period": "month_price"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(order_save_res.status(), StatusCode::OK);
    let order_save_json: Value =
        serde_json::from_slice(&to_bytes(order_save_res.into_body(), 65536).await.unwrap())
            .unwrap();
    let trade_no = order_save_json["data"]
        .as_str()
        .expect("trade_no")
        .to_string();

    // Alice checks out using her 5000-cent balance -> instant activation (`type: -1`)
    let checkout_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/user/order/checkout")
                .header(AUTHORIZATION, &alice_auth_header)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "trade_no": trade_no }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(checkout_res.status(), StatusCode::OK);
    let checkout_json: Value =
        serde_json::from_slice(&to_bytes(checkout_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(checkout_json["type"], json!(-1));
    assert_eq!(checkout_json["data"], json!(true));

    // Verify Alice's balance (`5000 - 2900 = 2100` cents) and `getSubscribe` URL
    let user_sub_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/user/getSubscribe")
                .header(AUTHORIZATION, &alice_auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(user_sub_res.status(), StatusCode::OK);
    let user_sub_json: Value =
        serde_json::from_slice(&to_bytes(user_sub_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        user_sub_json["data"]["subscribe_url"],
        json!(format!("https://panel.xboard.io/s/{alice_token}"))
    );
    assert_eq!(user_sub_json["data"]["transfer_enable"], json!(100 * GB));
    {
        let db_snap = stack.harness.db.lock().await;
        assert_eq!(
            db_snap
                .users
                .iter()
                .find(|u| u.id == alice_id)
                .unwrap()
                .balance,
            2_100,
            "alice_id={alice_id}, orders={:?}, users={:?}",
            db_snap.orders,
            db_snap.users
        );
    }

    // -------------------------------------------------------------------------
    // 5. UniProxy Node Sync (`user`, ETag `304`, and `1.5x` Traffic `push`)
    // -------------------------------------------------------------------------
    let uni_user_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/user?node_id=15&node_type=vmess&token=node_secret_token_e2e_001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(uni_user_res.status(), StatusCode::OK);
    let etag = uni_user_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let uni_user_json: Value =
        serde_json::from_slice(&to_bytes(uni_user_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(uni_user_json["users"][0]["id"], json!(alice_id));
    assert_eq!(uni_user_json["users"][0]["uuid"], json!(alice_uuid));
    assert_eq!(uni_user_json["users"][0]["speed_limit"], json!(500));
    assert_eq!(uni_user_json["users"][0]["device_limit"], json!(3));

    // Repeat with `If-None-Match` -> 304 Not Modified
    let uni_304 = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/user?node_id=15&node_type=vmess&token=node_secret_token_e2e_001")
                .header(IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(uni_304.status(), StatusCode::NOT_MODIFIED);

    // Node 15 (`rate_bps = 15000` = `1.5x`) pushes 1_000_000 upload + 3_000_000 download
    let push_payload = json!({
        alice_id.to_string(): [1_000_000i64, 3_000_000i64]
    });
    let uni_push = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/server/UniProxy/push?node_id=15&node_type=vmess&token=node_secret_token_e2e_001")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(push_payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(uni_push.status(), StatusCode::OK);

    // -------------------------------------------------------------------------
    // 6. Client Subscription Pulls across Protocols & Routes
    // -------------------------------------------------------------------------
    // 6a. Mihomo (`Clash.Meta`) via short route `GET /s/{token}`
    let mihomo_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{alice_token}"))
                .header(HOST, "panel.xboard.io")
                .header(USER_AGENT, "Clash.Meta/v1.19.10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mihomo_res.status(), StatusCode::OK);
    assert_eq!(mihomo_res.headers().get(CONTENT_TYPE).unwrap(), "text/yaml");
    let sub_userinfo = mihomo_res
        .headers()
        .get("subscription-userinfo")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        sub_userinfo.starts_with(&format!(
            "upload=1500000; download=4500000; total={}; expire=",
            100 * GB
        )),
        "unexpected subscription-userinfo header: {sub_userinfo}"
    );
    let mihomo_body = String::from_utf8(
        to_bytes(mihomo_res.into_body(), 262_144)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mihomo_yaml: Value =
        serde_saphyr::from_str(&mihomo_body).expect("valid Mihomo YAML output");
    let proxies = mihomo_yaml["proxies"].as_array().expect("proxies array");

    let proxy_names: Vec<&str> = proxies.iter().filter_map(|p| p["name"].as_str()).collect();
    assert!(
        proxy_names.iter().any(|n| n.contains("剩余流量：")),
        "missing remaining traffic virtual node in {proxy_names:?}"
    );
    assert!(
        proxy_names.iter().any(|n| n.contains("套餐到期：")),
        "missing expiry virtual node in {proxy_names:?}"
    );
    assert!(proxy_names.contains(&"[vless]香港 IPLC 01"));
    assert!(proxy_names.contains(&"[Hy2]新加坡 Hy2 高速"));
    assert!(proxy_names.contains(&"[ss]日本 SS2022 中继"));
    assert!(proxy_names.contains(&"[ss]台湾 SS 经典"));
    assert!(proxy_names.contains(&"[vmess]美国 GIA 1.5x"));
    assert!(proxy_names.contains(&"[trojan]韩国 BGP Trojan"));

    // Verify VLESS Reality fields, Hy2 port-hopping, and Child SS2022 parent-derived serverKey
    let vless_node = proxies
        .iter()
        .find(|p| p["name"] == "[vless]香港 IPLC 01")
        .unwrap();
    assert_eq!(
        vless_node["reality-opts"]["public-key"],
        json!("mF0R_7vK8jZpL3xY9wQ2nS4tB6cD8eF0gH2iJ4kL6mN")
    );
    assert_eq!(vless_node["reality-opts"]["short-id"], json!("a1b2c3d4"));

    let hy2_node = proxies
        .iter()
        .find(|p| p["name"] == "[Hy2]新加坡 Hy2 高速")
        .unwrap();
    assert_eq!(hy2_node["ports"], json!("20000-20010"));
    let hy2_port = hy2_node["port"].as_u64().unwrap();
    assert!((20000..=20010).contains(&hy2_port));

    let ss2022_node = proxies
        .iter()
        .find(|p| p["name"] == "[ss]日本 SS2022 中继")
        .unwrap();
    let expected_parent_md5 = hex::encode(Md5::digest(parent_ss_created_ts.to_string().as_bytes()));
    let expected_server_key = B64_STD.encode(&expected_parent_md5.as_bytes()[..16]);
    let expected_user_key = B64_STD.encode(&alice_uuid.as_bytes()[..16]);
    assert_eq!(
        ss2022_node["password"],
        json!(format!("{expected_server_key}:{expected_user_key}"))
    );

    // 6b. Sing-box via `/api/v1/client/subscribe?token=...&flag=sing-box`
    let singbox_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/client/subscribe?token={alice_token}&flag=sing-box"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(singbox_res.status(), StatusCode::OK);
    let singbox_json: Value =
        serde_json::from_slice(&to_bytes(singbox_res.into_body(), 262_144).await.unwrap()).unwrap();
    assert!(singbox_json["outbounds"].as_array().unwrap().len() >= 6);

    // 6c. Surge, Shadowrocket & General Base64 + Query Filtering (`?types=vless&filter=HK`)
    let filtered_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v2/client/subscribe?token={alice_token}&flag=meta&types=vless&filter=HK"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(filtered_res.status(), StatusCode::OK);
    let filtered_yaml: Value =
        serde_saphyr::from_slice(&to_bytes(filtered_res.into_body(), 131_072).await.unwrap())
            .unwrap();
    let filtered_names: Vec<&str> = filtered_yaml["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(filtered_names.iter().any(|n| n.contains("过滤掉5条线路")));
    assert!(filtered_names.contains(&"[vless]香港 IPLC 01"));
    assert!(!filtered_names.contains(&"[vmess]美国 GIA 1.5x"));

    let sr_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{alice_token}?flag=shadowrocket"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sr_res.status(), StatusCode::OK);
    let sr_b64 = String::from_utf8(
        to_bytes(sr_res.into_body(), 131_072)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let sr_decoded = String::from_utf8(B64_STD.decode(sr_b64.trim()).unwrap()).unwrap();
    assert!(sr_decoded.starts_with("STATUS="));
    assert!(sr_decoded.contains("vless://"));
    assert!(sr_decoded.contains("hysteria2://"));

    // 6d. Runtime dynamic `subscribe_path` hot-update (`"s"` -> `"sub"`)
    stack
        .settings
        .set("subscribe_path", json!("sub"))
        .await
        .unwrap();
    let hot_sub_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/sub/{alice_token}?flag=surge"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hot_sub_res.status(), StatusCode::OK);
    let surge_text = String::from_utf8(
        to_bytes(hot_sub_res.into_body(), 131_072)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(surge_text.contains("[Proxy]"));

    // -------------------------------------------------------------------------
    // 7. Client App Config (V1 YAML + V2 JSON) & App Version (Modern + Legacy UA)
    // -------------------------------------------------------------------------
    let v1_app_cfg = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/client/app/getConfig?token={alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v1_app_cfg.status(), StatusCode::OK);
    let v1_app_yaml: Value =
        serde_saphyr::from_slice(&to_bytes(v1_app_cfg.into_body(), 131_072).await.unwrap())
            .expect("valid app.clash.yaml");
    let app_proxy_names: Vec<&str> = v1_app_yaml["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    assert!(app_proxy_names.contains(&"台湾 SS 经典"));
    assert!(app_proxy_names.contains(&"美国 GIA 1.5x"));
    assert!(app_proxy_names.contains(&"韩国 BGP Trojan"));
    assert!(!app_proxy_names.contains(&"日本 SS2022 中继")); // Legacy Clash excludes SS2022

    let v2_app_cfg = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v2/client/app/getConfig?token={alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_app_cfg.status(), StatusCode::OK);
    let v2_app_json: Value =
        serde_json::from_slice(&to_bytes(v2_app_cfg.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        v2_app_json["data"]["app_info"]["app_name"],
        json!("XBoardPro")
    );
    assert!(v2_app_json["data"]["config_hash"].as_str().unwrap().len() == 32);

    let modern_ver = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/client/app/getVersion?token={alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(modern_ver.status(), StatusCode::OK);
    let modern_ver_json: Value =
        serde_json::from_slice(&to_bytes(modern_ver.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(modern_ver_json["data"]["windows_version"], json!("2.5.0"));
    assert_eq!(modern_ver_json["data"]["android_version"], json!("2.4.8"));

    let legacy_ver = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v2/client/app/getVersion?token={alice_token}"))
                .header(USER_AGENT, "tidalab/4.0.0 (Windows NT 10.0; Win64; x64)")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy_ver.status(), StatusCode::OK);
    let legacy_ver_json: Value =
        serde_json::from_slice(&to_bytes(legacy_ver.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(legacy_ver_json["data"]["version"], json!("2.5.0"));
    assert_eq!(
        legacy_ver_json["data"]["download_url"],
        json!("https://cdn.xboard.io/XBoard-2.5.0-win64.exe")
    );

    // -------------------------------------------------------------------------
    // 8. Negative Auth & Ban Checks
    // -------------------------------------------------------------------------
    let no_token_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/client/subscribe")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_token_res.status(), StatusCode::FORBIDDEN);
    let no_token_json: Value =
        serde_json::from_slice(&to_bytes(no_token_res.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(no_token_json["message"], json!("token is null"));

    let bad_token_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/sub/not-a-valid-hex-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_token_res.status(), StatusCode::FORBIDDEN);
    let bad_token_json: Value =
        serde_json::from_slice(&to_bytes(bad_token_res.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(bad_token_json["message"], json!("token is error"));

    // Banning Alice immediately revokes `/sub/{token}` -> 403 empty text/plain
    stack
        .harness
        .db
        .lock()
        .await
        .users
        .iter_mut()
        .find(|u| u.id == alice_id)
        .unwrap()
        .banned = true;

    let banned_sub_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/sub/{alice_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(banned_sub_res.status(), StatusCode::FORBIDDEN);
    assert!(
        to_bytes(banned_sub_res.into_body(), 4096)
            .await
            .unwrap()
            .is_empty()
    );

    let _ = tokio::fs::remove_dir_all(&stack.spa_tmp).await;
}

// =============================================================================
// E2E Test 2: CLI Operations (`reset-password`, `reset-user`, `clear-user`,
//             `check-server`, and `migrate-from-v2b` with PHP `$2y$` bcrypt)
// =============================================================================

#[tokio::test]
async fn ops_cli_commands_and_v2b_migration_e2e() {
    let stack = assemble_full_stack().await;

    // 1. Install admin + configure Telegram bot token
    stack
        .ops_cli
        .install(InstallOptions {
            email: Some("ops@xboard.io".to_string()),
            password: Some("InitialAdmin#123".to_string()),
            secure_path: Some("ops-panel".to_string()),
            server_token: Some("srv_token_cli_test".to_string()),
            rotate_credentials: false,
            promote_existing: false,
        })
        .await
        .unwrap();
    stack
        .settings
        .set("telegram_bot_token", json!("888999:CLI_BOT_TOKEN"))
        .await
        .unwrap();

    // 2. Import legacy V2Board JSON bundle (`migrate-from-v2b`) including a PHP `$2y$` bcrypt user!
    let php_2y_hash = bcrypt::hash("LegacyUserPass88", 4)
        .unwrap()
        .replacen("$2b$", "$2y$", 1);
    let legacy_token = "abcdef0123456789abcdef0123456789";
    let future_exp = (Utc::now() + Duration::days(60)).timestamp();

    let bundle_json = json!({
        "settings": {
            "app_name": "MigratedXboard",
            "secure_path": "should_not_overwrite_existing"
        },
        "server_groups": [
            { "id": 1, "name": "Migrated VIP" }
        ],
        "plans": [
            {
                "id": 1,
                "group_id": 1,
                "transfer_enable": 200,
                "name": "Legacy 200G",
                "month_price": 1990
            }
        ],
        "servers": [
            {
                "id": 100,
                "type": "vless",
                "group_ids": "[1]",
                "name": "东京 VLESS 节点",
                "rate": "1.5",
                "host": "tyo.migrated.io",
                "port": 443,
                "server_port": 443,
                "tags": ["JP"],
                "protocol_settings": {
                    "tls": 1,
                    "network": "tcp",
                    "tls_settings": { "server_name": "tyo.migrated.io" }
                }
            }
        ],
        "users": [
            {
                "id": 50,
                "email": "Bob.Legacy@Example.com",
                "password": php_2y_hash,
                "balance": 3500,
                "transfer_enable": 50 * GB,
                "uuid": "550e8400-e29b-41d4-a716-446655440000",
                "token": legacy_token,
                "group_id": 1,
                "plan_id": 1,
                "expired_at": future_exp
            },
            {
                "id": 51,
                "email": "ghost-inactive@example.com",
                "password": "$2y$04$invalidunused",
                "balance": 0,
                "transfer_enable": 0
            }
        ]
    })
    .to_string();

    let mig_summary = stack
        .ops_cli
        .migrate_from_v2b(&bundle_json, false, false)
        .await
        .expect("migrate-from-v2b succeeds");
    assert_eq!(mig_summary.settings_imported, 1); // `app_name` imported, `secure_path` preserved!
    assert_eq!(mig_summary.groups_imported, 1);
    assert_eq!(mig_summary.plans_imported, 1);
    assert_eq!(mig_summary.servers_imported, 1);
    assert_eq!(mig_summary.users_imported, 2);
    assert_eq!(
        stack.settings.get_string("secure_path", "").await.unwrap(),
        "ops-panel"
    );
    assert_eq!(stack.harness.db.lock().await.servers[0].rate_bps, 15_000);

    // Migrated user Bob logs in seamlessly with legacy `$2y$` password & pulls `/s/{legacy_token}`!
    let bob_login = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/passport/auth/login")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "bob.legacy@example.com",
                        "password": "LegacyUserPass88"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_login.status(), StatusCode::OK);

    let bob_sub = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{legacy_token}?flag=meta"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bob_sub.status(), StatusCode::OK);

    // 3. `clear-user` deletes ONLY `ghost-inactive@example.com` while preserving admin, Bob,
    //    funded accounts (`balance > 0`), staff accounts, and accounts with historical orders.
    {
        let mut db = stack.harness.db.lock().await;
        let now = Utc::now();
        let make_inactive = |id: i64, email: &str, bal: i64, staff: bool| User {
            id,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "hash".into(),
            password_algo: None,
            password_salt: None,
            balance: bal,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_auto_check: false,
            commission_balance: 0,
            commission_debt: 0,
            balance_debt: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: staff,
            last_login_at: None,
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
            token: random_hex_32(),
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: now,
            updated_at: now,
        };
        let funded_id = db.alloc_id();
        let staff_id = db.alloc_id();
        let ordered_id = db.alloc_id();
        db.users.push(make_inactive(
            funded_id,
            "funded-inactive@example.com",
            500,
            false,
        ));
        db.users.push(make_inactive(
            staff_id,
            "staff-inactive@example.com",
            0,
            true,
        ));
        db.users.push(make_inactive(
            ordered_id,
            "ordered-inactive@example.com",
            0,
            false,
        ));
        let oid = db.alloc_id();
        db.orders.push(Order {
            id: oid,
            invite_user_id: None,
            user_id: ordered_id,
            plan_id: 1,
            coupon_id: None,
            payment_id: None,
            order_type: Order::TYPE_NEW_PURCHASE,
            period: "monthly".into(),
            trade_no: format!("HIST{oid}"),
            callback_no: None,
            manual_paid: false,
            total_amount: 1000,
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
            paid_at: Some(now),
            created_at: now,
            updated_at: now,
        });
    }
    let clear_res = stack.ops_cli.clear_inactive_users().await.unwrap();
    assert_eq!(
        clear_res.deleted_count, 1,
        "only true ghost account without balance/staff/orders should be deleted"
    );
    assert_eq!(stack.harness.db.lock().await.users.len(), 5);

    // 4. `reset-password` updates Bob's password & rejects old password
    let reset_pw = stack
        .ops_cli
        .reset_password("bob.legacy@example.com", Some("BrandNewBob#999"))
        .await
        .unwrap();
    assert_eq!(reset_pw.new_password, "BrandNewBob#999");

    let old_pw_login = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/passport/auth/login")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "bob.legacy@example.com",
                        "password": "LegacyUserPass88"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(old_pw_login.status(), StatusCode::BAD_REQUEST);

    let new_pw_login = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/passport/auth/login")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "email": "bob.legacy@example.com",
                        "password": "BrandNewBob#999"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_pw_login.status(), StatusCode::OK);

    // 5. `reset-user` rotates UUID & subscription token -> old link 403s, new link 200s
    let rotate_res = stack.ops_cli.reset_all_users().await.unwrap();
    assert_eq!(rotate_res.affected_count, 5);

    let old_link_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{legacy_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(old_link_res.status(), StatusCode::FORBIDDEN);

    let rotated_token = stack
        .harness
        .db
        .lock()
        .await
        .users
        .iter()
        .find(|u| u.email == "bob.legacy@example.com")
        .unwrap()
        .token
        .clone();
    assert_ne!(rotated_token, legacy_token);

    let new_link_res = stack
        .app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/s/{rotated_token}?flag=meta"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(new_link_res.status(), StatusCode::OK);

    // 6. `check-server` detects stale heartbeat (> 1800s), notifies admin on Telegram, and clears key
    let now_ts = Utc::now().timestamp();
    stack.harness.db.lock().await.kv_cache.insert(
        "SERVER_VLESS_LAST_CHECK_AT_100".to_string(),
        (now_ts - 2400).to_string(),
    );

    let check1 = stack.ops_cli.check_offline_servers(now_ts).await.unwrap();
    assert_eq!(check1.checked_count, 1);
    assert_eq!(check1.offline_alerted.len(), 1);
    assert_eq!(check1.offline_alerted[0].name, "东京 VLESS 节点");

    {
        let db = stack.harness.db.lock().await;
        assert_eq!(db.tg_messages.len(), 1);
        assert_eq!(db.tg_messages[0].0, 900_888);
        assert!(db.tg_messages[0].1.contains("节点掉线通知"));
        assert!(db.tg_messages[0].1.contains("tyo.migrated.io"));
    }

    // Second run immediately after must NOT send duplicate alerts
    let check2 = stack.ops_cli.check_offline_servers(now_ts).await.unwrap();
    assert!(check2.offline_alerted.is_empty());

    // A heartbeat committed while Telegram delivers the stale alert survives its cleanup.
    let key = "SERVER_VLESS_LAST_CHECK_AT_100".to_string();
    {
        let mut db = stack.harness.db.lock().await;
        db.kv_cache.insert(key.clone(), (now_ts - 2400).to_string());
        db.heartbeat_during_alert = Some((key.clone(), now_ts.to_string()));
    }
    let recovered = stack.ops_cli.check_offline_servers(now_ts).await.unwrap();
    assert_eq!(recovered.offline_alerted.len(), 1);
    assert_eq!(
        stack.harness.db.lock().await.kv_cache.get(&key),
        Some(&now_ts.to_string())
    );
    assert!(
        stack
            .ops_cli
            .check_offline_servers(now_ts)
            .await
            .unwrap()
            .offline_alerted
            .is_empty()
    );
    assert_eq!(stack.harness.db.lock().await.tg_messages.len(), 2);

    let _ = tokio::fs::remove_dir_all(&stack.spa_tmp).await;
}
