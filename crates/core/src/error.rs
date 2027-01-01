use thiserror::Error;

pub type AppResult<T> = Result<T, AppError>;

/// Unified domain & infrastructure error type across Xboard crates.
/// Aligns with legacy `App\Helpers\ResponseEnum` and `App\Exceptions\ApiException`.
#[derive(Debug, Error)]
pub enum AppError {
    /// Request payload or query validation failure (HTTP 422)
    #[error("{message}")]
    Validation {
        message: String,
        errors: Option<serde_json::Value>,
    },

    /// Missing or invalid credentials / expired token (HTTP 401)
    #[error("{0}")]
    Unauthorized(String),

    /// Insufficient privileges, banned user, or disabled machine (HTTP 403)
    #[error("{0}")]
    Forbidden(String),

    /// Requested entity does not exist (HTTP 404)
    #[error("{0}")]
    NotFound(String),

    /// Rate limit exceeded (HTTP 429)
    #[error("{0}")]
    TooManyRequests(String),

    /// Explicit business rule rejection (aligns with `ApiException`)
    #[error("{message}")]
    Business {
        http_status: u16,
        code: u32,
        message: String,
    },

    /// PostgreSQL / SQLx error (logged internally, sanitized 500 response externally)
    #[error("数据库服务异常")]
    Database(#[from] sqlx::Error),

    /// Redis error (logged internally, sanitized 500 response externally)
    #[error("缓存服务异常")]
    Redis(#[from] redis::RedisError),

    /// Unexpected internal error (HTTP 500)
    #[error("服务器内部错误")]
    Internal(#[from] anyhow::Error),
}

impl AppError {
    pub fn validation(message: impl Into<String>) -> Self {
        Self::Validation {
            message: message.into(),
            errors: None,
        }
    }

    pub fn validation_with_details(message: impl Into<String>, errors: serde_json::Value) -> Self {
        Self::Validation {
            message: message.into(),
            errors: Some(errors),
        }
    }

    pub fn business(http_status: u16, code: u32, message: impl Into<String>) -> Self {
        Self::Business {
            http_status,
            code,
            message: message.into(),
        }
    }

    /// Maps the error variant to its HTTP status code.
    pub fn http_status_code(&self) -> u16 {
        match self {
            Self::Validation { .. } => 422,
            Self::Unauthorized(_) => 401,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::TooManyRequests(_) => 429,
            Self::Business { http_status, .. } => *http_status,
            Self::Database(_) | Self::Redis(_) | Self::Internal(_) => 500,
        }
    }

    /// Full underlying error detail for **server-side logs only**.
    ///
    /// Walks the error source chain and appends each distinct underlying
    /// message after the sanitized display string, e.g.
    /// `数据库服务异常: column "claimed_at" does not exist`.
    /// The `Display` impl deliberately sanitizes storage errors (a bare
    /// "数据库服务异常" is all a job-run record or an API client ever
    /// sees); without this, the next database failure is undiagnosable
    /// from the logs, as happened with the 2026-12-09 chat-cleanup
    /// failures. NEVER send this string to API clients or render it in
    /// the UI — it may contain database internals.
    pub fn log_detail(&self) -> String {
        use std::error::Error as _;
        let mut detail = self.to_string();
        let mut source = self.source();
        while let Some(err) = source {
            let msg = err.to_string();
            if !msg.is_empty() && !detail.contains(msg.as_str()) {
                detail.push_str(": ");
                detail.push_str(&msg);
            }
            source = err.source();
        }
        detail
    }

    /// Public user-facing message (sanitizes internal storage errors).
    pub fn client_message(&self) -> &str {
        match self {
            Self::Validation { message, .. } => message,
            Self::Unauthorized(msg) => msg,
            Self::Forbidden(msg) => msg,
            Self::NotFound(msg) => msg,
            Self::TooManyRequests(msg) => msg,
            Self::Business { message, .. } => message,
            Self::Database(_) | Self::Redis(_) | Self::Internal(_) => "服务器错误",
        }
    }

    /// User/guest-facing message (M01): internal details (payment module
    /// names, config keys, app_url, bot tokens, admin/settings wording…)
    /// are fuzzed to a vague prompt; the full text stays in server logs
    /// and on the admin audience (`client_message`).
    pub fn public_message(&self) -> String {
        fuzz_public_message(self.client_message())
    }

    /// Stable machine-readable code exposed in the API envelope so
    /// clients can distinguish e.g. an expired session (403000) from an
    /// IP ban (403001) or a disabled feature (403003) without matching
    /// on message text.
    pub fn code(&self) -> u32 {
        match self {
            Self::Validation { .. } => 422000,
            Self::Unauthorized(_) => 401000,
            Self::Forbidden(_) => 403000,
            Self::NotFound(_) => 404000,
            Self::TooManyRequests(_) => 429000,
            Self::Business { code, .. } => *code,
            Self::Database(_) | Self::Redis(_) | Self::Internal(_) => 500000,
        }
    }

    pub fn validation_errors(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Validation { errors, .. } => errors.as_ref(),
            _ => None,
        }
    }
}

/// Payment-module / gateway names that must never reach user prompts.
const PAYMENT_MARKERS: &[&str] = &[
    "stripe",
    "alipay",
    "epay",
    "btcpay",
    "coinbase",
    "coinpayments",
    "mgate",
    "paypal",
    "wechatpay",
    "payment config",
    "支付模块",
    "支付配置",
    "支付渠道配置",
    // R1/P0-17: Chinese driver/gateway names leaked past the English-only
    // marker list (alipay_f2f / mgate / TG QR errors reached user toasts).
    "支付宝",
    "微信支付",
    "支付网关",
    "支付二维码",
    "支付平台",
    "网关",
    "gateway",
    "易支付",
    "当面付",
];
/// Internal-detail markers fuzzed for user/guest audiences (M01 red line:
/// no payment module names, config keys, entry paths, admin internals).
const INTERNAL_MARKERS: &[&str] = &[
    "not configured",
    "未配置",
    "尚未配置",
    "app_url",
    "bot token",
    "telegram bot",
    "private key",
    "secret",
    "webhook",
    "trusted_proxies",
    "请联系管理员",
    "联系管理员",
    "管理员设置",
    "admin ->",
    "admin→",
    "settings 页面",
    "后台设置",
    "hmac",
    "database",
    "sqlx",
    "redis",
    "/api/v1/",
    "/api/v2/",
    "secure_path",
    "server_token",
    "配置键",
    "环境变量",
    "env var",
];

fn contains_snake_case_key(msg: &str) -> bool {
    // A bare `some_config_key` token is an internal setting name.
    msg.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|tok| {
            tok.len() >= 5
                && tok.contains('_')
                && tok
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && tok.bytes().next().is_some_and(|b| b.is_ascii_lowercase())
        })
}

/// Fuzz one message for user/guest audiences; safe business messages pass
/// through unchanged (they double as i18n keys on the user frontend).
pub fn fuzz_public_message(msg: &str) -> String {
    let lower = msg.to_ascii_lowercase();
    if PAYMENT_MARKERS.iter().any(|m| lower.contains(m)) {
        return "支付暂时不可用，请稍后重试".to_string();
    }
    if INTERNAL_MARKERS
        .iter()
        .any(|m| lower.contains(&m.to_ascii_lowercase()))
        || contains_snake_case_key(msg)
        || lower.contains("http://")
        || lower.contains("https://")
    {
        return "服务暂时不可用，请稍后重试".to_string();
    }
    msg.to_string()
}

/// Recursively fuzz string values in a validation-errors payload.
pub fn fuzz_validation_errors(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(fuzz_public_message(s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(fuzz_validation_errors).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), fuzz_validation_errors(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_detail_exposes_sqlx_cause_while_display_stays_sanitized() {
        let err = AppError::Database(sqlx::Error::RowNotFound);
        // What the job-run log and the API client see: sanitized only.
        assert_eq!(err.to_string(), "数据库服务异常");
        assert_eq!(err.client_message(), "服务器错误");
        // What the server log gets: sanitized display + underlying cause.
        assert_eq!(
            err.log_detail(),
            "数据库服务异常: no rows returned by a query that expected to return at least one row"
        );
    }

    #[test]
    fn log_detail_walks_the_error_chain() {
        let err = AppError::Internal(
            anyhow::anyhow!("column \"claimed_at\" does not exist")
                .context("claiming due chat-cleanup rows"),
        );
        assert_eq!(err.to_string(), "服务器内部错误");
        assert_eq!(
            err.log_detail(),
            "服务器内部错误: claiming due chat-cleanup rows: column \"claimed_at\" does not exist"
        );
    }

    #[test]
    fn log_detail_is_display_when_there_is_no_underlying_cause() {
        let err = AppError::NotFound("admin not found".to_string());
        assert_eq!(err.log_detail(), "admin not found");
    }
    #[test]
    fn public_message_fuzzes_internal_details_only() {
        for (raw, want) in [
            (
                "Missing required payment config: pid",
                "支付暂时不可用，请稍后重试",
            ),
            (
                "stripe_pk_live is not configured",
                "支付暂时不可用，请稍后重试",
            ),
            (
                "Invalid Alipay private key: bad pem",
                "支付暂时不可用，请稍后重试",
            ),
            ("app_url 未配置，请联系管理员", "服务暂时不可用，请稍后重试"),
            (
                "Telegram Bot token is not configured",
                "服务暂时不可用，请稍后重试",
            ),
            // R1/P0-17 Chinese payment markers (exact strings from
            // alipay_f2f.rs / mgate.rs / telegram self_service QR).
            ("从支付宝请求失败", "支付暂时不可用，请稍后重试"),
            ("解析支付宝响应失败", "支付暂时不可用，请稍后重试"),
            ("支付宝网关返回错误", "支付暂时不可用，请稍后重试"),
            ("支付网关请求失败", "支付暂时不可用，请稍后重试"),
            ("生成支付二维码失败", "支付暂时不可用，请稍后重试"),
            ("微信支付暂时维护", "支付暂时不可用，请稍后重试"),
            ("余额不足", "余额不足"),
            ("The user does not exist", "The user does not exist"),
            ("邮箱或密码错误", "邮箱或密码错误"),
        ] {
            assert_eq!(fuzz_public_message(raw), want, "{raw}");
        }
        let v = fuzz_validation_errors(&serde_json::json!({"x": ["app_url 未配置"]}));
        assert_eq!(v["x"][0], "服务暂时不可用，请稍后重试");
    }
}
