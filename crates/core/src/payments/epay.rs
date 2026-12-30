use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, config_string_or_int, encode_form_sorted,
    format_cents_trimmed, join_raw_sorted, md5_hex, parse_major_to_cents, require_config_str,
};
use crate::security::ensure_safe_outbound_url;

/// Rainbow EPay (易支付) payment gateway driver (`plugins-core/Epay/Plugin.php`).
#[derive(Debug, Default, Clone)]
pub struct EpayGateway {
    enforce_ssrf: bool,
}

/// EPay canonicalisation is raw `k=v&k=v` + secret (protocol-fixed, cannot
/// be changed without breaking gateway interop). That encoding is
/// ambiguous: a value containing `&`/`=` lets one signed string be
/// re-parsed as a different parameter set — the classic signing-oracle
/// attack where a checkout signature (steered via an injected
/// `return_url`/`notify_url`, e.g. Referer/Host injection in the PHP
/// original) is replayed as a forged `TRADE_SUCCESS` callback. Reject
/// `&`/`=` in every signed key/value on both sides so the canonical
/// string always parses back to exactly the parameter set that was
/// signed. Legitimate EPay values never need them: our `name` is the
/// numeric trade_no, `notify_url` carries no query string, the
/// `return_url` query is stripped before signing (see
/// `strip_url_query`), and gateway callback fields
/// (pid/trade_no/money/type/status) are plain tokens.
fn reject_canonical_injection<'a>(
    pairs: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> AppResult<()> {
    for (k, v) in pairs {
        if k.is_empty()
            || !k
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || v.contains('&')
            || v.contains('=')
        {
            return Err(AppError::business(422, 422, "verify error"));
        }
    }
    Ok(())
}

/// Drop any query string from a URL we are about to sign. The human
/// return link on an entry-path site is a hash route carrying
/// `?trade_no=...`, whose `=` would trip `reject_canonical_injection`
/// and make every EPay checkout fail. The trade number is not needed
/// for the return landing (the orders list is), and stripping is
/// strictly safer than relaxing the guard: what gets signed is
/// exactly the query-free URL the gateway redirects to. Handles both
/// a real query (`/orders?trade_no=1`) and a hash-route query
/// (`/#/orders?trade_no=1`); a fragment without a query is kept.
fn strip_url_query(url: &str) -> String {
    match url.split_once('?') {
        Some((head, _)) => head.to_string(),
        None => url.to_string(),
    }
}

impl EpayGateway {
    pub fn new() -> Self {
        Self {
            enforce_ssrf: false,
        }
    }

    pub fn with_ssrf(enforce_ssrf: bool) -> Self {
        Self { enforce_ssrf }
    }
}

impl PaymentGateway for EpayGateway {
    fn code(&self) -> &'static str {
        "EPay"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["epay"]
    }

    fn display_name(&self) -> &'static str {
        "易支付"
    }

    fn icon(&self) -> &'static str {
        "💳"
    }

    fn expected_currency(&self, _config: &Value) -> Option<String> {
        Some("CNY".to_string())
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "url".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "支付网关地址".to_string(),
                    placeholder: "https://pay.example.com".to_string(),
                    description: "请填写完整的支付网关地址，必须为 https 且不带 query/fragment"
                        .to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "pid".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "商户ID".to_string(),
                    placeholder: String::new(),
                    description: "请填写商户ID".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "通信密钥".to_string(),
                    placeholder: String::new(),
                    description: "请填写通信密钥".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "type".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "支付类型".to_string(),
                    placeholder: "alipay / wxpay / qqpay".to_string(),
                    description: "支付类型，如: alipay, wxpay, qqpay 等，可自定义".to_string(),
                    required: false,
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
            // Round-5 U2: strip query/fragment from a stored base
            // before appending /submit.php (save now rejects them).
            let gateway_owned = require_config_str(config, "url")?
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .to_string();
            let gateway_url = gateway_owned.trim_end_matches('/');
            let _ = ensure_safe_outbound_url(gateway_url, true, self.enforce_ssrf).await?;
            let pid = config_string_or_int(config, "pid").ok_or_else(|| {
                AppError::business(400, 400, "Missing required payment config: pid")
            })?;
            let secret = require_config_str(config, "key")?;

            let mut params = BTreeMap::new();
            params.insert("money".to_string(), format_cents_trimmed(ctx.total_amount));
            params.insert("name".to_string(), ctx.trade_no.clone());
            params.insert("notify_url".to_string(), ctx.notify_url.clone());
            params.insert("out_trade_no".to_string(), ctx.trade_no.clone());
            params.insert("pid".to_string(), pid);
            params.insert("return_url".to_string(), strip_url_query(&ctx.return_url));

            if let Some(pay_type) = config_str(config, "type") {
                params.insert("type".to_string(), pay_type.to_string());
            }

            // Signing-oracle guard: never sign an ambiguous canonical
            // string (see `reject_canonical_injection`).
            reject_canonical_injection(params.iter())?;
            let sign_payload = format!("{}{secret}", join_raw_sorted(&params));
            let sign = md5_hex(sign_payload.as_bytes());
            params.insert("sign".to_string(), sign);
            params.insert("sign_type".to_string(), "MD5".to_string());

            let redirect_url = format!("{gateway_url}/submit.php?{}", encode_form_sorted(&params));
            Ok(PaymentPayResult {
                pay_type: 1,
                data: json!(redirect_url),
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
            let secret = config_str(config, "key")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            let expected_pid = config_string_or_int(config, "pid")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;

            let mut params = req.merged_params();
            let Some(sign) = params.remove("sign").filter(|s| !s.trim().is_empty()) else {
                return Err(AppError::business(422, 422, "verify error"));
            };
            let sign_type = params.remove("sign_type");
            if let Some(st) = sign_type.as_deref()
                && st != "MD5"
            {
                return Err(AppError::business(422, 422, "verify error"));
            }

            let out_trade_no = params
                .get("out_trade_no")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?
                .to_string();
            let callback_no = params
                .get("trade_no")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?
                .to_string();

            if params.get("pid").map(String::as_str) != Some(expected_pid.as_str()) {
                return Err(AppError::business(422, 422, "verify error"));
            }
            if params.get("trade_status").map(String::as_str) != Some("TRADE_SUCCESS") {
                return Err(AppError::business(422, 422, "verify error"));
            }

            let money_str = params
                .get("money")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            let paid_amount_cents = parse_major_to_cents(money_str)
                .map_err(|_| AppError::business(422, 422, "verify error"))?;
            if paid_amount_cents <= 0 {
                return Err(AppError::business(422, 422, "verify error"));
            }

            reject_canonical_injection(params.iter())?;
            let sign_payload = format!("{}{secret}", join_raw_sorted(&params));
            let expected_sign = md5_hex(sign_payload.as_bytes());

            if !constant_time_eq_str(&expected_sign, &sign.to_ascii_lowercase()) {
                return Err(AppError::business(422, 422, "verify error"));
            }

            Ok(NotifyOutcome::Verified(VerifiedNotify {
                trade_no: out_trade_no,
                callback_no,
                paid_amount_cents,
                currency: Some("CNY".to_string()),
                user_id: None,
                custom_result: Some("success".to_string()),
            }))
        })
    }
}
