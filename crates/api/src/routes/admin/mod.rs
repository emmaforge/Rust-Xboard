pub mod commerce;
pub mod config;
pub mod ip_ban;
pub mod server;
pub mod subscribe_guard;
pub mod subscribe_risk;
pub mod telegram_suite;
pub mod two_factor;
pub mod update;
pub mod user_content;

use std::net::SocketAddr;

use axum::body::{Body, to_bytes};
use axum::extract::{ConnectInfo, FromRequest, Query, Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use xboard_core::crypto::constant_time_eq_str;
use xboard_core::error::AppError;
use xboard_core::security::resolve_real_client_ip;
use xboard_core::services::admin::dto::{NewAuditLog, SortItem};
use xboard_core::services::admin::{resolve_audit_action, sanitize_audit_payload};

use crate::response::ApiError;
use crate::state::AppState;

const MAX_AUDIT_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Flexible ID list request accepting `{ "ids": [...] }` as well as legacy aliases.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct SortIdsRequest {
    #[serde(alias = "plan_ids", alias = "knowledge_ids", alias = "notice_ids")]
    pub ids: Vec<i64>,
}

/// Flexible server sort payload supporting both `{ "sorts": [{ "id", "order" }] }` and `{ "ids": [...] }`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ServerSortRequest {
    #[serde(default)]
    pub sorts: Vec<SortItem>,
    #[serde(default)]
    pub ids: Vec<i64>,
}

impl ServerSortRequest {
    pub fn into_sort_items(self) -> Vec<SortItem> {
        if !self.sorts.is_empty() {
            return self.sorts;
        }
        self.ids
            .into_iter()
            .enumerate()
            .map(|(idx, id)| SortItem {
                id,
                order: (idx + 1) as i32,
            })
            .collect()
    }
}

/// Flexible extractor that parses JSON or form body when present, or falls back to query string / defaults.
#[derive(Debug, Clone)]
pub struct OptionalFlexibleBody<T>(pub T);

impl<S, T> FromRequest<S> for OptionalFlexibleBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Default + Send,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let uri = req.uri().clone();
        let (parts, body) = req.into_parts();
        let bytes = to_bytes(body, MAX_AUDIT_BODY_BYTES).await.map_err(|err| {
            ApiError(AppError::validation(format!("Invalid request body: {err}")))
        })?;

        if bytes.is_empty() {
            if let Ok(Query(parsed)) = Query::<T>::try_from_uri(&uri) {
                return Ok(Self(parsed));
            }
            return Ok(Self(T::default()));
        }

        if content_type.starts_with("application/x-www-form-urlencoded") {
            let rebuilt = Request::from_parts(parts, Body::from(bytes));
            let axum::Form(parsed) = axum::Form::<T>::from_request(rebuilt, state)
                .await
                .map_err(|err| {
                    ApiError(AppError::validation(format!("Invalid form payload: {err}")))
                })?;
            return Ok(Self(parsed));
        }

        let parsed = serde_json::from_slice::<T>(&bytes).map_err(|err| {
            ApiError(AppError::validation(format!("Invalid JSON payload: {err}")))
        })?;
        Ok(Self(parsed))
    }
}

fn sanitize_download_filename(filename: &str) -> String {
    filename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect()
}

/// Builds a `text/csv` attachment download response.
pub fn csv_attachment_response(filename: &str, csv_body: String) -> Response {
    let safe_name = sanitize_download_filename(filename);
    let mut res = (StatusCode::OK, csv_body).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\"")) {
        res.headers_mut().insert(CONTENT_DISPOSITION, disp);
    }
    res
}

/// Builds a `text/plain` attachment download response.
pub fn txt_attachment_response(filename: &str, txt_body: String) -> Response {
    let safe_name = sanitize_download_filename(filename);
    let mut res = (StatusCode::OK, txt_body).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(disp) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\"")) {
        res.headers_mut().insert(CONTENT_DISPOSITION, disp);
    }
    res
}

/// Extracts Bearer credential strictly from `Authorization` header (`H2`, `M10`).
fn extract_raw_credential(req: &Request) -> Option<String> {
    if let Some(val) = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && !val.trim().is_empty()
    {
        return Some(val.to_string());
    }
    None
}

fn extract_client_ip(req: &Request, state: &AppState, enabled: bool) -> Option<String> {
    let peer_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    let cf_ip = req
        .headers()
        .get("cf-connecting-ip")
        .and_then(|v| v.to_str().ok());
    let xff = req
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    let x_real_ip = req.headers().get("x-real-ip").and_then(|v| v.to_str().ok());
    resolve_real_client_ip(
        peer_ip,
        cf_ip,
        xff,
        x_real_ip,
        &state.trusted_proxies,
        &state.cloudflare_proxies,
        enabled,
    )
}

