use std::collections::BTreeMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::{FixedOffset, Utc};
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey};
use rsa::pkcs8::{DecodePrivateKey, DecodePublicKey};
use rsa::sha2::Sha256;
use rsa::{PrivateKey, PublicKey};
use serde_json::{Value, json};

use crate::error::{AppError, AppResult};
use crate::payments::{
    BoxFuture, NotifyOutcome, NotifyRequest, PaymentContext, PaymentFormField, PaymentGateway,
    PaymentPayResult, VerifiedNotify, config_str, encode_form_sorted, format_cents_trimmed,
    join_raw_sorted, parse_major_to_cents, require_config_str,
};
use crate::security::{ensure_safe_outbound_url, reject_forbidden_peer_addr};

const DEFAULT_ALIPAY_GATEWAY: &str = "https://openapi.alipay.com/gateway.do";

/// Alipay Face-to-Face (支付宝当面付) payment gateway driver (`plugins-core/AlipayF2f`).
/// Strictly enforces RSA2 (RSASSA-PKCS1-v1_5 + SHA-256); legacy SHA-1 `RSA` is forbidden (`H7`).
#[derive(Clone)]
pub struct AlipayF2fGateway {
    http: reqwest::Client,
    enforce_ssrf: bool,
}

impl AlipayF2fGateway {
    pub fn new(http: reqwest::Client) -> Self {
        Self {
            http,
            enforce_ssrf: false,
        }
    }

    pub fn with_ssrf(http: reqwest::Client, enforce_ssrf: bool) -> Self {
        Self { http, enforce_ssrf }
    }

    /// Parses an RSA private key from either full PEM (PKCS#1 or PKCS#8) or raw single-line base64.
    pub fn parse_private_key(raw: &str) -> AppResult<PrivateKey> {
        let trimmed = raw.trim();
        if trimmed.contains("-----BEGIN") {
            if let Ok(key) = PrivateKey::from_pkcs8_pem(trimmed) {
                return Ok(key);
            }
            if let Ok(key) = PrivateKey::from_pkcs1_pem(trimmed) {
                return Ok(key);
            }
        }

        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let der = BASE64_STD.decode(&compact).map_err(|err| {
            AppError::business(400, 400, format!("Invalid Alipay private key: {err}"))
        })?;

        PrivateKey::from_pkcs1_der(&der)
            .or_else(|_| PrivateKey::from_pkcs8_der(&der))
            .map_err(|err| {
                AppError::business(400, 400, format!("Invalid Alipay private key: {err}"))
            })
    }

    /// Parses an Alipay RSA public key from either full PEM (SPKI or PKCS#1) or raw single-line base64.
    pub fn parse_public_key(raw: &str) -> AppResult<PublicKey> {
        let trimmed = raw.trim();
        if trimmed.contains("-----BEGIN") {
            if let Ok(key) = PublicKey::from_public_key_pem(trimmed) {
                return Ok(key);
            }
            if let Ok(key) = PublicKey::from_pkcs1_pem(trimmed) {
                return Ok(key);
            }
        }

        let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
        let der = BASE64_STD.decode(&compact).map_err(|err| {
            AppError::business(400, 400, format!("Invalid Alipay public key: {err}"))
        })?;

        PublicKey::from_public_key_der(&der)
            .or_else(|_| PublicKey::from_pkcs1_der(&der))
            .map_err(|err| {
                AppError::business(400, 400, format!("Invalid Alipay public key: {err}"))
            })
    }

    /// Signs `sign_data` strictly using RSA2 (SHA-256) and returns standard Base64 signature (`H7`).
    pub fn sign_rsa(
        private_key: &PrivateKey,
        sign_type: &str,
        sign_data: &str,
    ) -> AppResult<String> {
        if !sign_type.eq_ignore_ascii_case("RSA2") {
            return Err(AppError::business(
                400,
                400,
                "Unsupported Alipay sign_type: only RSA2 is allowed",
            ));
        }
        let sig_bytes = private_key
            .pkcs1v15_sign::<Sha256>(sign_data.as_bytes())
            .map_err(|_| AppError::business(400, 400, "RSA2 sign failed"))?;
        Ok(BASE64_STD.encode(sig_bytes))
    }

