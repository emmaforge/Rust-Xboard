pub mod alipay_f2f;
pub mod btcpay;
pub mod coinbase;
pub mod coinpayments;
pub mod epay;
pub mod mgate;
pub mod stripe;

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Sha256, Sha512};
use url::form_urlencoded;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Dynamic configuration field schema rendered in Admin payment configuration forms.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentFormField {
    #[serde(rename = "type")]
    pub field_type: String,
    pub label: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    #[serde(default)]
    pub options: Vec<Value>,
}

/// Public summary of a built-in payment gateway driver.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentMethodDescriptor {
    pub code: String,
    pub name: String,
    pub icon: String,
}

/// Parameters passed to `PaymentGateway::pay`.
#[derive(Debug, Clone)]
pub struct PaymentContext {
    pub trade_no: String,
    /// Payable amount in integer cents (`i64`, 分), already including any handling fee.
    pub total_amount: i64,
    pub user_id: i64,
    pub notify_url: String,
    pub return_url: String,
    pub app_name: String,
    // NOTE (L-8): the legacy Stripe card-token field was removed 2026-12-06.
    // It was plumbed from `OrderCheckoutRequest.token` into this struct but no
    // gateway ever read it — the Stripe driver uses Checkout Sessions, not
    // tokens — so a client-supplied payment token vanished silently.
}

/// Checkout payload returned to the client (`OrderController@checkout`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PaymentPayResult {
    #[serde(rename = "type")]
    pub pay_type: i32,
    pub data: Value,
    /// Round-7 A7-P2-7: payable snapshot (incl. handling fee) for
    /// THIS attempt/session, set by checkout. Display surfaces
    /// (TG) must use it, not the order's current handling_amount,
    /// which a later web checkout on another channel rewrites.
    /// Serialized so the idempotency cache keeps it on cache hits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payable_cents: Option<i64>,
}

/// Incoming HTTP webhook/callback payload passed into `PaymentGateway::verify_notify`.
#[derive(Debug, Clone, Default)]
pub struct NotifyRequest {
    /// Lowercased HTTP header names -> header values.
    pub headers: HashMap<String, String>,
    /// URL query parameters.
    pub query: BTreeMap<String, String>,
    /// Parsed `application/x-www-form-urlencoded` body fields (if any).
    pub form: BTreeMap<String, String>,
    /// Raw unmodified HTTP body bytes (required for exact HMAC verification).
    pub raw_body: Vec<u8>,
}

impl NotifyRequest {
    /// Looks up a header case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers.get(&lower).map(String::as_str)
    }

    /// Merges query parameters with form body parameters (form overrides query, matching Laravel `$request->input()`).
    pub fn merged_params(&self) -> BTreeMap<String, String> {
        let mut out = self.query.clone();
        for (k, v) in &self.form {
            out.insert(k.clone(), v.clone());
        }
        out
    }

    /// Untrimmed UTF-8 representation of `raw_body` — the exact bytes
    /// the gateway signed. HMAC verification MUST use this, never the
    /// trimmed form (AK-L2): a trailing newline from the gateway would
    /// otherwise break every webhook signature.
    pub fn raw_body_str(&self) -> AppResult<&str> {
        std::str::from_utf8(&self.raw_body)
            .map_err(|_| AppError::validation("Invalid UTF-8 callback payload"))
    }
}

/// Verified payment callback metadata returned by `PaymentGateway::verify_notify` (`C2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedNotify {
    pub trade_no: String,
    pub callback_no: String,
    /// Actual paid amount in integer cents (`i64`, 分) verified from the signed gateway payload.
    pub paid_amount_cents: i64,
    /// Uppercase ISO currency code if reported by the gateway.
    pub currency: Option<String>,
    /// Paying user id stamped by the gateway at checkout, if the
    /// driver carries one (Stripe `metadata[user_id]`, AK-A1).
    /// Settlement verifies it against the order's owner when present
    /// (AQ-L1); `None` skips the check, so sessions created before
    /// the stamp existed keep settling.
    pub user_id: Option<i64>,
    pub custom_result: Option<String>,
}

/// Result of verifying an asynchronous payment gateway callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifyOutcome {
    /// Callback signature, terminal event, and paid amount are valid; verify against order & open.
    Verified(VerifiedNotify),
    /// Callback signature is valid, but event/status is non-terminal (e.g., `charge:created`, `InvoiceCreated`, pending IPN).
    Ignored { custom_result: String },
    /// Verified dispute, refund or receipt discrepancy. Never settles an
    /// order. Record for review and alert admins. For a coin mismatch,
    /// amount_cents is zero because the fiat value is unknown.
    Reconciliation {
        reason: String,
        trade_no: Option<String>,
        callback_no: String,
        amount_cents: i64,
        currency: Option<String>,
        custom_result: String,
    },
}

