use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use tracing::error;
use utoipa::ToSchema;
use xboard_core::error::AppError;

/// Standard JSON response envelope aligned with legacy `App\Helpers\ApiResponse`.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ApiEnvelope<T: Serialize> {
    pub status: &'static str,
    pub message: String,
    pub data: Option<T>,
    pub error: Option<serde_json::Value>,
}

impl<T: Serialize> ApiEnvelope<T> {
    pub fn success(data: T) -> Json<Self> {
        Json(Self {
            status: "success",
            message: "操作成功".to_string(),
            data: Some(data),
            error: None,
        })
    }

    pub fn success_with_message(data: T, message: impl Into<String>) -> Json<Self> {
        Json(Self {
            status: "success",
            message: message.into(),
            data: Some(data),
            error: None,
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
        let last_page = ((safe_total.saturating_add(safe_per_page - 1)) / safe_per_page).max(1);
        Json(Self {
            total: safe_total,
            current_page: current_page.max(1),
            per_page: safe_per_page,
            last_page,
            data,
        })
    }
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
        let body = ApiEnvelope::<serde_json::Value> {
            status: "fail",
            message: err.client_message().to_string(),
            data: None,
            error: err.validation_errors().cloned(),
        };

        (status, Json(body)).into_response()
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
