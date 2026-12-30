use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use url::Url;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::Payment;
use crate::payments::{
    NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGatewayRegistry,
    PaymentMethodDescriptor, PaymentPayResult, VerifiedNotify,
};
use crate::plugins::{PluginRegistry, is_enabled_or_default};
use crate::security::{frontend_page_url, origin_url, validate_public_http_url};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Verified payment callback outcome enriched with the database `payment.id`
/// that passed signature verification (`C2` channel-binding enforcement).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaymentNotifyOutcome {
    Verified {
        payment_id: i64,
        notify: VerifiedNotify,
    },
    Ignored {
        custom_result: String,
    },
    Reconciliation {
        payment_id: i64,
        reason: String,
        trade_no: Option<String>,
        callback_no: String,
        amount_cents: i64,
        currency: Option<String>,
        custom_result: String,
    },
}

/// Public payment method item returned by `GET /api/v1/user/order/getPaymentMethod`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentMethodItemDto {
    pub id: i64,
    pub name: String,
    // The gateway driver name (`payment` column) is deliberately NOT
    // exposed to users: it fingerprints the payment module in use.
    pub icon: Option<String>,
    /// Fixed handling fee in cents (`i64`, 分).
    pub handling_fee_fixed: Option<i64>,
    /// Percentage handling fee (e.g., `2.5` for `250 bps`), formatted cleanly for frontend compatibility.
    pub handling_fee_percent: Option<Value>,
}

impl From<&Payment> for PaymentMethodItemDto {
    fn from(p: &Payment) -> Self {
        // Round-8 D8-P2-6: display clamps like the compute side.
        let handling_fee_percent = p
            .handling_fee_percent_bps
            .map(|bps| bps.clamp(0, 10_000))
            .map(|bps| {
                // Convert integer basis points (`100` = `1.00%`) to exact decimal JSON number without drift
                let whole = bps / 100;
                let frac = (bps % 100).abs();
                if frac == 0 {
                    Value::from(whole)
                } else {
                    let s = format!("{whole}.{frac:02}")
                        .trim_end_matches('0')
                        .trim_end_matches('.')
                        .to_string();
                    serde_json::from_str::<Value>(&s).unwrap_or_else(|_| Value::from(whole))
                }
            });
        Self {
            id: p.id,
            name: p.name.clone(),
            icon: p.icon.clone(),
            handling_fee_fixed: p.handling_fee_fixed.map(|f| f.clamp(0, 10_000_000)),
            handling_fee_percent,
        }
    }
}

/// Computes payment handling fee in integer cents (`i64`, 分) using zero floating-point arithmetic.
/// `handling_fee_percent_bps`: `100` = `1.00%`, `10000` = `100.00%`.
/// Formula: `round((total_amount * bps) / 10000) + fixed_fee`.
pub fn compute_handling_amount(
    total_amount: i64,
    handling_fee_fixed: Option<i64>,
    handling_fee_percent_bps: Option<i32>,
) -> Option<i64> {
    // Round-10 A附带②: cap fixed fee on compute side too (bps parity).
    let fixed = handling_fee_fixed.unwrap_or(0).clamp(0, 10_000_000);
    // Round-7 D7-P1-2: clamp bps at 100% on the compute side too --
    // a stored/imported bps > 10000 must never charge >100% fee.
    let bps = i64::from(handling_fee_percent_bps.unwrap_or(0).clamp(0, 10_000));
    if fixed == 0 && bps == 0 {
        return None;
    }
    let percent_fee = if bps > 0 && total_amount > 0 {
        ((i128::from(total_amount) * i128::from(bps) + 5_000) / 10_000) as i64
    } else {
        0
    };
    Some(percent_fee.saturating_add(fixed))
}

