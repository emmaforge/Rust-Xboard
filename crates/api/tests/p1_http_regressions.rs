use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::types::Json;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::build_router;
use xboard_api::state::AppState;
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::error::{AppError, AppResult};
use xboard_core::models::{Order, Payment, Plan, Server, ServerMachine, ServerType, User};
use xboard_core::payments::{PaymentGatewayRegistry, join_raw_sorted, md5_hex};
use xboard_core::services::order::{
    AdminOrderAssignRequest, CheckoutPrepareResult, OrderPolicyConfig, OrderSaveRequest,
    OrderService, OrderStore, OrderWithPlanList, OrderWithRelations, PaidOutcome,
    PossibleDuplicateAfterFallbackAlert, attempt_validation_applies,
    match_any_unexpired_attempt_exact,
};
use xboard_core::services::payment::{PaymentService, PaymentStore, compute_handling_amount};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug)]
struct PaymentAttempt {
    order_id: i64,
    payment_id: i64,
    handling_amount: Option<i64>,
    payable_amount: i64,
}

#[derive(Clone, Debug)]
struct ReconciliationEntry {
    id: i64,
    order_id: i64,
    trade_no: String,
    payment_id: i64,
    callback_no: String,
    paid_amount: i64,
    reason: String,
    notes: String,
}

#[derive(Default)]
struct HttpP1Db {
    users: Vec<User>,
    payments: Vec<Payment>,
    orders: Vec<Order>,
    attempts: Vec<PaymentAttempt>,
    reconciliations: Vec<ReconciliationEntry>,
    next_recon_id: i64,
}

impl HttpP1Db {
    /// Mirror the PG reconciliation upsert: same dedup key
    /// `(order_id, payment_id, callback_no)`, and on conflict refresh
    /// the money/reason/notes fields instead of keeping the first row
    /// (R-L5/R2-L1). Returns `(reconciliation_id, inserted)` so the
    /// AU-L2 branch can populate alert metadata only on first creation,
    /// exactly like the PG writer.
    #[allow(clippy::too_many_arguments)]
    fn upsert_reconciliation(
        &mut self,
        order_id: i64,
        trade_no: &str,
        payment_id: i64,
        callback_no: String,
        paid_amount: i64,
        reason: &str,
        notes: String,
    ) -> (i64, bool) {
        if let Some(row) = self.reconciliations.iter_mut().find(|r| {
            r.order_id == order_id && r.payment_id == payment_id && r.callback_no == callback_no
        }) {
            row.paid_amount = paid_amount;
            row.reason = reason.to_string();
            row.notes = notes;
            return (row.id, false);
        }
        self.next_recon_id += 1;
        let id = self.next_recon_id;
        self.reconciliations.push(ReconciliationEntry {
            id,
            order_id,
            trade_no: trade_no.to_string(),
            payment_id,
            callback_no,
            paid_amount,
            reason: reason.to_string(),
            notes,
        });
        (id, true)
    }
}

#[derive(Clone, Default)]
struct HttpP1Harness {
    db: Arc<Mutex<HttpP1Db>>,
}

impl SettingStore for HttpP1Harness {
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
        let mut m = HashMap::new();
        m.insert(
            "app_url".to_string(),
            Some("https://panel.example.com".to_string()),
        );
        m.insert("app_name".to_string(), Some("XboardTest".to_string()));
        Box::pin(async move { Ok(m) })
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

impl AuthRepository for HttpP1Harness {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async move {
            Ok(self
                .db
                .lock()
                .await
                .users
                .iter()
                .find(|u| u.id == user_id)
                .map(AuthenticatedUser::from))
        })
    }
    fn find_user_by_sanctum_hash(
        &self,
        _token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async { Ok(None) })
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

impl PaymentStore for HttpP1Harness {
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

    // R-M8 fallout: the behaviour gate treats a missing `v2_plugins` row
    // as disabled, and this harness has no plugin table — it models a
    // fresh install where the Phase 0 migration seeded the builtins as
    // enabled, so every plugin lookup reports enabled.
    fn is_plugin_enabled(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        Box::pin(async { Ok(Some(true)) })
    }
}

