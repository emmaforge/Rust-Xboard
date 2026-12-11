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

    pub fn validation_errors(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Validation { errors, .. } => errors.as_ref(),
            _ => None,
        }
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
}