/// Builds the full gateway callback URL, honoring per-payment
/// `notify_domain` overrides. M01: the URL carries only the opaque payment
/// uuid — never the driver/method name (user-visible in some gateway
/// forms). The legacy `notify/{method}/{uuid}` route stays accepted for
/// in-flight checkouts; `method` is kept in the signature for callers.
pub fn build_notify_url(
    base_url: &str,
    notify_domain: Option<&str>,
    _method: &str,
    uuid: &str,
) -> String {
    let path = format!("/api/v1/guest/payment/notify/{uuid}");
    if let Some(domain) = notify_domain.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(parsed) = Url::parse(domain) {
            let origin = if parsed.host_str().is_some() {
                parsed.origin().ascii_serialization()
            } else {
                domain.trim_end_matches('/').to_string()
            };
            return format!("{origin}{path}");
        }
        return format!("{}{path}", domain.trim_end_matches('/'));
    }
    // Machine callback: origin only, never a frontend entry path.
    format!("{}{path}", origin_url(base_url))
}

/// Storage abstraction for `v2_payment` queries.
pub trait PaymentStore: Send + Sync {
    fn list_enabled_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>>;
    fn find_payment_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>>;
    fn find_payment_by_uuid(&self, uuid: &str) -> BoxFuture<'_, AppResult<Option<Payment>>>;

    /// `v2_plugins.is_enabled` for the plugin owning a payment driver
    /// (WS4 Phase 0 gate). Default impl returns `Ok(None)` ("no row") so
    /// existing test stores keep working; callers treat `None` as
    /// disabled for builtins (R-M8 fail-closed, see
    /// `is_enabled_or_default`). Production impl queries Postgres.
    fn is_plugin_enabled(&self, code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let _ = code;
        Box::pin(async { Ok(None) })
    }
}

/// Production PostgreSQL `PaymentStore`.
pub struct PgPaymentStore {
    db: PgPool,
}