impl OrderStore for HttpP1Harness {
    fn create_order_tx(
        &self,
        _user_id: i64,
        _req: OrderSaveRequest,
        _policy: OrderPolicyConfig,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<Order>> {
        Box::pin(async { Err(AppError::business(400, 400, "unused")) })
    }

    fn prepare_checkout_tx(
        &self,
        user_id: i64,
        trade_no: String,
        payment: Option<Payment>,
        _currency: Option<String>,
    ) -> BoxFuture<'_, AppResult<CheckoutPrepareResult>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let idx = db
                .orders
                .iter()
                .position(|o| o.trade_no == trade_no && o.user_id == user_id && o.status == 0)
                .ok_or_else(|| {
                    AppError::business(400, 400, "Order does not exist or has been paid")
                })?;
            let pay = payment
                .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;
            let total_amount = db.orders[idx].total_amount;
            let order_id = db.orders[idx].id;
            let handling = compute_handling_amount(
                total_amount,
                pay.handling_fee_fixed,
                pay.handling_fee_percent_bps,
            );
            let payable = total_amount.saturating_add(handling.unwrap_or(0));
            db.attempts.push(PaymentAttempt {
                order_id,
                payment_id: pay.id,
                handling_amount: handling,
                payable_amount: payable,
            });
            db.orders[idx].handling_amount = handling;
            db.orders[idx].payment_id = Some(pay.id);
            Ok(CheckoutPrepareResult::RequiresGateway {
                order: Box::new(db.orders[idx].clone()),
                payable_total_amount: payable,
                checkout_attempt_id: None,
            })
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
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let order = trade_no
                .as_deref()
                .and_then(|tno| db.orders.iter().find(|o| o.trade_no == tno).cloned())
                .or_else(|| {
                    db.orders
                        .iter()
                        .find(|o| {
                            o.payment_id == Some(payment_id)
                                && o.callback_no.as_deref() == Some(callback_no.trim())
                        })
                        .cloned()
                });
            let Some(order) = order else {
                return Ok(None);
            };
            let recon_cb = if callback_no.trim().is_empty() {
                format!("gwrecon-{payment_id}-{}", order.id)
            } else {
                format!("{}:{reason}", callback_no.trim())
            };
            let (recon_id, inserted) = db.upsert_reconciliation(
                order.id,
                &order.trade_no,
                payment_id,
                recon_cb,
                amount_cents.max(0),
                &reason,
                format!("gateway event {reason}"),
            );
            Ok(Some((recon_id, order.trade_no, inserted)))
        })
    }

    fn mark_paid_and_open_tx(
        &self,
        trade_no: String,
        callback_no: String,
        paid_amount_cents: Option<i64>,
        verified_payment_id: Option<i64>,
        _verified_currency: Option<String>,
        verified_user_id: Option<i64>,
        _policy: OrderPolicyConfig,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<PaidOutcome>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let idx = db
                .orders
                .iter()
                .position(|o| o.trade_no == trade_no)
                .ok_or_else(|| AppError::business(400, 400202, "order is not found"))?;
            let order = db.orders[idx].clone();
            // AQ-L1: same owner check as the PG implementation.
            // F-AT-4: like production, a mismatch records a
            // `user_mismatch` reconciliation row and acks the
            // gateway instead of a bare 400.
            if let Some(uid) = verified_user_id
                && uid != order.user_id
            {
                let Some(pid) = verified_payment_id.or(order.payment_id) else {
                    return Err(AppError::business(400, 400, "Payment user mismatch"));
                };
                let recon_cb = {
                    let t = callback_no.trim();
                    if t.is_empty() {
                        format!("usermismatch-{pid}-{}-{uid}", order.id)
                    } else {
                        t.to_string()
                    }
                };
                let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                let expected_cents = order.amount_with_handling();
                let notes = format!(
                    "user_mismatch for order {} (payment_id={}, callback_no={}, paid_cents={}, expected_cents={}); expected_user_id={}, callback_user_id={}",
                    order.trade_no, pid, recon_cb, paid_cents, expected_cents, order.user_id, uid
                );
                let (recon_id, inserted) = db.upsert_reconciliation(
                    order.id,
                    &order.trade_no,
                    pid,
                    recon_cb,
                    paid_cents,
                    "user_mismatch",
                    notes,
                );
                return Ok(PaidOutcome::AmountMismatchRecorded {
                    order_id: order.id,
                    trade_no: order.trade_no,
                    reconciliation_id: recon_id,
                    paid_amount_cents: paid_cents,
                    expected_amount_cents: expected_cents,
                    reason: "user_mismatch".to_string(),
                    inserted,
                });
            }

            let trimmed_cb = callback_no.trim().to_string();
            let mut settled_handling = order.handling_amount;
            if attempt_validation_applies(order.status) {
                let attempts: Vec<_> = db
                    .attempts
                    .iter()
                    .rev()
                    .filter(|a| a.order_id == order.id && Some(a.payment_id) == verified_payment_id)
                    .take(50)
                    .map(|a| (a.handling_amount, a.payable_amount, None, None))
                    .collect();
                let expected = if let Some(latest) = attempts.first() {
                    settled_handling = latest.0;
                    latest.1
                } else {
                    if verified_payment_id.is_some() && verified_payment_id != order.payment_id {
                        let message = if order.payment_id.is_some() {
                            "Payment channel mismatch"
                        } else {
                            "Order has no bound payment channel"
                        };
                        return Err(AppError::business(400, 400, message));
                    }
                    order.amount_with_handling()
                };
                if let Some(paid) = paid_amount_cents {
                    if let Some(matched) = match_any_unexpired_attempt_exact(&attempts, paid, now) {
                        settled_handling = matched.0;
                    } else if !attempts.is_empty() || paid != expected {
                        let pid = verified_payment_id.or(order.payment_id).ok_or_else(|| {
                            AppError::business(400, 400, "Payment amount mismatch")
                        })?;
                        let key = if trimmed_cb.is_empty() {
                            format!("mismatch-{pid}-{}-{paid}", order.id)
                        } else {
                            trimmed_cb
                        };
                        let (reconciliation_id, inserted) = db.upsert_reconciliation(
                            order.id,
                            &order.trade_no,
                            pid,
                            key,
                            paid,
                            "amount_mismatch",
                            format!("paid_cents={paid}, expected_cents={expected}"),
                        );
                        return Ok(PaidOutcome::AmountMismatchRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id,
                            paid_amount_cents: paid,
                            expected_amount_cents: expected,
                            reason: "amount_mismatch".into(),
                            inserted,
                        });
                    }
                }
            }

            if order.status == Order::STATUS_CANCELLED {
                if let Some(vpid) = verified_payment_id {
                    let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                    // R2-L1 mirror: the synthetic key carries the
                    // amount, exactly like PG (`late-{vpid}-{id}-{paid}`).
                    let recon_cb = if trimmed_cb.is_empty() {
                        format!("late-{vpid}-{}-{paid_cents}", order.id)
                    } else {
                        trimmed_cb.clone()
                    };
                    let notes = format!(
                        "Verified gateway callback received for cancelled order {} (payment_id={}, callback_no={}, paid_cents={})",
                        order.trade_no, vpid, recon_cb, paid_cents
                    );
                    let (recon_id, inserted) = db.upsert_reconciliation(
                        order.id,
                        &order.trade_no,
                        vpid,
                        recon_cb,
                        paid_cents,
                        "late_payment_after_cancel",
                        notes,
                    );
                    return Ok(PaidOutcome::LatePaymentRecorded {
                        order_id: order.id,
                        trade_no: order.trade_no,
                        reconciliation_id: recon_id,
                        paid_amount_cents: paid_cents,
                        reason: "late_payment_after_cancel".to_string(),
                        inserted,
                    });
                }
                return Err(AppError::business(409, 409, "Order has been cancelled"));
            }

            if matches!(
                order.status,
                Order::STATUS_COMPLETED | Order::STATUS_DISCOUNTED
            ) {
                let mut fallback_duplicate_alert = None;
                if let Some(vpid) = verified_payment_id {
                    let same_channel = order.payment_id == Some(vpid);
                    // F-AV-4: mirror the PG COMPLETED branch (F-AT-2,
                    // decided 2026-12-11, option 2: ack + reconciliation
                    // row): a `trade_no` callback_no is the same payment
                    // in either direction. A match that relies only on
                    // the stored-side `trade_no` disjunct (stored
                    // callback_no == trade_no) is still acked, but now
                    // also writes a
                    // `possible_duplicate_after_fallback`
                    // reconciliation row for operator review — the
                    // stored data cannot tell the same session's PI
                    // event apart from a genuinely distinct second
                    // payment. An exact `callback_no` match — or a
                    // plain retry of the fallback session event —
                    // writes no row. This harness mirrors the CURRENT
                    // PG behaviour.
                    let exact_same_cb = trimmed_cb.is_empty()
                        || order.callback_no.as_deref() == Some(trimmed_cb.as_str());
                    let stored_trade_no_fallback = !exact_same_cb
                        && order.callback_no.as_deref() == Some(order.trade_no.as_str());
                    let same_cb =
                        exact_same_cb || stored_trade_no_fallback || trimmed_cb == order.trade_no;
                    if !(same_channel && same_cb) {
                        let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                        // R2-L1 mirror: synthetic key carries the
                        // amount, exactly like PG
                        // (`dup-{vpid}-{id}-{paid_cents}`).
                        let recon_cb = if trimmed_cb.is_empty() {
                            format!("dup-{vpid}-{}-{paid_cents}", order.id)
                        } else {
                            trimmed_cb.clone()
                        };
                        let notes = format!(
                            "Distinct verified gateway payment received for already-completed order {} (settled payment_id={:?}, callback_no={:?}; incoming payment_id={}, callback_no={}, paid_cents={})",
                            order.trade_no,
                            order.payment_id,
                            order.callback_no,
                            vpid,
                            recon_cb,
                            paid_cents
                        );
                        let (recon_id, inserted) = db.upsert_reconciliation(
                            order.id,
                            &order.trade_no,
                            vpid,
                            recon_cb,
                            paid_cents,
                            "duplicate_payment_after_complete",
                            notes,
                        );
                        return Ok(PaidOutcome::LatePaymentRecorded {
                            order_id: order.id,
                            trade_no: order.trade_no,
                            reconciliation_id: recon_id,
                            paid_amount_cents: paid_cents,
                            reason: "duplicate_payment_after_complete".to_string(),
                            inserted,
                        });
                    }
                    // AU-L2 mirror: stored-side trade_no fallback match
                    // — ack normally (the `AlreadyProcessed` return
                    // below), but write the distinct-reason row, same
                    // dedup key as the duplicate branch so a retry of
                    // the PI event refreshes the row (paid_amount /
                    // reason / notes, via `upsert_reconciliation`)
                    // instead of adding a second one. BH-L1 mirror:
                    // alert metadata is populated only on first insert.
                    // `trimmed_cb` is non-empty here by construction.
                    if same_channel && stored_trade_no_fallback {
                        let paid_cents = paid_amount_cents.unwrap_or(0).max(0);
                        let expected_cents = order.amount_with_handling();
                        let notes = format!(
                            "possible_duplicate_after_fallback for order {} (payment_id={}, callback_no={}, paid_cents={}, expected_cents={}); matched only via the stored trade_no fallback (stored callback_no == trade_no, settled payment_id={:?}); this may be the same payment's payment_intent event or a genuinely distinct second payment — review in the gateway dashboard: refund if distinct, confirm if the same payment",
                            order.trade_no,
                            vpid,
                            trimmed_cb,
                            paid_cents,
                            expected_cents,
                            order.payment_id
                        );
                        let (reconciliation_id, inserted) = db.upsert_reconciliation(
                            order.id,
                            &order.trade_no,
                            vpid,
                            trimmed_cb.clone(),
                            paid_cents,
                            "possible_duplicate_after_fallback",
                            notes,
                        );
                        if inserted {
                            fallback_duplicate_alert = Some(Box::new(
                                xboard_core::services::order::PossibleDuplicateAfterFallbackAlert {
                                    reason: "possible_duplicate_after_fallback".to_string(),
                                    order_id: order.id,
                                    trade_no: order.trade_no.clone(),
                                    reconciliation_id,
                                    paid_amount_cents: paid_cents,
                                    expected_amount_cents: expected_cents,
                                    callback_no: trimmed_cb.clone(),
                                },
                            ));
                        }
                    }
                }
                return Ok(PaidOutcome::AlreadyProcessed {
                    status: order.status,
                    fallback_duplicate_alert,
                });
            }

            db.orders[idx].status = Order::STATUS_COMPLETED;
            db.orders[idx].paid_at = Some(now);
            db.orders[idx].callback_no = (!trimmed_cb.is_empty()).then_some(trimmed_cb);
            if let Some(vpid) = verified_payment_id {
                db.orders[idx].payment_id = Some(vpid);
                db.orders[idx].handling_amount = settled_handling;
            }
            Ok(PaidOutcome::Opened {
                order_id: order.id,
                trade_no: order.trade_no,
                duplicate_alert: None,
            })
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
        _user_id_filter: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let o = db
                .orders
                .iter_mut()
                .find(|o| o.trade_no == trade_no && o.status == Order::STATUS_PENDING)
                .ok_or_else(|| AppError::business(400, 400, "Order cannot be cancelled"))?;
            o.status = Order::STATUS_CANCELLED;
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
        _user_id: i64,
        _status: Option<i16>,
    ) -> BoxFuture<'_, AppResult<OrderWithPlanList>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn find_user_order_detail(
        &self,
        _user_id: i64,
        _trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<OrderWithRelations>>> {
        Box::pin(async { Ok(None) })
    }
    fn find_user_order_status(
        &self,
        _user_id: i64,
        _trade_no: &str,
    ) -> BoxFuture<'_, AppResult<Option<i16>>> {
        Box::pin(async { Ok(None) })
    }
    fn assign_order_tx(
        &self,
        _req: AdminOrderAssignRequest,
        _policy: OrderPolicyConfig,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<String>> {
        Box::pin(async { Err(AppError::business(400, 400, "unused")) })
    }
}

