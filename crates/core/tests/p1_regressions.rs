use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use uuid::Uuid;
use xboard_core::error::AppResult;
use xboard_core::models::{Order, Payment};
use xboard_core::payments::{NotifyRequest, PaymentGatewayRegistry, join_raw_sorted, md5_hex};
use xboard_core::redis_pool::RuntimeRedisCache;
use xboard_core::services::admin::dto::{
    AdminTicketDetailDto, AdminTicketMessageDto, AdminTicketUserBriefDto, NormalizedPlanSave,
};
use xboard_core::services::admin::pg_store::PgRedisAdminStore;
use xboard_core::services::admin::store::{AdminStore, NormalizedPaymentSave};
use xboard_core::services::admin_ops::{
    AdminOpsService, AdminOpsStore, COMMISSION_STATUS_INVALID, COMMISSION_STATUS_ISSUING,
    COMMISSION_STATUS_PENDING, COMMISSION_STATUS_VALID, PgRedisAdminOpsStore,
    validate_admin_commission_transition,
};
use xboard_core::services::gift_card::{GiftCardStore, PgGiftCardStore};
use xboard_core::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
use xboard_core::services::order::{
    AdminOrderAssignRequest, CheckoutPrepareResult, OrderPolicyConfig, OrderSaveRequest,
    OrderStore, PaidOutcome, PgOrderStore,
};
use xboard_core::services::payment::{PaymentService, PaymentStore};
use xboard_core::services::traffic_reset_admin::TrafficResetService;
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn sample_order(status: i16, commission_status: i16, commission_balance: i64) -> Order {
    let now = Utc::now();
    Order {
        id: 101,
        invite_user_id: Some(7),
        user_id: 2,
        plan_id: 1,
        coupon_id: None,
        payment_id: Some(1),
        order_type: Order::TYPE_NEW_PURCHASE,
        period: "month_price".to_string(),
        trade_no: "ORD-COMM-001".to_string(),
        callback_no: Some("CB-001".to_string()),
        manual_paid: false,
        total_amount: 1000,
        handling_amount: None,
        discount_amount: None,
        surplus_amount: None,
        surplus_credit: None,
        balance_amount: None,
        surplus_order_ids: None,
        status,
        commission_status,
        commission_balance,
        actual_commission_balance: None,
        paid_at: Some(now),
        created_at: now,
        updated_at: now,
    }
}

#[test]
fn p1_commission_state_machine_blocks_duplicate_approval_and_uncompleted_orders() {
    // 1. Non-completed orders cannot be approved (0 -> 1)
    let pending_order = sample_order(Order::STATUS_PENDING, COMMISSION_STATUS_PENDING, 100);
    assert!(
        validate_admin_commission_transition(
            &pending_order,
            COMMISSION_STATUS_ISSUING,
            false,
            false
        )
        .is_err()
    );
    let cancelled_order = sample_order(Order::STATUS_CANCELLED, COMMISSION_STATUS_PENDING, 100);
    assert!(
        validate_admin_commission_transition(
            &cancelled_order,
            COMMISSION_STATUS_ISSUING,
            false,
            false
        )
        .is_err()
    );

    // 2. Completed order without inviter or positive commission cannot be approved
    let mut no_inviter = sample_order(Order::STATUS_COMPLETED, COMMISSION_STATUS_PENDING, 100);
    no_inviter.invite_user_id = None;
    assert!(
        validate_admin_commission_transition(&no_inviter, COMMISSION_STATUS_ISSUING, false, false)
            .is_err()
    );
    let zero_comm = sample_order(Order::STATUS_COMPLETED, COMMISSION_STATUS_PENDING, 0);
    assert!(
        validate_admin_commission_transition(&zero_comm, COMMISSION_STATUS_ISSUING, false, false)
            .is_err()
    );

    // 3. Valid completed order transitions 0 -> 1
    let completed = sample_order(Order::STATUS_COMPLETED, COMMISSION_STATUS_PENDING, 100);
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_ISSUING, false, false)
            .is_ok()
    );
    // Rejecting pending/issuing is allowed (0 -> 3, 1 -> 3)
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_INVALID, false, false)
            .is_ok()
    );
    let issuing = sample_order(Order::STATUS_COMPLETED, COMMISSION_STATUS_ISSUING, 100);
    assert!(
        validate_admin_commission_transition(&issuing, COMMISSION_STATUS_INVALID, false, false)
            .is_ok()
    );
    // Round-8 A8-P2-1 (P1): clawed-back commission can never be
    // restored to pending/issuing, but invalidating stays allowed.
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_ISSUING, false, true)
            .is_err()
    );
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_PENDING, false, true)
            .is_err()
    );
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_INVALID, false, true)
            .is_ok()
    );
    // Duplicate approval 1 -> 1 is blocked
    assert!(
        validate_admin_commission_transition(&issuing, COMMISSION_STATUS_ISSUING, false, false)
            .is_err()
    );

    // 4. Direct admin set to VALID (2) or out-of-range status is forbidden
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_VALID, false, false)
            .is_err()
    );
    assert!(validate_admin_commission_transition(&completed, 99, false, false).is_err());

    // 5. Once settled (status=2, existing commission log, or actual_commission_balance > 0),
    //    reverting back to 1 (replaying approve) or any other state is strictly rejected.
    let settled = sample_order(Order::STATUS_COMPLETED, COMMISSION_STATUS_VALID, 100);
    assert!(
        validate_admin_commission_transition(&settled, COMMISSION_STATUS_ISSUING, false, false)
            .is_err()
    );
    assert!(
        validate_admin_commission_transition(&settled, COMMISSION_STATUS_PENDING, false, false)
            .is_err()
    );
    assert!(
        validate_admin_commission_transition(&settled, COMMISSION_STATUS_INVALID, false, false)
            .is_err()
    );

    // Even if status column were still 0, an existing ledger row or actual_commission_balance blocks re-approval
    assert!(
        validate_admin_commission_transition(&completed, COMMISSION_STATUS_ISSUING, true, false)
            .is_err()
    );
    let mut already_paid_amt = completed.clone();
    already_paid_amt.actual_commission_balance = Some(100);
    assert!(
        validate_admin_commission_transition(
            &already_paid_amt,
            COMMISSION_STATUS_ISSUING,
            false,
            false
        )
        .is_err()
    );
}

#[derive(Clone)]
struct SinglePaymentStore {
    payment: Payment,
    /// WS4 Phase 0: simulated `v2_plugins.is_enabled` for the payment's
    /// owning plugin. `None` = no row (counts as DISABLED for builtins,
    /// R-M8 fail-closed — a deleted builtin must stop working).
    plugin_enabled: Option<bool>,
}

impl SinglePaymentStore {
    fn with_plugin(payment: Payment, plugin_enabled: Option<bool>) -> Self {
        Self {
            payment,
            plugin_enabled,
        }
    }
}

impl SettingStore for SinglePaymentStore {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async { Ok(None) })
    }
    fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async { Ok(HashMap::new()) })
    }
    fn upsert_entries(
        &self,
        _entries: &[(String, Option<String>)],
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn delete_entry(&self, _name: &str) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl PaymentStore for SinglePaymentStore {
    fn list_enabled_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        let out = if self.payment.enable {
            vec![self.payment.clone()]
        } else {
            Vec::new()
        };
        Box::pin(async move { Ok(out) })
    }
    fn find_payment_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        let out = (self.payment.id == id).then(|| self.payment.clone());
        Box::pin(async move { Ok(out) })
    }
    fn find_payment_by_uuid(&self, uuid: &str) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        let out = (self.payment.uuid == uuid).then(|| self.payment.clone());
        Box::pin(async move { Ok(out) })
    }
    fn is_plugin_enabled(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let out = self.plugin_enabled;
        Box::pin(async move { Ok(out) })
    }
}

/// No-op mail fakes for building `AdminOpsService` in PG tests (the order
/// sweep never sends mail).
struct StubMailStore;

impl MailStore for StubMailStore {
    fn get_custom_template(
        &self,
        _template_name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
        Box::pin(async { Ok(None) })
    }
    fn record_mail_log<'a>(
        &'a self,
        _email: &'a str,
        _subject: &'a str,
        _template_name: &'a str,
        _error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

struct StubMailTransport;

impl MailTransport for StubMailTransport {
    fn send_html<'a>(
        &'a self,
        _to_email: &'a str,
        _subject: &'a str,
        _html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn p1_disabled_payment_channel_blocks_new_checkout_and_callbacks() {
    let now = Utc::now();
    let disabled_epay = Payment {
        id: 11,
        uuid: "epay-disabled-01".to_string(),
        payment: "EPay".to_string(),
        name: "Disabled EPay".to_string(),
        icon: None,
        config: Json(json!({
            "url": "https://epay.example.com",
            "pid": "1001",
            "key": "secret_epay_key"
        })),
        notify_domain: None,
        handling_fee_fixed: None,
        handling_fee_percent_bps: None,
        enable: false,
        sort: Some(1),
        created_at: now,
        updated_at: now,
    };

    let store = Arc::new(SinglePaymentStore {
        payment: disabled_epay,
        // No plugin row: R-M8 fail-closed also blocks checkout, but the
        // channel itself is disabled here, so this test still exercises
        // the channel kill-switch (F-07) specifically.
        plugin_enabled: None,
    });
    let settings = SettingService::with_store(store.clone(), std::time::Duration::from_secs(60));
    let svc = PaymentService::new(
        settings,
        PaymentGatewayRegistry::with_default_client().unwrap(),
        store,
    );

    // 1. Disabled channel is hidden from checkout list and rejected for new checkouts
    assert!(svc.list_enabled_methods().await.unwrap().is_empty());
    assert!(svc.require_enabled_payment(11).await.is_err());

    // 2. F-07: a validly signed in-flight callback on a DISABLED channel must
    // now be rejected — disabling the channel is the admin's kill-switch
    // (mirrors upstream `PaymentService::notify`: 'gate is not enable').
    // In-flight orders time out after 2 h; a later callback lands in
    // reconciliation instead of settling.
    let mut query = BTreeMap::new();
    query.insert("money".to_string(), "10.00".to_string());
    query.insert("out_trade_no".to_string(), "ORD-INFLIGHT-1".to_string());
    query.insert("pid".to_string(), "1001".to_string());
    query.insert("trade_no".to_string(), "EPAY-CB-888".to_string());
    query.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
    let sign = md5_hex(format!("{}secret_epay_key", join_raw_sorted(&query)).as_bytes());
    query.insert("sign".to_string(), sign);
    query.insert("sign_type".to_string(), "MD5".to_string());

    let req = NotifyRequest {
        headers: HashMap::new(),
        query,
        form: BTreeMap::new(),
        raw_body: Vec::new(),
    };
    // T4/P1-2: verified callback on disabled channel -> reconciliation, never settles.
    let outcome = svc
        .verify_notify("EPay", "epay-disabled-01", &req)
        .await
        .expect("verified disabled-channel callback is recorded, not dropped");
    assert!(matches!(
        outcome,
        xboard_core::services::payment::PaymentNotifyOutcome::Reconciliation { ref reason, .. }
            if reason == "channel_disabled"
    ));

    // 3. Driver spoofing is still rejected even when disabled
    assert!(
        svc.verify_notify("StripeCheckout", "epay-disabled-01", &req)
            .await
            .is_err()
    );
}

/// WS4 Phase 0: disabling the owning plugin hides the driver from checkout
/// (list + require + pay) while in-flight callbacks still settle.
#[tokio::test]
async fn ws4_disabled_plugin_hides_driver_from_checkout_but_keeps_inflight_settlement() {
    fn enabled_epay(id: i64, uuid: &str) -> Payment {
        let now = Utc::now();
        Payment {
            id,
            uuid: uuid.to_string(),
            payment: "EPay".to_string(),
            name: "EPay".to_string(),
            icon: None,
            config: Json(json!({
                "url": "https://epay.example.com",
                "pid": "1001",
                "key": "secret_epay_key"
            })),
            notify_domain: None,
            handling_fee_fixed: None,
            handling_fee_percent_bps: None,
            enable: true,
            sort: Some(1),
            created_at: now,
            updated_at: now,
        }
    }

    fn service(plugin_enabled: Option<bool>) -> PaymentService {
        let store = Arc::new(SinglePaymentStore::with_plugin(
            enabled_epay(21, "epay-plugin-01"),
            plugin_enabled,
        ));
        let settings =
            SettingService::with_store(store.clone(), std::time::Duration::from_secs(60));
        PaymentService::new(
            settings,
            PaymentGatewayRegistry::with_default_client().unwrap(),
            store,
        )
    }

    // 1. No plugin row (None) = DISABLED for builtins (R-M8 fail-closed):
    // a deleted builtin must stop working, not keep settling while the
    // panel shows it uninstalled.
    let svc = service(None);
    assert!(svc.list_enabled_methods().await.unwrap().is_empty());
    assert!(
        svc.require_enabled_payment(21).await.is_err(),
        "a missing builtin plugin row must block checkout"
    );

    // 2. Plugin explicitly enabled: checkout works.
    let svc = service(Some(true));
    assert_eq!(svc.list_enabled_methods().await.unwrap().len(), 1);
    assert!(svc.require_enabled_payment(21).await.is_ok());

    // 3. Plugin disabled: hidden from the checkout list, rejected for new
    //    checkouts, and `pay` refuses to build a checkout.
    let svc = service(Some(false));
    assert!(svc.list_enabled_methods().await.unwrap().is_empty());
    let err = svc
        .require_enabled_payment(21)
        .await
        .expect_err("disabled plugin must block checkout");
    assert!(
        err.to_string().contains("not available"),
        "unexpected error: {err}"
    );
    let payment = enabled_epay(21, "epay-plugin-01");
    let err = svc
        .pay(&payment, "ORD-WS4-1", 1000, 2, None)
        .await
        .expect_err("disabled plugin must refuse pay()");
    assert!(
        err.to_string().contains("unavailable"),
        "unexpected error: {err}"
    );

    // 4. …but a validly signed in-flight callback still settles: disabling
    //    the plugin is an offering switch, not a settlement kill-switch
    //    (the channel itself is still enabled here).
    let mut query = BTreeMap::new();
    query.insert("money".to_string(), "10.00".to_string());
    query.insert("out_trade_no".to_string(), "ORD-WS4-1".to_string());
    query.insert("pid".to_string(), "1001".to_string());
    query.insert("trade_no".to_string(), "EPAY-CB-999".to_string());
    query.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
    let sign = md5_hex(format!("{}secret_epay_key", join_raw_sorted(&query)).as_bytes());
    query.insert("sign".to_string(), sign);
    query.insert("sign_type".to_string(), "MD5".to_string());
    let req = NotifyRequest {
        headers: HashMap::new(),
        query,
        form: BTreeMap::new(),
        raw_body: Vec::new(),
    };
    let outcome = svc
        .verify_notify("EPay", "epay-plugin-01", &req)
        .await
        .expect("in-flight callback on a disabled plugin still settles");
    assert!(
        matches!(
            outcome,
            xboard_core::services::payment::PaymentNotifyOutcome::Verified { .. }
        ),
        "unexpected outcome: {outcome:?}"
    );
}

/// Audit #5: checkout with no `app_url` and no trusted request Host fails
/// closed instead of falling back to the request Origin or loopback — the
/// gateway must never receive an attacker-steered `notify_url`/`return_url`.
/// A host-derived origin (the panel's own Host) still works.
#[tokio::test]
async fn audit5_pay_fails_closed_without_app_url_and_host_origin() {
    let now = Utc::now();
    let payment = Payment {
        id: 21,
        uuid: "epay-audit5-01".to_string(),
        payment: "EPay".to_string(),
        name: "EPay".to_string(),
        icon: None,
        config: Json(json!({
            "url": "https://epay.example.com",
            "pid": "1001",
            "key": "secret_epay_key"
        })),
        notify_domain: None,
        handling_fee_fixed: None,
        handling_fee_percent_bps: None,
        enable: true,
        sort: Some(1),
        created_at: now,
        updated_at: now,
    };
    // Empty settings: no `app_url`.
    let store = Arc::new(SinglePaymentStore::with_plugin(payment.clone(), Some(true)));
    let settings = SettingService::with_store(store.clone(), std::time::Duration::from_secs(60));
    let svc = PaymentService::new(
        settings,
        PaymentGatewayRegistry::with_default_client().unwrap(),
        store,
    );

    // No app_url and no host origin: fail closed.
    let err = svc
        .pay(&payment, "ORD-AUDIT5-1", 1000, 42, None)
        .await
        .expect_err("checkout without app_url or Host must fail closed");
    // T4: user-facing error is fuzzed; internal config names must
    // not leak (全模糊提示).
    assert!(
        err.to_string().contains("支付暂时不可用") && !err.to_string().contains("app_url"),
        "unexpected error: {err}"
    );

    // Host-derived origin (the panel's own Host): checkout proceeds and the
    // gateway URLs are anchored to it.
    let result = svc
        .pay(
            &payment,
            "ORD-AUDIT5-2",
            1000,
            42,
            Some("https://panel.example.com"),
        )
        .await
        .unwrap();
    let data = result.data.to_string();
    assert!(
        data.contains("panel.example.com"),
        "gateway pay URL should be anchored to the Host origin: {data}"
    );
}

/// R-L17: `get_stripe_public_key` is gated by the channel enable flag and
/// the owning plugin gate — a disabled channel (or a disabled/missing
/// plugin row) must not serve its publishable key, matching `pay` /
/// `list_enabled_methods` / `require_enabled_payment`.
#[tokio::test]
async fn get_stripe_public_key_is_gated_by_channel_and_plugin() {
    fn stripe_payment(id: i64, enabled: bool) -> Payment {
        let now = Utc::now();
        Payment {
            id,
            uuid: format!("stripe-key-{id}"),
            payment: "Stripe".to_string(),
            name: "Stripe".to_string(),
            icon: None,
            config: Json(json!({
                "stripe_pk_live": "pk_live_test123",
                "stripe_sk_live": "sk_live_test456"
            })),
            notify_domain: None,
            handling_fee_fixed: None,
            handling_fee_percent_bps: None,
            enable: enabled,
            sort: Some(1),
            created_at: now,
            updated_at: now,
        }
    }

    fn service(payment: Payment, plugin_enabled: Option<bool>) -> PaymentService {
        let store = Arc::new(SinglePaymentStore::with_plugin(payment, plugin_enabled));
        let settings =
            SettingService::with_store(store.clone(), std::time::Duration::from_secs(60));
        PaymentService::new(
            settings,
            PaymentGatewayRegistry::with_default_client().unwrap(),
            store,
        )
    }

    // 1. No plugin row (missing builtin row) → gated off (R-M8 fail-closed).
    let svc = service(stripe_payment(31, true), None);
    let err = svc
        .get_stripe_public_key(31)
        .await
        .expect_err("a missing plugin row must not serve the key");
    assert!(
        err.to_string().contains("not available"),
        "unexpected error: {err}"
    );

    // 2. Plugin disabled → gated off.
    let svc = service(stripe_payment(31, true), Some(false));
    let err = svc
        .get_stripe_public_key(31)
        .await
        .expect_err("a disabled plugin must not serve the key");
    assert!(
        err.to_string().contains("not available"),
        "unexpected error: {err}"
    );

    // 3. Channel disabled (plugin enabled) → gated off.
    let svc = service(stripe_payment(31, false), Some(true));
    let err = svc
        .get_stripe_public_key(31)
        .await
        .expect_err("a disabled channel must not serve the key");
    assert!(
        err.to_string().contains("not available"),
        "unexpected error: {err}"
    );

    // 4. Enabled channel + enabled plugin → key served.
    let svc = service(stripe_payment(31, true), Some(true));
    assert_eq!(
        svc.get_stripe_public_key(31).await.unwrap(),
        "pk_live_test123"
    );

    // 5. Non-Stripe channel → unchanged "not found" behaviour.
    let mut epay = stripe_payment(32, true);
    epay.payment = "EPay".to_string();
    let svc = service(epay, Some(true));
    let err = svc
        .get_stripe_public_key(32)
        .await
        .expect_err("a non-Stripe channel has no publishable key");
    assert!(
        err.to_string().contains("payment is not found"),
        "unexpected error: {err}"
    );
}

#[test]
fn p1_admin_ticket_detail_dto_serializes_flat_top_level_fields_consumed_by_frontend() {
    let now = Utc::now();
    let user_dto = AdminTicketUserBriefDto {
        id: 2,
        email: "member@example.com".to_string(),
    };

    let dto = AdminTicketDetailDto {
        id: 42,
        user_id: 2,
        subject: "Node connectivity issue".to_string(),
        level: 2,
        status: 0,
        reply_status: 0,
        last_reply_user_id: Some(2),
        user: Some(user_dto),
        created_at: now,
        updated_at: now,
        messages: vec![
            AdminTicketMessageDto {
                id: 1001,
                user_id: 2,
                ticket_id: 42,
                message: "Cannot connect to Tokyo node".to_string(),
                is_me: true,
                is_admin: false,
                images: vec![],
                linked_images: vec![],
                created_at: now,
                updated_at: now,
            },
            AdminTicketMessageDto {
                id: 1002,
                user_id: 1,
                ticket_id: 42,
                message: "Checking node health now".to_string(),
                is_me: false,
                is_admin: true,
                images: vec![],
                linked_images: vec![],
                created_at: now,
                updated_at: now,
            },
        ],
    };

    let val: Value = serde_json::to_value(&dto).expect("serialize AdminTicketDetailDto");
    assert!(
        val.get("ticket").is_none(),
        "ticket detail must serialize flat top-level fields, not nested under `ticket`"
    );
    assert_eq!(val["id"], 42);
    assert_eq!(val["user_id"], 2);
    assert_eq!(val["subject"], "Node connectivity issue");
    assert_eq!(val["status"], 0);
    assert_eq!(val["user"]["email"], "member@example.com");
    assert!(
        val["user"].get("token").is_none(),
        "ticket user brief must not carry subscribe token"
    );
    assert_eq!(val["messages"].as_array().unwrap().len(), 2);
    assert_eq!(val["messages"][0]["is_me"], true);
    assert_eq!(val["messages"][0]["is_admin"], false);
    assert_eq!(val["messages"][1]["is_me"], false);
    assert_eq!(val["messages"][1]["is_admin"], true);
}

#[test]
fn p1_migration_000007_declares_all_required_tables_indexes_and_restrict_fks() {
    let m7 =
        include_str!("../../../migrations/20261201000007_p1_financial_and_integrity_fixes.sql");
    assert!(m7.contains("uq_v2_commission_log_trade_inviter"));
    assert!(m7.contains("CREATE TABLE IF NOT EXISTS v2_payment_reconciliation"));
    assert!(m7.contains("uq_v2_payment_reconciliation_dedup"));
    assert!(m7.contains("CREATE TABLE IF NOT EXISTS v2_order_payment_attempt"));
    assert!(m7.contains("fk_v2_order_payment_id_restrict"));
    assert!(m7.contains("fk_v2_gift_card_usage_code_id_restrict"));
    assert!(m7.contains("fk_v2_gift_card_usage_template_id_restrict"));
    assert!(m7.contains("fk_v2_gift_card_code_template_id_restrict"));
}

// =============================================================================
// Live PostgreSQL Regressions (executed when TEST_DATABASE_URL or DATABASE_URL is set)
// =============================================================================

async fn connect_pg_schema(schema_name: &str) -> Option<sqlx::PgPool> {
    let url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .ok()?;
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect postgres");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema_name} CASCADE; CREATE SCHEMA {schema_name};"
    )))
    .execute(&admin)
    .await
    .expect("recreate schema");
    admin.close().await;

    let s = schema_name.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let schema = s.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {schema}, public; SET application_name TO '{schema}';"
                )))
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect isolated pool");

    for sql in [
        include_str!("../../../migrations/20261201000001_init_schema.sql"),
        include_str!("../../../migrations/20261201000002_security_and_constraints.sql"),
        include_str!("../../../migrations/20261201000003_postgres_only_runtime.sql"),
        include_str!("../../../migrations/20261201000004_hardening_and_indexes.sql"),
        include_str!("../../../migrations/20261201000005_perf_and_multinode.sql"),
        include_str!("../../../migrations/20261201000007_p1_financial_and_integrity_fixes.sql"),
        include_str!("../../../migrations/20261201000008_manual_paid_flag.sql"),
        include_str!("../../../migrations/20261206000001_payment_attempt_currency.sql"),
        include_str!("../../../migrations/20261208000011_plan_force_update.sql"),
        include_str!("../../../migrations/20261228000001_batch3_payment_jobs_traffic.sql"),
    ] {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply migration");
    }

    Some(pool)
}