    /// Verifies a Base64 RSA2 (SHA-256) signature against `sign_data`; rejects SHA-1 `RSA` (`H7`).
    pub fn verify_rsa(
        public_key: &PublicKey,
        sign_type: &str,
        sign_data: &str,
        signature_b64: &str,
    ) -> bool {
        if !sign_type.eq_ignore_ascii_case("RSA2") {
            return false;
        }
        let Ok(sig_bytes) = BASE64_STD.decode(signature_b64.trim()) else {
            return false;
        };
        public_key
            .pkcs1v15_verify::<Sha256>(sign_data.as_bytes(), &sig_bytes)
            .is_ok()
    }
}

impl PaymentGateway for AlipayF2fGateway {
    fn code(&self) -> &'static str {
        "AlipayF2F"
    }

    fn aliases(&self) -> &'static [&'static str] {
        &["alipayf2f", "alipay_f2f"]
    }

    fn display_name(&self) -> &'static str {
        "支付宝当面付"
    }

    fn icon(&self) -> &'static str {
        "💙"
    }

    fn expected_currency(&self, _config: &Value) -> Option<String> {
        Some("CNY".to_string())
    }

    fn config_form(&self) -> BTreeMap<String, PaymentFormField> {
        BTreeMap::from([
            (
                "app_id".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "支付宝APPID".to_string(),
                    placeholder: String::new(),
                    description: "支付宝开放平台应用的APPID".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "private_key".to_string(),
                PaymentFormField {
                    field_type: "text".to_string(),
                    label: "支付宝私钥".to_string(),
                    placeholder: String::new(),
                    description: "应用私钥，用于签名".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "public_key".to_string(),
                PaymentFormField {
                    field_type: "text".to_string(),
                    label: "支付宝公钥".to_string(),
                    placeholder: String::new(),
                    description: "支付宝公钥，用于验签".to_string(),
                    required: true,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "gateway_url".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "网关地址（可选）".to_string(),
                    placeholder: "https://openapi.alipay.com/gateway.do".to_string(),
                    description: "留空用官方网关；自定义须为 https 地址".to_string(),
                    required: false,
                    value: None,
                    options: Vec::new(),
                },
            ),
            (
                "product_name".to_string(),
                PaymentFormField {
                    field_type: "string".to_string(),
                    label: "自定义商品名称".to_string(),
                    placeholder: String::new(),
                    description: "将会体现在支付宝账单中".to_string(),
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
            let app_id = require_config_str(config, "app_id")?;
            let private_key_str = require_config_str(config, "private_key")?;
            let private_key = Self::parse_private_key(private_key_str)?;

            let subject = config_str(config, "product_name")
                .map(str::to_string)
                .unwrap_or_else(|| format!("{} - 订阅", ctx.app_name));

            let biz_content = json!({
                "subject": subject,
                "out_trade_no": ctx.trade_no,
                "total_amount": format_cents_trimmed(ctx.total_amount),
            })
            .to_string();

            // Alipay expects China Standard Time (UTC+8) formatted as `YYYY-MM-DD HH:MM:SS`
            let cst = FixedOffset::east_opt(8 * 3600)
                .unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
            let timestamp = Utc::now()
                .with_timezone(&cst)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string();

            let mut params = BTreeMap::new();
            params.insert("_input_charset".to_string(), "UTF-8".to_string());
            params.insert("app_id".to_string(), app_id.to_string());
            params.insert("biz_content".to_string(), biz_content);
            params.insert("charset".to_string(), "UTF-8".to_string());
            params.insert("method".to_string(), "alipay.trade.precreate".to_string());
            params.insert("notify_url".to_string(), ctx.notify_url.clone());
            params.insert("sign_type".to_string(), "RSA2".to_string());
            params.insert("timestamp".to_string(), timestamp);
            params.insert("version".to_string(), "1.0".to_string());

            let sign_data = join_raw_sorted(&params);
            let sign = Self::sign_rsa(&private_key, "RSA2", &sign_data)?;
            params.insert("sign".to_string(), sign);

            let gateway_url = config_str(config, "gateway_url").unwrap_or(DEFAULT_ALIPAY_GATEWAY);
            ensure_safe_outbound_url(gateway_url, false, self.enforce_ssrf).await?;
            let request_url = if gateway_url.contains('?') {
                format!("{gateway_url}&{}", encode_form_sorted(&params))
            } else {
                format!("{gateway_url}?{}", encode_form_sorted(&params))
            };
            let resp = self
                .http
                .get(request_url)
                .send()
                .await
                .map_err(|_| AppError::business(400, 400, "从支付宝请求失败"))?;
            // R-L8: post-connect peer check (see `reject_forbidden_peer_addr`).
            if self.enforce_ssrf {
                reject_forbidden_peer_addr(resp.remote_addr())?;
            }

            let body: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(400, 400, "解析支付宝响应失败"))?;

            let inner = body
                .get("alipay_trade_precreate_response")
                .ok_or_else(|| AppError::business(400, 400, "从支付宝请求失败"))?;

            if inner.get("msg").and_then(Value::as_str) != Some("Success") {
                // R1/P0-17: gateway sub_msg is external verbatim text naming
                // the driver — log it server-side only (same rule as mgate
                // R-L4), never return it to the checkout caller.
                let sub_msg = inner
                    .get("sub_msg")
                    .or_else(|| inner.get("msg"))
                    .and_then(Value::as_str)
                    .unwrap_or("支付宝网关返回错误");
                tracing::warn!(gateway_error = %sub_msg, "AlipayF2f pay() gateway error");
                return Err(AppError::business(400, 400, "支付暂时不可用，请稍后重试"));
            }

            let qr_code = inner
                .get("qr_code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| AppError::business(400, 400, "获取付款二维码失败"))?;

            Ok(PaymentPayResult {
                pay_type: 0,
                data: json!(qr_code),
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
            let public_key_str = config_str(config, "public_key")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))?;
            let public_key = Self::parse_public_key(public_key_str)
                .map_err(|_| AppError::business(422, 422, "verify error"))?;

            let mut params = req.merged_params();
            if params.get("trade_status").map(String::as_str) != Some("TRADE_SUCCESS") {
                return Err(AppError::business(422, 422, "verify error"));
            }

            let Some(sign) = params.remove("sign").filter(|s| !s.trim().is_empty()) else {
                return Err(AppError::business(422, 422, "verify error"));
            };
            let sign_type = params
                .remove("sign_type")
                .unwrap_or_else(|| "RSA2".to_string());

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

            let sign_data = join_raw_sorted(&params);
            if !Self::verify_rsa(&public_key, &sign_type, &sign_data, &sign) {
                return Err(AppError::business(422, 422, "verify error"));
            }

            let paid_amount_cents = params
                .get("total_amount")
                .ok_or_else(|| AppError::business(422, 422, "verify error"))
                .and_then(|s| parse_major_to_cents(s))
                .map_err(|_| AppError::business(422, 422, "verify error"))?;
            if paid_amount_cents <= 0 {
                return Err(AppError::business(422, 422, "verify error"));
            }

            // Round-5 U7: app_id is required in config and must be
            // present + matching in the callback (missing no longer
            // passes), and canonical injection is rejected like EPay.
            if params
                .iter()
                .any(|(k, v)| k.contains('&') || k.contains('=') || v.contains('&'))
            {
                return Err(AppError::business(422, 422, "verify error"));
            }
            match (config_str(config, "app_id"), params.get("app_id")) {
                (Some(cfg), Some(cb)) if cb.trim() == cfg => {}
                _ => return Err(AppError::business(422, 422, "verify error")),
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
