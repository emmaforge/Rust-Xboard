use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tracing::{error, warn};
use utoipa::ToSchema;
use xboard_core::error::AppError;

/// Standard JSON response envelope aligned with legacy `App\Helpers\ApiResponse`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ApiEnvelope<T: Serialize> {
    pub status: &'static str,
    pub message: String,
    pub data: Option<T>,
    pub error: Option<serde_json::Value>,
    /// Machine-readable error code; null on success.
    pub code: Option<u32>,
}

impl<T: Serialize> ApiEnvelope<T> {
    pub fn success(data: T) -> Json<Self> {
        Json(Self {
            status: "success",
            message: "操作成功".to_string(),
            data: Some(data),
            error: None,
            code: None,
        })
    }

    pub fn success_with_message(data: T, message: impl Into<String>) -> Json<Self> {
        Json(Self {
            status: "success",
            message: message.into(),
            data: Some(data),
            error: None,
            code: None,
        })
    }
}

/// Paginated JSON response envelope aligned with legacy `ApiResponse::paginate`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct PaginatedEnvelope<T: Serialize> {
    pub total: i64,
    pub current_page: i64,
    pub per_page: i64,
    pub last_page: i64,
    pub data: Vec<T>,
}

impl<T: Serialize> PaginatedEnvelope<T> {
    pub fn new(total: i64, current_page: i64, per_page: i64, data: Vec<T>) -> Json<Self> {
        let safe_total = total.max(0);
        let safe_per_page = per_page.clamp(1, 1000);
        Json(Self {
            total: safe_total,
            current_page: current_page.max(1),
            per_page: safe_per_page,
            last_page: xboard_core::services::last_page(safe_total, safe_per_page),
            data,
        })
    }
}

tokio::task_local! {
    /// M01 audience flag: set by the admin middleware for the whole handler
    /// future. Admin sees full error detail; everyone else (user/guest/
    /// node/spa) gets the fuzzed public message, full text only in logs.
    pub static ADMIN_AUDIENCE: bool;
}

pub fn is_admin_audience() -> bool {
    ADMIN_AUDIENCE.try_with(|v| *v).unwrap_or(false)
}

/// Wrapper converting `xboard_core::error::AppError` into an HTTP JSON response.
#[derive(Debug)]
pub struct ApiError(pub AppError);

impl From<AppError> for ApiError {
    fn from(err: AppError) -> Self {
        Self(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let err = self.0;
        match &err {
            AppError::Database(db_err) => {
                error!(error = %db_err, "Unhandled PostgreSQL error");
            }
            AppError::Redis(redis_err) => {
                error!(error = %redis_err, "Unhandled Redis error");
            }
            AppError::Internal(internal_err) => {
                error!(error = %internal_err, "Unhandled internal error");
            }
            _ => {}
        }

        let status = StatusCode::from_u16(err.http_status_code())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let (message, error_payload) = if is_admin_audience() {
            (
                err.client_message().to_string(),
                err.validation_errors().cloned(),
            )
        } else {
            let public = err.public_message();
            if public != err.client_message() {
                // Full detail stays server-side only.
                warn!(error = %err.log_detail(), status = %status, "user-facing error fuzzed (M01)");
            }
            (
                public,
                err.validation_errors()
                    .map(xboard_core::error::fuzz_validation_errors),
            )
        };
        let body = ApiEnvelope::<serde_json::Value> {
            status: "fail",
            message,
            data: None,
            error: error_payload,
            code: Some(err.code()),
        };

        (status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[test]
fn paginated_envelope_preserves_last_partial_page() {
    for size in [1, 2, 1000, i64::MAX] {
        let Json(page) = PaginatedEnvelope::<u8>::new(i64::MAX, 0, size, vec![]);
        assert_eq!(page.current_page, 1);
        assert_eq!(page.per_page, size.min(1000));
        assert_eq!(
            page.last_page,
            (i64::MAX as u64).div_ceil(page.per_page as u64) as i64
        );
    }
}