fn sign_epay_notify_uri(
    uuid: &str,
    key: &str,
    out_trade_no: &str,
    cb_no: &str,
    money: &str,
) -> String {
    let mut params = BTreeMap::new();
    params.insert("money".to_string(), money.to_string());
    params.insert("out_trade_no".to_string(), out_trade_no.to_string());
    params.insert("pid".to_string(), "1001".to_string());
    params.insert("trade_no".to_string(), cb_no.to_string());
    params.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
    let sign = md5_hex(format!("{}{key}", join_raw_sorted(&params)).as_bytes());
    params.insert("sign".to_string(), sign);
    params.insert("sign_type".to_string(), "MD5".to_string());
    let qs = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter())
        .finish();
    format!("/api/v1/guest/payment/notify/EPay/{uuid}?{qs}")
}

async fn send_req(
    app: &Router,
    method: &str,
    uri: &str,
    auth: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(a) = auth {
        builder = builder.header("Authorization", a);
    }
    let req = if let Some(json_body) = body {
        builder
            .header("Content-Type", "application/json")
            .body(Body::from(serde_json::to_vec(&json_body).unwrap()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn pending_order(now: DateTime<Utc>, id: i64, trade_no: &str) -> Order {
    Order {
        id,
        invite_user_id: None,
        user_id: 2,
        plan_id: 1,
        coupon_id: None,
        payment_id: None,
        order_type: Order::TYPE_NEW_PURCHASE,
        period: "month_price".to_string(),
        trade_no: trade_no.to_string(),
        callback_no: None,
        manual_paid: false,
        total_amount: 1000,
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
    }
}

async fn checkout_fixture(
    orders: &[(i64, &str)],
    second_channel: bool,
) -> (Arc<HttpP1Harness>, Router, String) {
    let now = Utc::now();
    let harness = Arc::new(HttpP1Harness::default());
    {
        let mut db = harness.db.lock().await;
        db.users.push(User {
            id: 2,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "buyer@example.com".to_string(),
            password: "hash".to_string(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: 0,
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
            last_login_at: None,
            last_login_ip: None,
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: 0,
            last_online_at: None,
            remind_expire: true,
            remind_traffic: true,
            token: "0123456789abcdef0123456789abcdef".to_string(),
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: now,
            updated_at: now,
        });
        db.payments.push(Payment {
            id: 1,
            uuid: "epay-a-uuid".to_string(),
            payment: "EPay".to_string(),
            name: "EPay A".to_string(),
            icon: None,
            config: Json(json!({
                "url": "https://epay-a.example.com",
                "pid": "1001",
                "key": "key_channel_a"
            })),
            notify_domain: None,
            handling_fee_fixed: None,
            handling_fee_percent_bps: None,
            enable: true,
            sort: Some(1),
            created_at: now,
            updated_at: now,
        });
        if second_channel {
            db.payments.push(Payment {
                id: 2,
                uuid: "epay-b-uuid".to_string(),
                payment: "EPay".to_string(),
                name: "EPay B".to_string(),
                icon: None,
                config: Json(json!({
                    "url": "https://epay-b.example.com",
                    "pid": "1001",
                    "key": "key_channel_b"
                })),
                notify_domain: None,
                handling_fee_fixed: Some(50),
                handling_fee_percent_bps: None,
                enable: true,
                sort: Some(2),
                created_at: now,
                updated_at: now,
            });
        }
        for &(id, trade_no) in orders {
            db.orders.push(pending_order(now, id, trade_no));
        }
    }
    let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
    let principal = AuthenticatedUser {
        id: 2,
        email: "buyer@example.com".to_string(),
        uuid: Uuid::new_v4(),
        group_id: Some(1),
        plan_id: None,
        is_admin: false,
        is_staff: false,
        banned: false,
        session_id: Some(901),
    };
    let auth_hdr = format!("Bearer {}", jwt.sign_user(&principal).unwrap());
    let settings = SettingService::with_store(harness.clone(), StdDuration::from_secs(60));
    let auth_svc = AuthService::new(harness.clone(), jwt);
    let pay_svc = PaymentService::new(
        settings.clone(),
        PaymentGatewayRegistry::with_default_client().unwrap(),
        harness.clone(),
    );
    let order_svc = OrderService::new(settings, pay_svc.clone(), harness.clone());

    let mut state = AppState::from_services(auth_svc, None, None);
    state.payment = Some(pay_svc);
    state.order = Some(order_svc);
    let app = build_router(state);
    (harness, app, auth_hdr)
}

#[tokio::test]
async fn pending_receipts_require_exact_amount_with_and_without_attempts() {
    for with_attempt in [true, false] {
        let trade = "ORD-AMOUNT";
        let (harness, app, _) = checkout_fixture(&[(40, trade)], false).await;
        {
            let mut db = harness.db.lock().await;
            db.orders[0].payment_id = Some(1);
            db.orders[0].handling_amount = Some(50);
            if with_attempt {
                for fee in [25, 50] {
                    db.attempts.push(PaymentAttempt {
                        order_id: 40,
                        payment_id: 1,
                        handling_amount: Some(fee),
                        payable_amount: 1000 + fee,
                    });
                }
            }
        }
        for (callback, money, cents, count) in [
            ("over", "10.51", 1051, 1),
            ("over", "10.51", 1051, 1),
            ("under", "10.49", 1049, 2),
        ] {
            let uri = sign_epay_notify_uri("epay-a-uuid", "key_channel_a", trade, callback, money);
            let (status, body) = send_req(&app, "GET", &uri, None, None).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body, "success");
            let db = harness.db.lock().await;
            assert_eq!(db.orders[0].status, Order::STATUS_PENDING);
            assert!(db.orders[0].paid_at.is_none());
            assert!(db.orders[0].callback_no.is_none());
            assert_eq!(db.reconciliations.len(), count);
            let row = db.reconciliations.last().unwrap();
            assert_eq!(row.reason, "amount_mismatch");
            assert_eq!(row.paid_amount, cents);
            assert_eq!(row.callback_no, callback);
        }
        let (money, fee) = if with_attempt {
            ("10.25", 25)
        } else {
            ("10.50", 50)
        };
        let uri = sign_epay_notify_uri("epay-a-uuid", "key_channel_a", trade, "exact", money);
        let (status, body) = send_req(&app, "GET", &uri, None, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "success");
        let db = harness.db.lock().await;
        assert_eq!(db.orders[0].status, Order::STATUS_COMPLETED);
        assert_eq!(db.orders[0].handling_amount, Some(fee));
        assert_eq!(db.orders[0].callback_no.as_deref(), Some("exact"));
        assert_eq!(db.reconciliations.len(), 2);
    }
}

#[tokio::test]
async fn p1_http_cancelled_late_callback_and_recheckout_disabled_channel_flows() {
    let (harness, app, auth_hdr) =
        checkout_fixture(&[(10, "ORD-SWITCH-10"), (11, "ORD-CANCEL-11")], true).await;

    // -------------------------------------------------------------------------
    // Case A (P1 #3): Checkout on Channel A (1000), switch to Channel B (1050),
    // disable Channel A, then receive in-flight signed callback from disabled Channel A!
    // -------------------------------------------------------------------------
    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-SWITCH-10", "method": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-SWITCH-10", "method": 2 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Disable Channel A to stop new checkouts
    harness.db.lock().await.payments[0].enable = false;

    // New checkout on disabled Channel A must be rejected
    let (st_new_disabled, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-CANCEL-11", "method": 1 })),
    )
    .await;
    assert_eq!(st_new_disabled, StatusCode::BAD_REQUEST);

    // T4/P1-2: in-flight signed callback from disabled Channel A must NOT
    // settle, but the verified payment is recorded for reconciliation.
    let uri_a = sign_epay_notify_uri(
        "epay-a-uuid",
        "key_channel_a",
        "ORD-SWITCH-10",
        "CB-SWITCH-A",
        "10.00",
    );
    let (st_a, body_a) = send_req(&app, "GET", &uri_a, None, None).await;
    assert_eq!(st_a, StatusCode::OK);
    assert_eq!(body_a, "success");
    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 10).unwrap();
        assert_eq!(ord.status, Order::STATUS_PENDING);
        assert_eq!(ord.payment_id, Some(2));
        assert_eq!(db.reconciliations.len(), 1);
        assert_eq!(db.reconciliations[0].reason, "channel_disabled");
    }

    // Replay dedups to the same reconciliation row.
    let (st_a_retry, _) = send_req(&app, "GET", &uri_a, None, None).await;
    assert_eq!(st_a_retry, StatusCode::OK);
    assert_eq!(harness.db.lock().await.reconciliations.len(), 1);

    // Re-enable Channel A: the same in-flight callback now settles the order.
    harness.db.lock().await.payments[0].enable = true;
    let (st_a, body_a) = send_req(&app, "GET", &uri_a, None, None).await;
    assert_eq!(st_a, StatusCode::OK);
    assert_eq!(body_a, "success");

    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 10).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.payment_id, Some(1));
        assert_eq!(ord.handling_amount, None);
    }

    // Replaying is idempotent; the channel_disabled row remains for audit.
    let (st_a_retry, body_a_retry) = send_req(&app, "GET", &uri_a, None, None).await;
    assert_eq!(st_a_retry, StatusCode::OK);
    assert_eq!(body_a_retry, "success");
    assert_eq!(harness.db.lock().await.reconciliations.len(), 1);

    // If user ALSO paid on Channel B's open page (distinct callback), must NOT ack success!
    let uri_b_dup = sign_epay_notify_uri(
        "epay-b-uuid",
        "key_channel_b",
        "ORD-SWITCH-10",
        "CB-SWITCH-B-DUP",
        "10.50",
    );
    let (st_b_dup, body_b_dup) = send_req(&app, "GET", &uri_b_dup, None, None).await;
    assert_eq!(st_b_dup, StatusCode::CONFLICT);
    assert_ne!(body_b_dup.trim(), "success");
    {
        let db = harness.db.lock().await;
        assert_eq!(db.reconciliations.len(), 2);
        assert_eq!(
            db.reconciliations[1].reason,
            "duplicate_payment_after_complete"
        );
    }

    // -------------------------------------------------------------------------
    // Case B (P1 #2): Checkout ORD-CANCEL-11 on Channel B -> Cancel -> Late callback
    // Must return 409 Conflict (NEVER 200 success), keep order CANCELLED, and record reconciliation!
    // -------------------------------------------------------------------------
    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-CANCEL-11", "method": 2 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/cancel",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-CANCEL-11" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let uri_late = sign_epay_notify_uri(
        "epay-b-uuid",
        "key_channel_b",
        "ORD-CANCEL-11",
        "CB-LATE-001",
        "10.50",
    );
    let (st_late, body_late) = send_req(&app, "GET", &uri_late, None, None).await;
    assert_eq!(
        st_late,
        StatusCode::CONFLICT,
        "late callback on cancelled order must NOT return 200 success"
    );
    assert_ne!(body_late.trim(), "success");

    // Retrying the same late callback is idempotent: still 409 Conflict, no duplicate reconciliation row
    let (st_late2, _) = send_req(&app, "GET", &uri_late, None, None).await;
    assert_eq!(st_late2, StatusCode::CONFLICT);

    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 11).unwrap();
        assert_eq!(ord.status, Order::STATUS_CANCELLED);
        let cancel_recons: Vec<_> = db
            .reconciliations
            .iter()
            .filter(|r| r.order_id == 11)
            .collect();
        assert_eq!(cancel_recons.len(), 1);
        assert_eq!(cancel_recons[0].trade_no, "ORD-CANCEL-11");
        assert_eq!(cancel_recons[0].reason, "late_payment_after_cancel");
        assert_eq!(cancel_recons[0].paid_amount, 1050);
    }

    let _ = std::marker::PhantomData::<Plan>;
}

