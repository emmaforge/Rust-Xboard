use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, format_cents_fixed_2, hmac_sha256_hex,
    parse_json_major_to_cents, require_config_str,
};
use crate::security::{ensure_safe_outbound_url, reject_forbidden_peer_addr};

/// Percent-encodes one URL path segment (RFC 3986 unreserved set kept
/// verbatim, everything else `%XX`). `store_id` is admin-configured text;
/// without encoding a `/` in it rewrites the invoice-lookup path on the
/// same host (audit pass 1 L11).
pub fn encode_path_segment(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

pub const PAID_OVER: &str = "btcpay_paid_over";
pub const PAID_PARTIAL: &str = "btcpay_paid_partial";

/// BTCPay Server payment gateway driver (`plugins-core/Btcpay/Plugin.php`).
#[derive(Clone)]
pub struct BtcpayGateway {
    http: reqwest::Client,
    enforce_ssrf: bool,
}

impl BtcpayGateway {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            enforce_ssrf: false,
        }
    }

    pub fn with_ssrf(http: reqwest::Client, enforce_ssrf: bool) -> Self {
        Self { http, enforce_ssrf }
    }
}

impl PaymentGateway for BtcpayGateway {
    fn code(&self) -> &'static str {
        "BTCPay"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["btcpay"]
    }

    fn display_name(&self) -> &'static str {
        "BTCPay"
    }

    fn icon(&self) -> &'static str {
        "₿"
    }

    fn expected_currency(&self, config: &Value) -> Option<String> {
        Some(
            config_str(config, "currency")
                .unwrap_or("CNY")
                .to_ascii_uppercase(),
        )
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "btcpay_url".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "API接口所在网址".to_string(),
                    placeholder: "https://your-btcpay.com/".to_string(),
                    description: "包含最后的斜杠，例如：https://your-btcpay.com/".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "btcpay_storeId".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "Store ID".to_string(),
                    placeholder: String::new(),
                    description: "BTCPay商店标识符".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "btcpay_api_key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "API KEY".to_string(),
                    placeholder: String::new(),
                    description: "个人设置中的API KEY(非商店设置中的)".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "currency".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "结算货币".to_string(),
                    placeholder: "CNY".to_string(),
                    description: "BTCPay 商店结算货币，默认 CNY；须与商店币种一致".to_string(),
                    required: false,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "btcpay_webhook_key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "WEBHOOK KEY".to_string(),
                    placeholder: String::new(),
                    description: "Webhook通知密钥".to_string(),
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
            let base_url = require_config_str(config, "btcpay_url")?.trim_end_matches('/');
            let store_id = require_config_str(config, "btcpay_storeId")?;
            let api_key = require_config_str(config, "btcpay_api_key")?;
            let currency = config_str(config, "currency").unwrap_or("CNY");
            ensure_safe_outbound_url(base_url, false, self.enforce_ssrf).await?;

            let body = json!({
                "jsonResponse": true,
                "amount": format_cents_fixed_2(ctx.total_amount),
                "currency": currency,
                "metadata": {
                    "orderId": ctx.trade_no
                }
            });

            let url = format!(
                "{base_url}/api/v1/stores/{}/invoices",
                encode_path_segment(store_id)
            );
            let resp = self
                .http
                .post(&url)
                .header("Authorization", format!("token {api_key}"))
                .json(&body)
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "BTCPay request failed"))?;
            // R-L8: post-connect peer check (see `reject_forbidden_peer_addr`).
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(resp.remote_addr())?;
            }

            let ret: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "BTCPay response error"))?;

            let checkout_link = ret
                .get("checkoutLink")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "BTCPay error!"))?;

            Ok(PaymentPayResult {
                pay_type: 1,
                data: json!(checkout_link),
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
            let webhook_key = require_config_str(config, "btcpay_webhook_key")?;
            let base_url = require_config_str(config, "btcpay_url")?.trim_end_matches('/');
            let store_id = require_config_str(config, "btcpay_storeId")?;
            let api_key = require_config_str(config, "btcpay_api_key")?;
            let expected_currency = config_str(config, "currency").unwrap_or("CNY");

            let payload = req.raw_body_str()?;
            let sig_header = req.header("btcpay-sig").unwrap_or_default().trim();
            let computed = format!(
                "sha256={}",
                hmac_sha256_hex(webhook_key.as_bytes(), payload.as_bytes())?
            );

            if !constant_time_eq_str(&sig_header.to_ascii_lowercase(), &computed) {
                return Err(AppError::business(
                    400,
                    400,
                    "HMAC signature does not match",
                ));
            }

            let json_param: Value = serde_json::from_str(payload)
                .map_err(|_| AppError::business(400, 400, "Invalid BTCPay webhook JSON"))?;

            // C4: Only accept terminal `InvoiceSettled` webhook events!
            let event_type = json_param
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if event_type != "InvoiceSettled" {
                return Ok(NotifyOutcome::Ignored {
                    custom_result: "ignored".to_string(),
                });
            }

            let invoice_id = json_param
                .get("invoiceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "Missing invoiceId"))?
                .to_string();
            if !invoice_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(AppError::business(400, 400, "Invalid invoiceId"));
            }

            ensure_safe_outbound_url(base_url, false, self.enforce_ssrf).await?;
            let detail_url = format!(
                "{base_url}/api/v1/stores/{}/invoices/{invoice_id}",
                encode_path_segment(store_id)
            );
            // L09: per-request 10s timeout for the webhook invoice
            // re-check (vs the shared client's 30s): a slow BTCPay
            // must not hold the webhook handler; BTCPay retries the
            // webhook and settlement is idempotent.
            let detail_resp = self
                .http
                .get(&detail_url)
                .timeout(std::time::Duration::from_secs(10))
                .header("Authorization", format!("token {api_key}"))
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "BTCPay invoice fetch failed"))?;
            // R-L3: check the HTTP status BEFORE parsing JSON — a 500 (or
            // any non-2xx) carrying a JSON body that happens to contain a
            // Settled status must never be trusted as a settled invoice.
            if !detail_resp.status().is_success() {
                return Err(AppError::business(400, 400, "BTCPay invoice fetch failed"));
            }
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(detail_resp.remote_addr())?;
            }

            let detail: Value = detail_resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "BTCPay invoice parse error"))?;

            // C4: Strictly require `status == "Settled"` (never accept New / Processing / Expired / Invalid)!
            let status = detail
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !status.eq_ignore_ascii_case("Settled") {
                return Err(AppError::business(
                    400,
                    400,
                    "BTCPay invoice is not settled",
                ));
            }

            // C2: Verify settled invoice amount and currency
            let amount_val = detail
                .get("amount")
                .ok_or_else(|| AppError::business(400, 400, "BTCPay invoice missing amount"))?;
            let paid_amount_cents = parse_json_major_to_cents(amount_val)?;
            if paid_amount_cents <= 0 {
                return Err(AppError::business(
                    400,
                    400,
                    "BTCPay invoice amount invalid",
                ));
            }

            let currency = Some(
                detail
                    .get("currency")
                    .and_then(Value::as_str)
                    .map(|c| c.trim().to_ascii_uppercase())
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| {
                        AppError::business(400, 400, "BTCPay invoice missing currency")
                    })?,
            );

            let out_trade_no = detail
                .pointer("/metadata/orderId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "BTCPay invoice missing orderId"))?
                .to_string();

            // F-AT-6 (AQ-L2 treatment): advisory only — the
            // settlement snapshot check governs. A hard 400 here
            // made a legitimate callback fail before settlement
            // when an admin changed `currency` mid-flight, with no
            // reconciliation row written.
            // AU-L3 (F-AT-3 treatment): the warn runs after the
            // order/invoice identity is known and carries it, so it
            // can be correlated with the reconciliation row.
            if let Some(ref cur) = currency
                && !cur.eq_ignore_ascii_case(expected_currency)
            {
                tracing::warn!(
                    invoice_id = invoice_id.as_str(),
                    trade_no = out_trade_no.as_str(),
                    callback_currency = cur.as_str(),
                    expected_currency = expected_currency,
                    "BTCPay invoice currency differs from live config; deferring to the settlement snapshot check"
                );
            }

            // Invoice amount is the quote. For an explicit discrepancy the
            // re-fetched invoice supplies a direction but no fiat receipt.
            let additional = detail
                .get("additionalStatus")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            if let Some(reason) = [("PaidOver", PAID_OVER), ("PaidPartial", PAID_PARTIAL)]
                .into_iter()
                .find_map(|(status, reason)| {
                    additional.eq_ignore_ascii_case(status).then_some(reason)
                })
            {
                return Ok(NotifyOutcome::Reconciliation {
                    reason: reason.into(),
                    trade_no: Some(out_trade_no),
                    callback_no: invoice_id,
                    amount_cents: 0,
                    currency,
                    custom_result: "success".into(),
                });
            }
            Ok(NotifyOutcome::Verified(VerifiedNotify {
                trade_no: out_trade_no,
                callback_no: invoice_id,
                paid_amount_cents,
                currency,
                user_id: None,
                custom_result: Some("success".to_string()),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_path_segment_keeps_unreserved_and_escapes_slash() {
        assert_eq!(encode_path_segment("store-1_ABC.~"), "store-1_ABC.~");
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
        assert_eq!(encode_path_segment("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(encode_path_segment(""), "");
    }
}
