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
    PossibleDuplicateAfterFallbackAlert,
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
                let expected_cents = order
                    .total_amount
                    .saturating_add(order.handling_amount.unwrap_or(0));
                let notes = format!(
                    "user_mismatch for order {} (payment_id={}, callback_no={}, paid_cents={}, expected_cents={}); expected_user_id={}, callback_user_id={}",
                    order.trade_no, pid, recon_cb, paid_cents, expected_cents, order.user_id, uid
                );
                let (recon_id, _inserted) = db.upsert_reconciliation(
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
                    paid_amount_cents: paid_amount_cents.unwrap_or(0).max(0),
                    expected_amount_cents: order
                        .total_amount
                        .saturating_add(order.handling_amount.unwrap_or(0)),
                    reason: "user_mismatch".to_string(),
                    inserted: true,
                });
            }

            let mut settled_handling: Option<Option<i64>> = None;
            if let Some(vpid) = verified_payment_id {
                let matching_attempts: Vec<PaymentAttempt> = db
                    .attempts
                    .iter()
                    .rev()
                    .filter(|a| a.order_id == order.id && a.payment_id == vpid)
                    .cloned()
                    .collect();
                if !matching_attempts.is_empty() {
                    if let Some(paid_cents) = paid_amount_cents {
                        let matched = matching_attempts
                            .iter()
                            .find(|a| a.payable_amount == paid_cents)
                            .or_else(|| {
                                matching_attempts
                                    .iter()
                                    .find(|a| paid_cents >= a.payable_amount)
                            })
                            .ok_or_else(|| {
                                AppError::business(400, 400, "Payment amount mismatch")
                            })?;
                        settled_handling = Some(matched.handling_amount);
                    } else {
                        settled_handling = Some(matching_attempts[0].handling_amount);
                    }
                } else {
                    match order.payment_id {
                        Some(pid) if pid == vpid => {
                            if let Some(paid_cents) = paid_amount_cents {
                                let expected = order
                                    .total_amount
                                    .saturating_add(order.handling_amount.unwrap_or(0));
                                if paid_cents < expected {
                                    return Err(AppError::business(
                                        400,
                                        400,
                                        "Payment amount mismatch",
                                    ));
                                }
                            }
                            settled_handling = Some(order.handling_amount);
                        }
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
            }

            let trimmed_cb = callback_no.trim().to_string();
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
                    let (recon_id, _inserted) = db.upsert_reconciliation(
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
                        inserted: true,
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
                        let (recon_id, _inserted) = db.upsert_reconciliation(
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
                            inserted: true,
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
                        let expected_cents = order
                            .total_amount
                            .saturating_add(order.handling_amount.unwrap_or(0));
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
                if let Some(h) = settled_handling {
                    db.orders[idx].handling_amount = h;
                }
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

#[tokio::test]
async fn p1_http_cancelled_late_callback_and_recheckout_disabled_channel_flows() {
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
        db.orders.push(Order {
            id: 10,
            invite_user_id: None,
            user_id: 2,
            plan_id: 1,
            coupon_id: None,
            payment_id: None,
            order_type: Order::TYPE_NEW_PURCHASE,
            period: "month_price".to_string(),
            trade_no: "ORD-SWITCH-10".to_string(),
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
        });
        db.orders.push(Order {
            id: 11,
            invite_user_id: None,
            user_id: 2,
            plan_id: 1,
            coupon_id: None,
            payment_id: None,
            order_type: Order::TYPE_NEW_PURCHASE,
            period: "month_price".to_string(),
            trade_no: "ORD-CANCEL-11".to_string(),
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
        });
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
        for (id, trade_no) in [(20, "ORD-AXAZ4-20"), (21, "ORD-AXAZ4-21")] {
            db.orders.push(Order {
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
            });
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
                id,
                invite_user_id: None,
                user_id: 2,
                plan_id: 1,
                coupon_id: None,
                payment_id: Some(1),
                order_type: Order::TYPE_NEW_PURCHASE,
                period: "month_price".to_string(),
                trade_no: trade_no.to_string(),
                callback_no: Some(callback_no.to_string()),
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