/// Compile-time, type-safe payment gateway trait replacing PHP dynamic directory reflection.
pub trait PaymentGateway: Send + Sync {
    fn code(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str];
    fn display_name(&self) -> &'static str;
    fn icon(&self) -> &'static str;
    fn config_form(&self) -> BTreeMap<String, PaymentFormField>;

    /// Currency this gateway settles in for the given channel config, as an
    /// uppercase ISO code (B-L-1). Used to snapshot the checkout currency
    /// into `v2_order_payment_attempt` so settlement can compare the
    /// callback currency against the currency agreed at checkout time —
    /// never against live config, which an admin may edit between checkout
    /// and callback. `None` means the driver declares no currency (MGate
    /// without `mgate_source_currency`): settlement skips the currency
    /// comparison for that attempt. Gateways with a fixed currency (EPay /
    /// Alipay: CNY) return it unconditionally.
    fn expected_currency(&self, _config: &Value) -> Option<String> {
        None
    }

    fn pay<'a>(
        &'a self,
        ctx: &'a PaymentContext,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<PaymentPayResult>>;

    fn verify_notify<'a>(
        &'a self,
        req: &'a NotifyRequest,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<NotifyOutcome>>;
}

/// Registry holding all built-in payment gateway drivers and sharing a single `reqwest::Client`.
#[derive(Clone)]
pub struct PaymentGatewayRegistry {
    gateways: Vec<Arc<dyn PaymentGateway>>,
}

impl PaymentGatewayRegistry {
    /// Production constructor enabling strict outbound SSRF checks (`H10`) and disabling HTTP redirects.
    pub fn with_production_client() -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                AppError::Internal(anyhow::anyhow!(
                    "Failed to build payment reqwest client: {err}"
                ))
            })?;
        Ok(Self::with_http_client_and_ssrf(http, true))
    }

    /// Test-friendly constructor disabling HTTP redirects while allowing loopback mock servers (`127.0.0.1`).
    pub fn with_default_client() -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                AppError::Internal(anyhow::anyhow!(
                    "Failed to build payment reqwest client: {err}"
                ))
            })?;
        Ok(Self::with_http_client_and_ssrf(http, false))
    }

    pub fn with_http_client(http: reqwest::Client) -> Self {
        Self::with_http_client_and_ssrf(http, false)
    }

    pub fn with_http_client_and_ssrf(http: reqwest::Client, enforce_ssrf: bool) -> Self {
        let gateways: Vec<Arc<dyn PaymentGateway>> = vec![
            Arc::new(epay::EpayGateway::with_ssrf(enforce_ssrf)),
            Arc::new(alipay_f2f::AlipayF2fGateway::with_ssrf(
                http.clone(),
                enforce_ssrf,
            )),
            Arc::new(stripe::StripeGateway::with_ssrf(http.clone(), enforce_ssrf)),
            Arc::new(btcpay::BtcpayGateway::with_ssrf(http.clone(), enforce_ssrf)),
            Arc::new(coinbase::CoinbaseGateway::with_ssrf(
                http.clone(),
                enforce_ssrf,
            )),
            Arc::new(coinpayments::CoinPaymentsGateway::new()),
            Arc::new(mgate::MgateGateway::with_ssrf(http, enforce_ssrf)),
        ];
        Self { gateways }
    }

    pub fn with_gateways(gateways: Vec<Arc<dyn PaymentGateway>>) -> Self {
        Self { gateways }
    }

    pub fn resolve(&self, method: &str) -> Option<Arc<dyn PaymentGateway>> {
        let needle = method.trim();
        if needle.is_empty() {
            return None;
        }
        for gw in &self.gateways {
            if gw.code().eq_ignore_ascii_case(needle)
                || gw
                    .aliases()
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(needle))
            {
                return Some(Arc::clone(gw));
            }
        }
        None
    }

    pub fn list_descriptors(&self) -> Vec<PaymentMethodDescriptor> {
        self.gateways
            .iter()
            .map(|gw| PaymentMethodDescriptor {
                code: gw.code().to_string(),
                name: gw.display_name().to_string(),
                icon: gw.icon().to_string(),
            })
            .collect()
    }

    pub fn render_form(
        &self,
        method: &str,
        config: &Value,
    ) -> AppResult<BTreeMap<String, PaymentFormField>> {
        let gw = self
            .resolve(method)
            .ok_or_else(|| AppError::business(400, 400, "payment method is unavailable"))?;
        let mut form = gw.config_form();
        for (key, field) in &mut form {
            if let Some(existing) = config.get(key)
                && !existing.is_null()
            {
                field.value = Some(existing.clone());
            } else if field.value.is_none() {
                field.value = Some(Value::String(String::new()));
            }
        }
        Ok(form)
    }
}