impl PgPaymentStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl PaymentStore for PgPaymentStore {
    fn list_enabled_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        Box::pin(async move {
            let rows: Vec<Payment> = sqlx::query_as(
                r#"
                SELECT * FROM v2_payment
                WHERE enable = TRUE
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn find_payment_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        Box::pin(async move {
            let row: Option<Payment> = sqlx::query_as("SELECT * FROM v2_payment WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_payment_by_uuid(&self, uuid: &str) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        let u = uuid.to_string();
        Box::pin(async move {
            let row: Option<Payment> = sqlx::query_as("SELECT * FROM v2_payment WHERE uuid = $1")
                .bind(&u)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn is_plugin_enabled(&self, code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let code = code.to_string();
        Box::pin(async move {
            let enabled: Option<bool> =
                sqlx::query_scalar("SELECT is_enabled FROM v2_plugins WHERE code = $1")
                    .bind(&code)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(enabled)
        })
    }
}

/// Payment gateway orchestrator replacing legacy PHP dynamic plugin reflection (`App\Services\PaymentService`).
#[derive(Clone)]
pub struct PaymentService {
    settings: SettingService,
    registry: PaymentGatewayRegistry,
    store: Arc<dyn PaymentStore>,
}

impl PaymentService {
    pub fn new(
        settings: SettingService,
        registry: PaymentGatewayRegistry,
        store: Arc<dyn PaymentStore>,
    ) -> Self {
        Self {
            settings,
            registry,
            store,
        }
    }

    pub fn from_pg(db: PgPool, settings: SettingService, registry: PaymentGatewayRegistry) -> Self {
        Self::new(settings, registry, Arc::new(PgPaymentStore::new(db)))
    }

    pub fn registry(&self) -> &PaymentGatewayRegistry {
        &self.registry
    }

    /// Lists all enabled payment channels for the checkout screen (`OrderController@getPaymentMethod`).
    /// Channels whose owning plugin is disabled in `v2_plugins` are hidden
    /// (WS4 Phase 0 gate — a disabled payment driver must not be offered at
    /// checkout). A missing plugin row counts as disabled (R-M8).
    pub async fn list_enabled_methods(&self) -> AppResult<Vec<PaymentMethodItemDto>> {
        let rows = self.store.list_enabled_payments().await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            // T4/A4-L3: deleted/unknown driver never listed.
            if self.registry.resolve(&row.payment).is_none() {
                continue;
            }
            if !self.plugin_gate_allows(&row.payment).await? {
                continue;
            }
            out.push(PaymentMethodItemDto::from(row));
        }
        Ok(out)
    }

    /// Returns descriptors for all compile-time registered payment drivers.
    pub fn available_drivers(&self) -> Vec<PaymentMethodDescriptor> {
        self.registry.list_descriptors()
    }

    /// Currency the given channel settles in (B-L-1), resolved through the
    /// channel's driver from its stored config. Used to snapshot the
    /// checkout currency into `v2_order_payment_attempt` at checkout time.
    pub fn expected_currency(&self, payment: &Payment) -> Option<String> {
        self.registry
            .resolve(&payment.payment)
            .and_then(|gw| gw.expected_currency(&payment.config.0))
    }

    /// Renders dynamic configuration schema for a payment driver (`PaymentService::form`).
    pub fn form_schema(
        &self,
        method: &str,
        config: &Value,
    ) -> AppResult<BTreeMap<String, PaymentFormField>> {
        self.registry.render_form(method, config)
    }

    /// Looks up Stripe publishable key for a payment ID (`CommController@getStripePublicKey`).
    /// The key itself is publishable by design, but the channel must still
    /// be enabled (R-L17): a disabled channel — or a channel whose owning
    /// plugin is disabled — must not serve its key, matching `pay` /
    /// `list_enabled_methods` / `require_enabled_payment`.
    pub async fn get_stripe_public_key(&self, payment_id: i64) -> AppResult<String> {
        let payment = self
            .store
            .find_payment_by_id(payment_id)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "payment is not found"))?;
        let is_stripe = self
            .registry
            .resolve(&payment.payment)
            .is_some_and(|gw| gw.code() == "StripeCheckout");
        if !is_stripe {
            return Err(AppError::business(400, 400, "payment is not found"));
        }
        if !payment.enable || !self.plugin_gate_allows(&payment.payment).await? {
            return Err(AppError::business(
                400,
                400,
                "Payment method is not available",
            ));
        }
        payment
            .config
            .0
            .get("stripe_pk_live")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| AppError::business(400, 400, "支付暂时不可用，请稍后重试"))
    }

    /// Loads an enabled payment channel by ID. Besides the channel's own
    /// `enable` flag, the owning plugin must be enabled in `v2_plugins`
    /// (WS4 Phase 0 gate).
    pub async fn require_enabled_payment(&self, payment_id: i64) -> AppResult<Payment> {
        let payment = self
            .store
            .find_payment_by_id(payment_id)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "Payment method is not available"))?;
        if !payment.enable {
            return Err(AppError::business(
                400,
                400,
                "Payment method is not available",
            ));
        }
        if !self.plugin_gate_allows(&payment.payment).await? {
            return Err(AppError::business(
                400,
                400,
                "Payment method is not available",
            ));
        }
        Ok(payment)
    }

    /// WS4 Phase 0 plugin gate: `true` when the plugin owning `method`'s
    /// driver is enabled. A missing `v2_plugins` row counts as DISABLED
    /// for builtins (R-M8 fail-closed — the Phase 0 migration seeds all
    /// builtin rows, so a missing row is never a legitimate state and a
    /// deleted builtin must stop working). A method no registered plugin
    /// owns is not gated here (driver resolution fails downstream with
    /// "payment method is unavailable").
    async fn plugin_gate_allows(&self, method: &str) -> AppResult<bool> {
        let Some(gw) = self.registry.resolve(method) else {
            return Ok(false);
        };
        let Some(plugin) = PluginRegistry::find_payment_plugin(gw.code(), gw.aliases()) else {
            return Ok(true);
        };
        Ok(is_enabled_or_default(
            self.store.is_plugin_enabled(plugin.manifest().code).await?,
        ))
    }

    /// Invokes the configured `PaymentGateway::pay` driver for a checkout order.
    /// The owning plugin must be enabled in `v2_plugins` (WS4 Phase 0 gate);
    /// a disabled driver refuses new checkouts. The gate deliberately does
    /// NOT apply to `verify_notify` below: disabling a plugin hides its
    /// driver from new checkouts but still lets already-created orders
    /// settle (assessment §2: "verify_notify keeps settling in-flight
    /// checkouts"). The *channel* kill-switch is separate: `verify_notify`
    /// rejects callbacks when the `v2_payment` channel itself is disabled
    /// (F-07).
    pub async fn pay(
        &self,
        payment: &Payment,
        trade_no: &str,
        payable_total_amount: i64,
        user_id: i64,
        // Audit #5: host-derived origin only (from `RequestHostOrigin` in
        // `order_checkout`, or `None` for non-HTTP callers such as the
        // Telegram Suite). NEVER an `Origin`/`Referer` value — an attacker
        // page must not steer `notify_url`/`return_url`.
        request_host_origin: Option<&str>,
    ) -> AppResult<PaymentPayResult> {
        let gw = self
            .registry
            .resolve(&payment.payment)
            .ok_or_else(|| AppError::business(400, 400, "payment method is unavailable"))?;

        if !self.plugin_gate_allows(&payment.payment).await? {
            return Err(AppError::business(
                400,
                400,
                "payment method is unavailable",
            ));
        }

        let configured_app_url = self
            .settings
            .get_opt_string("app_url")
            .await?
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        // H4 (audit #5, supersedes the R-L1 deliberate-keep of 2026-12-07):
        // strictly prefer configured `app_url`; otherwise use the request
        // Host only. There is NO `Origin` fallback and NO loopback fallback:
        // with neither `app_url` nor a trusted Host, checkout fails closed
        // instead of handing the gateway an attacker-steered or unreachable
        // `notify_url`/`return_url`. A panel that never set `app_url` keeps
        // working as long as users check out over https from the panel's own
        // Host through a trusted proxy (loopback proxies are trusted by
        // default since R-M1, so a same-host Caddy/Nginx with TLS works with
        // no extra config); over plain http — e.g. a staging panel behind
        // a non-TLS proxy — there is no trusted https Host, so `app_url`
        // must be set explicitly (Admin → Settings). non-HTTP callers
        // (Telegram Suite checkout) must have `app_url` configured, as
        // before — the gateway cannot call back loopback either way.
        let app_url = match configured_app_url {
            Some(url) => url,
            None => {
                let host_origin = request_host_origin
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|orig| validate_public_http_url(orig, false).ok())
                    .map(|u| u.as_str().trim_end_matches('/').to_string());
                match host_origin {
                    Some(url) => url,
                    None => {
                        return Err(AppError::business(400, 400, "支付暂时不可用，请稍后重试"));
                    }
                }
            }
        };
        let app_name = self.settings.get_string("app_name", "XBoard").await?;

        let validated_notify_domain = payment
            .notify_domain
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|dom| validate_public_http_url(dom, false).ok().map(|_| dom));

        let notify_url = build_notify_url(
            &app_url,
            validated_notify_domain,
            &payment.payment,
            &payment.uuid,
        );
        // Human return link: hash route when app_url carries an
        // entry path, native /orders/<trade_no> otherwise. Amount /
        // signature handling is untouched (notify path only).
        let return_url = frontend_page_url(
            &app_url,
            &format!("orders/{trade_no}"),
            &format!("orders?trade_no={trade_no}"),
        );

        let ctx = PaymentContext {
            trade_no: trade_no.to_string(),
            total_amount: payable_total_amount,
            user_id,
            notify_url,
            return_url,
            app_name,
        };

        let result = gw.pay(&ctx, &payment.config.0).await?;
        // M10: redirect-type results must be https URLs (no credentials) —
        // a compromised/misconfigured gateway must not hand the browser a
        // javascript:/data:/http: navigation target.
        if result.pay_type == 1 {
            let url = result.data.as_str().unwrap_or("");
            let ok = url::Url::parse(url).is_ok_and(|u| {
                u.scheme() == "https"
                    && u.host_str().is_some()
                    && u.username().is_empty()
                    && u.password().is_none()
            });
            if !ok {
                tracing::warn!(method = %payment.payment, "gateway returned non-https redirect URL; refusing");
                return Err(AppError::business(400, 400, "支付暂时不可用，请稍后重试"));
            }
        }
        Ok(result)
    }