#[tokio::test]
async fn pg_p1_all_four_database_integrity_scenarios() {
    let Some(pool) = connect_pg_schema("test_p1_financial_integrity").await else {
        return;
    };

    let now: DateTime<Utc> = Utc::now();
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let inviter_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('inviter@example.com', 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let buyer_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, invite_user_id) VALUES ('buyer@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '22222222-2222-4222-8222-222222222222', $1) RETURNING id",
    )
    .bind(inviter_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    let redis = RuntimeRedisCache::disabled();
    let admin_store = PgRedisAdminStore::new(pool.clone(), redis);
    let ops_store = Arc::new(PgRedisAdminOpsStore::new(pool.clone()));
    let order_store = PgOrderStore::new(pool.clone());
    let gift_store = PgGiftCardStore::new(pool.clone());

    // -------------------------------------------------------------------------
    // Scenario 1: Duplicate commission approval + independent payout idempotency
    // -------------------------------------------------------------------------
    let comm_order_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_order (
            invite_user_id, user_id, plan_id, "type", period, trade_no,
            total_amount, status, commission_status, commission_balance
        )
        VALUES ($1, $2, $3, 1, 'monthly', 'PG-COMM-1', 1000, 3, 0, 100)
        RETURNING id
        "#,
    )
    .bind(inviter_id)
    .bind(buyer_id)
    .bind(plan_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    // First approve (0 -> 1) succeeds
    assert!(
        admin_store
            .update_order_commission_status("PG-COMM-1", COMMISSION_STATUS_ISSUING)
            .await
            .unwrap()
    );
    // Settle once -> 100 cents paid
    let paid1 = ops_store
        .settle_single_order_commission_tx(
            comm_order_id,
            &[xboard_core::services::admin_ops::CommissionPayoutEntry {
                inviter_id,
                amount_cents: 100,
            }],
            false,
        )
        .await
        .unwrap();
    assert_eq!(paid1, 100);

    // Replaying exact same approve request (2 -> 1) MUST fail
    assert!(
        admin_store
            .update_order_commission_status("PG-COMM-1", COMMISSION_STATUS_ISSUING)
            .await
            .is_err()
    );

    // Even if DB status were manually tampered back to 1, independent idempotency pays 0!
    sqlx::query("UPDATE v2_order SET commission_status = 1 WHERE id = $1")
        .bind(comm_order_id)
        .execute(&pool)
        .await
        .unwrap();
    let paid2 = ops_store
        .settle_single_order_commission_tx(
            comm_order_id,
            &[xboard_core::services::admin_ops::CommissionPayoutEntry {
                inviter_id,
                amount_cents: 100,
            }],
            false,
        )
        .await
        .unwrap();
    assert_eq!(paid2, 0);

    let inviter_comm: i64 =
        sqlx::query_scalar("SELECT commission_balance FROM v2_user WHERE id = $1")
            .bind(inviter_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let log_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_commission_log WHERE trade_no = 'PG-COMM-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(inviter_comm, 100);
    assert_eq!(log_count, 1);

    // -------------------------------------------------------------------------
    // Scenario 2 & 3: Re-checkout channel snapshot, cancelled late payment, FK restrict on drop_payment
    // -------------------------------------------------------------------------
    let pay_a: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-a-01', 'EPay', 'EPay A', '{}'::jsonb, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let pay_b: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, handling_fee_fixed, enable) VALUES ('pay-b-02', 'EPay', 'EPay B', '{}'::jsonb, 50, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Order 1: checkout on A (1000), switch to B (1050), then settle via A's original 1000 snapshot!
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-SWITCH-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();

    assert!(matches!(
        order_store
            .prepare_checkout_tx(
                buyer_id,
                "PG-SWITCH-1".into(),
                Some(pay_a.clone()),
                Some("CNY".to_string())
            )
            .await
            .unwrap(),
        CheckoutPrepareResult::RequiresGateway {
            payable_total_amount: 1000,
            ..
        }
    ));
    assert!(matches!(
        order_store
            .prepare_checkout_tx(
                buyer_id,
                "PG-SWITCH-1".into(),
                Some(pay_b.clone()),
                Some("CNY".to_string())
            )
            .await
            .unwrap(),
        CheckoutPrepareResult::RequiresGateway {
            payable_total_amount: 1050,
            ..
        }
    ));

    let settled = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "CB-SWITCH-A".into(),
            Some(1000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));

    // Deleting referenced payment channel A MUST be rejected (app guard + FK RESTRICT)
    assert!(admin_store.drop_payment(pay_a.id).await.is_err());

    // Order 2: checkout on A, cancel order, then late verified payment arrives -> LatePaymentRecorded
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-LATE-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-LATE-1".into(),
            Some(pay_a.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();
    assert!(
        order_store
            .cancel_order_tx("PG-LATE-1".into(), Some(buyer_id))
            .await
            .unwrap()
    );

    let late = order_store
        .mark_paid_and_open_tx(
            "PG-LATE-1".into(),
            "CB-LATE-A".into(),
            Some(1000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        late,
        PaidOutcome::LatePaymentRecorded {
            paid_amount_cents: 1000,
            ..
        }
    ));
    let recon_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-LATE-1' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recon_count, 1);

    // R2-L1 / R3-L7: a second late callback with an EMPTY callback_no
    // and a different amount must leave its own row (the synthetic key
    // carries the amount). NOTE which branch these actually take: the
    // attempt-amount gate runs BEFORE the cancelled-order branch, and
    // the only checkout attempt for this order is payable 1000, so a
    // 1500/2000 callback is an amount mismatch, NOT a late payment —
    // `AmountMismatchRecorded` with the mismatch key. The DO UPDATE
    // refresh is still exercised: the 2000 repeat reuses the
    // `CB-LATE-A` key of the first late row and refreshes it in place
    // (same row id, amount 1000 -> 2000, reason becomes
    // `amount_mismatch`) instead of inserting a second row. A
    // different-amount repeat can never reach the late branch itself:
    // with one attempt per (order, channel) the payable is constant,
    // so only the mismatch path (same key, same DO UPDATE shape) can
    // refresh the row — the old test asserted `LatePaymentRecorded`
    // here, which fails on real Postgres.
    let late_row_id: i64 = sqlx::query_scalar(
        "SELECT id FROM v2_payment_reconciliation WHERE trade_no = 'PG-LATE-1' AND callback_no = 'CB-LATE-A'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let late_empty_cb = order_store
        .mark_paid_and_open_tx(
            "PG-LATE-1".into(),
            "".into(),
            Some(1500),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        late_empty_cb,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 1500,
            expected_amount_cents: 1000,
            ..
        }
    ));
    let late_repeat_cb = order_store
        .mark_paid_and_open_tx(
            "PG-LATE-1".into(),
            "CB-LATE-A".into(),
            Some(2000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        late_repeat_cb,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 2000,
            expected_amount_cents: 1000,
            ..
        }
    ));
    let recon_amounts: Vec<i64> = sqlx::query_scalar(
        "SELECT paid_amount FROM v2_payment_reconciliation WHERE trade_no = 'PG-LATE-1' AND status = 'pending_refund' ORDER BY paid_amount",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(recon_amounts, vec![1500, 2000]);
    // DO UPDATE refresh: the repeat updated the SAME row (same id),
    // not a new one — and the row count stays 2.
    let late_row_after: (i64, i64, String) = sqlx::query_as(
        "SELECT id, paid_amount, reason FROM v2_payment_reconciliation WHERE trade_no = 'PG-LATE-1' AND callback_no = 'CB-LATE-A'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        late_row_after.0, late_row_id,
        "repeat callback must refresh the same reconciliation row, not insert a new one"
    );
    assert_eq!(late_row_after.1, 2000);
    assert_eq!(late_row_after.2, "amount_mismatch");
    let recon_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-LATE-1' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recon_count, 2);

    // R3-L7 (dup branch): PG-SWITCH-1 settled via pay_a (payable
    // 1000). A second verified payment via pay_b — whose own checkout
    // attempt is payable 1050 (handling 50) — reaches the
    // duplicate-payment branch and records exactly one row.
    let dup_first = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "CB-DUP-A".into(),
            Some(1050),
            Some(pay_b.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    let dup_id = match dup_first {
        PaidOutcome::LatePaymentRecorded {
            reconciliation_id,
            paid_amount_cents: 1050,
            reason,
            ..
        } => {
            assert_eq!(reason, "duplicate_payment_after_complete");
            reconciliation_id
        }
        other => panic!("expected dup LatePaymentRecorded, got {other:?}"),
    };
    // Same-amount repeat: the dup branch's own DO UPDATE refreshes the
    // same row (idempotent — same reconciliation id, still one row).
    let dup_repeat_same = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "CB-DUP-A".into(),
            Some(1050),
            Some(pay_b.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            dup_repeat_same,
            PaidOutcome::LatePaymentRecorded {
                reconciliation_id,
                ..
            } if reconciliation_id == dup_id
        ),
        "same-amount dup repeat must return the same reconciliation id, got {dup_repeat_same:?}"
    );
    // Different-amount repeat: the mismatch gate fires first (pay_b's
    // attempt is payable 1050), but the key is the same `CB-DUP-A`, so
    // the mismatch upsert refreshes the SAME dup row in place.
    let dup_repeat_diff = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "CB-DUP-A".into(),
            Some(2000),
            Some(pay_b.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        dup_repeat_diff,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 2000,
            expected_amount_cents: 1050,
            ..
        }
    ));
    let dup_row_after: (i64, i64, String) = sqlx::query_as(
        "SELECT id, paid_amount, reason FROM v2_payment_reconciliation WHERE trade_no = 'PG-SWITCH-1' AND callback_no = 'CB-DUP-A'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dup_row_after.0, dup_id,
        "different-amount dup repeat must refresh the same row, not insert a new one"
    );
    assert_eq!(dup_row_after.1, 2000);
    assert_eq!(dup_row_after.2, "amount_mismatch");
    let dup_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-SWITCH-1' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dup_count, 1);

    // I2-L6 (carried R3-L7): the dup branch's two remaining shapes.
    // (a) Empty callback_no takes the synthetic
    // `dup-{vpid}-{order_id}-{paid_cents}` key — a separate row, not
    // a refresh of the CB-DUP-A row. (b) A second distinct verified
    // payment — here the settled channel pay_a with a different
    // callback_no, so `verified_payment_id` differs from the first
    // dup row's pay_b — also lands in its own row: the conflict key
    // is (order_id, payment_id, callback_no).
    let dup_empty = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "".into(),
            Some(1050),
            Some(pay_b.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    let dup_empty_id = match dup_empty {
        PaidOutcome::LatePaymentRecorded {
            reconciliation_id,
            paid_amount_cents: 1050,
            reason,
            ..
        } => {
            assert_eq!(reason, "duplicate_payment_after_complete");
            reconciliation_id
        }
        other => {
            panic!("expected dup LatePaymentRecorded for empty callback_no, got {other:?}")
        }
    };
    assert_ne!(
        dup_empty_id, dup_id,
        "empty callback_no must land in its own row, not refresh CB-DUP-A"
    );
    let dup_empty_row: (String, i64, String) = sqlx::query_as(
        "SELECT callback_no, paid_amount, reason FROM v2_payment_reconciliation WHERE id = $1",
    )
    .bind(dup_empty_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        dup_empty_row.0.starts_with("dup-"),
        "empty callback_no must use the synthetic dup- key, got {}",
        dup_empty_row.0
    );
    assert_eq!(dup_empty_row.1, 1050);
    assert_eq!(dup_empty_row.2, "duplicate_payment_after_complete");

    let dup_second_channel = order_store
        .mark_paid_and_open_tx(
            "PG-SWITCH-1".into(),
            "CB-DUP-A2".into(),
            Some(1000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    let dup_second_id = match dup_second_channel {
        PaidOutcome::LatePaymentRecorded {
            reconciliation_id,
            paid_amount_cents: 1000,
            reason,
            ..
        } => {
            assert_eq!(reason, "duplicate_payment_after_complete");
            reconciliation_id
        }
        other => {
            panic!("expected dup LatePaymentRecorded for a second channel, got {other:?}")
        }
    };
    assert_ne!(dup_second_id, dup_id);
    assert_ne!(dup_second_id, dup_empty_id);
    let dup_count_after: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-SWITCH-1' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dup_count_after, 3,
        "three distinct dup payments must be three rows"
    );

    // -------------------------------------------------------------------------
    // Scenario 3b (WS1b B-L-1): settlement currency must match the checkout snapshot.
    // -------------------------------------------------------------------------
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-CUR-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-CUR-1".into(),
            Some(pay_a.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();
    // The attempt snapshot must carry the checkout currency.
    let snapshot_currency: Option<String> = sqlx::query_scalar(
        "SELECT currency FROM v2_order_payment_attempt WHERE trade_no = 'PG-CUR-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(snapshot_currency.as_deref(), Some("CNY"));

    // A verified callback in another currency (same numeric amount) must NOT settle.
    // Audit pass 2 H-1: it is recorded durably instead of erroring with no trace.
    let cur_mismatch = order_store
        .mark_paid_and_open_tx(
            "PG-CUR-1".into(),
            "CB-CUR-USD".into(),
            Some(1000),
            Some(pay_a.id),
            Some("USD".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        cur_mismatch,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 1000,
            expected_amount_cents: 1000,
            ..
        }
    ));
    let cur_recon: (String, i64) = sqlx::query_as(
        "SELECT reason, paid_amount FROM v2_payment_reconciliation WHERE trade_no = 'PG-CUR-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(cur_recon.0, "currency_mismatch");
    assert_eq!(cur_recon.1, 1000);
    // The order is still pending after the rejected callback.
    let cur_status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'PG-CUR-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cur_status, Order::STATUS_PENDING);

    // The same callback in the snapshot currency settles normally.
    let cur_settled = order_store
        .mark_paid_and_open_tx(
            "PG-CUR-1".into(),
            "CB-CUR-CNY".into(),
            Some(1000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(cur_settled, PaidOutcome::Opened { .. }));

    // -------------------------------------------------------------------------
    // Scenario 3c (audit pass 2 H-1 / pass 3 P-5): amount-mismatched callbacks
    // are recorded durably (under-pay AND over-pay, snapshot path).
    // -------------------------------------------------------------------------
    for (trade_no, paid) in [("PG-AMT-UNDER", 900), ("PG-AMT-OVER", 1100)] {
        sqlx::query(
            r#"
            INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
            VALUES ($1, $2, 1, 'monthly', $3, 1000, 0)
            "#,
        )
        .bind(buyer_id)
        .bind(plan_id)
        .bind(trade_no)
        .execute(&pool)
        .await
        .unwrap();
        order_store
            .prepare_checkout_tx(
                buyer_id,
                trade_no.into(),
                Some(pay_a.clone()),
                Some("CNY".to_string()),
            )
            .await
            .unwrap();
        let mismatched = order_store
            .mark_paid_and_open_tx(
                trade_no.into(),
                format!("CB-{trade_no}"),
                Some(paid),
                Some(pay_a.id),
                Some("CNY".to_string()),
                None,
                OrderPolicyConfig::default(),
                now,
            )
            .await
            .unwrap();
        assert!(matches!(
            mismatched,
            PaidOutcome::AmountMismatchRecorded {
                paid_amount_cents,
                expected_amount_cents: 1000,
                ..
            } if paid_amount_cents == paid
        ));
        let status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = $1")
            .bind(trade_no)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, Order::STATUS_PENDING);
    }
    let amt_recon: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE reason = 'amount_mismatch' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(amt_recon, 2);

    // -------------------------------------------------------------------------
    // Scenario 3d: fallback paths unify on exact equality (P-5) — over-pay
    // with no attempt snapshot, and under-pay with no verified channel.
    // -------------------------------------------------------------------------
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-AMT-NOSNAP', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-AMT-NOSNAP".into(),
            Some(pay_a.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();
    // Delete the snapshot to force the pre-migration fallback path.
    sqlx::query("DELETE FROM v2_order_payment_attempt WHERE trade_no = 'PG-AMT-NOSNAP'")
        .execute(&pool)
        .await
        .unwrap();
    let nosnap = order_store
        .mark_paid_and_open_tx(
            "PG-AMT-NOSNAP".into(),
            "CB-NOSNAP-OVER".into(),
            Some(1500),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        nosnap,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 1500,
            expected_amount_cents: 1000,
            ..
        }
    ));
    // No verified channel: under-pay against the bound channel is recorded.
    let noverified = order_store
        .mark_paid_and_open_tx(
            "PG-AMT-NOSNAP".into(),
            "CB-NOVERIFIED-UNDER".into(),
            Some(500),
            None,
            None,
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        noverified,
        PaidOutcome::AmountMismatchRecorded {
            paid_amount_cents: 500,
            expected_amount_cents: 1000,
            ..
        }
    ));

    // -------------------------------------------------------------------------
    // Scenario 4: Gift card concurrent redemption vs delete_gift_code preserves usage ledger
    // -------------------------------------------------------------------------
    let tpl_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_gift_card_template (name, \"type\", rewards, admin_id) VALUES ('Bal 100', 1, '{\"balance\":100}'::jsonb, 1) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let code_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_gift_card_code (template_id, code, status, max_usage) VALUES ($1, 'GC-CONC-0001', 0, 1) RETURNING id",
    )
    .bind(tpl_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    let (redeem_res, delete_res) = tokio::join!(
        gift_store.redeem_tx(buyer_id, "GC-CONC-0001".into(), None, None, 1, now),
        admin_store.delete_gift_code(code_id),
    );
    let user_balance: i64 = sqlx::query_scalar("SELECT balance FROM v2_user WHERE id = $1")
        .bind(buyer_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let usage_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE code_id = $1")
            .bind(code_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    // Either redeem won (balance +100, usage_count == 1, delete failed) OR delete won (balance 0, usage_count == 0, redeem failed).
    // In NO interleaving may balance increase while usage_count is 0!
    if redeem_res.is_ok() {
        assert!(
            delete_res.is_err(),
            "delete must fail once gift code is redeemed"
        );
        assert_eq!(user_balance, 100);
        assert_eq!(usage_count, 1);
        // Even raw SQL DELETE is blocked by ON DELETE RESTRICT FK!
        assert!(
            sqlx::query("DELETE FROM v2_gift_card_code WHERE id = $1")
                .bind(code_id)
                .execute(&pool)
                .await
                .is_err()
        );
    } else {
        assert!(delete_res.is_ok());
        assert_eq!(user_balance, 0);
        assert_eq!(usage_count, 0);
    }
}

/// Shared setup for the AR/AS/AT PG settlement tests: isolated
/// schema, one group/plan/payment, a buyer and a second user.
/// Returns (pool, order_store, plan_id, buyer_id, other_id,
/// payment). Like every PG test in this file it returns `None`
/// (vacuous pass) without TEST_DATABASE_URL.
async fn ar_at_pg_setup(
    schema: &str,
) -> Option<(sqlx::PgPool, PgOrderStore, i64, i64, i64, Payment)> {
    let pool = connect_pg_schema(schema).await?;
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let buyer_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('buyer@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '22222222-2222-4222-8222-222222222222') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let other_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('other@example.com', 'h', 'cccccccccccccccccccccccccccccccc', '33333333-3333-4333-8333-333333333333') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let pay: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-ar-at-01', 'EPay', 'EPay AR/AT', '{}'::jsonb, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let order_store = PgOrderStore::new(pool.clone());
    Some((pool, order_store, plan_id, buyer_id, other_id, pay))
}

/// F-AT-1 (PG level): a settlement callback whose stamped user id
/// is not the order owner must not credit. F-AT-4: it records a
/// durable `user_mismatch` reconciliation row and acks (the outcome
/// is `AmountMismatchRecorded`, not an error) — the gateway stops
/// retrying a callback that can never settle. The order stays
/// PENDING and remains settleable by the real owner.
#[tokio::test]
async fn pg_ar_at_user_mismatch_records_reconciliation_and_acks() {
    let Some((pool, order_store, plan_id, buyer_id, other_id, pay)) =
        ar_at_pg_setup("test_ar_at_user_mismatch").await
    else {
        return;
    };
    let now: DateTime<Utc> = Utc::now();
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-USER-MM', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-USER-MM".into(),
            Some(pay.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();

    let mismatched = order_store
        .mark_paid_and_open_tx(
            "PG-USER-MM".into(),
            "CB-USER-MM".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            Some(other_id),
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(
        mismatched,
        PaidOutcome::AmountMismatchRecorded { ref reason, .. }
            if reason.as_str() == "user_mismatch"
    ));
    let recon: (String, String, i64) = sqlx::query_as(
        "SELECT reason, notes, paid_amount FROM v2_payment_reconciliation WHERE trade_no = 'PG-USER-MM'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recon.0, "user_mismatch");
    assert!(
        recon.1.contains(&format!("expected_user_id={buyer_id}")),
        "notes must name the expected owner: {}",
        recon.1
    );
    assert!(
        recon.1.contains(&format!("callback_user_id={other_id}")),
        "notes must name the callback user: {}",
        recon.1
    );
    assert_eq!(recon.2, 1000);
    let status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'PG-USER-MM'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, Order::STATUS_PENDING);
    // No credit: the buyer still has no plan.
    let buyer_plan: Option<i64> = sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
        .bind(buyer_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(buyer_plan, None);

    // The same payment from the real owner still settles.
    let settled = order_store
        .mark_paid_and_open_tx(
            "PG-USER-MM".into(),
            "CB-USER-MM".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            Some(buyer_id),
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));
}

/// F-AT-2 / AU-L2 (PG level): a `trade_no` callback_no is the same
/// payment in either direction. A session event without
/// `payment_intent` settles with `callback_no = trade_no` (AO-L2
/// fallback); the later PI event (callback_no = the PI id) must be
/// an idempotent ack — not a spurious
/// `duplicate_payment_after_complete` row + 409 loop — and, per the
/// decided AU-L2 option 2, writes exactly one
/// `possible_duplicate_after_fallback` reconciliation row
/// (`pending_refund`) for operator review, with BH-L1 alert metadata
/// populated only on that first insert. The reverse direction
/// (PI settles first, then the session event) writes no row.
#[tokio::test]
async fn pg_ar_at_trade_no_callback_is_same_payment() {
    let Some((pool, order_store, plan_id, buyer_id, _other_id, pay)) =
        ar_at_pg_setup("test_ar_at_trade_no_same_payment").await
    else {
        return;
    };
    let now: DateTime<Utc> = Utc::now();
    // Direction 1: session-without-PI settles first (callback_no =
    // trade_no), then the PI event arrives.
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-TN-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-TN-1".into(),
            Some(pay.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();
    let settled = order_store
        .mark_paid_and_open_tx(
            "PG-TN-1".into(),
            "PG-TN-1".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));
    let pi_after = order_store
        .mark_paid_and_open_tx(
            "PG-TN-1".into(),
            "pi_3TN1".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    match pi_after {
        PaidOutcome::AlreadyProcessed {
            fallback_duplicate_alert,
            ..
        } => {
            let alert = fallback_duplicate_alert
                .expect("first AU-L2 fallback row must carry BH-L1 alert metadata");
            assert_eq!(alert.trade_no, "PG-TN-1");
            assert_eq!(alert.callback_no, "pi_3TN1");
            assert_eq!(alert.paid_amount_cents, 1000);
            assert_eq!(alert.expected_amount_cents, 1000);
        }
        other => panic!("expected AlreadyProcessed, got {other:?}"),
    }
    let recon_rows: Vec<(String, String, String, i64)> = sqlx::query_as(
        "SELECT reason, status, callback_no, paid_amount \
         FROM v2_payment_reconciliation WHERE trade_no = 'PG-TN-1'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        recon_rows,
        vec![(
            "possible_duplicate_after_fallback".to_string(),
            "pending_refund".to_string(),
            "pi_3TN1".to_string(),
            1000,
        )],
        "exactly one AU-L2 fallback row, no duplicate_payment_after_complete row"
    );

    // PI-event retry: still an idempotent ack, still exactly one
    // row (upsert refresh), and no second BH-L1 alert.
    let pi_retry = order_store
        .mark_paid_and_open_tx(
            "PG-TN-1".into(),
            "pi_3TN1".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    match pi_retry {
        PaidOutcome::AlreadyProcessed {
            fallback_duplicate_alert,
            ..
        } => assert!(
            fallback_duplicate_alert.is_none(),
            "PI-event retry refreshes the row and must not re-alert"
        ),
        other => panic!("expected AlreadyProcessed, got {other:?}"),
    }
    let dup_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-TN-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dup_rows, 1, "PI-event retry must not add a second row");

    // Direction 2: PI settles first, then the session-without-PI event.
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-TN-2', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-TN-2".into(),
            Some(pay.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();
    let settled = order_store
        .mark_paid_and_open_tx(
            "PG-TN-2".into(),
            "pi_3TN2".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));
    let session_after = order_store
        .mark_paid_and_open_tx(
            "PG-TN-2".into(),
            "PG-TN-2".into(),
            Some(1000),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    match session_after {
        PaidOutcome::AlreadyProcessed {
            fallback_duplicate_alert,
            ..
        } => assert!(
            fallback_duplicate_alert.is_none(),
            "reverse direction writes no row and must not alert"
        ),
        other => panic!("expected AlreadyProcessed, got {other:?}"),
    }
    let dup_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-TN-2'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        dup_rows, 0,
        "no spurious duplicate_payment_after_complete row"
    );
}

/// F-AT-8 (PG level): N concurrent identical settlements of the
/// same order must credit exactly once — the `FOR UPDATE` +
/// conditional-`UPDATE` + `rows_affected == 1` mechanism. NOTE:
/// this test is vacuous without TEST_DATABASE_URL (it returns
/// early like all PG tests in this file); run it against a live
/// database to execute the assertions.
#[tokio::test]
async fn pg_ar_at_concurrent_duplicate_settlements_credit_once() {
    let Some((pool, order_store, plan_id, buyer_id, _other_id, pay)) =
        ar_at_pg_setup("test_ar_at_concurrent_settle").await
    else {
        return;
    };
    let now: DateTime<Utc> = Utc::now();
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-CONC-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();
    order_store
        .prepare_checkout_tx(
            buyer_id,
            "PG-CONC-1".into(),
            Some(pay.clone()),
            Some("CNY".to_string()),
        )
        .await
        .unwrap();

    let store = Arc::new(order_store);
    let mut handles = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        let pay_id = pay.id;
        handles.push(tokio::spawn(async move {
            store
                .mark_paid_and_open_tx(
                    "PG-CONC-1".into(),
                    "pi_3CONC".into(),
                    Some(1000),
                    Some(pay_id),
                    Some("CNY".to_string()),
                    None,
                    OrderPolicyConfig::default(),
                    now,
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
    let status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'PG-CONC-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, Order::STATUS_COMPLETED);
    let recon_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE trade_no = 'PG-CONC-1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recon_rows, 0);
    let buyer_plan: Option<i64> = sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
        .bind(buyer_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(buyer_plan, Some(plan_id));
}

/// M05 (PostgreSQL-backed; skipped without TEST_DATABASE_URL; supersedes
/// L-3): settlement recognises ANY unexpired checkout attempt by exact
/// amount. Two checkouts on the SAME channel with a fee change in between
/// leave attempts [1050 (latest), 1000]; an over-paid callback (1100) is
/// rejected, the older 1000 attempt settles (user paid on the old page),
/// and a second distinct payment afterwards is duplicate/pending-refund —
/// the order opens exactly once.
#[tokio::test]
async fn pg_m05_settlement_matches_any_unexpired_attempt_exact() {
    let Some(pool) = connect_pg_schema("test_p1_l3_settlement").await else {
        return;
    };

    let now: DateTime<Utc> = Utc::now();
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let buyer_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('buyer@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '22222222-2222-4222-8222-222222222222') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut pay_a: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-l3-01', 'EPay', 'EPay L3', '{}'::jsonb, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let order_store = PgOrderStore::new(pool.clone());

    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'PG-L3-1', 1000, 0)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .execute(&pool)
    .await
    .unwrap();

    // First checkout on A: payable 1000 (no handling fee).
    assert!(matches!(
        order_store
            .prepare_checkout_tx(
                buyer_id,
                "PG-L3-1".into(),
                Some(pay_a.clone()),
                Some("CNY".to_string())
            )
            .await
            .unwrap(),
        CheckoutPrepareResult::RequiresGateway {
            payable_total_amount: 1000,
            ..
        }
    ));
    // Fee change, then a second checkout on the SAME channel: payable 1050.
    pay_a.handling_fee_fixed = Some(50);
    assert!(matches!(
        order_store
            .prepare_checkout_tx(
                buyer_id,
                "PG-L3-1".into(),
                Some(pay_a.clone()),
                Some("CNY".to_string())
            )
            .await
            .unwrap(),
        CheckoutPrepareResult::RequiresGateway {
            payable_total_amount: 1050,
            ..
        }
    ));
    // The attempt snapshots are newest-first [1050, 1000].
    let payables: Vec<i64> = sqlx::query_scalar(
        "SELECT payable_amount FROM v2_order_payment_attempt WHERE trade_no = 'PG-L3-1' ORDER BY created_at DESC, id DESC",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(payables, vec![1050, 1000]);

    // Over-paid callback (1100): the old `>=` fallback would have settled
    // this against the 1050 attempt. It must be rejected now.
    let over_err = order_store
        .mark_paid_and_open_tx(
            "PG-L3-1".into(),
            "CB-L3-OVER".into(),
            Some(1100),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .expect_err("over-paid callback must be rejected");
    assert!(
        over_err.to_string().contains("amount mismatch"),
        "unexpected error: {over_err}"
    );
    // The order is still pending after the rejected over-paid callback.
    let status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'PG-L3-1'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, Order::STATUS_PENDING);

    // M05: callback for the older (still unexpired) 1000 attempt settles.
    let settled = order_store
        .mark_paid_and_open_tx(
            "PG-L3-1".into(),
            "CB-L3-OLD".into(),
            Some(1000),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));

    // A second distinct payment (latest attempt amount) must NOT open
    // again; it is recorded as duplicate pending-refund.
    let dup = order_store
        .mark_paid_and_open_tx(
            "PG-L3-1".into(),
            "CB-L3-OK".into(),
            Some(1050),
            Some(pay_a.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(
        !matches!(dup, PaidOutcome::Opened { .. }),
        "duplicate payment must not open twice: {dup:?}"
    );
    let dup_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation \
         WHERE trade_no = 'PG-L3-1' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(dup_rows >= 1, "duplicate payment must be pending-refund");
}

/// WS4 Phase 0 (PostgreSQL-backed; skipped without TEST_DATABASE_URL):
/// the Phase 0 migration adds the manifest columns + seeds the 8 builtins,
/// and the PG stores round-trip the new columns (upsert preserves config
/// and `is_enabled` on version bump; enable/disable flips the gate the
/// payment + telegram services read).
///
/// UNVERIFIED in the sandbox (no Postgres here); run with
/// `TEST_DATABASE_URL=postgres://... cargo test -p xboard-core --test p1_regressions ws4_pg_plugins`.
#[tokio::test]
async fn ws4_pg_plugins_migration_and_store_roundtrip() {
    use xboard_core::plugins::PluginRegistry;
    use xboard_core::services::admin::store::PluginUpsert;
    use xboard_core::services::payment::PgPaymentStore;
    use xboard_core::services::telegram::{PgTelegramStore, TelegramStore};

    let Some(pool) = connect_pg_schema("test_ws4_plugins").await else {
        return;
    };

    // Apply the Phase 0 migration on top of the base schema.
    sqlx::raw_sql(include_str!(
        "../../../migrations/20261206000002_plugin_phase0.sql"
    ))
    .execute(&pool)
    .await
    .expect("apply WS4 Phase 0 migration");

    // 1. Seeded rows: all 8 builtins installed + enabled + protected.
    let seeded: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugins WHERE source = 'builtin' AND is_enabled AND is_protected",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seeded, 8, "migration must seed all 8 builtin plugins");
    let codes: Vec<String> = sqlx::query_scalar("SELECT code FROM v2_plugins ORDER BY code")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        codes,
        [
            "alipay_f2f",
            "btcpay",
            "coinbase",
            "coinpayments",
            "epay",
            "mgate",
            "stripe",
            "telegram",
        ]
    );

    let redis = RuntimeRedisCache::disabled();
    let admin_store = PgRedisAdminStore::new(pool.clone(), redis);
    let payment_store = PgPaymentStore::new(pool.clone());
    let telegram_store = PgTelegramStore::new(pool.clone());

    // 2. Gates read the seeded state: enabled.
    assert_eq!(
        payment_store.is_plugin_enabled("stripe").await.unwrap(),
        Some(true)
    );
    assert_eq!(
        telegram_store.is_plugin_enabled("telegram").await.unwrap(),
        Some(true)
    );
    assert_eq!(payment_store.is_plugin_enabled("nope").await.unwrap(), None);

    // 3. Disable via the admin store; both gates flip.
    assert!(
        admin_store
            .set_plugin_enabled("stripe", false)
            .await
            .unwrap()
    );
    assert_eq!(
        payment_store.is_plugin_enabled("stripe").await.unwrap(),
        Some(false)
    );
    assert!(
        admin_store
            .set_plugin_enabled("stripe", true)
            .await
            .unwrap()
    );

    // 4. Upsert with a newer version preserves the stored config +
    //    `is_enabled` (the upgrade path) and refreshes metadata.
    let spec = PluginRegistry::find("stripe").unwrap().manifest();
    // Give the seeded row a config first, then upgrade past it.
    assert!(
        admin_store
            .update_plugin_config("stripe", json!({ "currency": "CNY" }))
            .await
            .unwrap()
    );
    admin_store
        .upsert_plugin(PluginUpsert {
            code: spec.code,
            name: spec.name,
            plugin_type: spec.plugin_type,
            version: "9.9.9",
            description: spec.description,
            author: spec.author,
            is_protected: spec.is_protected,
            source: "builtin",
            config: json!({ "currency": "USD" }),
        })
        .await
        .unwrap();
    let row = admin_store
        .find_plugin("stripe")
        .await
        .unwrap()
        .expect("stripe row");
    assert_eq!(row.version, "9.9.9");
    assert_eq!(row.description.as_deref(), Some(spec.description));
    assert_eq!(row.author.as_deref(), Some(spec.author));
    assert!(row.is_protected);
    assert_eq!(row.source, "builtin");
    assert!(row.is_enabled, "upsert must not re-enable/disable");
    assert_eq!(
        row.config.as_ref().map(|j| j.0.clone()),
        Some(json!({ "currency": "CNY" })),
        "upsert must preserve the stored config, not overwrite it"
    );

    // Config update round-trips through the store.
    assert!(
        admin_store
            .update_plugin_config("stripe", json!({ "currency": "USD" }))
            .await
            .unwrap()
    );
    let row = admin_store.find_plugin("stripe").await.unwrap().unwrap();
    assert_eq!(
        row.config.as_ref().map(|j| j.0.clone()),
        Some(json!({ "currency": "USD" }))
    );

    // 5. Delete removes the row; the gate then reports "no row".
    assert!(admin_store.delete_plugin("stripe").await.unwrap());
    assert!(admin_store.find_plugin("stripe").await.unwrap().is_none());
    assert_eq!(
        payment_store.is_plugin_enabled("stripe").await.unwrap(),
        None
    );
}

/// Audit pass 2 M-1 / pass 3 P-3: paid orders stuck in PROCESSING are
/// dead-lettered to `v2_payment_reconciliation` after 6h of failed opens
/// (once — repeat sweeps do not duplicate the row), younger stuck orders
/// keep retrying without a row, and a PROCESSING order gets a cancel+refund
/// exit via `AdminOpsService::cancel`.
#[tokio::test]
async fn pg_processing_deadletter_and_cancel_exit() {
    let Some(pool) = connect_pg_schema("test_p1_processing_deadletter").await else {
        return;
    };
    let now = Utc::now();

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let buyer_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('buyer-dl@example.com', 'h', 'cccccccccccccccccccccccccccccccc', '33333333-3333-4333-8333-333333333333') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let pay_a: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-dl-01', 'EPay', 'EPay A', '{}'::jsonb, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let coupon_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_coupon (code, name, \"type\", value, limit_use, started_at, ended_at) VALUES ('DL-COUPON', 'DL', 1, 100, 0, NOW() - INTERVAL '1 day', NOW() + INTERVAL '1 day') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Two PROCESSING orders whose plan does not exist, so `open` fails with
    // "订阅不存在": one 7h old (past the M04 30min dead-letter age), one
    // 10min old (still inside the retry window).
    for (trade_no, age_minutes) in [("PG-DL-OLD", 420), ("PG-DL-YOUNG", 10)] {
        let paid_at = now - Duration::minutes(age_minutes);
        sqlx::query(
            r#"
            INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status, payment_id, paid_at, created_at)
            VALUES ($1, 999999, 1, 'monthly', $2, 1000, 1, $3, $4, $4)
            "#,
        )
        .bind(buyer_id)
        .bind(trade_no)
        .bind(pay_a.id)
        .bind(paid_at)
        .execute(&pool)
        .await
        .unwrap();
    }
    // A cancellable PROCESSING order: real plan, balance paid, coupon used.
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, coupon_id, "type", period, trade_no, total_amount, balance_amount, status, payment_id, callback_no, paid_at, created_at)
        VALUES ($1, $2, $3, 1, 'monthly', 'PG-DL-CANCEL', 1000, 500, 1, $4, 'CB-DL-CANCEL', $5, $5)
        "#,
    )
    .bind(buyer_id)
    .bind(plan_id)
    .bind(coupon_id)
    .bind(pay_a.id)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    let ops_store = Arc::new(PgRedisAdminOpsStore::new(pool.clone()));
    let settings_store = Arc::new(SinglePaymentStore::with_plugin(pay_a.clone(), Some(true)));
    let settings = SettingService::with_store(settings_store, std::time::Duration::from_secs(60));
    let mail = MailService::new(Arc::new(StubMailStore), Arc::new(StubMailTransport));
    let traffic_reset = TrafficResetService::from_pg_redis(
        pool.clone(),
        RuntimeRedisCache::disabled(),
        settings.clone(),
    );
    let admin_ops = AdminOpsService::new(ops_store.clone(), settings, mail, traffic_reset);

    // No bound payment channel: nothing durable can be recorded.
    let mut no_pay_order = sample_order(Order::STATUS_PROCESSING, 0, 0);
    no_pay_order.payment_id = None;
    assert!(
        ops_store
            .record_processing_open_failure(&no_pay_order, "boom")
            .await
            .unwrap()
            .is_none()
    );

    // First sweep: both broken opens error, only the past-30min one dead-letters.
    let report = admin_ops
        .process_pending_and_processing_orders(now)
        .await
        .unwrap();
    assert_eq!(report.opened_processing, 0);
    assert_eq!(report.errors, 2);
    assert_eq!(report.dead_lettered_processing, 1);
    let dl_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE reason = 'open_failed' AND status = 'pending_refund'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dl_count, 1);

    // Second sweep: same errors, but the dead-letter row is NOT duplicated.
    let report2 = admin_ops
        .process_pending_and_processing_orders(now)
        .await
        .unwrap();
    assert_eq!(report2.errors, 2);
    assert_eq!(report2.dead_lettered_processing, 0);
    let dl_count2: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE reason = 'open_failed'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(dl_count2, 1);

    // Cancel exit for the PROCESSING order: refund + coupon + recon row.
    assert!(admin_ops.cancel("PG-DL-CANCEL").await.unwrap());
    let status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'PG-DL-CANCEL'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, Order::STATUS_CANCELLED);
    let balance: i64 = sqlx::query_scalar("SELECT balance FROM v2_user WHERE id = $1")
        .bind(buyer_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(balance, 500);
    let limit_use: Option<i32> =
        sqlx::query_scalar("SELECT limit_use FROM v2_coupon WHERE id = $1")
            .bind(coupon_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(limit_use, Some(1));
    let cancel_recon: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_payment_reconciliation WHERE reason = 'processing_order_cancelled' AND trade_no = 'PG-DL-CANCEL'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(cancel_recon, 1);
    // A cancelled order can no longer be cancelled.
    assert!(admin_ops.cancel("PG-DL-CANCEL").await.is_err());
}

/// Audit #9/#10: gift-card `expire_days` must not convert a lifetime user
/// (`expired_at` NULL) into `now + N days`, a plan grant must not do so
/// either, and plan + traffic/device rewards on one card must ADD on top of
/// the plan base instead of the plan grant overwriting them.
#[tokio::test]
async fn pg_giftcard_lifetime_and_plan_additive() {
    let Some(pool) = connect_pg_schema("test_p1_giftcard_lifetime_additive").await else {
        return;
    };
    let now = Utc::now();
    let gift_store = PgGiftCardStore::new(pool.clone());

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    // Plan: 10 GB traffic, 2 devices.
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, device_limit, speed_limit, name, prices) VALUES ($1, 10, 2, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let gb: i64 = 1024 * 1024 * 1024;
    let plan_bytes = 10 * gb;

    async fn make_user(
        pool: &sqlx::PgPool,
        email: &str,
        plan_id: Option<i64>,
        expired_at: Option<DateTime<Utc>>,
        transfer_enable: i64,
        device_limit: Option<i32>,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_user (email, password, token, uuid, plan_id, expired_at, transfer_enable, device_limit) VALUES ($1, 'h', $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(email)
        .bind(Uuid::new_v4().simple().to_string())
        .bind(Uuid::new_v4())
        .bind(plan_id)
        .bind(expired_at)
        .bind(transfer_enable)
        .bind(device_limit)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    async fn make_code(pool: &sqlx::PgPool, code: &str, rewards: &str) {
        let tpl_id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_gift_card_template (name, \"type\", rewards, admin_id) VALUES ($1, 1, $2::jsonb, 1) RETURNING id",
        )
        .bind(format!("tpl-{code}"))
        .bind(rewards)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v2_gift_card_code (template_id, code, status, max_usage) VALUES ($1, $2, 0, 1)",
        )
        .bind(tpl_id)
        .bind(code)
        .execute(pool)
        .await
        .unwrap();
    }

    // #9a: lifetime user + expire_days card stays lifetime.
    let u_lifetime = make_user(
        &pool,
        "gc-life@example.com",
        Some(plan_id),
        None,
        plan_bytes,
        Some(2),
    )
    .await;
    make_code(&pool, "GC-EXP-1", r#"{"expire_days": 30}"#).await;
    gift_store
        .redeem_tx(u_lifetime, "GC-EXP-1".into(), None, None, 1, now)
        .await
        .unwrap();
    let expired: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT expired_at FROM v2_user WHERE id = $1")
            .bind(u_lifetime)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        expired.is_none(),
        "lifetime user must stay lifetime, got {expired:?}"
    );

    // #9b: expiring user + expire_days card extends from the old expiry.
    let u_expiring = make_user(
        &pool,
        "gc-exp@example.com",
        Some(plan_id),
        Some(now + Duration::days(10)),
        plan_bytes,
        Some(2),
    )
    .await;
    make_code(&pool, "GC-EXP-2", r#"{"expire_days": 30}"#).await;
    gift_store
        .redeem_tx(u_expiring, "GC-EXP-2".into(), None, None, 1, now)
        .await
        .unwrap();
    let expired2: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT expired_at FROM v2_user WHERE id = $1")
            .bind(u_expiring)
            .fetch_one(&pool)
            .await
            .unwrap();
    let expired2 = expired2.expect("expiring user keeps an expiry");
    assert!(
        expired2 >= now + Duration::days(39) && expired2 <= now + Duration::days(41),
        "expected ~now+40d, got {expired2:?}"
    );

    // #10: plan + traffic/device on one card: plan base 10 GB / 2 devices,
    // plus 5 GB / 1 device on top.
    let u_fresh = make_user(
        &pool,
        "gc-fresh@example.com",
        None,
        Some(now + Duration::days(5)),
        0,
        Some(0),
    )
    .await;
    make_code(
        &pool,
        "GC-PLAN-ADD",
        &format!(r#"{{"plan_id": {plan_id}, "transfer_enable": 5, "device_limit": 1}}"#),
    )
    .await;
    gift_store
        .redeem_tx(u_fresh, "GC-PLAN-ADD".into(), None, None, 1, now)
        .await
        .unwrap();
    let (got_plan, got_transfer, got_device): (Option<i64>, i64, Option<i32>) =
        sqlx::query_as("SELECT plan_id, transfer_enable, device_limit FROM v2_user WHERE id = $1")
            .bind(u_fresh)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(got_plan, Some(plan_id));
    assert_eq!(got_transfer, 15 * gb, "plan base 10 GB + card 5 GB");
    assert_eq!(got_device, Some(3), "plan base 2 devices + card 1");

    // #9c: lifetime user + plan grant with a validity still stays lifetime.
    let u_lifetime2 = make_user(
        &pool,
        "gc-life2@example.com",
        Some(plan_id),
        None,
        plan_bytes,
        Some(2),
    )
    .await;
    make_code(
        &pool,
        "GC-PLAN-LIFE",
        &format!(r#"{{"plan_id": {plan_id}, "expire_days": 30}}"#),
    )
    .await;
    gift_store
        .redeem_tx(u_lifetime2, "GC-PLAN-LIFE".into(), None, None, 1, now)
        .await
        .unwrap();
    let expired3: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT expired_at FROM v2_user WHERE id = $1")
            .bind(u_lifetime2)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        expired3.is_none(),
        "lifetime user must stay lifetime after plan grant"
    );
}

/// Audit #12: plan force-sync only touches unexpired, unbanned holders, and
/// `transfer_enable` follows the new base only for holders still on the old
/// base — a gift-card/manual top-up above the base survives the sync.
#[tokio::test]
async fn pg_plan_force_sync_skips_expired_banned_and_topped_up() {
    use std::collections::BTreeMap;
    use xboard_core::services::admin::dto::NormalizedPlanSave;

    let Some(pool) = connect_pg_schema("test_p1_plan_force_sync").await else {
        return;
    };
    let now = Utc::now();
    let admin_store = PgRedisAdminStore::new(pool.clone(), RuntimeRedisCache::disabled());

    let group_a: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('A') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let group_b: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('B') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    // Plan stored with transfer_enable = 10 (GB, old-style value).
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, device_limit, speed_limit, name, prices) VALUES ($1, 10, 2, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_a)
    .fetch_one(&pool)
    .await
    .unwrap();
    let gb: i64 = 1024 * 1024 * 1024;
    let base_bytes = 10 * gb;

    async fn holder(
        pool: &sqlx::PgPool,
        email: &str,
        plan_id: i64,
        group_id: i64,
        expired_at: Option<DateTime<Utc>>,
        banned: bool,
        transfer_enable: i64,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_user (email, password, token, uuid, plan_id, group_id, expired_at, banned, transfer_enable, device_limit, speed_limit) VALUES ($1, 'h', $2, $3, $4, $5, $6, $7, $8, 2, 100) RETURNING id",
        )
        .bind(email)
        .bind(Uuid::new_v4().simple().to_string())
        .bind(Uuid::new_v4())
        .bind(plan_id)
        .bind(group_id)
        .bind(expired_at)
        .bind(banned)
        .bind(transfer_enable)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    // On-base, active: synced (group B, 20 GB, device 3).
    let u_active = holder(
        &pool,
        "fs-active@example.com",
        plan_id,
        group_a,
        Some(now + Duration::days(30)),
        false,
        base_bytes,
    )
    .await;
    // On-base but expired: untouched.
    let u_expired = holder(
        &pool,
        "fs-expired@example.com",
        plan_id,
        group_a,
        Some(now - Duration::days(1)),
        false,
        base_bytes,
    )
    .await;
    // On-base but banned: untouched.
    let u_banned = holder(
        &pool,
        "fs-banned@example.com",
        plan_id,
        group_a,
        Some(now + Duration::days(30)),
        true,
        base_bytes,
    )
    .await;
    // Active but topped up above the base (10 GB + 5 GB gift): group/speed/
    // device sync, transfer stays at the topped-up value.
    let u_topped = holder(
        &pool,
        "fs-topped@example.com",
        plan_id,
        group_a,
        Some(now + Duration::days(30)),
        false,
        base_bytes + 5 * gb,
    )
    .await;
    // Lifetime (expired_at NULL), on-base: synced.
    let u_lifetime = holder(
        &pool,
        "fs-life@example.com",
        plan_id,
        group_a,
        None,
        false,
        base_bytes,
    )
    .await;

    let mut prices = BTreeMap::new();
    prices.insert("monthly".to_string(), 1000);
    assert!(
        admin_store
            .save_plan(&NormalizedPlanSave {
                id: Some(plan_id),
                name: "Pro".to_string(),
                content: None,
                reset_traffic_method: None,
                transfer_enable_bytes: 20 * gb,
                prices_cents: prices,
                group_id: Some(group_b),
                speed_limit: Some(200),
                device_limit: Some(3),
                capacity_limit: None,
                tags: vec![],
                force_update: true,
                carry_prices_cents: BTreeMap::new(),
                carry_transfer_bytes: None,
            })
            .await
            .unwrap()
    );

    async fn row(
        pool: &sqlx::PgPool,
        user_id: i64,
    ) -> (Option<i64>, i64, Option<i32>, Option<i32>) {
        sqlx::query_as(
            "SELECT group_id, transfer_enable, device_limit, speed_limit FROM v2_user WHERE id = $1",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    assert_eq!(
        row(&pool, u_active).await,
        (Some(group_b), 20 * gb, Some(3), Some(200))
    );
    assert_eq!(
        row(&pool, u_expired).await,
        (Some(group_a), base_bytes, Some(2), Some(100))
    );
    assert_eq!(
        row(&pool, u_banned).await,
        (Some(group_a), base_bytes, Some(2), Some(100))
    );
    assert_eq!(
        row(&pool, u_topped).await,
        (Some(group_b), base_bytes + 5 * gb, Some(3), Some(200)),
        "topped-up transfer survives; group/speed/device still sync"
    );
    assert_eq!(
        row(&pool, u_lifetime).await,
        (Some(group_b), 20 * gb, Some(3), Some(200))
    );
}

/// Audit #13: reconciliation list (status filter, newest first) and status
/// update (`pending_refund` -> `refunded`/`confirmed` only, once).
/// Round-26 A26-P2-1 (`round26_carry_equal_in_tx`): carry-equal
/// re-verification inside the write transaction. Injection:
/// admin B corrects the dirty stored value first; admin A's
/// stale carry save afterwards must be loud-rejected and the
/// dirty value must not resurrect. Normal carry (still equal)
/// still saves. Skipped without TEST_DATABASE_URL.
#[tokio::test]
async fn pg_round26_carry_equal_in_tx() {
    let Some(pool) = connect_pg_schema("test_round26_carry_equal").await else {
        return;
    };
    let store = PgRedisAdminStore::new(pool.clone(), RuntimeRedisCache::disabled());
    let gb: i64 = 1024 * 1024 * 1024;
    // Plan with dirty stored prices: unknown key + negative cents.
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (transfer_enable, name, prices) VALUES ($1, 'P', \
         '{\"monthly\":1000,\"weird\":-500}'::jsonb) RETURNING id",
    )
    .bind(10 * gb)
    .fetch_one(&pool)
    .await
    .unwrap();
    let plan_spec = |name: &str, carry: BTreeMap<String, i64>| {
        let mut prices = BTreeMap::new();
        prices.insert("monthly".to_string(), 1000);
        for (k, v) in &carry {
            prices.insert(k.clone(), *v);
        }
        NormalizedPlanSave {
            id: Some(plan_id),
            name: name.to_string(),
            content: None,
            reset_traffic_method: None,
            transfer_enable_bytes: 10 * gb,
            prices_cents: prices,
            group_id: None,
            speed_limit: None,
            device_limit: None,
            capacity_limit: None,
            tags: vec![],
            force_update: false,
            carry_prices_cents: carry,
            carry_transfer_bytes: None,
        }
    };
    let mut carry = BTreeMap::new();
    carry.insert("weird".to_string(), -500);
    // Normal rename with still-equal carry: saves.
    assert!(
        store
            .save_plan(&plan_spec("P2", carry.clone()))
            .await
            .unwrap()
    );
    // Admin B corrects the dirty value away.
    sqlx::query("UPDATE v2_plan SET prices = '{\"monthly\":1000}'::jsonb WHERE id = $1")
        .bind(plan_id)
        .execute(&pool)
        .await
        .unwrap();
    // Admin A's stale carry save: loud-rejected, no resurrection.
    assert!(store.save_plan(&plan_spec("P3", carry)).await.is_err());
    let prices: Json<BTreeMap<String, i64>> =
        sqlx::query_scalar("SELECT prices FROM v2_plan WHERE id = $1")
            .bind(plan_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!prices.0.contains_key("weird"), "dirty price resurrected");

    // Payment with out-of-range fee + non-object config.
    let pay_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_payment (uuid, payment, name, config, handling_fee_fixed, \
         handling_fee_percent_bps, enable) VALUES ('carry001', 'alipay', 'A', \
         '\"dirty\"'::jsonb, 99999999, 20000, FALSE) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let pay_spec = |name: &str| NormalizedPaymentSave {
        id: Some(pay_id),
        uuid: "carry001".to_string(),
        payment: "alipay".to_string(),
        name: name.to_string(),
        icon: None,
        config: json!("dirty"),
        notify_domain: None,
        handling_fee_fixed: Some(99_999_999),
        handling_fee_percent_bps: Some(20_000),
        carry_fee_fixed: Some(99_999_999),
        carry_fee_percent_bps: Some(20_000),
        carry_config: Some(json!("dirty")),
        submitted_config: None,
    };
    // Still-equal carry rename: saves.
    assert!(store.save_payment(&pay_spec("A2")).await.unwrap());
    // Admin B corrects fee + config.
    sqlx::query(
        "UPDATE v2_payment SET handling_fee_fixed = 100, handling_fee_percent_bps = 100, \
         config = '{}'::jsonb WHERE id = $1",
    )
    .bind(pay_id)
    .execute(&pool)
    .await
    .unwrap();
    // Stale carry: loud-rejected, corrected values stay.
    assert!(store.save_payment(&pay_spec("A3")).await.is_err());
    let (fixed, bps): (Option<i64>, Option<i32>) = sqlx::query_as(
        "SELECT handling_fee_fixed, handling_fee_percent_bps FROM v2_payment WHERE id = $1",
    )
    .bind(pay_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((fixed, bps), (Some(100), Some(100)));
}

#[tokio::test]
async fn pg_payment_reconciliation_list_and_update() {
    let Some(pool) = connect_pg_schema("test_p1_reconciliation_ui").await else {
        return;
    };
    let admin_store = PgRedisAdminStore::new(pool.clone(), RuntimeRedisCache::disabled());

    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('recon@example.com', 'h', 'dddddddddddddddddddddddddddddddd', '44444444-4444-4444-8444-444444444444') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES (NULL, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let pay_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-recon-01', 'EPay', 'EPay', '{}'::jsonb, TRUE) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let order_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_order (user_id, plan_id, \"type\", period, trade_no, total_amount, status, payment_id) VALUES ($1, $2, 1, 'monthly', 'PG-RECON-1', 1000, 0, $3) RETURNING id",
    )
    .bind(user_id)
    .bind(plan_id)
    .bind(pay_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    async fn insert_recon(
        pool: &sqlx::PgPool,
        order_id: i64,
        user_id: i64,
        pay_id: i64,
        callback_no: &str,
        reason: &str,
        created_at: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_payment_reconciliation (order_id, trade_no, user_id, payment_id, callback_no, paid_amount, order_status, reason, status, created_at, updated_at) VALUES ($1, 'PG-RECON-1', $2, $3, $4, 1000, 0, $5, 'pending_refund', $6::timestamptz, $6::timestamptz) RETURNING id",
        )
        .bind(order_id)
        .bind(user_id)
        .bind(pay_id)
        .bind(callback_no)
        .bind(reason)
        .bind(created_at)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    let id_old = insert_recon(
        &pool,
        order_id,
        user_id,
        pay_id,
        "CB-RECON-OLD",
        "amount_mismatch",
        "2026-01-01T00:00:00Z",
    )
    .await;
    let id_new = insert_recon(
        &pool,
        order_id,
        user_id,
        pay_id,
        "CB-RECON-NEW",
        "currency_mismatch",
        "2026-02-01T00:00:00Z",
    )
    .await;

    // Newest first, no filter.
    let (rows, total) = admin_store
        .list_payment_reconciliations(None, 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 2);
    assert_eq!(rows[0].id, id_new);
    assert_eq!(rows[1].id, id_old);
    assert_eq!(rows[0].reason, "currency_mismatch");
    assert_eq!(rows[0].status, "pending_refund");

    // Status filter.
    let (rows, total) = admin_store
        .list_payment_reconciliations(Some("refunded"), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 0);
    assert!(rows.is_empty());

    // Update to refunded; second update is refused (no longer pending).
    assert!(
        admin_store
            .update_payment_reconciliation_status(id_new, "refunded")
            .await
            .unwrap()
    );
    assert!(
        !admin_store
            .update_payment_reconciliation_status(id_new, "confirmed")
            .await
            .unwrap()
    );
    // Invalid target status never moves a row.
    assert!(
        !admin_store
            .update_payment_reconciliation_status(id_old, "pending_refund")
            .await
            .unwrap()
    );
    let (rows, total) = admin_store
        .list_payment_reconciliations(Some("refunded"), 10, 0)
        .await
        .unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows[0].id, id_new);
    // Missing row.
    assert!(
        !admin_store
            .update_payment_reconciliation_status(999999, "refunded")
            .await
            .unwrap()
    );
}

/// Audit #26: a per-order cancel failure inside the expired-order sweep
/// must be logged with its trade_no (it used to vanish in
/// `if let Ok(true)`), and the sweep must still cancel the other orders.
/// The failing order's refund overflows BIGINT on purpose
/// (`balance 1 + balance_amount i64::MAX`), so `cancel_order_tx` errors
/// deterministically; the order stays PENDING for the next round.
#[tokio::test]
async fn pg_expired_cleanup_logs_per_order_cancel_failure() {
    let Some(pool) = connect_pg_schema("test_reg_expired_cleanup_26").await else {
        return;
    };

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let good_user: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, balance) VALUES ('good26@example.com', 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111', 0) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let bad_user: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, balance) VALUES ('bad26@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '22222222-2222-4222-8222-222222222222', 1) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let old = Utc::now() - Duration::hours(3);
    for (user, trade_no, balance_amount) in [
        (good_user, "GOOD-26", 500i64),
        (bad_user, "BAD-26", i64::MAX),
    ] {
        sqlx::query(
            r#"
            INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status, balance_amount, created_at)
            VALUES ($1, $2, 'new', 1, $3, 1000, 0, $4, $5)
            "#,
        )
        .bind(user)
        .bind(plan_id)
        .bind(trade_no)
        .bind(balance_amount)
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    }

    #[derive(Clone)]
    struct CaptureWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let captured = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let writer_buf = captured.clone();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || CaptureWriter(writer_buf.clone()))
        .finish();

    // Same `with_default` trap as the ws-outbox test (R3): the closure
    // only creates the future, so the dispatcher guard must be held
    // across the await for the warn log to reach the capture writer.
    let order_store = PgOrderStore::new(pool.clone());
    let _log_guard = tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber));
    let cancelled = order_store
        .cancel_expired_pending_orders_tx(7200, Utc::now())
        .await
        .expect("sweep must not fail on a single bad order");
    drop(_log_guard);
    assert_eq!(cancelled, vec!["GOOD-26".to_string()]);

    let good_status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'GOOD-26'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(good_status, Order::STATUS_CANCELLED);
    let good_balance: i64 = sqlx::query_scalar("SELECT balance FROM v2_user WHERE id = $1")
        .bind(good_user)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(good_balance, 500);
    let bad_status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_order WHERE trade_no = 'BAD-26'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        bad_status,
        Order::STATUS_PENDING,
        "failed order stays pending"
    );

    let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("per-order cancel failed") && logs.contains("BAD-26"),
        "sweep must log the failed trade_no; captured logs:\n{logs}"
    );
}

/// Audit #28: a lifetime upgrade's surplus is computed from the LAST
/// onetime order only, so only that order may be marked DISCOUNTED when
/// the upgrade opens. An older completed monthly order must keep its
/// COMPLETED status.
#[tokio::test]
async fn pg_lifetime_upgrade_marks_only_last_onetime_order_discounted() {
    let Some(pool) = connect_pg_schema("test_reg_lifetime_upgrade_28").await else {
        return;
    };
    let now: DateTime<Utc> = Utc::now();

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_a: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 10, 'A', '{\"month_price\":1000,\"onetime\":5000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let plan_b: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 20, 'B', '{\"month_price\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    // Lifetime holder of plan A: 10 GB quota, 9 GB used -> onetime surplus
    // = 5000 * 1/10 = 500; upgrade total = 1000 - 500 = 500.
    let gb: i64 = 1_073_741_824;
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, plan_id, group_id, transfer_enable, u, d, expired_at) VALUES ('life28@example.com', 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111', $1, $2, $3, $4, $5, NULL) RETURNING id",
    )
    .bind(plan_a)
    .bind(group_id)
    .bind(10 * gb)
    .bind(5 * gb)
    .bind(4 * gb)
    .fetch_one(&pool)
    .await
    .unwrap();

    let old_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'monthly', 'OLD-28', 1000, 3)
        RETURNING id
        "#,
    )
    .bind(user_id)
    .bind(plan_a)
    .fetch_one(&pool)
    .await
    .unwrap();
    let last_onetime_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_order (user_id, plan_id, "type", period, trade_no, total_amount, status)
        VALUES ($1, $2, 1, 'onetime', 'LAST-28', 5000, 3)
        RETURNING id
        "#,
    )
    .bind(user_id)
    .bind(plan_a)
    .fetch_one(&pool)
    .await
    .unwrap();

    let pay: Payment = sqlx::query_as(
        "INSERT INTO v2_payment (uuid, payment, name, config, enable) VALUES ('pay-28', 'EPay', 'EPay 28', '{}'::jsonb, TRUE) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let order_store = PgOrderStore::new(pool.clone());
    let order = order_store
        .create_order_tx(
            user_id,
            OrderSaveRequest {
                plan_id: plan_b,
                period: "month_price".to_string(),
                coupon_code: None,
            },
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .expect("upgrade order must be created");
    assert_eq!(order.order_type, Order::TYPE_UPGRADE);
    assert_eq!(order.total_amount, 500, "1000 - 500 onetime surplus");
    let surplus_ids: Option<Json<Vec<i64>>> =
        sqlx::query_scalar("SELECT surplus_order_ids FROM v2_order WHERE id = $1")
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        surplus_ids.map(|j| j.0),
        Some(vec![last_onetime_id]),
        "only the last onetime order is recorded for discounting"
    );

    let settled = order_store
        .mark_paid_and_open_tx(
            order.trade_no.clone(),
            "CB-28".into(),
            Some(500),
            Some(pay.id),
            Some("CNY".to_string()),
            None,
            OrderPolicyConfig::default(),
            now,
        )
        .await
        .unwrap();
    assert!(matches!(settled, PaidOutcome::Opened { .. }));

    let last_status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1")
        .bind(last_onetime_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(last_status, Order::STATUS_DISCOUNTED);
    let old_status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1")
        .bind(old_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        old_status,
        Order::STATUS_COMPLETED,
        "unrelated order keeps COMPLETED"
    );
}

/// AK-L4 (PostgreSQL-backed; skipped without TEST_DATABASE_URL): admin
/// `order/assign` must reject a negative `total_amount` before touching
/// the database — a negative assignment used to create a PENDING order
/// that sat until the 2-hour auto-cancel. 0 stays legal (free
/// assignment), so it must pass the guard and fail later on the missing
/// plan instead.
#[tokio::test]
async fn pg_assign_order_rejects_negative_total_amount() {
    let Some(pool) = connect_pg_schema("test_ak_l4_assign_negative_amount").await else {
        return;
    };
    let store = PgOrderStore::new(pool.clone());

    let err = store
        .assign_order_tx(
            AdminOrderAssignRequest {
                email: "nobody@example.com".to_string(),
                plan_id: 1,
                period: "month_price".to_string(),
                total_amount: -1,
            },
            OrderPolicyConfig::default(),
            Utc::now(),
        )
        .await
        .expect_err("negative total_amount must be rejected");
    assert_eq!(err.client_message(), "分配金额不能为负数");

    let err = store
        .assign_order_tx(
            AdminOrderAssignRequest {
                email: "nobody@example.com".to_string(),
                plan_id: 1,
                period: "month_price".to_string(),
                total_amount: 0,
            },
            OrderPolicyConfig::default(),
            Utc::now(),
        )
        .await
        .expect_err("empty schema has no plan to assign");
    assert_eq!(
        err.client_message(),
        "该订阅不存在",
        "a zero amount must pass the guard and reach the plan lookup"
    );
}

/// Loopback-skip (PostgreSQL-backed; skipped without TEST_DATABASE_URL):
/// `node_status_counts` must exclude loopback announcement nodes
/// entirely — they never report heartbeats, so without the skip they
/// would count as offline on every run.
#[tokio::test]
async fn pg_node_status_counts_skips_loopback_nodes() {
    let Some(pool) = connect_pg_schema("test_loopback_node_counts").await else {
        return;
    };
    let now = Utc::now().timestamp();
    // One announcement node on loopback (no heartbeat row at all) and
    // one real node, also with no heartbeat row.
    for (name, host) in [("公告节点", "127.0.0.1"), ("真实节点", "1.2.3.4")] {
        sqlx::query(
            "INSERT INTO v2_server (\"type\", name, host, port, server_port, show, enabled) VALUES ('vmess', $1, $2, '80', 80, TRUE, TRUE)",
        )
        .bind(name)
        .bind(host)
        .execute(&pool)
        .await
        .unwrap();
    }
    let (total, _online, _no_push, offline, bad_names) =
        xboard_core::services::telegram_suite::store::node_status_counts(&pool, now)
            .await
            .unwrap();
    assert_eq!(
        total, 1,
        "the loopback announcement node must not count at all"
    );
    assert_eq!(offline, 1);
    assert_eq!(bad_names, vec!["真实节点（离线）".to_string()]);
}

/// Alert node list (PostgreSQL-backed; skipped without
/// TEST_DATABASE_URL): `node_status_counts` must list EVERY bad
/// node — the old 5-name cap showed only 5 names for 28 offline
/// nodes, so the count and the names disagreed.
#[tokio::test]
async fn pg_node_status_counts_lists_all_bad_nodes() {
    let Some(pool) = connect_pg_schema("test_all_bad_node_names").await else {
        return;
    };
    let now = Utc::now().timestamp();
    // 7 offline nodes (no heartbeat row at all).
    for i in 1..=7 {
        sqlx::query(
            "INSERT INTO v2_server (\"type\", name, host, port, server_port, show, enabled) VALUES ('vmess', $1, '1.2.3.4', '80', 80, TRUE, TRUE)",
        )
        .bind(format!("离线节点{i}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    // 1 no-push node: fresh check-in, never pushed traffic.
    let no_push_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_server (\"type\", name, host, port, server_port, show, enabled) VALUES ('vmess', '无推送节点', '1.2.3.5', '80', 80, TRUE, TRUE) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v2_server_runtime_state (server_id, server_type, last_check_at, last_push_at) VALUES ($1, 'vmess', $2, NULL)",
    )
    .bind(no_push_id)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();
    // 1 online node: fresh check-in and fresh push.
    let online_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_server (\"type\", name, host, port, server_port, show, enabled) VALUES ('vmess', '在线节点', '1.2.3.6', '80', 80, TRUE, TRUE) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO v2_server_runtime_state (server_id, server_type, last_check_at, last_push_at) VALUES ($1, 'vmess', $2, $2)",
    )
    .bind(online_id)
    .bind(now)
    .execute(&pool)
    .await
    .unwrap();

    let (total, online, no_push, offline, bad_names) =
        xboard_core::services::telegram_suite::store::node_status_counts(&pool, now)
            .await
            .unwrap();
    assert_eq!((total, online, no_push, offline), (9, 1, 1, 7));
    assert_eq!(
        bad_names,
        vec![
            "离线节点1（离线）",
            "离线节点2（离线）",
            "离线节点3（离线）",
            "离线节点4（离线）",
            "离线节点5（离线）",
            "离线节点6（离线）",
            "离线节点7（离线）",
            "无推送节点（无推送）",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<String>>(),
        "every bad node must be listed, not just the first 5"
    );
}

/// Round-19 A19-P2-1 (PostgreSQL-backed; skipped without
/// TEST_DATABASE_URL): FK KEY SHARE edges in the global lock
/// order. Three concurrent shapes, each looped with fresh
/// rows to force interleavings; NO outcome may be a
/// deadlock (40P01) -- business outcomes only.
///   1. assign (plan FOR UPDATE -> buyer+inviter) x gift
///      plan grant (plan KEY SHARE -> users) same buyer+plan.
///   2. assign x clawback snapshot restore (snapshot plan
///      KEY SHARE -> users) same buyer, assign plan ==
///      snapshot plan.
///   3. mutual-invite assign (buyer U, inviter I<U) x gift
///      redeem by I (id-ordered user locks I -> U).
#[tokio::test]
// Round-22 staging merge (`round22_pg_test_bindings`): uuid
// columns bind Uuid values (not text, 42804) and every
// make_user token is unique (23505) -- shipped test must
// run green as-is under TEST_DATABASE_URL, no temp copy.
async fn pg_round19_fk_key_share_lock_order_no_deadlock() {
    use xboard_core::services::admin::dto::OrderClawbackRequest;
    use xboard_core::services::admin_ops::{AssignOrderLockedRound18, NewAssignedOrder};

    let Some(pool) = connect_pg_schema("test_round19_fk_key_share").await else {
        return;
    };
    let now = Utc::now();
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut plan_ids = Vec::new();
    for name in ["P1", "P2"] {
        let pid: i64 = sqlx::query_scalar(
            "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, $2, '{\"month_price\":1000}'::jsonb) RETURNING id",
        )
        .bind(group_id)
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap();
        plan_ids.push(pid);
    }
    let (plan_a, plan_b) = (plan_ids[0], plan_ids[1]);

    async fn make_user(
        pool: &sqlx::PgPool,
        email: String,
        invite_user_id: Option<i64>,
        plan_id: Option<i64>,
        group_id: i64,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_user (email, password, token, uuid, invite_user_id, plan_id, group_id, expired_at) VALUES ($1, 'h', $2, $3, $4, $5, $6, NOW() + INTERVAL '30 days') RETURNING id",
        )
        .bind(email)
        .bind(Uuid::new_v4().simple().to_string())
        .bind(Uuid::new_v4())
        .bind(invite_user_id)
        .bind(plan_id)
        .bind(group_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    async fn make_plan_code(pool: &sqlx::PgPool, code: &str, plan_id: i64) {
        let tpl_id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_gift_card_template (name, \"type\", rewards, admin_id) VALUES ($1, 1, $2::jsonb, 1) RETURNING id",
        )
        .bind(format!("tpl-{code}"))
        .bind(format!(r#"{{"plan_id": {plan_id}, "expire_days": 30}}"#))
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v2_gift_card_code (template_id, code, status, max_usage) VALUES ($1, $2, 0, 1)",
        )
        .bind(tpl_id)
        .bind(code)
        .execute(pool)
        .await
        .unwrap();
    }
    fn assert_no_deadlock<T: std::fmt::Debug>(res: &AppResult<T>, shape: &str) {
        if let Err(err) = res {
            let text = format!("{err:?} {}", err.log_detail());
            assert!(
                !text.contains("deadlock") && !text.contains("40P01"),
                "{shape}: deadlock leaked: {text}"
            );
        }
    }
    let assign_req = |user_id: i64, plan_id: i64, trade_no: String| {
        (
            AssignOrderLockedRound18 {
                user_id,
                plan_id,
                period: "month_price".to_string(),
                total_amount: 1000,
                trade_no: trade_no.clone(),
                commission_first_time_enable: false,
                invite_commission_pct: 10,
                now,
            },
            NewAssignedOrder {
                invite_user_id: None,
                user_id,
                plan_id,
                order_type: 1,
                period: "month_price".to_string(),
                trade_no,
                total_amount: 1000,
                commission_balance: 0,
            },
        )
    };

    let ops_store = Arc::new(PgRedisAdminOpsStore::new(pool.clone()));
    let gift_store = PgGiftCardStore::new(pool.clone());
    let admin_store = PgRedisAdminStore::new(pool.clone(), RuntimeRedisCache::disabled());

    for i in 0..20 {
        // Shape 1: assign x gift plan grant, same buyer + plan.
        let buyer = make_user(
            &pool,
            format!("r19-s1-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        make_plan_code(&pool, &format!("R19-S1-{i}"), plan_a).await;
        let (req, spec) = assign_req(buyer, plan_a, format!("R19S1-{i}"));
        let (assign_res, gift_res) = tokio::join!(
            ops_store.assign_order_locked_round18(&req, &spec),
            gift_store.redeem_tx(buyer, format!("R19-S1-{i}"), None, None, 1, now),
        );
        assert_no_deadlock(&assign_res, "assign x gift");
        assert_no_deadlock(&gift_res, "assign x gift");
        assert!(gift_res.is_ok(), "gift grant must succeed: {gift_res:?}");

        // Shape 2: assign(plan_b) x clawback restoring snapshot plan_b.
        let buyer2 = make_user(
            &pool,
            format!("r19-s2-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let order_id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_order (user_id, plan_id, \"type\", period, trade_no, total_amount, status) VALUES ($1, $2, 1, 'month_price', $3, 1000, 3) RETURNING id",
        )
        .bind(buyer2)
        .bind(plan_a)
        .bind(format!("R19S2-OLD-{i}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v2_order_open_snapshot (order_id, user_id, plan_id, group_id, expired_at, transfer_enable) VALUES ($1, $2, $3, $4, NOW() + INTERVAL '10 days', 100)",
        )
        .bind(order_id)
        .bind(buyer2)
        .bind(plan_b)
        .bind(group_id)
        .execute(&pool)
        .await
        .unwrap();
        let (req2, spec2) = assign_req(buyer2, plan_b, format!("R19S2-{i}"));
        let claw_req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(format!("R19S2-OLD-{i}")),
            gateway_refund_no: format!("GW-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let (assign_res2, claw_res) = tokio::join!(
            ops_store.assign_order_locked_round18(&req2, &spec2),
            admin_store.clawback_order(claw_req, None),
        );
        assert_no_deadlock(&assign_res2, "assign x clawback");
        assert_no_deadlock(&claw_res, "assign x clawback");
        assert!(claw_res.is_ok(), "clawback must succeed: {claw_res:?}");

        // Shape 3: mutual invite. I created first (I < U),
        // U.invite = I, I.invite = U. Assign to U (locks
        // plan -> I,U id order) x gift redeem by I (locks
        // I,U id order, grants plan_a).
        let inviter = make_user(
            &pool,
            format!("r19-s3-i-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let buyer3 = make_user(
            &pool,
            format!("r19-s3-u-{i}@example.com"),
            Some(inviter),
            None,
            group_id,
        )
        .await;
        sqlx::query("UPDATE v2_user SET invite_user_id = $1 WHERE id = $2")
            .bind(buyer3)
            .bind(inviter)
            .execute(&pool)
            .await
            .unwrap();
        make_plan_code(&pool, &format!("R19-S3-{i}"), plan_a).await;
        let (req3, spec3) = assign_req(buyer3, plan_a, format!("R19S3-{i}"));
        let (assign_res3, gift_res3) = tokio::join!(
            ops_store.assign_order_locked_round18(&req3, &spec3),
            gift_store.redeem_tx(inviter, format!("R19-S3-{i}"), None, None, 1, now),
        );
        assert_no_deadlock(&assign_res3, "mutual-invite assign x gift");
        assert_no_deadlock(&gift_res3, "mutual-invite assign x gift");
    }
}

/// Round-20 A20-P2-1/2 (PostgreSQL-backed; skipped without
/// TEST_DATABASE_URL -- LOCAL RUN WITHOUT PG IS VACUOUS, staging
/// MUST run with TEST_DATABASE_URL): FK KEY SHARE edges the
/// round-19 sweep missed, each with a lock-holder barrier
/// (test tx holds the contended row, both racers are observed
/// blocked in pg_stat_activity, then released). No outcome may
/// be a deadlock (40P01); business results asserted per shape.
/// Applies the FULL migration set first (the shared harness
/// list predates the snapshot/clawback FK migration, so the
/// round-19 shapes are re-run here under real FKs, incl. the
/// mystery-pool gift grant).
///   1. upgrade open (snapshot writes OLD plan) x assign(old)
///   2. top-up open (snapshot writes CURRENT plan) x assign(cur)
///   3. clawback (inviter<buyer, admin set) x assign(buyer)
///   4. update_user plan change x assign(new plan)
///   5. gift redeem with invite changed mid-flight x mutual gift
///   6. round-19 shapes 1-3 + mystery-pool plan grant x assign
#[tokio::test]
async fn pg_round20_fk_key_share_lock_order_no_deadlock() {
    use xboard_core::services::admin::dto::{NormalizedUserUpdate, OrderClawbackRequest};
    use xboard_core::services::admin_ops::{
        AdminOrderOpenPolicy, AssignOrderLockedRound18, NewAssignedOrder,
    };

    let Some(pool) = connect_pg_schema("test_round20_fk_key_share").await else {
        return;
    };
    // Remaining migrations not in the shared harness list, in
    // filename order (20261208000011 / 20261228000001 already
    // applied by the harness).
    for sql in [
        include_str!("../../../migrations/20261201000009_queue_claim_indexes_and_dedup.sql"),
        include_str!("../../../migrations/20261204000001_cache_pending_invalidation.sql"),
        include_str!("../../../migrations/20261206000002_plugin_phase0.sql"),
        include_str!("../../../migrations/20261208000001_session_ip_user_agent.sql"),
        include_str!("../../../migrations/20261208000002_user_login_log.sql"),
        include_str!("../../../migrations/20261208000003_subscribe_guard.sql"),
        include_str!("../../../migrations/20261208000004_job_run_log.sql"),
        include_str!("../../../migrations/20261208000005_subscribe_risk.sql"),
        include_str!("../../../migrations/20261208000006_telegram_suite.sql"),
        include_str!("../../../migrations/20261208000007_topup_plan_fk.sql"),
        include_str!("../../../migrations/20261208000008_telegram_suite_bigint.sql"),
        include_str!("../../../migrations/20261208000009_ticket_message_images.sql"),
        include_str!("../../../migrations/20261208000010_admin_two_factor.sql"),
        include_str!("../../../migrations/20261209000001_telegram_suite_chat_cleanup.sql"),
        include_str!("../../../migrations/20261209000002_telegram_suite_chat_cleanup_claim.sql"),
        include_str!("../../../migrations/20261228000002_batch5_db_admin.sql"),
        include_str!("../../../migrations/20261228000003_round2_r4_import_export.sql"),
        include_str!("../../../migrations/20261228000004_round3_audit_secret_scrub.sql"),
        include_str!("../../../migrations/20261228000005_round3_not_valid_visibility.sql"),
        include_str!("../../../migrations/20261228000006_round4_audit_scrub_full.sql"),
        include_str!("../../../migrations/20261228000007_round5_audit_scrub_decryption.sql"),
        include_str!("../../../migrations/20261229000001_round6_mux_scrub.sql"),
        include_str!("../../../migrations/20261229000002_round7_scrub.sql"),
        include_str!("../../../migrations/20261229000003_round8_scrub_checks.sql"),
        include_str!("../../../migrations/20261229000004_round9_scrub_checks.sql"),
        include_str!("../../../migrations/20261229000005_round10_scrub_checks.sql"),
        include_str!("../../../migrations/20261229000006_round11_scrub_checks.sql"),
        include_str!("../../../migrations/20261229000007_round15_coupon_marker_backfill.sql"),
    ] {
        sqlx::raw_sql(sql)
            .execute(&pool)
            .await
            .expect("apply remaining migration");
    }

    let now = Utc::now();
    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let mut plan_ids = Vec::new();
    for name in ["P1", "P2"] {
        let pid: i64 = sqlx::query_scalar(
            "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, $2, '{\"month_price\":1000}'::jsonb) RETURNING id",
        )
        .bind(group_id)
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap();
        plan_ids.push(pid);
    }
    let (plan_a, plan_b) = (plan_ids[0], plan_ids[1]);
    let admin_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, is_admin) VALUES ('r20-admin@example.com', 'h', $1, $2, TRUE) RETURNING id",
    )
    .bind(Uuid::new_v4().simple().to_string())
    .bind(Uuid::new_v4())
    .fetch_one(&pool)
    .await
    .unwrap();

    async fn make_user(
        pool: &sqlx::PgPool,
        email: String,
        invite_user_id: Option<i64>,
        plan_id: Option<i64>,
        group_id: i64,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_user (email, password, token, uuid, invite_user_id, plan_id, group_id, expired_at) VALUES ($1, 'h', $2, $3, $4, $5, $6, NOW() + INTERVAL '30 days') RETURNING id",
        )
        .bind(email)
        .bind(Uuid::new_v4().simple().to_string())
        .bind(Uuid::new_v4())
        .bind(invite_user_id)
        .bind(plan_id)
        .bind(group_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    async fn make_order(
        pool: &sqlx::PgPool,
        user_id: i64,
        plan_id: i64,
        order_type: i16,
        status: i16,
        trade_no: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO v2_order (user_id, plan_id, \"type\", period, trade_no, total_amount, status) VALUES ($1, $2, $3, 'month_price', $4, 1000, $5) RETURNING id",
        )
        .bind(user_id)
        .bind(plan_id)
        .bind(order_type)
        .bind(trade_no)
        .bind(status)
        .fetch_one(pool)
        .await
        .unwrap()
    }
    async fn make_code(pool: &sqlx::PgPool, code: &str, rewards: String, special: Option<String>) {
        let card_type: i16 = if special.is_some() { 3 } else { 1 };
        let tpl_id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_gift_card_template (name, \"type\", rewards, special_config, admin_id) VALUES ($1, $4, $2::jsonb, $3::jsonb, 1) RETURNING id",
        )
        .bind(format!("tpl-{code}"))
        .bind(rewards)
        .bind(special)
        .bind(card_type)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO v2_gift_card_code (template_id, code, status, max_usage) VALUES ($1, $2, 0, 1)",
        )
        .bind(tpl_id)
        .bind(code)
        .execute(pool)
        .await
        .unwrap();
    }
    fn assert_no_deadlock<T: std::fmt::Debug>(res: &AppResult<T>, shape: &str) {
        if let Err(err) = res {
            let text = format!("{err:?} {}", err.log_detail());
            assert!(
                !text.contains("deadlock") && !text.contains("40P01"),
                "{shape}: deadlock leaked: {text}"
            );
        }
    }
    /// Barrier: wait until at least `n` backends OF THIS TEST
    /// (application_name = test schema, round-21 A21-P2-3
    /// `round21_pg_wait_blocked_scoped`) are lock-blocked --
    /// never count other tests'/the whole database's waits.
    async fn wait_blocked(pool: &sqlx::PgPool, n: i64) {
        for _ in 0..200 {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND pid <> pg_backend_pid() AND application_name = current_setting('application_name')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("barrier: racers never blocked (wanted {n})");
    }

    /// Round-23 A23-P2-2 (`round23_pg_advisory_wait_assert`):
    /// wait until at least `n` backends of this test are blocked
    /// specifically on an ADVISORY lock. The first racer holds
    /// the money-graph advisory and blocks on the holder row, so
    /// a correctly-joined later racer MUST queue on advisory
    /// before touching any row. If either side drops the join,
    /// nobody queues on advisory and this times out red --
    /// deterministic, unlike hoping the old ring forms.
    async fn wait_advisory_blocked(pool: &sqlx::PgPool, n: i64) {
        for _ in 0..200 {
            let blocked: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND wait_event = 'advisory' AND pid <> pg_backend_pid() AND application_name = current_setting('application_name')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if blocked >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("barrier: racers never advisory-blocked (wanted {n})");
    }
    let assign_req = |user_id: i64, plan_id: i64, trade_no: String| {
        (
            AssignOrderLockedRound18 {
                user_id,
                plan_id,
                period: "month_price".to_string(),
                total_amount: 1000,
                trade_no: trade_no.clone(),
                commission_first_time_enable: false,
                invite_commission_pct: 10,
                now,
            },
            NewAssignedOrder {
                invite_user_id: None,
                user_id,
                plan_id,
                order_type: 1,
                period: "month_price".to_string(),
                trade_no,
                total_amount: 1000,
                commission_balance: 0,
            },
        )
    };
    let open_policy = AdminOrderOpenPolicy {
        system_reset_method: 1,
        new_order_event_id: 0,
        renew_order_event_id: 0,
        change_order_event_id: 0,
    };

    let ops_store = Arc::new(PgRedisAdminOpsStore::new(pool.clone()));
    let admin_store = Arc::new(PgRedisAdminStore::new(
        pool.clone(),
        RuntimeRedisCache::disabled(),
    ));

    for i in 0..5 {
        // Shape 1: upgrade open (buyer on plan_a, order -> plan_b)
        // x assign(plan_a). Barrier holds plan_a FOR UPDATE.
        let buyer = make_user(
            &pool,
            format!("r20-s1-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let tno = format!("R20S1-{i}");
        make_order(&pool, buyer, plan_b, 3, 1, &tno).await;
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(plan_a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let (req, spec) = assign_req(buyer, plan_a, format!("R20S1A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        let ops2 = ops_store.clone();
        let tno2 = tno.clone();
        let open_task =
            tokio::spawn(async move { ops2.open_order_tx(&tno2, now, open_policy).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let assign_res = assign_task.await.unwrap();
        let open_res = open_task.await.unwrap();
        assert_no_deadlock(&assign_res, "upgrade open x assign(old)");
        assert_no_deadlock(&open_res, "upgrade open x assign(old)");
        assert!(open_res.is_ok(), "upgrade open must succeed: {open_res:?}");
        let snap_plan: Option<i64> =
            sqlx::query_scalar("SELECT plan_id FROM v2_order_open_snapshot WHERE user_id = $1")
                .bind(buyer)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(snap_plan, Some(plan_a), "snapshot keeps pre-open plan");

        // Shape 2: top-up open (buyer on plan_a) x assign(plan_a).
        let buyer2 = make_user(
            &pool,
            format!("r20-s2-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let tno = format!("R20S2-{i}");
        make_order(&pool, buyer2, 0, 5, 1, &tno).await;
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(plan_a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let (req, spec) = assign_req(buyer2, plan_a, format!("R20S2A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        let ops2 = ops_store.clone();
        let tno2 = tno.clone();
        let open_task =
            tokio::spawn(async move { ops2.open_order_tx(&tno2, now, open_policy).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let assign_res = assign_task.await.unwrap();
        let open_res = open_task.await.unwrap();
        assert_no_deadlock(&assign_res, "topup open x assign(cur)");
        assert_no_deadlock(&open_res, "topup open x assign(cur)");
        assert!(open_res.is_ok(), "topup open must succeed: {open_res:?}");
        let balance: i64 = sqlx::query_scalar("SELECT balance FROM v2_user WHERE id = $1")
            .bind(buyer2)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(balance, 1000, "topup credited exactly once");

        // Shape 3: clawback (inviter < buyer, admin set, snapshot
        // plan_b, commission log) x assign(plan_b, same buyer).
        // Barrier holds buyer FOR UPDATE.
        let inviter = make_user(
            &pool,
            format!("r20-s3-i-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let buyer3 = make_user(
            &pool,
            format!("r20-s3-{i}@example.com"),
            Some(inviter),
            Some(plan_a),
            group_id,
        )
        .await;
        let tno = format!("R20S3-{i}");
        let order_id = make_order(&pool, buyer3, plan_a, 1, 3, &tno).await;
        sqlx::query(
            "INSERT INTO v2_order_open_snapshot (order_id, user_id, plan_id, group_id, expired_at, transfer_enable) VALUES ($1, $2, $3, $4, NOW() + INTERVAL '10 days', 100)",
        )
        .bind(order_id)
        .bind(buyer3)
        .bind(plan_b)
        .bind(group_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE v2_user SET commission_balance = 100 WHERE id = $1")
            .bind(inviter)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO v2_commission_log (invite_user_id, user_id, trade_no, order_amount, get_amount) VALUES ($1, $2, $3, 1000, 100)",
        )
        .bind(inviter)
        .bind(buyer3)
        .bind(&tno)
        .execute(&pool)
        .await
        .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer3)
            .execute(&mut *hold)
            .await
            .unwrap();
        let claw_req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(tno.clone()),
            gateway_refund_no: format!("GW20-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task =
            tokio::spawn(async move { adm.clawback_order(claw_req, Some(admin_id)).await });
        let (req, spec) = assign_req(buyer3, plan_b, format!("R20S3A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let claw_res = claw_task.await.unwrap();
        let assign_res = assign_task.await.unwrap();
        assert_no_deadlock(&claw_res, "clawback x assign");
        assert_no_deadlock(&assign_res, "clawback x assign");
        assert!(claw_res.is_ok(), "clawback must succeed: {claw_res:?}");
        let anchor_admin: Option<i64> =
            sqlx::query_scalar("SELECT admin_id FROM v2_order_clawback WHERE order_id = $1")
                .bind(order_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(anchor_admin, Some(admin_id));
        // Round-21 A21-P2-3: business assertions -- commission
        // really recovered (100 clawed, inviter balance drained,
        // no debt), entitlement restored to snapshot plan_b
        // (assign also targets plan_b, so either order lands
        // there; a clawback that skipped restore + assign
        // failure would leave plan_a).
        let (comm_clawed, comm_debt): (i64, i64) = sqlx::query_as(
            "SELECT commission_clawed, commission_debt FROM v2_order_clawback WHERE order_id = $1",
        )
        .bind(order_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((comm_clawed, comm_debt), (100, 0), "commission recovered");
        let inv_comm: i64 =
            sqlx::query_scalar("SELECT commission_balance FROM v2_user WHERE id = $1")
                .bind(inviter)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(inv_comm, 0, "inviter commission balance drained");
        let buyer_plan: Option<i64> =
            sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
                .bind(buyer3)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(buyer_plan, Some(plan_b), "entitlement on snapshot plan");

        // Shape 4 (round-21 A21-P2-3 barrier redesign): holder
        // locks the BUYER; assign(plan_b) takes plan_b FOR
        // UPDATE then blocks on buyer; only then update_user
        // starts. New code: update's plan KEY SHARE queues
        // behind assign's plan lock, buyer untouched -- release
        // lets assign finish, then update. Old code: update
        // locked buyer first (queued behind assign), then its
        // FK KEY SHARE on plan_b waited assign while assign
        // waited buyer -- the ring CAN form (queue order
        // dependent), so old code can go red here; the old
        // barrier (holder on plan_b, both queue on plan) could
        // never form it. 5 iterations.
        let buyer4 = make_user(
            &pool,
            format!("r20-s4-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer4)
            .execute(&mut *hold)
            .await
            .unwrap();
        let (req, spec) = assign_req(buyer4, plan_b, format!("R20S4A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        wait_blocked(&pool, 1).await;
        let spec_upd = NormalizedUserUpdate {
            id: buyer4,
            plan_id: Some(Some(plan_b)),
            ..Default::default()
        };
        let adm = admin_store.clone();
        let upd_task = tokio::spawn(async move { adm.update_user(&spec_upd, false).await });
        // Round-23: update MUST queue on advisory behind assign.
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let upd_res = upd_task.await.unwrap();
        let assign_res = assign_task.await.unwrap();
        assert_no_deadlock(&upd_res, "update_user x assign");
        assert_no_deadlock(&assign_res, "update_user x assign");
        assert!(upd_res.is_ok(), "update_user must succeed: {upd_res:?}");
        let cur_plan: Option<i64> = sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
            .bind(buyer4)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cur_plan, Some(plan_b));

        // Shape 5: gift redeem by U while admin changes U.invite
        // I1 -> I2 (I2 < U) mid-flight, x gift redeem by I2
        // (I2.invite = U, mutual). Barrier tx holds U and has
        // already written the new invite (uncommitted).
        let i2 = make_user(
            &pool,
            format!("r20-s5-i2-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let i1 = make_user(
            &pool,
            format!("r20-s5-i1-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let buyer5 = make_user(
            &pool,
            format!("r20-s5-{i}@example.com"),
            Some(i1),
            None,
            group_id,
        )
        .await;
        sqlx::query("UPDATE v2_user SET invite_user_id = $1 WHERE id = $2")
            .bind(buyer5)
            .bind(i2)
            .execute(&pool)
            .await
            .unwrap();
        make_code(
            &pool,
            &format!("R20-S5-{i}"),
            format!(r#"{{"plan_id": {plan_a}, "expire_days": 30}}"#),
            None,
        )
        .await;
        make_code(
            &pool,
            &format!("R20-S5B-{i}"),
            format!(r#"{{"plan_id": {plan_a}, "expire_days": 30}}"#),
            None,
        )
        .await;
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("UPDATE v2_user SET invite_user_id = $1 WHERE id = $2")
            .bind(i2)
            .bind(buyer5)
            .execute(&mut *hold)
            .await
            .unwrap();
        let pool_a = pool.clone();
        let code_a = format!("R20-S5-{i}");
        let gift_a = tokio::spawn(async move {
            PgGiftCardStore::new(pool_a)
                .redeem_tx(buyer5, code_a, None, None, 1, now)
                .await
        });
        let pool_b = pool.clone();
        let code_b = format!("R20-S5B-{i}");
        let gift_b = tokio::spawn(async move {
            PgGiftCardStore::new(pool_b)
                .redeem_tx(i2, code_b, None, None, 1, now)
                .await
        });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let gift_a_res = gift_a.await.unwrap();
        let gift_b_res = gift_b.await.unwrap();
        assert_no_deadlock(&gift_a_res, "gift invite-change x mutual gift");
        assert_no_deadlock(&gift_b_res, "gift invite-change x mutual gift");
        assert!(gift_a_res.is_ok(), "gift U must succeed: {gift_a_res:?}");
        assert!(gift_b_res.is_ok(), "gift I2 must succeed: {gift_b_res:?}");
        let usage_invite: Option<i64> =
            sqlx::query_scalar("SELECT invite_user_id FROM v2_gift_card_usage WHERE user_id = $1")
                .bind(buyer5)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(usage_invite, Some(i2), "usage records the NEW inviter");

        // Shape 6a (round-19 shape 1 under real FKs): assign x
        // gift plan grant, same buyer + plan.
        let buyer6 = make_user(
            &pool,
            format!("r20-s6-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        make_code(
            &pool,
            &format!("R20-S6-{i}"),
            format!(r#"{{"plan_id": {plan_a}, "expire_days": 30}}"#),
            None,
        )
        .await;
        let (req, spec) = assign_req(buyer6, plan_a, format!("R20S6A-{i}"));
        // Round-21 A21-P2-3: barrier -- hold plan_a so both
        // racers are observed blocked before release.
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(plan_a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let ops6 = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops6.assign_order_locked_round18(&req, &spec).await });
        let pool6 = pool.clone();
        let gift_task = tokio::spawn(async move {
            PgGiftCardStore::new(pool6)
                .redeem_tx(buyer6, format!("R20-S6-{i}"), None, None, 1, now)
                .await
        });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let assign_res = assign_task.await.unwrap();
        let gift_res = gift_task.await.unwrap();
        assert_no_deadlock(&assign_res, "r19 assign x gift");
        assert_no_deadlock(&gift_res, "r19 assign x gift");
        assert!(gift_res.is_ok(), "gift grant must succeed: {gift_res:?}");

        // Shape 6b: mystery-pool plan grant (plan only inside
        // special_config.random_rewards) x assign(same plan).
        let buyer7 = make_user(
            &pool,
            format!("r20-s6b-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        make_code(
            &pool,
            &format!("R20-S6B-{i}"),
            "{}".to_string(),
            Some(format!(
                r#"{{"random_rewards": [{{"weight": 1, "plan_id": {plan_a}, "expire_days": 30}}]}}"#
            )),
        )
        .await;
        let (req, spec) = assign_req(buyer7, plan_a, format!("R20S6B-{i}"));
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(plan_a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let ops7 = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops7.assign_order_locked_round18(&req, &spec).await });
        let pool7 = pool.clone();
        let gift_task = tokio::spawn(async move {
            PgGiftCardStore::new(pool7)
                .redeem_tx(buyer7, format!("R20-S6B-{i}"), None, None, 1, now)
                .await
        });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let assign_res = assign_task.await.unwrap();
        let gift_res = gift_task.await.unwrap();
        assert_no_deadlock(&assign_res, "assign x mystery gift");
        assert_no_deadlock(&gift_res, "assign x mystery gift");
        assert!(gift_res.is_ok(), "mystery grant must succeed: {gift_res:?}");
        let cur_plan: Option<i64> = sqlx::query_scalar("SELECT plan_id FROM v2_user WHERE id = $1")
            .bind(buyer7)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(cur_plan, Some(plan_a), "mystery pool granted the plan");
    }

    // ===== Round-21 A21 shapes (same harness/FKs) =====
    // Shape 7: GATEWAY open (open_processing_order_tx ->
    // open_order_inner) of an upgrade carrying surplus x
    // clawback of the surplus source. Barrier holds buyer:
    // gateway pre-locks order rows then waits buyer; clawback
    // of source waits its row. Old gateway flipped surplus
    // after buyer lock -- ring with source clawback.
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r21-s7-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let src_tno = format!("R21S7SRC-{i}");
        let src_id = make_order(&pool, buyer, plan_a, 1, 3, &src_tno).await;
        let up_tno = format!("R21S7UP-{i}");
        let up_id = make_order(&pool, buyer, plan_b, 3, 1, &up_tno).await;
        sqlx::query(
            "UPDATE v2_order SET surplus_amount = 500, surplus_order_ids = $1::jsonb WHERE id = $2",
        )
        .bind(format!("[{src_id}]"))
        .bind(up_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let order_store = PgOrderStore::new(pool.clone());
        let gw_task = tokio::spawn(async move {
            order_store
                .open_processing_order_tx(up_id, OrderPolicyConfig::default(), now)
                .await
        });
        wait_blocked(&pool, 1).await;
        let claw_req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(src_tno.clone()),
            gateway_refund_no: format!("GW21S7-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task =
            tokio::spawn(async move { adm.clawback_order(claw_req, Some(admin_id)).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let gw_res = gw_task.await.unwrap();
        let claw_res = claw_task.await.unwrap();
        assert_no_deadlock(&gw_res, "gateway surplus open x clawback source");
        assert_no_deadlock(&claw_res, "gateway surplus open x clawback source");
        // Exactly one self-consistent outcome: source either
        // discounted (open won, clawback commission-only/err)
        // or clawed (clawback won); upgrade opened at most once.
        let src_status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1")
            .bind(src_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            src_status == 4 || src_status == 5,
            "source discounted or clawed, got {src_status}"
        );
    }

    // Shape 8: clawback of upgrade (restores surplus row) x
    // clawback of the surplus row itself. Barrier holds buyer.
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r21-s8-{i}@example.com"),
            None,
            Some(plan_b),
            group_id,
        )
        .await;
        let src_tno = format!("R21S8SRC-{i}");
        let src_id = make_order(&pool, buyer, plan_a, 1, 4, &src_tno).await;
        let up_tno = format!("R21S8UP-{i}");
        let up_id = make_order(&pool, buyer, plan_b, 3, 3, &up_tno).await;
        sqlx::query(
            "UPDATE v2_order SET surplus_amount = 500, surplus_order_ids = $1::jsonb WHERE id = $2",
        )
        .bind(format!("[{src_id}]"))
        .bind(up_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO v2_order_open_snapshot (order_id, user_id, plan_id, group_id, expired_at, transfer_enable) VALUES ($1, $2, $3, $4, NOW() + INTERVAL '10 days', 100)")
            .bind(up_id).bind(buyer).bind(plan_a).bind(group_id).execute(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let req_a = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(up_tno.clone()),
            gateway_refund_no: format!("GW21S8A-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let task_a = tokio::spawn(async move { adm.clawback_order(req_a, Some(admin_id)).await });
        wait_blocked(&pool, 1).await;
        let req_b = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(src_tno.clone()),
            gateway_refund_no: format!("GW21S8B-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm2 = admin_store.clone();
        let task_b = tokio::spawn(async move { adm2.clawback_order(req_b, Some(admin_id)).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let res_a = task_a.await.unwrap();
        let res_b = task_b.await.unwrap();
        assert_no_deadlock(&res_a, "clawback upgrade x clawback surplus");
        assert_no_deadlock(&res_b, "clawback upgrade x clawback surplus");
        assert!(res_a.is_ok(), "upgrade claw must succeed: {res_a:?}");
        assert!(res_b.is_ok(), "source claw must succeed: {res_b:?}");
        // Round-22 A22-P2-2: final-state assertions, not just
        // no-deadlock. Upgrade clawed (5) or still completed
        // (3); source clawed (5) or restored completed (3) or
        // still discounted (4) -- never a torn pair where the
        // upgrade is clawed AND the source stays discounted
        // with no clawback anchor.
        let (up_st, src_st): (i16, i16) = sqlx::query_as(
            "SELECT (SELECT status FROM v2_order WHERE id = $1), (SELECT status FROM v2_order WHERE id = $2)",
        )
        .bind(up_id)
        .bind(src_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(up_st == 3 || up_st == 5, "upgrade final {up_st}");
        assert!(
            src_st == 3 || src_st == 4 || src_st == 5,
            "source final {src_st}"
        );
        assert_eq!((up_st, src_st), (5, 5), "both clawed final state");
    }

    // Shape 9: double update_user demote/ban union order.
    // Two extra admins; demote one x ban the other (union =
    // target+inviter+all admins id order). Barrier holds the
    // smaller admin row so both queue in union order.
    for i in 0..5 {
        let adm_a: i64 = sqlx::query_scalar("INSERT INTO v2_user (email, password, token, uuid, is_admin) VALUES ($1, 'h', $2, $3, TRUE) RETURNING id")
            .bind(format!("r21-s9a-{i}@example.com")).bind(Uuid::new_v4().simple().to_string()).bind(Uuid::new_v4()).fetch_one(&pool).await.unwrap();
        let adm_b: i64 = sqlx::query_scalar("INSERT INTO v2_user (email, password, token, uuid, is_admin) VALUES ($1, 'h', $2, $3, TRUE) RETURNING id")
            .bind(format!("r21-s9b-{i}@example.com")).bind(Uuid::new_v4().simple().to_string()).bind(Uuid::new_v4()).fetch_one(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(adm_a.min(adm_b))
            .execute(&mut *hold)
            .await
            .unwrap();
        let spec_a = NormalizedUserUpdate {
            id: adm_a,
            is_admin: Some(false),
            invite_user_id: Some(Some(adm_b)),
            ..Default::default()
        };
        let adm = admin_store.clone();
        let task_a = tokio::spawn(async move { adm.update_user(&spec_a, false).await });
        // Round-22 A22-P2-2: sequential spawn + observe the
        // first racer blocked before spawning the second, so
        // the interleave is staged, not scheduler luck.
        wait_blocked(&pool, 1).await;
        let spec_b = NormalizedUserUpdate {
            id: adm_b,
            banned: Some(true),
            ..Default::default()
        };
        let adm2 = admin_store.clone();
        let task_b = tokio::spawn(async move { adm2.update_user(&spec_b, false).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let res_a = task_a.await.unwrap();
        let res_b = task_b.await.unwrap();
        assert_no_deadlock(&res_a, "double update_user union");
        assert_no_deadlock(&res_b, "double update_user union");
        // Last-admin guard: root admin_id remains, so both may
        // land; never a deadlock, never panel lockout.
        let usable: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM v2_user WHERE is_admin = TRUE AND banned = FALSE",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(usable >= 1, "at least one usable admin remains");
        // Round-22 A22-P2-2: both updates land (root admin
        // remains usable) and the final state is exact.
        assert!(res_a.is_ok(), "demote must succeed: {res_a:?}");
        assert!(res_b.is_ok(), "ban must succeed: {res_b:?}");
        let (a_admin, b_banned): (bool, bool) = sqlx::query_as(
            "SELECT (SELECT is_admin FROM v2_user WHERE id = $1), (SELECT banned FROM v2_user WHERE id = $2)",
        )
        .bind(adm_a)
        .bind(adm_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!a_admin, "adm_a demoted");
        assert!(b_banned, "adm_b banned");
    }

    // Round-26 staging-merged P2 (`round26_pg_coupon_show_fixture`):
    // shapes 1-19 fixture-default audit (third same-family
    // truncation: shape10 transfer -> shape11 quota -> shape13
    // coupon show). Every success assertion vs schema defaults:
    // 1-2 open (order status seeded, no purchase validation);
    // 3/8 clawback (snapshot/commission seeded); 4 update_user;
    // 5-6 gift (template status DEFAULT TRUE, code status 0);
    // 7 either-order, no dual-success assert; 9 demote/ban;
    // 10 create-reject: coupon now show=TRUE so the rejection
    // is provably the cleared entitlement (validate_plan_purchase
    // runs before coupon validation; plan_a show/sell FALSE +
    // renew + unavailable subscription), not Invalid coupon;
    // 11 transfer_enable seeded; 12 open; 13 create: plan_b
    // show/sell flipped below + coupon show=TRUE (the staging
    // round25 panic: show DEFAULT FALSE made create unreachable);
    // 14 free-cancel (coupon show=TRUE, create genuinely races);
    // 15 claw+drop (coupon show=TRUE same family); 16 assign
    // plan_b sellable + register (invite status FALSE = unused);
    // 17/18 destroy + reply-reject (ticket status 0 seeded);
    // 19 reply + create/withdraw-reject (commission seeded for
    // the withdraw sub-shape). Coupon limit_plan_ids/limit_period/
    // limit_use_with_user all NULL = unrestricted. Local no PG:
    // shapes 13-19 still need the staging whole-test rerun.
    // Shape 10: repeat clawback coupon heal x create-order.
    // Round-23 barrier redesign: holder holds the BUYER (not
    // the coupon -- that let clawback queue first and the old
    // ring could never form). Clawback first (advisory+order+
    // coupon, waits buyer); create MUST queue on advisory.
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r21-s10-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let coupon_id: i64 = sqlx::query_scalar("INSERT INTO v2_coupon (code, name, \"type\", value, show, limit_use, started_at, ended_at) VALUES ($1, 'r21', 1, 100, TRUE, 5, NOW() - INTERVAL '1 day', NOW() + INTERVAL '30 days') RETURNING id")
            .bind(format!("R21C-{i}")).fetch_one(&pool).await.unwrap();
        let tno = format!("R21S10-{i}");
        let oid = make_order(&pool, buyer, plan_a, 1, 5, &tno).await;
        sqlx::query(
            "UPDATE v2_order SET coupon_id = $1, coupon_limit_deducted = TRUE WHERE id = $2",
        )
        .bind(coupon_id)
        .bind(oid)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO v2_order_clawback (order_id, trade_no, user_id, admin_id, gateway_refund_no, entitlement_action) VALUES ($1, $2, $3, $4, $5, 'restored_snapshot')")
            .bind(oid).bind(&tno).bind(buyer).bind(admin_id).bind(format!("GW21S10-{i}")).execute(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(tno.clone()),
            gateway_refund_no: format!("GW21S10R-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task = tokio::spawn(async move { adm.clawback_order(req, Some(admin_id)).await });
        wait_blocked(&pool, 1).await;
        let order_store = PgOrderStore::new(pool.clone());
        let code = format!("R21C-{i}");
        let create_task = tokio::spawn(async move {
            order_store
                .create_order_tx(
                    buyer,
                    OrderSaveRequest {
                        plan_id: plan_a,
                        period: "month_price".to_string(),
                        coupon_code: Some(code),
                    },
                    OrderPolicyConfig::default(),
                    now,
                )
                .await
        });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let claw_res = claw_task.await.unwrap();
        let create_res = create_task.await.unwrap();
        assert_no_deadlock(&claw_res, "repeat clawback heal x create coupon");
        assert_no_deadlock(&create_res, "repeat clawback heal x create coupon");
        let marker: bool =
            sqlx::query_scalar("SELECT coupon_limit_deducted FROM v2_order WHERE id = $1")
                .bind(oid)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!marker, "heal cleared deducted marker exactly once");
        // Round-24 staging-merged P2 (`round24_pg_shape10_serial_final`):
        // advisory serialization makes clawback deterministically
        // first; it clears the buyer's entitlement, so the queued
        // create MUST then fail cleanly on subscription availability
        // (staging round23 proved double-success unreachable: create
        // returned a business expiry error, no 40P01). Assert the
        // serial final state instead: no deadlock (above), clawback
        // succeeds, create is a clean business rejection, heal
        // marker cleared exactly once (above), coupon limit is
        // heal-only +1 (5 -> 6, rejected create deducts nothing),
        // and no second order row was created for the buyer.
        let limit_use: Option<i32> =
            sqlx::query_scalar("SELECT limit_use FROM v2_coupon WHERE id = $1")
                .bind(coupon_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(claw_res.is_ok(), "claw heal must succeed: {claw_res:?}");
        assert!(
            create_res.is_err(),
            "create after serial clawback must be cleanly rejected: {create_res:?}"
        );
        assert_eq!(limit_use, Some(6), "coupon limit heal-only");
        let buyer_orders: i64 =
            sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_order WHERE user_id = $1")
                .bind(buyer)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(buyer_orders, 1, "rejected create left no order row");
    }

    // ===== Round-22 A22 shapes (`round22_pg_shapes`) =====
    // Old-code-red reasoning (non-deterministic, staging
    // must run): shapes 11-14 stage the exact interleaves
    // the round-22 audit rings need -- holder barrier +
    // sequential spawn + wait_blocked between racers. On
    // pre-round22 code the first racer holds its first row
    // class and waits the holder, the second takes the
    // complementary class and waits the first; releasing
    // the holder closes the ring (40P01) in the staged
    // order. Queue order can still vary, so red on old
    // code is probable, not guaranteed -- labelled as such.
    // Shape 11: GATEWAY top-up open x assign(current plan).
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r22-s11-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        // Round-25 staging-merged P2 (`round25_pg_shape11_fixture`):
        // the fixture plan is not show/sell (schema defaults), so a
        // same-plan assign takes the renew path, which requires an
        // available subscription -- make_user leaves
        // transfer_enable = 0, making `assign must succeed`
        // deterministically unreachable (staging round24 panic).
        // Seed a live quota so assign is genuinely reachable. Scoped
        // to this shape: a global fixture change would flip shape
        // 10's serial final state (create after clawback).
        sqlx::query("UPDATE v2_user SET transfer_enable = 100 WHERE id = $1")
            .bind(buyer)
            .execute(&pool)
            .await
            .unwrap();
        let tno = format!("R22S11-{i}");
        let top_id = make_order(&pool, buyer, 0, 5, 1, &tno).await;
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_plan WHERE id = $1 FOR UPDATE")
            .bind(plan_a)
            .execute(&mut *hold)
            .await
            .unwrap();
        let order_store = PgOrderStore::new(pool.clone());
        let gw_task = tokio::spawn(async move {
            order_store
                .open_processing_order_tx(top_id, OrderPolicyConfig::default(), now)
                .await
        });
        wait_blocked(&pool, 1).await;
        let (req, spec) = assign_req(buyer, plan_a, format!("R22S11A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let gw_res = gw_task.await.unwrap();
        let assign_res = assign_task.await.unwrap();
        assert_no_deadlock(&gw_res, "gateway topup open x assign(cur)");
        assert_no_deadlock(&assign_res, "gateway topup open x assign(cur)");
        assert!(gw_res.is_ok(), "gateway topup must succeed: {gw_res:?}");
        assert!(assign_res.is_ok(), "assign must succeed: {assign_res:?}");
        let balance: i64 = sqlx::query_scalar("SELECT balance FROM v2_user WHERE id = $1")
            .bind(buyer)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(balance, 1000, "gateway topup credited exactly once");
    }
    // Shape 12: shape-7 variant, snapshot plan == target
    // plan (buyer already on plan_b, source snapshot plan_b).
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r22-s12-{i}@example.com"),
            None,
            Some(plan_b),
            group_id,
        )
        .await;
        let src_tno = format!("R22S12SRC-{i}");
        let src_id = make_order(&pool, buyer, plan_b, 1, 3, &src_tno).await;
        sqlx::query("INSERT INTO v2_order_open_snapshot (order_id, user_id, plan_id, group_id, expired_at, transfer_enable) VALUES ($1, $2, $3, $4, NOW() + INTERVAL '10 days', 100)")
            .bind(src_id).bind(buyer).bind(plan_b).bind(group_id).execute(&pool).await.unwrap();
        let up_tno = format!("R22S12UP-{i}");
        let up_id = make_order(&pool, buyer, plan_b, 3, 1, &up_tno).await;
        sqlx::query(
            "UPDATE v2_order SET surplus_amount = 500, surplus_order_ids = $1::jsonb WHERE id = $2",
        )
        .bind(format!("[{src_id}]"))
        .bind(up_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let order_store = PgOrderStore::new(pool.clone());
        let gw_task = tokio::spawn(async move {
            order_store
                .open_processing_order_tx(up_id, OrderPolicyConfig::default(), now)
                .await
        });
        wait_blocked(&pool, 1).await;
        let claw_req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(src_tno.clone()),
            gateway_refund_no: format!("GW22S12-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task =
            tokio::spawn(async move { adm.clawback_order(claw_req, Some(admin_id)).await });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let gw_res = gw_task.await.unwrap();
        let claw_res = claw_task.await.unwrap();
        assert_no_deadlock(&gw_res, "open x clawback snapshot=target");
        assert!(gw_res.is_ok(), "gateway open must succeed: {gw_res:?}");
        assert_no_deadlock(&claw_res, "open x clawback snapshot=target");
        let src_status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1")
            .bind(src_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            src_status == 4 || src_status == 5,
            "source discounted or clawed, got {src_status}"
        );
    }
    // Shape 13: three-way open x clawback-with-coupon x
    // create same coupon + same target plan.
    // Round-25 staging-merged P2 (`round25_pg_shape11_fixture`):
    // same-family unreachable-assertion audit for shapes 12-18.
    // Shape 13's create (buyer2, no plan, buying plan_b) and shape
    // 16's assign (inviter plan_a -> plan_b) are NEW purchases of a
    // plan the fixture left show/sell = FALSE, so both success
    // assertions were deterministically unreachable too. Flip
    // plan_b sellable from here on (shapes 1-12 already ran; shape
    // 10's serial final state is untouched). Shapes 12/14/15/17/18
    // success assertions do not pass purchase validation (open /
    // clawback / ticket / destroy paths) and were audited reachable
    // as-is.
    sqlx::query("UPDATE v2_plan SET show = TRUE, sell = TRUE WHERE id = $1")
        .bind(plan_b)
        .execute(&pool)
        .await
        .unwrap();
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r22-s13-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let buyer2 = make_user(
            &pool,
            format!("r22-s13b-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let coupon_id: i64 = sqlx::query_scalar("INSERT INTO v2_coupon (code, name, \"type\", value, show, limit_use, started_at, ended_at) VALUES ($1, 'r22', 1, 100, TRUE, 5, NOW() - INTERVAL '1 day', NOW() + INTERVAL '30 days') RETURNING id")
            .bind(format!("R22C13-{i}")).fetch_one(&pool).await.unwrap();
        let src_tno = format!("R22S13SRC-{i}");
        let src_id = make_order(&pool, buyer, plan_a, 1, 3, &src_tno).await;
        sqlx::query(
            "UPDATE v2_order SET coupon_id = $1, coupon_limit_deducted = TRUE WHERE id = $2",
        )
        .bind(coupon_id)
        .bind(src_id)
        .execute(&pool)
        .await
        .unwrap();
        let up_tno = format!("R22S13UP-{i}");
        let up_id = make_order(&pool, buyer, plan_b, 3, 1, &up_tno).await;
        sqlx::query(
            "UPDATE v2_order SET surplus_amount = 500, surplus_order_ids = $1::jsonb WHERE id = $2",
        )
        .bind(format!("[{src_id}]"))
        .bind(up_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let order_store = PgOrderStore::new(pool.clone());
        let gw_task = tokio::spawn(async move {
            order_store
                .open_processing_order_tx(up_id, OrderPolicyConfig::default(), now)
                .await
        });
        wait_blocked(&pool, 1).await;
        let claw_req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(src_tno.clone()),
            gateway_refund_no: format!("GW22S13-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task =
            tokio::spawn(async move { adm.clawback_order(claw_req, Some(admin_id)).await });
        wait_blocked(&pool, 2).await;
        let order_store2 = PgOrderStore::new(pool.clone());
        let code = format!("R22C13-{i}");
        let create_task = tokio::spawn(async move {
            order_store2
                .create_order_tx(
                    buyer2,
                    OrderSaveRequest {
                        plan_id: plan_b,
                        period: "month_price".to_string(),
                        coupon_code: Some(code),
                    },
                    OrderPolicyConfig::default(),
                    now,
                )
                .await
        });
        wait_advisory_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let gw_res = gw_task.await.unwrap();
        let claw_res = claw_task.await.unwrap();
        let create_res = create_task.await.unwrap();
        assert_no_deadlock(&gw_res, "three-way open");
        assert!(gw_res.is_ok(), "three-way open must succeed: {gw_res:?}");
        assert!(
            create_res.is_ok(),
            "three-way create must succeed: {create_res:?}"
        );
        assert_no_deadlock(&claw_res, "three-way clawback");
        assert_no_deadlock(&create_res, "three-way create");
        let limit_use: Option<i32> =
            sqlx::query_scalar("SELECT limit_use FROM v2_coupon WHERE id = $1")
                .bind(coupon_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            matches!(limit_use, Some(4..=6)),
            "coupon limit net sane, got {limit_use:?}"
        );
    }
    // Shape 14: admin free inline-cancel x create same
    // coupon + same plan.
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r22-s14-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let buyer2 = make_user(
            &pool,
            format!("r22-s14b-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let coupon_id: i64 = sqlx::query_scalar("INSERT INTO v2_coupon (code, name, \"type\", value, show, limit_use, started_at, ended_at) VALUES ($1, 'r22', 1, 100, TRUE, 5, NOW() - INTERVAL '1 day', NOW() + INTERVAL '30 days') RETURNING id")
            .bind(format!("R22C14-{i}")).fetch_one(&pool).await.unwrap();
        let src_tno = format!("R22S14SRC-{i}");
        let src_id = make_order(&pool, buyer, plan_a, 1, 5, &src_tno).await;
        sqlx::query("INSERT INTO v2_order_clawback (order_id, trade_no, user_id, admin_id, gateway_refund_no, entitlement_action) VALUES ($1, $2, $3, $4, $5, 'restored_snapshot')")
            .bind(src_id).bind(&src_tno).bind(buyer).bind(admin_id).bind(format!("GW22S14-{i}")).execute(&pool).await.unwrap();
        let free_tno = format!("R22S14FREE-{i}");
        let free_id = make_order(&pool, buyer, plan_b, 3, 1, &free_tno).await;
        sqlx::query("UPDATE v2_order SET total_amount = 0, coupon_id = $1, coupon_limit_deducted = TRUE, surplus_amount = 500, surplus_order_ids = $2::jsonb WHERE id = $3")
            .bind(coupon_id).bind(format!("[{src_id}]")).bind(free_id).execute(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let ops = ops_store.clone();
        let free_tno2 = free_tno.clone();
        let open_task =
            tokio::spawn(async move { ops.open_order_tx(&free_tno2, now, open_policy).await });
        wait_blocked(&pool, 1).await;
        let order_store = PgOrderStore::new(pool.clone());
        let code = format!("R22C14-{i}");
        let create_task = tokio::spawn(async move {
            order_store
                .create_order_tx(
                    buyer2,
                    OrderSaveRequest {
                        plan_id: plan_b,
                        period: "month_price".to_string(),
                        coupon_code: Some(code),
                    },
                    OrderPolicyConfig::default(),
                    now,
                )
                .await
        });
        wait_blocked(&pool, 2).await;
        hold.commit().await.unwrap();
        let open_res = open_task.await.unwrap();
        let create_res = create_task.await.unwrap();
        assert_no_deadlock(&open_res, "admin free inline-cancel x create");
        assert_no_deadlock(&create_res, "admin free inline-cancel x create");
        let free_status: i16 = sqlx::query_scalar("SELECT status FROM v2_order WHERE id = $1")
            .bind(free_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(free_status, 2, "free order cancelled inline");
    }
    // ===== Round-23 A23 shapes 15-17 (`round23_pg_shapes`) =====
    // Each stages holder-row + first racer (advisory, waits
    // holder) + second racer that MUST advisory-queue. A
    // dropped advisory join on either side makes the advisory
    // wait time out red (reasoning labelled; local no PG).
    // Shape 15: drop referenced coupon x clawback its order.
    for i in 0..5 {
        let buyer = make_user(
            &pool,
            format!("r23-s15-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let coupon_id: i64 = sqlx::query_scalar("INSERT INTO v2_coupon (code, name, \"type\", value, show, limit_use, started_at, ended_at) VALUES ($1, 'r23', 1, 100, TRUE, 5, NOW() - INTERVAL '1 day', NOW() + INTERVAL '30 days') RETURNING id")
            .bind(format!("R23C15-{i}")).fetch_one(&pool).await.unwrap();
        let tno = format!("R23S15-{i}");
        let oid = make_order(&pool, buyer, plan_a, 1, 3, &tno).await;
        sqlx::query(
            "UPDATE v2_order SET coupon_id = $1, coupon_limit_deducted = TRUE WHERE id = $2",
        )
        .bind(coupon_id)
        .bind(oid)
        .execute(&pool)
        .await
        .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(buyer)
            .execute(&mut *hold)
            .await
            .unwrap();
        let req = OrderClawbackRequest {
            reconciliation_id: None,
            trade_no: Some(tno.clone()),
            gateway_refund_no: format!("GW23S15-{i}"),
            refund_amount: Some(1000),
            confirm_refund_returned: true,
        };
        let adm = admin_store.clone();
        let claw_task = tokio::spawn(async move { adm.clawback_order(req, Some(admin_id)).await });
        wait_blocked(&pool, 1).await;
        let adm2 = admin_store.clone();
        let drop_task = tokio::spawn(async move { adm2.drop_coupon(coupon_id).await });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let claw_res = claw_task.await.unwrap();
        let drop_res = drop_task.await.unwrap();
        assert_no_deadlock(&claw_res, "drop coupon x clawback");
        assert_no_deadlock(&drop_res, "drop coupon x clawback");
        assert!(claw_res.is_ok(), "claw must succeed: {claw_res:?}");
        assert!(drop_res.unwrap(), "coupon dropped after claw");
        let left: Option<i64> = sqlx::query_scalar("SELECT coupon_id FROM v2_order WHERE id = $1")
            .bind(oid)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, None, "cascade nulled order coupon");
    }
    // Shape 16: invite registration (try-out plan) x assign
    // inviter onto same plan.
    for i in 0..5 {
        use xboard_core::services::passport::{
            CreateUserSpec, PassportStore, PgRedisPassportStore,
        };
        let inviter = make_user(
            &pool,
            format!("r23-s16inv-{i}@example.com"),
            None,
            Some(plan_a),
            group_id,
        )
        .await;
        let code = format!("R23INV{i}");
        sqlx::query("INSERT INTO v2_invite_code (user_id, code, status) VALUES ($1, $2, FALSE)")
            .bind(inviter)
            .bind(&code)
            .execute(&pool)
            .await
            .unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(inviter)
            .execute(&mut *hold)
            .await
            .unwrap();
        let (req, spec) = assign_req(inviter, plan_b, format!("R23S16A-{i}"));
        let ops = ops_store.clone();
        let assign_task =
            tokio::spawn(async move { ops.assign_order_locked_round18(&req, &spec).await });
        wait_blocked(&pool, 1).await;
        let pool2 = pool.clone();
        let email = format!("r23-s16new-{i}@example.com");
        let reg_task = tokio::spawn(async move {
            PgRedisPassportStore::new(pool2)
                .create_user_transactional(CreateUserSpec {
                    email,
                    password_hash: "h".to_string(),
                    invite_code: Some(code),
                    invite_force: true,
                    invite_never_expire: false,
                    uuid: Uuid::new_v4(),
                    subscription_token: Uuid::new_v4().simple().to_string(),
                    remind_expire: false,
                    remind_traffic: false,
                    plan_id: Some(plan_b),
                    group_id: Some(group_id),
                    transfer_enable: 100,
                    speed_limit: None,
                    device_limit: None,
                    expired_at: None,
                    last_login_ip: None,
                })
                .await
        });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let assign_res = assign_task.await.unwrap();
        let reg_res = reg_task.await.unwrap();
        assert_no_deadlock(&assign_res, "register x assign inviter");
        assert_no_deadlock(&reg_res, "register x assign inviter");
        assert!(assign_res.is_ok(), "assign must succeed: {assign_res:?}");
        let new_user = reg_res.expect("register must succeed");
        assert_eq!(new_user.invite_user_id, Some(inviter));
        assert_eq!(new_user.plan_id, Some(plan_b));
    }
    // Shape 17: user ticket reply x destroy_user.
    for i in 0..5 {
        use xboard_core::services::ticket::{PgTicketStore, TicketStore};
        let victim = make_user(
            &pool,
            format!("r23-s17-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let ticket_id: i64 = sqlx::query_scalar("INSERT INTO v2_ticket (user_id, subject, level, status, reply_status, last_reply_user_id) VALUES ($1, 'r23', 0, 0, 0, $1) RETURNING id")
            .bind(victim).fetch_one(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(victim)
            .execute(&mut *hold)
            .await
            .unwrap();
        let adm = admin_store.clone();
        let destroy_task = tokio::spawn(async move { adm.destroy_user(victim).await });
        wait_blocked(&pool, 1).await;
        let pool2 = pool.clone();
        let reply_task = tokio::spawn(async move {
            PgTicketStore::new(pool2)
                .reply_user_ticket_tx(victim, ticket_id, "hi".to_string(), Vec::new(), false)
                .await
        });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let destroy_res = destroy_task.await.unwrap();
        let reply_res = reply_task.await.unwrap();
        assert_no_deadlock(&destroy_res, "reply x destroy");
        assert_no_deadlock(&reply_res, "reply x destroy");
        assert!(destroy_res.unwrap(), "user destroyed first");
        assert!(reply_res.is_err(), "reply after destroy must fail cleanly");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_user WHERE id = $1")
            .bind(victim)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }
    // Shape 18 (`round24_ticket_third_reply_advisory`): staff reply
    // via the admin_ops third implementation x destroy_user(staff).
    // Holder holds staff; destroy first (advisory, waits staff);
    // admin_ops reply MUST queue on advisory -- if that path ever
    // loses the advisory lock it takes the ticket row and waits
    // the staff KEY SHARE, nobody waits advisory, and
    // wait_advisory_blocked times out (deterministic red), instead
    // of the old ticket<->user ring closing as 40P01.
    for i in 0..5 {
        let owner = make_user(
            &pool,
            format!("r24-s18-owner-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let staff = make_user(
            &pool,
            format!("r24-s18-staff-{i}@example.com"),
            None,
            None,
            group_id,
        )
        .await;
        let ticket_id: i64 = sqlx::query_scalar("INSERT INTO v2_ticket (user_id, subject, level, status, reply_status, last_reply_user_id) VALUES ($1, 'r24', 0, 0, 0, $2) RETURNING id")
            .bind(owner).bind(staff).fetch_one(&pool).await.unwrap();
        let mut hold = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(staff)
            .execute(&mut *hold)
            .await
            .unwrap();
        let adm = admin_store.clone();
        let destroy_task = tokio::spawn(async move { adm.destroy_user(staff).await });
        wait_blocked(&pool, 1).await;
        let ops = ops_store.clone();
        let reply_task = tokio::spawn(async move {
            ops.add_ticket_reply_tx(ticket_id, staff, "hi", Vec::new(), true)
                .await
        });
        wait_advisory_blocked(&pool, 1).await;
        hold.commit().await.unwrap();
        let destroy_res = destroy_task.await.unwrap();
        let reply_res = reply_task.await.unwrap();
        assert_no_deadlock(&destroy_res, "admin_ops reply x destroy staff");
        assert_no_deadlock(&reply_res, "admin_ops reply x destroy staff");
        assert!(destroy_res.unwrap(), "staff destroyed first");
        assert!(
            reply_res.is_err(),
            "reply by destroyed staff must fail cleanly"
        );
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_user WHERE id = $1")
            .bind(staff)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0);
        // Ticket survives (owner intact); no reply message landed.
        let msgs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*)::bigint FROM v2_ticket_message WHERE ticket_id = $1",
        )
        .bind(ticket_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(msgs, 0, "destroyed staff reply left no message");
    }
    // Shape 19 (`round25_ticket_create_advisory`): user reply to an
    // open ticket x create-ticket / withdraw-ticket by the same
    // user. Holder holds the user row; reply first (advisory +
    // ticket lock, message INSERT waits the user FK KEY SHARE);
    // create/withdraw MUST queue on advisory -- if either entry
    // loses the advisory join it waits the user FOR UPDATE
    // instead, nobody waits advisory, and wait_advisory_blocked
    // times out (deterministic red) instead of the old
    // user<->ticket ring closing as 40P01. Serial final state:
    // reply succeeds, create/withdraw is then cleanly rejected
    // (an open ticket already exists), exactly one ticket and
    // one message for the user.
    for i in 0..5 {
        use xboard_core::services::ticket::{PgTicketStore, TicketStore};
        for withdraw in [false, true] {
            let user = make_user(
                &pool,
                format!("r25-s19-{i}-{withdraw}@example.com"),
                None,
                None,
                group_id,
            )
            .await;
            if withdraw {
                sqlx::query("UPDATE v2_user SET commission_balance = 10000 WHERE id = $1")
                    .bind(user)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let ticket_id: i64 = sqlx::query_scalar("INSERT INTO v2_ticket (user_id, subject, level, status, reply_status, last_reply_user_id) VALUES ($1, 'r25', 0, 0, 0, $1) RETURNING id")
                .bind(user).fetch_one(&pool).await.unwrap();
            let mut hold = pool.begin().await.unwrap();
            sqlx::query("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(user)
                .execute(&mut *hold)
                .await
                .unwrap();
            let pool2 = pool.clone();
            let reply_task = tokio::spawn(async move {
                PgTicketStore::new(pool2)
                    .reply_user_ticket_tx(user, ticket_id, "hi".to_string(), Vec::new(), false)
                    .await
            });
            wait_blocked(&pool, 1).await;
            let pool3 = pool.clone();
            let create_task = tokio::spawn(async move {
                let store = PgTicketStore::new(pool3);
                if withdraw {
                    store
                        .create_withdraw_ticket_tx(
                            user,
                            "withdraw".to_string(),
                            "alipay".to_string(),
                            "user@example.com".to_string(),
                            100,
                            10000,
                            0,
                        )
                        .await
                        .map(|_| ())
                } else {
                    store
                        .create_ticket_tx(
                            user,
                            "new".to_string(),
                            0,
                            "hello".to_string(),
                            Vec::new(),
                        )
                        .await
                        .map(|_| ())
                }
            });
            wait_advisory_blocked(&pool, 1).await;
            hold.commit().await.unwrap();
            let reply_res = reply_task.await.unwrap();
            let create_res = create_task.await.unwrap();
            assert_no_deadlock(&reply_res, "reply x create/withdraw ticket");
            assert_no_deadlock(&create_res, "reply x create/withdraw ticket");
            assert!(reply_res.is_ok(), "reply must succeed: {reply_res:?}");
            assert!(
                create_res.is_err(),
                "create after serial reply must be cleanly rejected \
                 (open ticket exists): {create_res:?}"
            );
            let (tickets, messages): (i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*)::bigint FROM v2_ticket WHERE user_id = $1), \
                        (SELECT COUNT(*)::bigint FROM v2_ticket_message WHERE user_id = $1)",
            )
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(tickets, 1, "exactly the original ticket remains");
            assert_eq!(messages, 1, "exactly the reply message landed");
        }
    }
}