// =============================================================================
// Shared Zero-Float Formatting & Cryptographic Helpers for Payment Drivers
// =============================================================================

/// Formats integer cents (`i64`) into `"XX.YY"` with exact 2 decimal digits, using zero floating-point math.
pub fn format_cents_fixed_2(cents: i64) -> String {
    let neg = cents < 0;
    let abs = cents.unsigned_abs();
    let major = abs / 100;
    let minor = abs % 100;
    if neg {
        format!("-{major}.{minor:02}")
    } else {
        format!("{major}.{minor:02}")
    }
}

/// Formats integer cents (`i64`) matching PHP `$amount / 100` stringification (`1000 -> "10"`, `1050 -> "10.5"`, `1055 -> "10.55"`).
pub fn format_cents_trimmed(cents: i64) -> String {
    let neg = cents < 0;
    let abs = cents.unsigned_abs();
    let major = abs / 100;
    let minor = abs % 100;
    let sign = if neg { "-" } else { "" };
    if minor == 0 {
        format!("{sign}{major}")
    } else if minor.is_multiple_of(10) {
        format!("{sign}{major}.{}", minor / 10)
    } else {
        format!("{sign}{major}.{minor:02}")
    }
}

/// Parses a decimal major-currency string (`"19.9"`, `"25.00"`, `"10"`) into exact `i64` cents (`1990`, `2500`, `1000`)
/// using pure integer arithmetic (`C2` — zero floats).
pub fn parse_major_to_cents(raw: &str) -> AppResult<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(AppError::business(422, 422, "invalid payment amount"));
    }
    let clean = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let (major_str, minor_str) = match clean.split_once('.') {
        Some((maj, min)) => (maj, min),
        None => (clean, ""),
    };
    if major_str.is_empty() || !major_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::business(422, 422, "invalid payment amount"));
    }
    if !minor_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::business(422, 422, "invalid payment amount"));
    }
    if minor_str.len() > 2 && minor_str[2..].bytes().any(|b| b != b'0') {
        return Err(AppError::business(
            422,
            422,
            "invalid payment amount precision",
        ));
    }
    let major = major_str
        .parse::<i64>()
        .map_err(|_| AppError::business(422, 422, "payment amount overflow"))?;
    let minor = match minor_str.len() {
        0 => 0i64,
        1 => (i64::from(minor_str.as_bytes()[0] - b'0')) * 10,
        _ => {
            i64::from(minor_str.as_bytes()[0] - b'0') * 10
                + i64::from(minor_str.as_bytes()[1] - b'0')
        }
    };
    major
        .checked_mul(100)
        .and_then(|v| v.checked_add(minor))
        .ok_or_else(|| AppError::business(422, 422, "payment amount overflow"))
}

/// Parses JSON value (`"42.00"` or `42`) as major currency into exact `i64` cents.
pub fn parse_json_major_to_cents(val: &Value) -> AppResult<i64> {
    match val {
        Value::String(s) => parse_major_to_cents(s),
        Value::Number(n) => parse_major_to_cents(&n.to_string()),
        _ => Err(AppError::business(422, 422, "missing payment amount")),
    }
}

pub fn config_str<'a>(config: &'a Value, key: &str) -> Option<&'a str> {
    config
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn config_string_or_int(config: &Value, key: &str) -> Option<String> {
    match config.get(key) {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub fn require_config_str<'a>(config: &'a Value, key: &str) -> AppResult<&'a str> {
    config_str(config, key).ok_or_else(|| {
        AppError::business(400, 400, format!("Missing required payment config: {key}"))
    })
}

pub fn join_raw_sorted(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

pub fn encode_form_sorted(params: &BTreeMap<String, String>) -> String {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

pub fn md5_hex(input: &[u8]) -> String {
    hex::encode(Md5::digest(input))
}

pub fn hmac_sha256_hex(secret: &[u8], payload: &[u8]) -> AppResult<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret)
        .map_err(|_| AppError::business(400, 400, "Invalid HMAC-SHA256 secret"))?;
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub fn hmac_sha512_hex(secret: &[u8], payload: &[u8]) -> AppResult<String> {
    let mut mac = Hmac::<Sha512>::new_from_slice(secret)
        .map_err(|_| AppError::business(400, 400, "Invalid HMAC-SHA512 secret"))?;
    mac.update(payload);
    Ok(hex::encode(mac.finalize().into_bytes()))
}
