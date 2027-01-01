use std::collections::BTreeMap;

use chrono::Utc;
use serde_json::{Value, json};

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, hmac_sha256_hex, require_config_str,
};
use crate::security::{ensure_safe_outbound_url, reject_forbidden_peer_addr};

const DEFAULT_STRIPE_API_BASE: &str = "https://api.stripe.com";
const DEFAULT_WEBHOOK_TOLERANCE_SECS: i64 = 300;
/// Minimum usable replay window (L-7): below 60 s, ordinary clock skew
/// between Stripe and the panel would reject legitimate webhooks.
const MIN_WEBHOOK_TOLERANCE_SECS: i64 = 60;
/// Maximum replay window: an admin-configured tolerance above one hour
/// would let a captured webhook replay for that long (audit pass 1 L2 /
/// pass 3 P-6). Clamped, never rejected, so a typo cannot break webhooks.
const MAX_WEBHOOK_TOLERANCE_SECS: i64 = 3600;

/// Normalises a configured Stripe webhook timestamp tolerance (L-7):
/// `None` or `<= 0` can no longer silently disable the replay check — both
/// fall back to the 300 s default; a positive value below 60 s is raised
/// to the 60 s floor, and anything above 3600 s is clamped to one hour.
/// Round-5 U2: read the configured tolerance from payment config,
/// accepting the admin form's string shape ("60") as well as numbers.
pub fn configured_webhook_tolerance_secs(config: &Value) -> i64 {
    config
        .get("webhook_tolerance_secs")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
        .unwrap_or(DEFAULT_WEBHOOK_TOLERANCE_SECS)
}

/// Round-6 V3 (A6-M2, 宝宝拍板拒绝): Stripe minor units are not
/// cents for zero-decimal (JPY/KRW/...) or three-decimal
/// (KWD/BHD/...) currencies. Panel amounts are cents, so sending
/// them as unit_amount would charge 100x / 0.1x and the callback
/// would still match the snapshot. Refused at save and pay time.
pub fn stripe_currency_supported(currency: &str) -> bool {
    !matches!(
        currency.trim().to_ascii_uppercase().as_str(),
        "BIF"
            | "CLP"
            | "DJF"
            | "GNF"
            | "JPY"
            | "KMF"
            | "KRW"
            | "MGA"
            | "PYG"
            | "RWF"
            | "UGX"
            | "VND"
            | "VUV"
            | "XAF"
            | "XOF"
            | "XPF"
            | "BHD"
            | "IQD"
            | "JOD"
            | "KWD"
            | "LYD"
            | "OMR"
            | "TND"
    )
}

pub fn resolve_webhook_tolerance_secs(configured: Option<i64>) -> i64 {
    match configured {
        None | Some(i64::MIN..=0) => DEFAULT_WEBHOOK_TOLERANCE_SECS,
        Some(t) => t.clamp(MIN_WEBHOOK_TOLERANCE_SECS, MAX_WEBHOOK_TOLERANCE_SECS),
    }
}

/// Stripe Checkout & Webhook payment gateway driver.
#[derive(Clone)]
pub struct StripeGateway {
    http: reqwest::Client,
    enforce_ssrf: bool,
}

