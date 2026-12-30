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

            // T4/P1-1: settlement params must be exactly the signed
            // data. Query params are unsigned and never participate.
            // Raw body (real IPN) is parsed strictly: duplicate fields
            // are rejected so signed bytes and parsed map cannot
            // diverge. Form-only fallback (no raw body) uses form
            // alone, still never query.
            let params = if !req.raw_body.is_empty() {
                let mut m = BTreeMap::new();
                for (k, v) in url::form_urlencoded::parse(&req.raw_body) {
                    if m.insert(k.into_owned(), v.into_owned()).is_some() {
                        return Err(AppError::business(400, 400, "Duplicate IPN field"));
                    }
                }
                m
            } else {
                req.form.clone()
            };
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

                // B-L-14: `amount1` is the created amount in currency1; the amount
                // actually received is reported in `received_amount`, denominated
                // in currency2 ("The amount of currency2 received at the time the
                // IPN was generated" — legacy CoinPayments IPN docs,
                // legacy.coinpayments.net/merchant-tools-ipn). A partially-funded
                // transaction must not settle on `amount1` alone: require the
                // received coin amount to cover the expected coin amount `amount2`.
                // `status == 2` is the gateway-documented ship condition (NOT
                // 0-conf) and is intentionally unchanged: status 1 is already
                // confirmed reception, status 2 is post-confirmation queued
                // payout. No `confirms`/`received_confirms` threshold is imposed:
                // the gateway's own status is the authority on confirmation, and
                // inventing a threshold would be guessing. Still UNVERIFIED live:
                // needs a sandbox IPN for a partial payment.
                let amount2 = params
                    .get("amount2")
                    .map(String::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing amount2"))?;
                let received_amount = params
                    .get("received_amount")
                    .map(String::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing received_amount"))?;
                if !decimal_str_gte(received_amount, amount2) {
                    return Err(AppError::business(
                        400,
                        400,
                        "CoinPayments received_amount short of amount2",
                    ));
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

/// Returns true iff non-negative decimal string `a >= b`, compared exactly
/// with arbitrary precision. Crypto amounts carry up to 8 decimals, which
/// `parse_major_to_cents` cannot represent, so this compares the integer
/// part (by length, then lexicographically) and the zero-padded fractional
/// part as strings. Anything unparsable returns false (fail closed).
fn decimal_str_gte(a: &str, b: &str) -> bool {
    fn split(s: &str) -> Option<(String, String)> {
        let t = s.trim().strip_prefix('+').unwrap_or(s.trim());
        if t.is_empty() || t.starts_with('-') {
            return None;
        }
        let (int, frac) = match t.split_once('.') {
            Some((i, f)) => (i, f),
            None => (t, ""),
        };
        if int.is_empty()
            || !int.bytes().all(|c| c.is_ascii_digit())
            || !frac.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        Some((int.trim_start_matches('0').to_string(), frac.to_string()))
    }
    let (Some((ai, af)), Some((bi, bf))) = (split(a), split(b)) else {
        return false;
    };
    if ai.len() != bi.len() {
        return ai.len() > bi.len();
    }
    if ai != bi {
        return ai > bi;
    }
    let width = af.len().max(bf.len());
    let mut ap = af;
    let mut bp = bf;
    while ap.len() < width {
        ap.push('0');
    }
    while bp.len() < width {
        bp.push('0');
    }
    ap >= bp
}
