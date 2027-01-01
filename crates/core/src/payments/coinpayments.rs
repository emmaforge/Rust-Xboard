use std::collections::BTreeMap;

use serde_json::{Value, json};
use url::Url;

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, encode_form_sorted, format_cents_fixed_2,
    hmac_sha512_hex, parse_major_to_cents, require_config_str,
};

/// CoinPayments IPN gateway driver (`plugins-core/CoinPayments/Plugin.php`).
#[derive(Debug, Default)]
pub struct CoinPaymentsGateway;

impl CoinPaymentsGateway {
    pub fn new() -> Self {
        Self
    }
}

impl PaymentGateway for CoinPaymentsGateway {
    fn code(&self) -> &'static str {
        "CoinPayments"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["coinpayments"]
    }

    fn display_name(&self) -> &'static str {
        "CoinPayments"
    }

    fn icon(&self) -> &'static str {
        "💰"
    }

    fn expected_currency(&self, config: &Value) -> Option<String> {
        config_str(config, "coinpayments_currency").map(|c| c.to_ascii_uppercase())
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "coinpayments_merchant_id".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Merchant ID".to_string(),
                    placeholder: String::new(),
                    description: "商户 ID，填写您在 Account Settings 中得到的 ID".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "coinpayments_ipn_secret".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "IPN Secret".to_string(),
                    placeholder: String::new(),
                    description: "通知密钥，填写您在 Merchant Settings 中自行设置的值".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "coinpayments_currency".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "货币代码".to_string(),
                    placeholder: "USD / CNY".to_string(),
                    description: "填写您的货币代码（大写），建议与 Merchant Settings 中的值相同"
                        .to_string(),
                    required: true,
                    value: None,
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
            let merchant_id = require_config_str(config, "coinpayments_merchant_id")?;
            let currency = require_config_str(config, "coinpayments_currency")?;

            let success_url = match Url::parse(&ctx.return_url) {
                Ok(parsed) if parsed.host_str().is_some() => parsed.origin().ascii_serialization(),
                _ => ctx.return_url.clone(),
            };

            let mut params = BTreeMap::new();
            params.insert(
                "amountf".to_string(),
                format_cents_fixed_2(ctx.total_amount),
            );
            params.insert("cancel_url".to_string(), ctx.return_url.clone());
            params.insert("cmd".to_string(), "_pay_simple".to_string());
            params.insert("currency".to_string(), currency.to_string());
            params.insert("ipn_url".to_string(), ctx.notify_url.clone());
            params.insert("item_name".to_string(), ctx.trade_no.clone());
            params.insert("item_number".to_string(), ctx.trade_no.clone());
            params.insert("merchant".to_string(), merchant_id.to_string());
            params.insert("reset".to_string(), "1".to_string());
            params.insert("success_url".to_string(), success_url);
            params.insert("want_shipping".to_string(), "0".to_string());

            Ok(PaymentPayResult {
                pay_type: 1,
                payable_cents: None,
                data: json!(format!(
                    "https://www.coinpayments.net/index.php?{}",
                    encode_form_sorted(&params)
                )),
            })
        })
    }

    fn verify_notify<'a>(
        &'a self,
        req: &'a NotifyRequest,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<NotifyOutcome>> {
        Box::pin(async move {
            let merchant_id = require_config_str(config, "coinpayments_merchant_id")?;
            let ipn_secret = require_config_str(config, "coinpayments_ipn_secret")?;
            let expected_currency = require_config_str(config, "coinpayments_currency")?;

            let params = ipn_fields(req)?;
            if params.get("merchant").map(String::as_str) != Some(merchant_id) {
                return Err(AppError::business(
                    400,
                    400,
                    "No or incorrect Merchant ID passed",
                ));
            }

            let sign_header = req
                .header("hmac")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let sorted_query = encode_form_sorted(&params);
            let hmac_sorted = hmac_sha512_hex(ipn_secret.as_bytes(), sorted_query.as_bytes())?;
            let hmac_raw = if !req.raw_body.is_empty() {
                Some(hmac_sha512_hex(ipn_secret.as_bytes(), &req.raw_body)?)
            } else {
                None
            };

            let valid = constant_time_eq_str(&hmac_sorted, &sign_header)
                || hmac_raw
                    .as_deref()
                    .is_some_and(|h| constant_time_eq_str(h, &sign_header));

            if !valid {
                return Err(AppError::business(
                    400,
                    400,
                    "HMAC signature does not match",
                ));
            }

            let status = params
                .get("status")
                .and_then(|s| s.parse::<i32>().ok())
                .ok_or_else(|| AppError::business(400, 400, "Invalid CoinPayments status"))?;

            if status >= 100 || status == 2 {
                let trade_no = params
                    .get("item_number")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing item_number"))?
                    .to_string();
                let callback_no = params
                    .get("txn_id")
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing txn_id"))?
                    .to_string();

                let amount1 = params
                    .get("amount1")
                    .ok_or_else(|| AppError::business(400, 400, "Missing amount1"))?;
                let paid_amount_cents = parse_major_to_cents(amount1)?;
                if paid_amount_cents <= 0 {
                    return Err(AppError::business(400, 400, "Invalid amount1"));
                }

                let currency1 = params
                    .get("currency1")
                    .map(|c| c.trim().to_ascii_uppercase())
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing currency1"))?;
                // F-AV-3 (AQ-L2 treatment, same as Stripe/BTCPay/
                // Coinbase): advisory only — the settlement snapshot
                // check governs. A hard 400 here made a legitimate
                // IPN fail before settlement when an admin changed
                // `coinpayments_currency` mid-flight, with no
                // reconciliation row written. The warn carries the
                // order + transaction identity (AU-L3 treatment),
                // so it can be correlated with the reconciliation row.
                if !currency1.eq_ignore_ascii_case(expected_currency) {
                    tracing::warn!(
                        trade_no = trade_no.as_str(),
                        callback_no = callback_no.as_str(),
                        callback_currency = currency1.as_str(),
                        expected_currency = expected_currency,
                        "CoinPayments currency1 differs from live config; deferring to the settlement snapshot check"
                    );
                }

                // The quote (amount1) is payable only on exact, positive receipt
                // in currency2. Status 2 and >=100 are both terminal IPNs.
                let expected = coin_amount(&params, "amount2")?;
                let received = coin_amount(&params, "received_amount")?;
                if expected == ("", "") || received != expected {
                    return Ok(NotifyOutcome::Reconciliation {
                        reason: COIN_AMOUNT_MISMATCH.into(),
                        trade_no: Some(trade_no),
                        callback_no,
                        amount_cents: 0, // actual fiat value unknown, never infer a conversion
                        currency: Some(currency1),
                        custom_result: "IPN OK".into(),
                    });
                }

                Ok(NotifyOutcome::Verified(VerifiedNotify {
                    trade_no,
                    callback_no,
                    paid_amount_cents,
                    currency: Some(currency1),
                    user_id: None,
                    custom_result: Some("IPN OK".to_string()),
                }))
            } else if status < 0 {
                Err(AppError::business(400, 400, "Payment Timed Out or Error"))
            } else {
                Ok(NotifyOutcome::Ignored {
                    custom_result: "IPN OK: pending".to_string(),
                })
            }
        })
    }
}