fn parse_audit_payload(content_type: &str, body: &[u8]) -> Option<Value> {
    if body.is_empty() {
        return None;
    }
    if content_type.starts_with("application/x-www-form-urlencoded") {
        let mut map = Map::new();
        for (k, v) in url::form_urlencoded::parse(body) {
            map.insert(k.into_owned(), Value::String(v.into_owned()));
        }
        return Some(sanitize_audit_payload(&Value::Object(map)));
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .map(|val| sanitize_audit_payload(&val))
}

/// Middleware enforcing dynamic `{secure_path}` validation (constant-time comparison,
/// returning `404 Not Found` on mismatch) and recording sanitized POST admin audit logs
/// into `v2_admin_audit_log` (`App\Http\Middleware\RequestLog`).
pub async fn admin_secure_path_and_audit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let admin_svc = match state.admin_service() {
        Ok(svc) => svc.clone(),
        Err(err) => return ApiError(err).into_response(),
    };

    let full_path = req.uri().path().to_string();
    let Some(rest) = full_path.strip_prefix("/api/v2/") else {
        return ApiError(AppError::NotFound("Not Found".to_string())).into_response();
    };
    let mut segs = rest.splitn(2, '/');
    let provided_path = segs.next().unwrap_or("");
    let sub_path = segs.next().unwrap_or("").to_string();

    let expected_path = match admin_svc.resolve_secure_path().await {
        Ok(p) => p,
        Err(err) => return ApiError(err).into_response(),
    };

    if !constant_time_eq_str(provided_path, &expected_path) {
        return ApiError(AppError::NotFound("Not Found".to_string())).into_response();
    }

    if req.method() != Method::POST {
        return next.run(req).await;
    }

    let admin_id_opt = match extract_raw_credential(&req) {
        Some(raw) => state
            .auth
            .verify_admin_bearer(&raw)
            .await
            .ok()
            .map(|principal| principal.user().id),
        None => None,
    };
    let real_ip_enabled = state.real_ip_resolve_enabled().await;
    let client_ip = extract_client_ip(&req, &state, real_ip_enabled);
    let content_type = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let method_str = req.method().as_str().to_string();

    let (parts, body) = req.into_parts();
    let bytes = match to_bytes(body, MAX_AUDIT_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => {
            return ApiError(AppError::validation(format!("Invalid request body: {err}")))
                .into_response();
        }
    };
    let sanitized_payload = parse_audit_payload(&content_type, &bytes);
    let rebuilt_req = Request::from_parts(parts, Body::from(bytes));

    let response = next.run(rebuilt_req).await;

    // L-11: log EVERY POST mutation with a known admin, success or failure — a
    // failed mutation (401/403/422/500) is exactly the trail an incident review
    // needs, and the old success-only gate hid it. Failed authentication has no
    // admin_id to record (`v2_admin_audit_log.admin_id` is NOT NULL), so it is
    // logged as a structured server-log event instead. GET reads are still not
    // logged (volume); that is a deliberate trade-off, see notes-ws1c.md.
    if let Some(admin_id) = admin_id_opt {
        let action = if response.status().is_success() {
            resolve_audit_action(&sub_path)
        } else {
            format!(
                "{}:failed:{}",
                resolve_audit_action(&sub_path),
                response.status().as_u16()
            )
        };
        let log = NewAuditLog {
            admin_id,
            action,
            method: method_str,
            uri: full_path,
            request_data: sanitized_payload,
            ip: client_ip,
        };
        if let Err(err) = admin_svc.record_audit_log(log).await {
            tracing::warn!(error = %err, "Failed to persist admin audit log");
        }
    } else if !response.status().is_success() {
        tracing::warn!(
            uri = %full_path,
            method = %method_str,
            ip = ?client_ip,
            status = %response.status(),
            "admin request without a valid admin credential was rejected"
        );
    }

    response
}

/// Combines all V2 Admin OpenAPI routers under `/api/v2/{secure_path}/*`.
pub fn admin_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .merge(config::router())
        .merge(ip_ban::router())
        .merge(server::router())
        .merge(commerce::router())
        .merge(user_content::router())
        .merge(update::router())
        .merge(subscribe_guard::router())
        .merge(subscribe_risk::router())
        .merge(telegram_suite::router())
        .merge(two_factor::router())
}