#[tokio::test]
async fn p1_http_trade_no_callback_is_same_payment_both_directions() {
    // F-AXAZ-4 (AY-L3): the p1_http harness COMPLETED branch mirrors the
    // two `trade_no` disjuncts of the PG implementation
    // (`order.rs:2089-2095`, F-AV-4) — a `callback_no` equal to the
    // order's `trade_no` is the same payment in either direction. Drive
    // both directions through the real HTTP notify route so a future
    // de-sync of the mirror fails the suite instead of passing silently.
    // AU-L2 (decided 2026-12-11, option 2): a callback that matches
    // only via the stored-side `trade_no` disjunct is acked AND writes
    // one `possible_duplicate_after_fallback` reconciliation row; the
    // reverse direction and exact-match retries write no row.
    let (harness, app, auth_hdr) =
        checkout_fixture(&[(20, "ORD-AXAZ4-20"), (21, "ORD-AXAZ4-21")], false).await;

    // --- Forward direction: settle with callback_no == trade_no, then a
    // distinct pi_... callback for the same order/channel.
    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-AXAZ4-20", "method": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Fallback settlement: the session event carried no payment_intent,
    // so the driver stored callback_no = trade_no (stripe.rs fallback).
    let uri_settle_trade_no = sign_epay_notify_uri(
        "epay-a-uuid",
        "key_channel_a",
        "ORD-AXAZ4-20",
        "ORD-AXAZ4-20",
        "10.00",
    );
    let (st, body) = send_req(&app, "GET", &uri_settle_trade_no, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 20).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.payment_id, Some(1));
        assert_eq!(ord.callback_no.as_deref(), Some("ORD-AXAZ4-20"));
    }

    // The later PI event for the same payment must be the same payment
    // (stored-side disjunct: stored callback_no == trade_no), not a
    // duplicate: HTTP 200 ack. AU-L2: the stored-side fallback match
    // also writes exactly one distinct-reason reconciliation row.
    let uri_pi_after = sign_epay_notify_uri(
        "epay-a-uuid",
        "key_channel_a",
        "ORD-AXAZ4-20",
        "pi_3AXAZ4FALLBACK",
        "10.00",
    );
    let (st, body) = send_req(&app, "GET", &uri_pi_after, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 20).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.callback_no.as_deref(), Some("ORD-AXAZ4-20"));
        assert_eq!(db.reconciliations.len(), 1);
        let row = &db.reconciliations[0];
        assert_eq!(row.order_id, 20);
        assert_eq!(row.trade_no, "ORD-AXAZ4-20");
        assert_eq!(row.payment_id, 1);
        assert_eq!(row.callback_no, "pi_3AXAZ4FALLBACK");
        assert_eq!(row.paid_amount, 1000);
        assert_eq!(row.reason, "possible_duplicate_after_fallback");
    }

    // A retry of the same PI event is idempotent: still HTTP 200 ack,
    // still exactly the one row (same dedup key refreshes, no second row).
    let (st, body) = send_req(&app, "GET", &uri_pi_after, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    {
        let db = harness.db.lock().await;
        assert_eq!(db.reconciliations.len(), 1);
        assert_eq!(
            db.reconciliations[0].reason,
            "possible_duplicate_after_fallback"
        );
    }

    // --- Reverse direction: settle with a pi_... callback, then a
    // trade_no callback for the same order/channel.
    let (st, _) = send_req(
        &app,
        "POST",
        "/api/v1/user/order/checkout",
        Some(&auth_hdr),
        Some(json!({ "trade_no": "ORD-AXAZ4-21", "method": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let uri_settle_pi = sign_epay_notify_uri(
        "epay-a-uuid",
        "key_channel_a",
        "ORD-AXAZ4-21",
        "pi_3AXAZ4REVERSE",
        "10.00",
    );
    let (st, body) = send_req(&app, "GET", &uri_settle_pi, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 21).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.callback_no.as_deref(), Some("pi_3AXAZ4REVERSE"));
    }

    // The later trade_no callback must be the same payment
    // (incoming-side disjunct: incoming callback_no == trade_no) and
    // writes no row of its own: still exactly the one row the forward
    // direction wrote (for order 20), none for order 21.
    let uri_trade_no_after = sign_epay_notify_uri(
        "epay-a-uuid",
        "key_channel_a",
        "ORD-AXAZ4-21",
        "ORD-AXAZ4-21",
        "10.00",
    );
    let (st, body) = send_req(&app, "GET", &uri_trade_no_after, None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body, "success");
    {
        let db = harness.db.lock().await;
        let ord = db.orders.iter().find(|o| o.id == 21).unwrap();
        assert_eq!(ord.status, Order::STATUS_COMPLETED);
        assert_eq!(ord.callback_no.as_deref(), Some("pi_3AXAZ4REVERSE"));
        assert_eq!(db.reconciliations.len(), 1);
        assert!(db.reconciliations.iter().all(|r| r.order_id == 20));
    }
}

/// BH-L1: alert metadata is populated only when the AU-L2 fallback
/// reconciliation row is first inserted. A PI-event retry refreshes
/// the row (paid_amount/notes, PG DO UPDATE mirror) with no second
/// alert; exact-match and reverse-direction callbacks never alert.
/// The HTTP test above pins the unchanged 200/"success" ack; the
/// guest route dispatches `SendTelegramAdmin` iff this metadata is
/// present, mirroring the LatePayment/AmountMismatch alerts.
#[tokio::test]
async fn fallback_duplicate_alert_only_on_first_reconciliation_insert() {
    fn take_alert(outcome: PaidOutcome) -> Option<PossibleDuplicateAfterFallbackAlert> {
        match outcome {
            PaidOutcome::AlreadyProcessed {
                status,
                fallback_duplicate_alert,
            } => {
                assert_eq!(status, Order::STATUS_COMPLETED);
                fallback_duplicate_alert.map(|alert| *alert)
            }
            other => panic!("expected AlreadyProcessed, got {other:?}"),
        }
    }

    let now = Utc::now();
    let harness = Arc::new(HttpP1Harness::default());
    {
        let mut db = harness.db.lock().await;
        for (id, trade_no, callback_no) in [
            (30, "ORD-BHL1-30", "ORD-BHL1-30"),
            (31, "ORD-BHL1-31", "pi_3BHL1REVERSE"),
        ] {
            db.orders.push(Order {
                payment_id: Some(1),
                callback_no: Some(callback_no.to_string()),
                status: Order::STATUS_COMPLETED,
                paid_at: Some(now),
                ..pending_order(now, id, trade_no)
            });
        }
    }
    let settings = SettingService::with_store(harness.clone(), StdDuration::from_secs(60));
    let pay_svc = PaymentService::new(
        settings.clone(),
        PaymentGatewayRegistry::with_default_client().unwrap(),
        harness.clone(),
    );
    let order_svc = OrderService::new(settings, pay_svc, harness.clone());

    // First PI event after the fallback settlement: row inserted,
    // alert metadata present with the operator-facing fields.
    let outcome = order_svc
        .mark_paid_and_open_verified("ORD-BHL1-30", "pi_3BHL1FALLBACK", 1000, 1, None, None)
        .await
        .unwrap();
    let alert = take_alert(outcome).expect("first fallback row must alert");
    assert_eq!(alert.order_id, 30);
    assert_eq!(alert.trade_no, "ORD-BHL1-30");
    assert_eq!(alert.paid_amount_cents, 1000);
    assert_eq!(alert.expected_amount_cents, 1000);
    assert_eq!(alert.callback_no, "pi_3BHL1FALLBACK");
    {
        let db = harness.db.lock().await;
        assert_eq!(db.reconciliations.len(), 1);
        assert_eq!(db.reconciliations[0].id, alert.reconciliation_id);
        assert_eq!(db.reconciliations[0].paid_amount, 1000);
        assert!(db.reconciliations[0].notes.contains("paid_cents=1000"));
    }

    // PI-event retry (different amount): same row refreshed, no alert.
    let outcome = order_svc
        .mark_paid_and_open_verified("ORD-BHL1-30", "pi_3BHL1FALLBACK", 1200, 1, None, None)
        .await
        .unwrap();
    assert!(take_alert(outcome).is_none(), "retry must not re-alert");
    {
        let db = harness.db.lock().await;
        assert_eq!(db.reconciliations.len(), 1);
        assert_eq!(db.reconciliations[0].paid_amount, 1200);
        assert!(db.reconciliations[0].notes.contains("paid_cents=1200"));
    }

    // Exact retry of the fallback session event: no row, no alert.
    let outcome = order_svc
        .mark_paid_and_open_verified("ORD-BHL1-30", "ORD-BHL1-30", 1000, 1, None, None)
        .await
        .unwrap();
    assert!(take_alert(outcome).is_none());

    // Reverse direction (PI settled first, then trade_no callback)
    // and exact PI retry: no row, no alert.
    let outcome = order_svc
        .mark_paid_and_open_verified("ORD-BHL1-31", "ORD-BHL1-31", 1000, 1, None, None)
        .await
        .unwrap();
    assert!(take_alert(outcome).is_none());
    let outcome = order_svc
        .mark_paid_and_open_verified("ORD-BHL1-31", "pi_3BHL1REVERSE", 1000, 1, None, None)
        .await
        .unwrap();
    assert!(take_alert(outcome).is_none());
    {
        let db = harness.db.lock().await;
        assert_eq!(db.reconciliations.len(), 1);
        assert!(db.reconciliations.iter().all(|r| r.order_id == 30));
    }
}

#[path = "../../core/tests/support/pg.rs"]
mod pg;

#[tokio::test]
async fn pg_subscription_config_head_does_not_start_countdown_or_count_as_delivery() {
    use xboard_core::redis_pool::RuntimeRedisCache;
    use xboard_core::services::client::ClientService;
    use xboard_core::services::user::UserCenterService;

    let Some(pool) = pg::test_pool("test_http_config").await else {
        eprintln!("TEST_DATABASE_URL absent: skipping subscription PG fixture");
        return;
    };
    let redis = RuntimeRedisCache::disabled();
    let settings = SettingService::new(pool.clone(), redis.clone());
    settings
        .set("subscribe_risk_burn_enabled", json!(true))
        .await
        .unwrap();
    settings
        .set("app_url", json!("https://panel.example.com"))
        .await
        .unwrap();
    settings.set("subscribe_path", json!("")).await.unwrap();
    let users = UserCenterService::from_pg_redis(pool.clone(), redis, settings.clone()).unwrap();
    let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
    let state = AppState::from_auth_only(AuthService::new(Arc::new(HttpP1Harness::default()), jwt))
        .with_client(ClientService::from_pg(pool.clone(), settings));
    let app = build_router(state);
    let fetch = async |method: &str, path: &str, status: StatusCode| {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), status, "{method} {path}");
        assert_eq!(res.headers()["cache-control"], "no-store");
        let kind = res.headers()["content-type"].clone();
        let body = to_bytes(res.into_body(), 262_144).await.unwrap();
        if method == "HEAD" {
            assert!(body.is_empty());
        } else if status.is_success() {
            assert!(!body.is_empty());
        }
        kind
    };
    let counts = async |id: i64| {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM v2_subscription_risk_burns WHERE user_id=$1),
                    (SELECT COUNT(*) FROM v2_subscription_risk_events WHERE user_id=$1),
                    (SELECT COUNT(*) FROM v2_subscribe_log WHERE user_id=$1 AND success)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    for version in [1, 2] {
        let old = Uuid::new_v4().simple().to_string();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_user (email, password, token, uuid, transfer_enable, u, d)
             VALUES ($1, 'h', $2, $3, 100, 40, 59) RETURNING id",
        )
        .bind(format!("config{version}@example.com"))
        .bind(&old)
        .bind(Uuid::new_v4())
        .fetch_one(&pool)
        .await
        .unwrap();
        let url = users.reset_security(id, None).await.unwrap();
        let path = url.strip_prefix("https://panel.example.com").unwrap();
        let token = path
            .strip_prefix("/api/v1/client/subscribe?token=")
            .unwrap();
        assert_ne!(old, token);
        let config = format!("/api/v{version}/client/app/getConfig?token={token}");
        fetch("GET", &config.replace(token, &old), StatusCode::FORBIDDEN).await;
        fetch("GET", &path.replace(token, &old), StatusCode::FORBIDDEN).await;
        if version == 1 {
            // Simulate a transient error before the first template cache fill.
            sqlx::query("ALTER TABLE v2_subscribe_templates RENAME TO offline_templates")
                .execute(&pool)
                .await
                .unwrap();
            fetch("GET", &config, StatusCode::INTERNAL_SERVER_ERROR).await;
            sqlx::query("ALTER TABLE offline_templates RENAME TO v2_subscribe_templates")
                .execute(&pool)
                .await
                .unwrap();
            let failure_status = sqlx::query_scalar::<_, i16>(
                "DELETE FROM v2_subscription_risk_events WHERE user_id=$1 AND decision='failed'
                 AND reason='subscription_failed' RETURNING response_status",
            )
            .bind(id)
            .fetch_optional(&pool)
            .await
            .unwrap();
            assert_eq!(failure_status, Some(500));
            assert_eq!(counts(id).await, (0, 0, 0));
        }
        fetch("HEAD", path, StatusCode::OK).await;
        let kind = fetch("HEAD", &config, StatusCode::OK).await;
        assert_eq!(counts(id).await, (0, 0, 0));
        assert_eq!(kind, fetch("GET", &config, StatusCode::OK).await);
        assert_eq!(counts(id).await, (1, 1, 1));
        let deadline = async || {
            sqlx::query_scalar::<_, i64>(
                "SELECT expires_at FROM v2_subscription_risk_burns WHERE user_id=$1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let first = deadline().await;
        fetch("HEAD", &config, StatusCode::OK).await;
        assert_eq!(counts(id).await, (1, 1, 1));
        fetch("GET", &config, StatusCode::OK).await;
        assert_eq!(deadline().await, first);
        for (used, expired) in [(60_i64, false), (59, true)] {
            sqlx::query(
                "UPDATE v2_user SET d=$2, expired_at=CASE WHEN $3 THEN NOW() END WHERE id=$1",
            )
            .bind(id)
            .bind(used)
            .bind(expired)
            .execute(&pool)
            .await
            .unwrap();
            for route in [path, &config] {
                for method in ["HEAD", "GET"] {
                    fetch(method, route, StatusCode::FORBIDDEN).await;
                }
            }
            assert_eq!(counts(id).await.1, 2);
            assert_eq!(deadline().await, first);
        }
        sqlx::query("UPDATE v2_user SET expired_at=NULL WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        let meta = format!("{path}&flag=meta");
        let headers = fetch("HEAD", &meta, StatusCode::OK).await;
        assert_eq!(headers, fetch("GET", &meta, StatusCode::OK).await);
        assert_eq!(counts(id).await.1, 3);

        sqlx::query("UPDATE v2_subscription_risk_burns SET expires_at=0 WHERE user_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        fetch("HEAD", &config, StatusCode::FORBIDDEN).await;
        fetch("HEAD", path, StatusCode::FORBIDDEN).await;
        fetch("GET", path, StatusCode::FORBIDDEN).await;
        assert!(
            xboard_core::services::risk::burn_is_rotated(&pool, id)
                .await
                .unwrap()
        );
        assert_eq!(counts(id).await.1, 3);
    }
    pool.close().await;
}

#[tokio::test]
async fn pg_subscription_head_applies_risk_to_each_route_without_delivery_side_effects() {
    use xboard_core::redis_pool::RuntimeRedisCache;
    use xboard_core::services::client::ClientService;

    let Some(pool) = pg::test_pool("test_http_subscribe_head_risk").await else {
        return;
    };
    let settings = SettingService::new(pool.clone(), RuntimeRedisCache::disabled());
    for (key, value) in [
        ("subscribe_risk_burn_enabled", json!(true)),
        ("subscribe_risk_ip_action", json!("deny")),
        ("subscribe_risk_ip_block_seconds", json!(600)),
        ("app_url", json!("https://panel.example.com")),
        ("subscribe_path", json!("s")),
    ] {
        settings.set(key, value).await.unwrap();
    }
    let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
    let app = build_router(
        AppState::from_auth_only(AuthService::new(Arc::new(HttpP1Harness::default()), jwt))
            .with_client(ClientService::from_pg(pool.clone(), settings)),
    );
    let fetch = async |method: &str, path: &str, status: StatusCode| {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{method} {path}");
        assert_eq!(response.headers()["cache-control"], "no-store");
        let headers = response.headers().clone();
        let body = to_bytes(response.into_body(), 262_144).await.unwrap();
        if method == "HEAD" {
            assert!(body.is_empty(), "{path}");
        } else if status.is_success() {
            assert!(!body.is_empty(), "{path}");
        }
        headers
    };
    let counts = async |id: i64| {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM v2_subscription_risk_burns WHERE user_id=$1),
                    (SELECT COUNT(*) FROM v2_subscription_risk_events WHERE user_id=$1),
                    (SELECT COUNT(*) FROM v2_subscribe_log WHERE user_id=$1 AND success)",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    for route in [1, 2, 3] {
        let path_for = |token: &str| match route {
            1 | 2 => format!("/api/v{route}/client/subscribe?token={token}"),
            _ => format!("/s/{token}"),
        };
        let token = Uuid::new_v4().simple().to_string();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_user (email,password,token,uuid,transfer_enable,u,d)
             VALUES ($1,'h',$2,$3,100,40,59) RETURNING id",
        )
        .bind(format!("head{route}@example.com"))
        .bind(&token)
        .bind(Uuid::new_v4())
        .fetch_one(&pool)
        .await
        .unwrap();
        let path = path_for(&token);
        let headers = fetch("HEAD", &path, StatusCode::OK).await;
        assert!(headers.contains_key("subscription-userinfo"));
        assert_eq!(counts(id).await, (0, 0, 0));
        let stored: String = sqlx::query_scalar("SELECT token FROM v2_user WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            stored, token,
            "an unarmed metadata probe cannot rotate the link"
        );

        let config = format!("/api/v2/client/app/getConfig?token={token}");
        fetch("GET", &config, StatusCode::OK).await;
        let before: (i64, i64, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT first_success_at,expires_at,rotated_at,cancelled_at
             FROM v2_subscription_risk_burns WHERE user_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(counts(id).await, (1, 1, 1));
        fetch("HEAD", &path, StatusCode::OK).await;
        let after: (i64, i64, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT first_success_at,expires_at,rotated_at,cancelled_at
             FROM v2_subscription_risk_burns WHERE user_id=$1",
        )
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            after, before,
            "HEAD cannot start or extend an armed countdown"
        );
        assert_eq!(counts(id).await, (1, 1, 1));

        sqlx::query("UPDATE v2_subscription_risk_burns SET expires_at=0 WHERE user_id=$1")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        fetch("HEAD", &path, StatusCode::FORBIDDEN).await;
        let current: String = sqlx::query_scalar("SELECT token FROM v2_user WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_ne!(
            current, token,
            "an expired armed token must rotate on every route"
        );
        assert!(
            xboard_core::services::risk::burn_is_rotated(&pool, id)
                .await
                .unwrap()
        );
        assert_eq!(counts(id).await, (1, 1, 1));

        // A separate valid token proves fixed-block rejection, not invalid-token rejection.
        let blocked_token = Uuid::new_v4().simple().to_string();
        let blocked_id: i64 = sqlx::query_scalar(
            "INSERT INTO v2_user (email,password,token,uuid,transfer_enable)
             VALUES ($1,'h',$2,$3,100) RETURNING id",
        )
        .bind(format!("head-blocked{route}@example.com"))
        .bind(&blocked_token)
        .bind(Uuid::new_v4())
        .fetch_one(&pool)
        .await
        .unwrap();
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO v2_subscription_risk_blocks (user_id,rule,triggered_at,blocked_until)
             VALUES ($1,'ip_limit',$2,$3)",
        )
        .bind(blocked_id)
        .bind(now)
        .bind(now + 600)
        .execute(&pool)
        .await
        .unwrap();
        let headers = fetch("HEAD", &path_for(&blocked_token), StatusCode::FORBIDDEN).await;
        let retry: i64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=600).contains(&retry));
        assert_eq!(counts(blocked_id).await, (0, 1, 0));
        let deny: (String, String, Option<i16>) = sqlx::query_as(
            "SELECT decision,reason,response_status FROM v2_subscription_risk_events WHERE user_id=$1",
        ).bind(blocked_id).fetch_one(&pool).await.unwrap();
        assert_eq!(
            deny,
            ("deny".to_string(), "ip_limit".to_string(), Some(403))
        );
        let unchanged: (String, i64, i64) = sqlx::query_as(
            "SELECT u.token,b.triggered_at,b.blocked_until FROM v2_user u
             JOIN v2_subscription_risk_blocks b ON b.user_id=u.id WHERE u.id=$1",
        )
        .bind(blocked_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(unchanged, (blocked_token, now, now + 600));
    }
    pool.close().await;
}