impl StripeGateway {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            enforce_ssrf: false,
        }
    }

    pub fn with_ssrf(http: reqwest::Client, enforce_ssrf: bool) -> Self {
        Self { http, enforce_ssrf }
    }

    /// Parses and verifies Stripe's `Stripe-Signature: t=...,v1=...` header (`M12` overflow-safe).
    pub fn verify_stripe_signature(
        sig_header: &str,
        raw_payload: &[u8],
        webhook_secret: &str,
        now_ts: i64,
        tolerance_secs: i64,
    ) -> AppResult<()> {
        let mut timestamp: Option<i64> = None;
        let mut v1_sigs: Vec<&str> = Vec::new();

        for part in sig_header.split(',') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            match k.trim() {
                "t" => {
                    timestamp = v.trim().parse::<i64>().ok();
                }
                "v1" => {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        v1_sigs.push(trimmed);
                    }
                }
                _ => {}
            }
        }

        let ts = timestamp
            .ok_or_else(|| AppError::business(400, 400, "Missing Stripe signature timestamp"))?;
        if v1_sigs.is_empty() {
            return Err(AppError::business(400, 400, "Missing Stripe v1 signature"));
        }
        // L-7: a configured `webhook_tolerance_secs` of 0 or negative used to
        // disable the replay check entirely (`tolerance_secs > 0` guard). The
        // tolerance is now normalised: <= 0 falls back to the 300 s default,
        // and any positive value below 60 s is raised to 60 s (below that,
        // ordinary clock skew would reject legitimate webhooks). The HMAC
        // still binds the payload; this only bounds the replay window.
        let tolerance_secs = resolve_webhook_tolerance_secs(Some(tolerance_secs));
        if now_ts.abs_diff(ts) > (tolerance_secs as u64) {
            return Err(AppError::business(
                400,
                400,
                "Stripe webhook timestamp outside tolerance window",
            ));
        }

        let mut signed_payload = Vec::with_capacity(32 + raw_payload.len());
        signed_payload.extend_from_slice(ts.to_string().as_bytes());
        signed_payload.push(b'.');
        signed_payload.extend_from_slice(raw_payload);

        let expected = hmac_sha256_hex(webhook_secret.as_bytes(), &signed_payload)?;
        let matched = v1_sigs
            .iter()
            .any(|candidate| constant_time_eq_str(&expected, &candidate.to_ascii_lowercase()));

        if !matched {
            return Err(AppError::business(
                400,
                400,
                "Stripe HMAC signature does not match",
            ));
        }
        Ok(())
    }
}

/// Sentinel `user_id` for a `metadata.user_id` that is present
/// but not a valid i64 (F-AT-7). Real user ids are positive, so
/// this value can never equal an order owner — the settlement-time
/// owner check treats it as a mismatch (durable `user_mismatch`
/// reconciliation row + gateway ack, F-AT-4) instead of silently
/// skipping the check. The raw value is logged here so the row is
/// diagnosable from the log.
const MALFORMED_USER_ID: i64 = i64::MIN;

/// Reads the `metadata.user_id` stamped by `pay()` (AK-A1) as an
/// `i64`, if present and well-formed. `None` means "no owner to
/// check" — the key is absent (sessions created before the stamp
/// existed) or explicitly null — and the settlement-time owner
/// check is skipped (AQ-L1); `pay()` always stamps a numeric user
/// id, so a well-formed callback from a stamped session always
/// carries one. A present-but-malformed value (non-numeric string,
/// overflow, `"2.0"`, float, ...) is NOT skipped: it maps to
/// `MALFORMED_USER_ID`, which fails the owner check (F-AT-7).
fn metadata_user_id(object: &Value) -> Option<i64> {
    let raw = object.pointer("/metadata/user_id")?;
    if raw.is_null() {
        return None;
    }
    if let Some(n) = raw.as_i64() {
        return Some(n);
    }
    if let Some(s) = raw.as_str() {
        if let Ok(n) = s.trim().parse::<i64>() {
            return Some(n);
        }
        tracing::warn!(
            raw_user_id = s,
            "Stripe metadata.user_id is present but not a valid user id; treating as user mismatch"
        );
        return Some(MALFORMED_USER_ID);
    }
    tracing::warn!(
        raw_user_id = %raw,
        "Stripe metadata.user_id is present but not a valid user id; treating as user mismatch"
    );
    Some(MALFORMED_USER_ID)
}

