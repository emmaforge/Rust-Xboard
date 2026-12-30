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

/// Coinbase Commerce payment gateway driver (`plugins-core/Coinbase/Plugin.php`).
#[derive(Clone)]
pub struct CoinbaseGateway {
    http: reqwest::Client,
    enforce_ssrf: bool,
}

impl CoinbaseGateway {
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

impl PaymentGateway for CoinbaseGateway {
    fn code(&self) -> &'static str {
        "Coinbase"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["coinbase"]
    }

    fn display_name(&self) -> &'static str {
        "Coinbase"
    }

    fn icon(&self) -> &'static str {
        "🪙"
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
                "coinbase_url".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "接口地址".to_string(),
                    placeholder: "https://api.commerce.coinbase.com/charges".to_string(),
                    description: "Coinbase Commerce API地址".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "coinbase_api_key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "API KEY".to_string(),
                    placeholder: String::new(),
                    description: "Coinbase Commerce API密钥".to_string(),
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
                    placeholder: "USD".to_string(),
                    description: "Coinbase Commerce 计价货币，默认 CNY；不支持的币种会建单失败"
                        .to_string(),
                    required: false,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "coinbase_webhook_key".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "WEBHOOK KEY".to_string(),
                    placeholder: String::new(),
                    description: "Webhook签名验证密钥".to_string(),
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
            let api_url = require_config_str(config, "coinbase_url")?;
            let api_key = require_config_str(config, "coinbase_api_key")?;
            let currency = config_str(config, "currency").unwrap_or("CNY");
            ensure_safe_outbound_url(api_url, false, self.enforce_ssrf).await?;

            let body = json!({
                "name": "订阅套餐",
                "description": format!("订单号 {}", ctx.trade_no),
                "pricing_type": "fixed_price",
                "local_price": {
                    "amount": format_cents_fixed_2(ctx.total_amount),
                    "currency": currency,
                },
                "metadata": {
                    "outTradeNo": ctx.trade_no
                }
            });

            let resp = self
                .http
                .post(api_url)
                .header("X-CC-Api-Key", api_key)
                .header("X-CC-Version", "2018-03-22")
                .json(&body)
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "Coinbase request failed"))?;
            // R-L8: post-connect peer check (see `reject_forbidden_peer_addr`).
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(resp.remote_addr())?;
            }

            let ret: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "Coinbase response error"))?;

            let hosted_url = ret
                .pointer("/data/hosted_url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "Coinbase error!"))?;

            Ok(PaymentPayResult {
                pay_type: 1,
                data: json!(hosted_url),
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
            let webhook_key = require_config_str(config, "coinbase_webhook_key")?;
            let expected_currency = config_str(config, "currency").unwrap_or("CNY");
            let payload = req.raw_body_str()?;
            let sig_header = req
                .header("x-cc-webhook-signature")
                .unwrap_or_default()
                .trim();

            let computed = hmac_sha256_hex(webhook_key.as_bytes(), payload.as_bytes())?;
            if !constant_time_eq_str(&sig_header.to_ascii_lowercase(), &computed) {
                return Err(AppError::business(
                    400,
                    400,
                    "HMAC signature does not match",
                ));
            }

            let json_param: Value = serde_json::from_str(payload)
                .map_err(|_| AppError::business(400, 400, "Invalid Coinbase webhook JSON"))?;

            // C3: Strictly accept ONLY terminal confirmed/resolved charge events!
            let event_type = json_param
                .pointer("/event/type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if event_type != "charge:confirmed" && event_type != "charge:resolved" {
                return Ok(NotifyOutcome::Ignored {
                    custom_result: "ignored".to_string(),
                });
            }

            let out_trade_no = json_param
                .pointer("/event/data/metadata/outTradeNo")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "Missing Coinbase outTradeNo"))?
                .to_string();

            // T4: confirmed+resolved are distinct events for the
            // SAME charge; callback identity must be the charge,
            // not the event, else resolved looks like a 2nd payment.
            let callback_no = json_param
                .pointer("/event/data/id")
                .or_else(|| json_param.pointer("/event/data/code"))
                .or_else(|| json_param.pointer("/event/id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "Missing Coinbase charge id"))?
                .to_string();

            // C2: Verify local pricing amount and currency from signed Coinbase event payload
            let amount_val = json_param
                .pointer("/event/data/pricing/local/amount")
                .or_else(|| json_param.pointer("/event/data/local_price/amount"))
                .ok_or_else(|| AppError::business(400, 400, "Missing Coinbase local amount"))?;
            let paid_amount_cents = parse_json_major_to_cents(amount_val)?;
            if paid_amount_cents <= 0 {
                return Err(AppError::business(400, 400, "Invalid Coinbase amount"));
            }

            // Round-5 U7: missing currency must not skip the
            // settlement currency comparison.
            let currency = Some(
                json_param
                    .pointer("/event/data/pricing/local/currency")
                    .or_else(|| json_param.pointer("/event/data/local_price/currency"))
                    .and_then(Value::as_str)
                    .map(|c| c.trim().to_ascii_uppercase())
                    .filter(|c| !c.is_empty())
                    .ok_or_else(|| AppError::business(400, 400, "Missing Coinbase currency"))?,
            );
            // F-AT-6 (AQ-L2 treatment): advisory only — the
            // settlement snapshot check governs. A hard 400 here
            // made a legitimate callback fail before settlement
            // when an admin changed `currency` mid-flight, with no
            // reconciliation row written.
            // AU-L3 (F-AT-3 treatment): the warn carries the order
            // + event identity, so it can be correlated with the
            // reconciliation row.
            if let Some(ref cur) = currency
                && !cur.eq_ignore_ascii_case(expected_currency)
            {
                tracing::warn!(
                    trade_no = out_trade_no.as_str(),
                    event_id = callback_no.as_str(),
                    callback_currency = cur.as_str(),
                    expected_currency = expected_currency,
                    "Coinbase event currency differs from live config; deferring to the settlement snapshot check"
                );
            }

            Ok(NotifyOutcome::Verified(VerifiedNotify {
                trade_no: out_trade_no,
                callback_no,
                paid_amount_cents,
                currency,
                user_id: None,
                custom_result: Some("success".to_string()),
            }))
        })
    }
}