pub const COIN_AMOUNT_MISMATCH: &str = "coin_amount_mismatch";

// Both verification and reconciliation use the same body, never query fields.
fn ipn_fields(req: &NotifyRequest) -> AppResult<BTreeMap<String, String>> {
    if req.raw_body.is_empty() {
        return Ok(req.form.clone());
    }
    let mut fields = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(&req.raw_body) {
        if fields.insert(k.into_owned(), v.into_owned()).is_some() {
            return Err(AppError::business(400, 400, "Duplicate IPN field"));
        }
    }
    Ok(fields)
}

/// Canonical unsigned decimal pair without rounding, padding or float conversion.
fn coin_amount<'a>(
    fields: &'a BTreeMap<String, String>,
    key: &str,
) -> AppResult<(&'a str, &'a str)> {
    let raw = fields
        .get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::business(400, 400, format!("Missing {key}")))?;
    let value = raw.strip_prefix('+').unwrap_or(raw);
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty()
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(AppError::business(400, 400, format!("Invalid {key}")));
    }
    Ok((
        whole.trim_start_matches('0'),
        fraction.trim_end_matches('0'),
    ))
}

/// Only after verification. Preserve the reported decimal strings and distinguish
/// the fiat quote from the unknown fiat value of a non-matching coin receipt.
pub fn mismatch_detail(req: &NotifyRequest) -> AppResult<String> {
    let fields = ipn_fields(req)?;
    let value = |key| fields.get(key).map(|s| s.trim()).unwrap_or("?");
    let currency = |key| {
        let s = value(key);
        if !s.is_empty()
            && s.len() <= 32
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            s
        } else {
            "?"
        }
    };
    Ok(format!(
        "; quoted={} {}, amount2={}, received_amount={}, currency2={}, fiat paid unknown",
        value("amount1"),
        currency("currency1"),
        value("amount2"),
        value("received_amount"),
        currency("currency2")
    ))
}