impl PaymentGateway for StripeGateway {
    fn code(&self) -> &'static str {
        "StripeCheckout"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &[
            "stripe",
            "stripecheckout",
            "stripecredit",
            "stripealipay",
            "stripewepay",
            "stripeall",
        ]
    }

    fn display_name(&self) -> &'static str {
        "Stripe"
    }

    fn icon(&self) -> &'static str {
        "💜"
    }

    fn expected_currency(&self, config: &Value) -> Option<String> {
        Some(
            config_str(config, "currency")
                .unwrap_or("cny")
                .to_ascii_uppercase(),
        )
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "stripe_sk_live".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Secret Key (sk_live_...)".to_string(),
                    placeholder: "sk_live_...".to_string(),
                    description: "Stripe 服务端密钥".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "stripe_pk_live".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Publishable Key (pk_live_...)".to_string(),
                    placeholder: "pk_live_...".to_string(),
                    description: "Stripe 前端公钥（供 Stripe Elements 使用）".to_string(),
                    required: false,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "stripe_webhook_key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Webhook Signing Secret (whsec_...)".to_string(),
                    placeholder: "whsec_...".to_string(),
                    description: "Stripe Webhook 签名密钥".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "currency".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "货币代码".to_string(),
                    placeholder: "cny / usd / hkd".to_string(),
                    description: "ISO 4217 小写货币代码，默认 cny；仅支持两位小数币种（JPY/KRW/KWD 等零/三小数币种会被拒绝）".to_string(),
                    required: false,
                    value: Some(json!("cny")),
                    options: Vec::new(),
                },
            ),
            (
                "stripe_api_base".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "API 地址（可选）".to_string(),
                    placeholder: "https://api.stripe.com".to_string(),
                    description: "留空用官方地址；自定义须为 https，密钥会发往该地址".to_string(),
                    required: false,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "webhook_tolerance_secs".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Webhook 时间戳容差（秒）".to_string(),
                    placeholder: "300".to_string(),
                    description:
                        "Stripe Webhook 时间戳容差，默认 300 秒；≤0 时按 300 处理，最小 60 秒"
                            .to_string(),
                    required: false,
                    value: Some(json!("300")),
                    options: Vec::new(),
                },
            ),
            (
                "payment_method_types".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "支付方式列表".to_string(),
                    placeholder: "card,alipay,wechat_pay".to_string(),
                    description: "逗号分隔的 Stripe 支付方式，默认 card".to_string(),
                    required: false,
                    value: Some(json!("card")),
                    options: Vec::new(),
                },
            ),
        ])
    }

    fn pay<'a>(
        &'a self,
        ctx: &'a PaymentContext,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<PaymentPayResult>> {
        Box::pin(async move {
            let sk = require_config_str(config, "stripe_sk_live")?;
            let currency = config_str(config, "currency")
                .unwrap_or("cny")
                .to_ascii_lowercase();
            if !stripe_currency_supported(&currency) {
                tracing::warn!(currency = %currency, "Stripe zero/three-decimal currency refused (amounts are cents)");
                return Err(AppError::business(400, 400, "支付暂时不可用，请稍后重试"));
            }
            let api_base = config_str(config, "stripe_api_base")
                .unwrap_or(DEFAULT_STRIPE_API_BASE)
                .trim_end_matches('/');
            let _ = ensure_safe_outbound_url(api_base, false, self.enforce_ssrf).await?;

            let methods: Vec<String> = config_str(config, "payment_method_types")
                .unwrap_or("card")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();

            let mut form_fields: Vec<(String, String)> = vec![
                ("mode".to_string(), "payment".to_string()),
                ("success_url".to_string(), ctx.return_url.clone()),
                ("cancel_url".to_string(), ctx.return_url.clone()),
                ("client_reference_id".to_string(), ctx.trade_no.clone()),
                ("metadata[out_trade_no]".to_string(), ctx.trade_no.clone()),
                ("metadata[user_id]".to_string(), ctx.user_id.to_string()),
                // AK-A1: stamp the same trade number onto the
                // PaymentIntent, so a `payment_intent.succeeded`
                // webhook can settle the order when the
                // `checkout.session.completed` delivery is lost — the
                // backup settler uses the PaymentIntent id as
                // `callback_no`, the same id the session branch uses,
                // so it stays idempotent. Deliberately NOT extended
                // to the Charge: a `charge.succeeded` event would
                // settle under the Charge id (`ch_…`), a different
                // `callback_no` for the same payment, and trip the
                // duplicate-payment reconciliation.
                (
                    "payment_intent_data[metadata][out_trade_no]".to_string(),
                    ctx.trade_no.clone(),
                ),
                (
                    "payment_intent_data[metadata][user_id]".to_string(),
                    ctx.user_id.to_string(),
                ),
                ("line_items[0][price_data][currency]".to_string(), currency),
                (
                    "line_items[0][price_data][unit_amount]".to_string(),
                    ctx.total_amount.to_string(),
                ),
                (
                    "line_items[0][price_data][product_data][name]".to_string(),
                    format!("{} - {}", ctx.app_name, ctx.trade_no),
                ),
                ("line_items[0][quantity]".to_string(), "1".to_string()),
            ];

            for (idx, pm) in methods.iter().enumerate() {
                form_fields.push((format!("payment_method_types[{idx}]"), pm.clone()));
            }

            let resp = self
                .http
                .post(format!("{api_base}/v1/checkout/sessions"))
                .bearer_auth(sk)
                .form(&form_fields)
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "Stripe API 请求失败"))?;
            // R-L8: post-connect peer check (see `reject_forbidden_peer_addr`).
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(resp.remote_addr())?;
            }

            let status = resp.status();
            let body: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "Stripe 响应解析失败"))?;

            if !status.is_success() {
                // Round-5 U2: upstream error text goes to the log
                // only; users get the vague prompt (全模糊).
                tracing::warn!(
                    status = %status,
                    error = body.pointer("/error/message").and_then(|v| v.as_str()).unwrap_or(""),
                    "Stripe checkout session creation failed"
                );
                return Err(AppError::business(400, 400, "支付暂时不可用，请稍后重试"));
            }

            let checkout_url = body
                .get("url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    AppError::business(400, 400, "Stripe response missing checkout url")
                })?;

            Ok(PaymentPayResult {
                pay_type: 1,
                data: json!(checkout_url),
                payable_cents: None,
            })
        })
    }

    fn verify_notify<'a>(
        &'a self,
        req: &'a NotifyRequest,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<NotifyOutcome>> {
        Box::pin(async move {
            let webhook_secret = config_str(config, "stripe_webhook_key")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            let expected_currency = config_str(config, "currency")
                .unwrap_or("cny")
                .to_ascii_uppercase();
            let sig_header = req
                .header("stripe-signature")
                .ok_or_else(|| AppError::business(422, 422, "Missing Stripe-Signature header"))?;

            // Round-5 U2: the admin form stores this as a string
            // ("60"); accept string and number alike, matching
            // validate_payment_config, or the configured replay
            // window silently stays at the 300s default.
            let tolerance = configured_webhook_tolerance_secs(config);

            Self::verify_stripe_signature(
                sig_header,
                &req.raw_body,
                webhook_secret,
                Utc::now().timestamp(),
                tolerance,
            )?;

            let event: Value = serde_json::from_slice(&req.raw_body)
                .map_err(|_| AppError::business(400, 400, "Invalid Stripe webhook JSON"))?;
            let event_type = event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            // F-AT-3: the event id, for correlating log lines with the
            // reconciliation row a callback may produce.
            let event_id = event.get("id").and_then(Value::as_str).unwrap_or_default();
            let object = event
                .pointer("/data/object")
                .ok_or_else(|| AppError::business(400, 400, "Missing Stripe event object"))?;

            match event_type {
                "checkout.session.completed" | "checkout.session.async_payment_succeeded" => {
                    if event_type == "checkout.session.completed"
                        && object.get("payment_status").and_then(Value::as_str) != Some("paid")
                    {
                        return Ok(NotifyOutcome::Ignored {
                            custom_result: "success".to_string(),
                        });
                    }
                    let paid_amount_cents = object
                        .get("amount_total")
                        .and_then(Value::as_i64)
                        .filter(|&a| a > 0)
                        .ok_or_else(|| {
                            AppError::business(400, 400, "Missing or invalid Stripe amount_total")
                        })?;
                    let currency = object
                        .get("currency")
                        .and_then(Value::as_str)
                        .map(|c| c.trim().to_ascii_uppercase());

                    let trade_no = object
                        .pointer("/metadata/out_trade_no")
                        .or_else(|| object.get("client_reference_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            AppError::business(400, 400, "Missing out_trade_no in Stripe session")
                        })?
                        .to_string();
                    // AQ-L2: advisory only — the settlement snapshot
                    // check is authoritative. The driver used to 400
                    // here on a mismatch against live config, so an
                    // admin changing `currency` mid-flight made a
                    // legitimate callback fail before settlement was
                    // reached, with no reconciliation row written.
                    // Settlement compares against the checkout-time
                    // snapshot and records a durable mismatch row.
                    // F-AT-3: the warn runs after `trade_no` is known
                    // and carries the order + event identity, so it
                    // can be correlated with the reconciliation row.
                    if let Some(ref cur) = currency
                        && cur != &expected_currency
                    {
                        tracing::warn!(
                            event_type = event_type,
                            event_id = event_id,
                            trade_no = trade_no.as_str(),
                            callback_currency = cur.as_str(),
                            expected_currency = expected_currency.as_str(),
                            "Stripe callback currency differs from live config; deferring to the settlement snapshot check"
                        );
                    }
                    // AO-L2 = AQ-L3: fall back to `trade_no`, never to
                    // the session id (`cs_…`), when `payment_intent`
                    // is absent — the PI branch uses the PI id as
                    // `callback_no`, so a session-id fallback would
                    // give one payment two callback identities and
                    // trip a spurious `duplicate_payment_after_complete`.
                    let callback_no = object
                        .get("payment_intent")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&trade_no)
                        .to_string();
                    Ok(NotifyOutcome::Verified(VerifiedNotify {
                        trade_no,
                        callback_no,
                        paid_amount_cents,
                        currency,
                        user_id: metadata_user_id(object),
                        custom_result: Some("success".to_string()),
                    }))
                }
                // AK-L1: `charge.succeeded` was removed from the accepted
                // events — the branch could never settle (it 400'd on
                // the missing metadata every time and Stripe retried
                // it), and it must stay removed even now that AK-A1
                // stamps the trade number onto the PaymentIntent:
                // Stripe copies PaymentIntent metadata to the Charge,
                // but a Charge event would settle under the Charge id
                // (`ch_…`) as `callback_no` — a different id for the
                // same payment — and trip the duplicate-payment
                // reconciliation. Subscribe only to
                // `checkout.session.*` / `payment_intent.succeeded`.
                "payment_intent.succeeded" => {
                    let paid_amount_cents = object
                        .get("amount_received")
                        .or_else(|| object.get("amount"))
                        .and_then(Value::as_i64)
                        .filter(|&a| a > 0)
                        .ok_or_else(|| {
                            AppError::business(400, 400, "Missing or invalid Stripe amount")
                        })?;
                    let currency = object
                        .get("currency")
                        .and_then(Value::as_str)
                        .map(|c| c.trim().to_ascii_uppercase());

                    let trade_no = object
                        .pointer("/metadata/out_trade_no")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            AppError::business(400, 400, "Missing out_trade_no in Stripe metadata")
                        })?
                        .to_string();
                    // AQ-L2: advisory only — see the session branch.
                    // The settlement snapshot check governs; a
                    // mid-flight admin currency change must not 400
                    // a legitimate backup-settlement callback.
                    // F-AT-3: warn after `trade_no` is known, with
                    // the order + event identity for correlation.
                    if let Some(ref cur) = currency
                        && cur != &expected_currency
                    {
                        tracing::warn!(
                            event_type = event_type,
                            event_id = event_id,
                            trade_no = trade_no.as_str(),
                            callback_currency = cur.as_str(),
                            expected_currency = expected_currency.as_str(),
                            "Stripe callback currency differs from live config; deferring to the settlement snapshot check"
                        );
                    }
                    let callback_no = object
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&trade_no)
                        .to_string();
                    Ok(NotifyOutcome::Verified(VerifiedNotify {
                        trade_no,
                        callback_no,
                        paid_amount_cents,
                        currency,
                        user_id: metadata_user_id(object),
                        custom_result: Some("success".to_string()),
                    }))
                }
                // M03: dispute / refund events are reconciliation +
                // admin-alert material, never Ignored. They do not
                // settle or un-open anything by themselves; the admin
                // decides on clawback after reviewing the gateway.
                "charge.dispute.created"
                | "charge.dispute.updated"
                | "charge.dispute.closed"
                | "charge.refunded"
                | "refund.created"
                | "refund.updated" => {
                    // Round-6 V3 (A6-M3): status decides. A won
                    // dispute / failed-or-canceled refund returned
                    // no money -- recording it催 clawback could
                    // strip a paying user. Pending refunds are
                    // recorded only once they succeed (the
                    // succeeded event follows). Dispute created/
                    // updated and closed-lost are recorded.
                    let obj_status = object.get("status").and_then(Value::as_str).unwrap_or("");
                    let record = match event_type {
                        "charge.dispute.closed" => obj_status == "lost",
                        "charge.dispute.created" | "charge.dispute.updated" => {
                            !matches!(obj_status, "won" | "warning_closed")
                        }
                        "refund.created" | "refund.updated" => obj_status == "succeeded",
                        // charge.refunded carries no refund status;
                        // amount_refunded > 0 is the signal.
                        _ => object
                            .get("amount_refunded")
                            .and_then(Value::as_i64)
                            .is_some_and(|a| a > 0),
                    };
                    if !record {
                        tracing::info!(
                            event_type = event_type,
                            event_id = event_id,
                            status = obj_status,
                            "Stripe dispute/refund event does not return money; acked without reconciliation"
                        );
                        return Ok(NotifyOutcome::Ignored {
                            custom_result: "success".to_string(),
                        });
                    }
                    let is_dispute = event_type.starts_with("charge.dispute");
                    let amount_cents = if event_type == "charge.refunded" {
                        object.get("amount_refunded").and_then(Value::as_i64)
                    } else {
                        object.get("amount").and_then(Value::as_i64)
                    }
                    .unwrap_or(0)
                    .max(0);
                    let currency = object
                        .get("currency")
                        .and_then(Value::as_str)
                        .map(|c| c.trim().to_ascii_uppercase());
                    let trade_no = object
                        .pointer("/metadata/out_trade_no")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    // Prefer the PaymentIntent id (the order's
                    // callback_no) so the caller can find the order
                    // even when the event carries no trade_no metadata.
                    let callback_no = object
                        .get("payment_intent")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| object.get("id").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default();
                    // Round-8 A8-P2-3: refund.* carries a SINGLE
                    // refund amount; keying it like the cumulative
                    // charge.refunded row let a second equal/smaller
                    // partial refund be dedup-swallowed. Scope
                    // refund.* rows by refund id (per-refund rows);
                    // charge.refunded stays the cumulative row.
                    // Operators must subscribe BOTH charge.refunded
                    // and refund.* (docs/migration-operations.md).
                    let callback_no = if matches!(event_type, "refund.created" | "refund.updated")
                        && let Some(rid) = object.get("id").and_then(Value::as_str)
                    {
                        format!("{callback_no}:refund:{rid}")
                    } else {
                        callback_no
                    };
                    tracing::warn!(
                        event_type = event_type,
                        event_id = event_id,
                        amount_cents,
                        "Stripe dispute/refund event received; recording reconciliation"
                    );
                    Ok(NotifyOutcome::Reconciliation {
                        // Round-7 A7-P1-2: dispute STAGE splits the
                        // dedup key. created/updated converge on
                        // gateway_dispute; closed-lost (money
                        // actually taken) is gateway_dispute_lost --
                        // its own row + alert even if the created
                        // row was already confirmed. Refund events
                        // converge on gateway_refund with cumulative
                        // amount semantics in the recon writer.
                        reason: if event_type == "charge.dispute.closed" {
                            "gateway_dispute_lost".to_string()
                        } else if is_dispute {
                            "gateway_dispute".to_string()
                        } else {
                            "gateway_refund".to_string()
                        },
                        trade_no,
                        callback_no,
                        amount_cents,
                        currency,
                        custom_result: "success".to_string(),
                    })
                }
                _ => Ok(NotifyOutcome::Ignored {
                    custom_result: "success".to_string(),
                }),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn signed_notify(event: Value) -> NotifyRequest {
        let body = serde_json::to_vec(&event).unwrap();
        let ts = Utc::now().timestamp();
        let mut signed = ts.to_string().into_bytes();
        signed.push(b'.');
        signed.extend_from_slice(&body);
        let sig = hmac_sha256_hex(b"whsec_test", &signed).unwrap();
        NotifyRequest {
            headers: HashMap::from([("stripe-signature".to_string(), format!("t={ts},v1={sig}"))]),
            query: Default::default(),
            form: Default::default(),
            raw_body: body,
        }
    }

    #[test]
    fn configured_tolerance_accepts_string_round5_u2() {
        assert_eq!(
            configured_webhook_tolerance_secs(&json!({"webhook_tolerance_secs": "60"})),
            60
        );
        assert_eq!(
            configured_webhook_tolerance_secs(&json!({"webhook_tolerance_secs": 120})),
            120
        );
        assert_eq!(configured_webhook_tolerance_secs(&json!({})), 300);
        assert_eq!(
            configured_webhook_tolerance_secs(&json!({"webhook_tolerance_secs": "junk"})),
            300
        );
    }

    #[tokio::test]
    async fn dispute_and_refund_events_become_reconciliation_m03() {
        let gateway = StripeGateway::new(reqwest::Client::new());
        let config = json!({ "stripe_webhook_key": "whsec_test", "currency": "cny" });

        let dispute = json!({
            "id": "evt_1",
            "type": "charge.dispute.created",
            "data": { "object": {
                "id": "dp_1",
                "amount": 1000,
                "currency": "cny",
                "payment_intent": "pi_123",
                "metadata": { "out_trade_no": "TRADE1" }
            }}
        });
        let outcome = gateway
            .verify_notify(&signed_notify(dispute), &config)
            .await
            .unwrap();
        match outcome {
            NotifyOutcome::Reconciliation {
                reason,
                trade_no,
                callback_no,
                amount_cents,
                ..
            } => {
                assert_eq!(reason, "gateway_dispute");
                assert_eq!(trade_no.as_deref(), Some("TRADE1"));
                assert_eq!(callback_no, "pi_123");
                assert_eq!(amount_cents, 1000);
            }
            other => panic!("expected reconciliation, got {other:?}"),
        }

        for kind in ["refund.created", "refund.updated"] {
            let event = json!({
                "id": "evt_part", "type": kind,
                "data": { "object": {
                    "id": "re_1", "payment_intent": "pi_123", "status": "succeeded",
                    "amount": 200, "currency": "cny"
                }}
            });
            let outcome = gateway
                .verify_notify(&signed_notify(event), &config)
                .await
                .unwrap();
            assert!(matches!(outcome,
                NotifyOutcome::Reconciliation {reason, trade_no: None, callback_no, amount_cents: 200, ..}
                if reason == "gateway_refund" && callback_no == "pi_123:refund:re_1"
            ));
        }
        let refund = json!({
            "id": "evt_2",
            "type": "charge.refunded",
            "data": { "object": {
                "id": "ch_1",
                "amount": 1000,
                "amount_refunded": 400,
                "currency": "cny",
                "payment_intent": "pi_123"
            }}
        });
        let outcome = gateway
            .verify_notify(&signed_notify(refund), &config)
            .await
            .unwrap();
        match outcome {
            NotifyOutcome::Reconciliation {
                reason,
                amount_cents,
                ..
            } => {
                assert_eq!(reason, "gateway_refund");
                assert_eq!(amount_cents, 400);
            }
            other => panic!("expected reconciliation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispute_closed_lost_is_terminal_reason_a7() {
        let gateway = StripeGateway::new(reqwest::Client::new());
        let config = json!({ "stripe_webhook_key": "whsec_test", "currency": "cny" });
        for (status, expect) in [("lost", Some("gateway_dispute_lost")), ("won", None)] {
            let ev = json!({
                "id": "evt_lost", "type": "charge.dispute.closed",
                "data": { "object": {
                    "id": "dp_1", "amount": 1000, "currency": "cny",
                    "status": status, "payment_intent": "pi_123"
                }}
            });
            let outcome = gateway
                .verify_notify(&signed_notify(ev), &config)
                .await
                .unwrap();
            match (outcome, expect) {
                (NotifyOutcome::Reconciliation { reason, .. }, Some(r)) => assert_eq!(reason, r),
                (NotifyOutcome::Ignored { .. }, None) => {}
                (other, e) => panic!("status {status} expect {e:?} got {other:?}"),
            }
        }
    }

    #[test]
    fn round6_stripe_currency_supported() {
        assert!(stripe_currency_supported("cny"));
        assert!(stripe_currency_supported("USD"));
        assert!(!stripe_currency_supported("jpy"));
        assert!(!stripe_currency_supported("KRW"));
        assert!(!stripe_currency_supported("kwd"));
    }
}