    /// Verifies an incoming asynchronous gateway webhook/callback (`PaymentService::notify`).
    /// Strictly enforces:
    /// 1. Payment row exists by `uuid`
    /// 2. `method` matches configured `payment.payment` (prevents driver spoofing)
    /// 3. Disabled channel (T4/P1-2): signature is verified first;
    ///    a verified callback never settles but is recorded for
    ///    reconciliation, so paid evidence is not lost.
    /// 4. Cryptographic signature verification passes against `payment.config`
    ///
    /// Downstream `OrderService::mark_paid_and_open_verified` strictly verifies that `payment.id`
    /// matches a recorded checkout attempt snapshot for the target order.
    pub async fn verify_notify(
        &self,
        method: &str,
        uuid: &str,
        req: &NotifyRequest,
    ) -> AppResult<PaymentNotifyOutcome> {
        let payment = self
            .store
            .find_payment_by_uuid(uuid)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "payment not found"))?;

        // Empty method = new uuid-only notify URL: driver derives from the
        // payment row itself. Legacy URLs still must match exactly.
        // Round-7 A7-P2-6: compare canonical names both sides -- a
        // legacy in-flight URL (StripeCheckout) must match the
        // canonicalized stored driver (Stripe), not 400-retry.
        if !method.trim().is_empty() {
            let want = crate::plugins::forms::canonical_payment_method(method.trim());
            let have = crate::plugins::forms::canonical_payment_method(&payment.payment);
            if want.is_none() || want != have {
                return Err(AppError::business(400, 400, "payment method mismatch"));
            }
        }

        let gw = self
            .registry
            .resolve(&payment.payment)
            .ok_or_else(|| AppError::business(400, 400, "payment method is unavailable"))?;

        // T4/P1-2: disabled channel = kill-switch for settlement,
        // not for evidence. Verify signature first; a verified
        // terminal callback on a disabled channel is recorded as
        // reconciliation (never settles); unverified is rejected
        // by the driver before reaching here.
        match gw.verify_notify(req, &payment.config.0).await? {
            NotifyOutcome::Verified(notify) if !payment.enable => {
                Ok(PaymentNotifyOutcome::Reconciliation {
                    payment_id: payment.id,
                    reason: "channel_disabled".to_string(),
                    trade_no: Some(notify.trade_no),
                    callback_no: notify.callback_no,
                    amount_cents: notify.paid_amount_cents,
                    currency: notify.currency,
                    custom_result: notify
                        .custom_result
                        .unwrap_or_else(|| "success".to_string()),
                })
            }
            NotifyOutcome::Verified(notify) => Ok(PaymentNotifyOutcome::Verified {
                payment_id: payment.id,
                notify,
            }),
            NotifyOutcome::Ignored { custom_result } => {
                Ok(PaymentNotifyOutcome::Ignored { custom_result })
            }
            NotifyOutcome::Reconciliation {
                reason,
                trade_no,
                callback_no,
                amount_cents,
                currency,
                custom_result,
            } => Ok(PaymentNotifyOutcome::Reconciliation {
                payment_id: payment.id,
                reason,
                trade_no,
                callback_no,
                amount_cents,
                currency,
                custom_result,
            }),
        }
    }
}

#[cfg(test)]
mod notify_url_tests {
    use super::build_notify_url;

    #[test]
    fn notify_url_never_carries_frontend_entry_path() {
        // Fallback base is a path-bearing app_url: origin only.
        assert_eq!(
            build_notify_url("https://panel.example.com/app/", None, "alipay", "uuid-1"),
            "https://panel.example.com/api/v1/guest/payment/notify/uuid-1"
        );
        // Dedicated notify domain wins and is origin-normalized.
        assert_eq!(
            build_notify_url(
                "https://panel.example.com/app/",
                Some("https://hook.example.com/"),
                "alipay",
                "uuid-1"
            ),
            "https://hook.example.com/api/v1/guest/payment/notify/uuid-1"
        );
        // Bare origin unchanged.
        assert_eq!(
            build_notify_url("https://panel.example.com", None, "epay", "uuid-2"),
            "https://panel.example.com/api/v1/guest/payment/notify/uuid-2"
        );
    }
}
