use std::collections::BTreeMap;

use serde_json::{Value, json};

use tracing::warn;

use crate::crypto::constant_time_eq_str;
use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, encode_form_sorted, md5_hex,
    parse_major_to_cents, require_config_str,
};
use crate::security::{ensure_safe_outbound_url, reject_forbidden_peer_addr};

/// MGate payment gateway driver (`plugins-core/Mgate/Plugin.php`).
#[derive(Clone)]
pub struct MgateGateway {
    http: reqwest::Client,
    enforce_ssrf: bool,
}

impl MgateGateway {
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

impl PaymentGateway for MgateGateway {
    fn code(&self) -> &'static str {
        "MGate"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["mgate"]
    }

    fn display_name(&self) -> &'static str {
        "MGate"
    }

    fn icon(&self) -> &'static str {
        "🏛️"
    }

    /// Audit pass 3 P-2: MGate defaults to CNY like every other gateway.
    /// An unconfigured `mgate_source_currency` used to leave the checkout
    /// currency snapshot NULL *and* skip the callback currency check
    /// *and* skip the settlement check — three layers all open at once.
    fn expected_currency(&self, config: &Value) -> Option<String> {
        Some(
            config_str(config, "mgate_source_currency")
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_else(|| "CNY".to_string()),
        )
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "mgate_url".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "API地址".to_string(),
                    placeholder: "https://mgate.example.com".to_string(),
                    description: "MGate支付网关API地址".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "mgate_app_id".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "APP ID".to_string(),
                    placeholder: String::new(),
                    description: "MGate应用标识符".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "mgate_app_secret".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "App Secret".to_string(),
                    placeholder: String::new(),
                    description: "MGate应用密钥".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "mgate_source_currency".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "源货币".to_string(),
                    placeholder: "CNY".to_string(),
                    description: "默认CNY，源货币类型".to_string(),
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
            // Round-5 U2: same base-URL hygiene as EPay.
            let api_base_owned = require_config_str(config, "mgate_url")?
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .to_string();
            let api_base = api_base_owned.trim_end_matches('/');
            let app_id = require_config_str(config, "mgate_app_id")?;
            let app_secret = require_config_str(config, "mgate_app_secret")?;
            ensure_safe_outbound_url(api_base, false, self.enforce_ssrf).await?;

            let mut params = BTreeMap::new();
            params.insert("app_id".to_string(), app_id.to_string());
            params.insert("notify_url".to_string(), ctx.notify_url.clone());
            params.insert("out_trade_no".to_string(), ctx.trade_no.clone());
            params.insert("return_url".to_string(), ctx.return_url.clone());
            params.insert("total_amount".to_string(), ctx.total_amount.to_string());
            // P-2: always declare the source currency (CNY default, see
            // `expected_currency`); the callback must echo it back.
            let currency = config_str(config, "mgate_source_currency")
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_else(|| "CNY".to_string());
            params.insert("source_currency".to_string(), currency);

            let sign_payload = format!("{}{app_secret}", encode_form_sorted(&params));
            let sign = md5_hex(sign_payload.as_bytes());
            params.insert("sign".to_string(), sign);

            let resp = self
                .http
                .post(format!("{api_base}/v1/gateway/fetch"))
                .header("User-Agent", "MGate")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(encode_form_sorted(&params))
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "网络异常"))?;
            // R-L8: post-connect peer check (see `reject_forbidden_peer_addr`).
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(resp.remote_addr())?;
            }

            let status = resp.status();
            let result: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "网络异常"))?;

            if !status.is_success() {
                // R-L4: gateway error text is NEVER returned verbatim to the
                // checkout caller (C-L4 residual) — it leaks gateway
                // internals. The verbatim text goes to the server-side log
                // only; the caller gets one generic message.
                if let Some(first_err) = result
                    .get("errors")
                    .and_then(Value::as_object)
                    .and_then(|obj| obj.values().next())
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                {
                    warn!(gateway_error = %first_err, status = %status, "MGate pay() gateway error");
                } else if let Some(msg) = result.get("message").and_then(Value::as_str) {
                    warn!(gateway_error = %msg, status = %status, "MGate pay() gateway error");
                } else {
                    warn!(status = %status, "MGate pay() gateway error (no detail)");
                }
                return Err(AppError::business(400, 400, "支付网关请求失败"));
            }

            let has_trade_no = result
                .pointer("/data/trade_no")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            let pay_url = result
                .pointer("/data/pay_url")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());

            match (has_trade_no, pay_url) {
                (true, Some(url)) => Ok(PaymentPayResult {
                    pay_type: 1,
                    data: json!(url),
                    payable_cents: None,
                }),
                _ => Err(AppError::business(400, 400, "接口请求失败")),
            }
        })
    }

    fn verify_notify<'a>(
        &'a self,
        req: &'a NotifyRequest,
        config: &'a Value,
    ) -> BoxFuture<'a, AppResult<NotifyOutcome>> {
        Box::pin(async move {
            let secret = config_str(config, "mgate_app_secret")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;

            let mut params = req.merged_params();
            let Some(sign) = params.remove("sign").filter(|s| !s.trim().is_empty()) else {
                return Err(AppError::business(422, 422, "verify error"));
            };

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

            let sign_payload = format!("{}{secret}", encode_form_sorted(&params));
            let expected_sign = md5_hex(sign_payload.as_bytes());
            if !constant_time_eq_str(&expected_sign, &sign.to_ascii_lowercase()) {
                return Err(AppError::business(422, 422, "verify error"));
            }

            // F-06: a valid MD5 alone must NOT settle an order. Require a terminal
            // success status and FAIL CLOSED on any missing/unknown status value.
            //
            // UNVERIFIED (needs a real MGate sandbox callback, operator-led): neither
            // the callback's status field name nor its success vocabulary is
            // documented anywhere public, and upstream (`plugins-core/Mgate/Plugin.php`)
            // reads no status field at all. The field names/values accepted here are
            // inferred from the Alipay-style conventions this driver already mirrors
            // (`out_trade_no`/`trade_no`, MD5 over sorted form) and from EPay in this
            // repo (`trade_status == "TRADE_SUCCESS"`). If the real callback carries
            // no status field, every callback is rejected (fail-closed: MGate
            // checkout is dead, never over-settled) until the allowlist below is
            // corrected from an observed callback.
            match mgate_terminal_status(&params) {
                MgateStatus::Success => {}
                MgateStatus::NonSuccess => {
                    return Ok(NotifyOutcome::Ignored {
                        custom_result: "success".to_string(),
                    });
                }
                MgateStatus::MissingOrUnknown => {
                    return Err(AppError::business(422, 422, "verify error"));
                }
            }

            // B-L-15: `total_amount` units are unproven from code. `pay()` sends
            // integer cents, so a plain integer is read as cents; a decimal string
            // ("19.90") is read as major units. A major-unit integer ("19") would
            // be misread as 19 cents and fail the settlement amount check
            // (fail-closed, never over-settled). Confirm units from a real callback.
            let total_amount_raw = params
                .get("total_amount")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            let paid_amount_cents = parse_mgate_total_amount(total_amount_raw)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;

            // P-2: the callback MUST declare its currency, and it must
            // match the configured (or default-CNY) source currency. A
            // missing `source_currency` is rejected outright: without it a
            // bare number cannot be told apart across currencies (¥1990 vs
            // $19.90). NOTE: if a real MGate callback turns out never to
            // carry this field, MGate settlement will reject everything
            // until the field is confirmed from a real sandbox callback
            // (G1) — that is the fail-closed trade-off, recorded as a
            // residual risk.
            let expected_cur = config_str(config, "mgate_source_currency")
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_else(|| "CNY".to_string());
            let currency = params
                .get("source_currency")
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| !c.is_empty())
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            if !currency.eq_ignore_ascii_case(&expected_cur) {
                return Err(AppError::business(422, 422, "verify error"));
            }
            let currency = Some(currency);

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

/// Outcome of the F-06 terminal-status check on an MGate callback.
enum MgateStatus {
    /// A recognised terminal-success value: the payment may settle.
    Success,
    /// A recognised non-success value (pending / failed / refunded / closed):
    /// signature is valid but the payment must not settle. The caller acks
    /// the gateway so it stops retrying; a later success callback, if any,
    /// settles the order.
    NonSuccess,
    /// No status field at all, or a value outside the known vocabulary:
    /// fail closed (reject the callback). The allowlist must be corrected
    /// from a real MGate sandbox callback before MGate can be called verified.
    MissingOrUnknown,
}

/// Candidate callback status field names, in priority order. `trade_status`
/// is the Alipay/EPay convention this driver already mirrors; the rest are
/// defensive fallbacks for aggregators that name the field differently.
const MGATE_STATUS_FIELDS: [&str; 5] = [
    "trade_status",
    "pay_status",
    "status",
    "order_status",
    "trade_state",
];

/// Terminal-success status values (matched case-insensitively, trimmed).
/// Deliberately excludes bare numerics (`"0"`/`"1"`): their meaning varies
/// across aggregators, so accepting them would be guessing.
const MGATE_SUCCESS_STATUSES: [&str; 10] = [
    "TRADE_SUCCESS",
    "TRADE_FINISHED",
    "SUCCESS",
    "PAY_SUCCESS",
    "PAID",
    "COMPLETED",
    "COMPLETE",
    "SETTLED",
    "APPROVED",
    "SUCCEEDED",
];

/// Non-terminal / terminal-failure values that are recognised as "do not
/// settle" rather than "unknown". Anything outside both lists is unknown.
const MGATE_NON_SUCCESS_STATUSES: [&str; 10] = [
    "WAIT_BUYER_PAY",
    "WAIT_PAY",
    "PENDING",
    "PROCESSING",
    "TRADE_CLOSED",
    "CLOSED",
    "FAILED",
    "FAIL",
    "REFUNDED",
    "REFUND",
];

fn mgate_terminal_status(params: &BTreeMap<String, String>) -> MgateStatus {
    let Some(raw) = MGATE_STATUS_FIELDS
        .iter()
        .find_map(|field| params.get(*field))
    else {
        return MgateStatus::MissingOrUnknown;
    };
    let value = raw.trim().to_ascii_uppercase();
    if value.is_empty() {
        return MgateStatus::MissingOrUnknown;
    }
    if MGATE_SUCCESS_STATUSES.contains(&value.as_str()) {
        MgateStatus::Success
    } else if MGATE_NON_SUCCESS_STATUSES.contains(&value.as_str()) {
        MgateStatus::NonSuccess
    } else {
        MgateStatus::MissingOrUnknown
    }
}

/// Parses the MGate callback `total_amount` (B-L-15). A plain integer is read
/// as cents, matching what `pay()` sends; a decimal string is read as major
/// units (`"19.90"` -> 1990 cents) via exact integer arithmetic.
fn parse_mgate_total_amount(raw: &str) -> AppResult<i64> {
    let trimmed = raw.trim();
    if trimmed.contains('.') {
        parse_major_to_cents(trimmed).map_err(|_| AppError::business(422, 422, "verify error"))
    } else {
        trimmed
            .parse::<i64>()
            .map_err(|_| AppError::business(422, 422, "verify error"))
    }
}