#[tokio::test]
async fn pg_coinpayments_receipts_keep_plan_and_topup_pending_until_exact_payment() {
    use xboard_core::payments::hmac_sha512_hex;
    use xboard_core::redis_pool::RuntimeRedisCache;
    use xboard_core::services::admin::pg_store::PgRedisAdminStore;
    use xboard_core::services::admin::store::AdminStore;
    use xboard_core::services::order::PgOrderStore;

    let Some(pool) = pg::test_pool("test_http_coinpayments").await else {
        eprintln!("TEST_DATABASE_URL absent: skipping CoinPayments PG fixture");
        return;
    };
    let harness = Arc::new(HttpP1Harness::default());
    let settings = SettingService::with_store(harness.clone(), StdDuration::from_secs(60));
    let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
    let mut state = AppState::from_auth_only(AuthService::new(harness, jwt));
    let pay = PaymentService::from_pg(
        pool.clone(),
        settings.clone(),
        PaymentGatewayRegistry::with_default_client().unwrap(),
    );
    state.order = Some(OrderService::from_pg(pool.clone(), settings, pay.clone()));
    state.payment = Some(pay);
    let app = build_router(state);
    let store = PgOrderStore::new(pool.clone());
    let admin = PgRedisAdminStore::new(pool.clone(), RuntimeRedisCache::disabled());
    let channel: Payment = sqlx::query_as(r#"INSERT INTO v2_payment
        (uuid, payment, name, enable, handling_fee_fixed, handling_fee_percent_bps, config)
        VALUES ('cp-test', 'CoinPayments', 'CP', TRUE, 25, 250,
        '{"coinpayments_merchant_id":"test","coinpayments_currency":"USD","coinpayments_ipn_secret":"local-test"}') RETURNING *"#)
        .fetch_one(&pool).await.unwrap();
    let plan: i64 = sqlx::query_scalar(r#"WITH g AS (INSERT INTO v2_server_group (name) VALUES ('CP') RETURNING id)
        INSERT INTO v2_plan (group_id, transfer_enable, name, prices) SELECT id, 100, 'Pro', '{"monthly":1000}' FROM g RETURNING id"#)
        .fetch_one(&pool).await.unwrap();

    for topup in [false, true] {
        let user: i64 = sqlx::query_scalar(
            "INSERT INTO v2_user (email,password,token,uuid) VALUES ($1,'h',$2,$3) RETURNING id",
        )
        .bind(format!("buyer-{topup}@example.com"))
        .bind(Uuid::new_v4().simple().to_string())
        .bind(Uuid::new_v4())
        .fetch_one(&pool)
        .await
        .unwrap();
        let trade = if topup {
            store
                .create_topup_order_tx(user, 1000, Utc::now())
                .await
                .unwrap()
                .trade_no
        } else {
            sqlx::query_scalar(
                r#"INSERT INTO v2_order (user_id,plan_id,"type",period,trade_no,total_amount,status)
                VALUES ($1,$2,1,'monthly','CP-PLAN',1000,0) RETURNING trade_no"#,
            )
            .bind(user)
            .bind(plan)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        store
            .prepare_checkout_tx(
                user,
                trade.clone(),
                Some(channel.clone()),
                Some("USD".into()),
            )
            .await
            .unwrap();

        let notify = |order: &str, txn: &str, received: &str| {
            let raw = format!(
                "status=100&merchant=test&item_number={order}&txn_id={txn}-{user}&currency1=USD&amount1=10.50&currency2=BTC&amount2=0.0005&received_amount={received}"
            );
            let request = Request::post(if topup {
                "/api/v1/guest/payment/notify/cp-test"
            } else {
                "/api/v1/guest/payment/notify/CoinPayments/cp-test"
            })
            .header("content-type", "application/x-www-form-urlencoded")
            .header(
                "hmac",
                hmac_sha512_hex(b"local-test", raw.as_bytes()).unwrap(),
            )
            .body(Body::from(raw))
            .unwrap();
            app.clone().oneshot(request)
        };
        let check =
            async |status, balance, plan_id| {
                let actual: (i16, i64, Option<i64>, Option<i64>, bool) = sqlx::query_as(
                "SELECT o.status, u.balance, u.plan_id, o.handling_amount, o.paid_at IS NOT NULL
                 FROM v2_order o JOIN v2_user u ON u.id=o.user_id WHERE o.trade_no=$1")
                .bind(&trade).fetch_one(&pool).await.unwrap();
                assert_eq!(
                    actual,
                    (
                        status,
                        balance,
                        plan_id,
                        Some(50),
                        status == Order::STATUS_COMPLETED
                    )
                );
            };
        let missing = notify("NO-SUCH-ORDER", "unknown", "0.001").await.unwrap();
        assert_eq!(missing.status(), StatusCode::SERVICE_UNAVAILABLE);
        for (txn, received) in [
            ("over", "0.000500000000000001"),
            ("short", "0.00049999"),
            ("exact", "0.00050000"),
        ] {
            let (a, b) = tokio::join!(notify(&trade, txn, received), notify(&trade, txn, received));
            for response in [a.unwrap(), b.unwrap()] {
                let status = response.status();
                let body = to_bytes(response.into_body(), 4096).await.unwrap();
                assert_eq!(status, StatusCode::OK, "{body:?}");
                assert_eq!(&body[..], b"IPN OK");
            }
            if txn != "exact" {
                check(Order::STATUS_PENDING, 0, None).await;
                let records: Vec<(i64, String)> = sqlx::query_as("SELECT id, notes FROM v2_payment_reconciliation
                    WHERE trade_no=$1 AND callback_no=$2 AND reason='coin_amount_mismatch' AND paid_amount=0 AND status='pending_refund'")
                    .bind(&trade).bind(format!("{txn}-{user}:coin_amount_mismatch")).fetch_all(&pool).await.unwrap();
                assert_eq!(records.len(), 1);
                let (id, notes) = &records[0];
                for fact in [
                    "currency2=BTC",
                    "amount2=0.0005",
                    &format!("received_amount={received}"),
                    "quoted=10.50 USD",
                ] {
                    assert!(notes.contains(fact), "{fact} missing from {notes}");
                }
                if txn == "over" {
                    assert!(
                        admin
                            .update_payment_reconciliation_registration(
                                *id,
                                "refunded",
                                None,
                                Some("manual".into()),
                                None
                            )
                            .await
                            .unwrap()
                    );
                    let retry = notify(&trade, txn, received).await.unwrap();
                    assert_eq!(retry.status(), StatusCode::OK);
                    let handled: (String, Option<i64>, String, String) = sqlx::query_as(
                        "SELECT status, refund_amount, gateway_refund_no, notes FROM v2_payment_reconciliation WHERE id=$1")
                        .bind(id).fetch_one(&pool).await.unwrap();
                    assert_eq!(
                        handled,
                        ("refunded".into(), None, "manual".into(), notes.clone())
                    );
                    check(Order::STATUS_PENDING, 0, None).await;
                }
            }
        }
        check(
            Order::STATUS_COMPLETED,
            if topup { 1000 } else { 0 },
            (!topup).then_some(plan),
        )
        .await;
        let rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM v2_payment_reconciliation WHERE trade_no=$1")
                .bind(&trade)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 2);
    }
    pool.close().await;
}
