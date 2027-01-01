pub mod extractors;
pub mod rate_limit;
pub mod response;
pub mod routes;
pub mod spa;
pub mod state;
pub mod ws;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, IF_NONE_MATCH, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderName, HeaderValue, Method, Response, StatusCode, Uri};
use axum::middleware;
use axum::routing::get;
use serde::Serialize;
use serde_json::{Map, Value};
use tower::limit::GlobalConcurrencyLimitLayer;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::security::redact_uri_query;

use crate::rate_limit::shared_rate_limit;
use crate::response::ApiEnvelope;
use crate::routes::admin::{admin_openapi_router, shared_admin_audit};
use crate::routes::client::{client_v1_openapi_router, client_v2_router};
use crate::routes::guest::guest_openapi_router;
use crate::routes::passport::{passport_v1_openapi_router, passport_v2_router};
use crate::routes::server::server_router;
use crate::routes::user::{user_v1_openapi_router, user_v2_router};
use crate::spa::spa_fallback_handler;
use crate::state::AppState;
use crate::ws::node_ws_upgrade;

const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");
const X_PERMITTED_CROSS_DOMAIN_POLICIES: HeaderName =
    HeaderName::from_static("x-permitted-cross-domain-policies");

#[derive(Debug, Serialize, ToSchema)]
pub struct HealthStatus {
    pub service: &'static str,
    pub status: &'static str,
    /// Database reachability as observed by THIS process: `"ok"` when a
    /// `SELECT 1` against the pool succeeded, `"unavailable"` when it
    /// failed or timed out, `"unknown"` when this process has no database
    /// pool at all (auth-only/test `AppState`; the production binary
    /// always builds its state from `CoreContext`, so a production
    /// health check always exercises the database).
    pub database: &'static str,
    /// Running release version (M50: the self-update health gate
    /// requires the NEW version to answer, so an old process still
    /// serving 200 cannot pass the gate).
    pub version: &'static str,
}

/// Liveness + dependency health for the update health gate and the
/// container `HEALTHCHECK` (R-L19).
///
/// The old handler returned a static `{"status":"ok"}` with no database
/// check, so a new binary that booted but could not reach Postgres passed
/// the update health gate and was marked `Applied`. This handler runs a
/// `SELECT 1` against the pool (2 s timeout) and answers 503 when the
/// database is unreachable, so `poll_health` in the detached updater —
/// which needs HTTP 200 — fails and the update rolls back. When this
/// process has no pool (`AppState::core` is `None`, only in auth-only /
/// test states), the endpoint stays 200 with `database: "unknown"`:
/// those states have no database to check, and failing them would break
/// the header/rate-limit tests that build an auth-only router.
#[utoipa::path(
    get,
    path = "/api/v1/health",
    tag = "System",
    responses(
        (status = 200, description = "Service is up; database reachable (or no pool in this process)", body = ApiEnvelope<HealthStatus>),
        (status = 503, description = "Service is up but the database is unreachable", body = ApiEnvelope<HealthStatus>)
    )
)]
pub async fn health_handler(
    State(state): State<AppState>,
) -> (StatusCode, axum::Json<ApiEnvelope<HealthStatus>>) {
    match &state.core {
        Some(core) => {
            // L19: cache the probe 5s so health checks cannot hammer the DB.
            static CACHE: std::sync::Mutex<Option<(std::time::Instant, bool)>> =
                std::sync::Mutex::new(None);
            let cached = CACHE
                .lock()
                .ok()
                .and_then(|c| *c)
                .filter(|(at, _)| at.elapsed() < Duration::from_secs(5))
                .map(|(_, ok)| ok);
            let db_ok = match cached {
                Some(ok) => ok,
                None => {
                    let ok = tokio::time::timeout(
                        Duration::from_secs(2),
                        sqlx::query("SELECT 1").execute(&core.db),
                    )
                    .await
                    .is_ok_and(|r| r.is_ok());
                    if let Ok(mut c) = CACHE.lock() {
                        *c = Some((std::time::Instant::now(), ok));
                    }
                    ok
                }
            };
            if db_ok {
                (
                    StatusCode::OK,
                    ApiEnvelope::success(HealthStatus {
                        service: "xboard-api",
                        status: "ok",
                        database: "ok",
                        version: env!("CARGO_PKG_VERSION"),
                    }),
                )
            } else {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(ApiEnvelope {
                        status: "error",
                        message: "service unavailable".to_string(),
                        data: Some(HealthStatus {
                            service: "xboard-api",
                            status: "degraded",
                            database: "unavailable",
                            version: env!("CARGO_PKG_VERSION"),
                        }),
                        error: None,
                        code: Some(500000),
                    }),
                )
            }
        }
        None => (
            StatusCode::OK,
            ApiEnvelope::success(HealthStatus {
                service: "xboard-api",
                status: "ok",
                database: "unknown",
                version: env!("CARGO_PKG_VERSION"),
            }),
        ),
    }
}

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer_auth",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .description(Some(
                        "Bearer JWT or legacy Sanctum session token (`Authorization: Bearer <token>`)",
                    ))
                    .build(),
            ),
        );
    }
}

#[derive(OpenApi)]
#[openapi(
    modifiers(&SecurityAddon),
    info(
        title = "Xboard Rust API",
        version = "0.1.0",
        description = "Xboard Rust + PostgreSQL + React 19 Backend OpenAPI 3.0 Specification"
    )
)]
pub struct ApiDoc;

/// Builds the complete `utoipa::openapi::OpenApi` document covering Health, Guest (incl. Telegram
/// Webhook & Payment Notify), Passport, User Center, and all V2 Admin endpoints without needing
/// live database or Redis connections.
pub fn build_openapi_doc() -> utoipa::openapi::OpenApi {
    let (_router, mut api) = OpenApiRouter::<AppState>::with_openapi(ApiDoc::openapi())
        .routes(routes!(health_handler))
        .merge(guest_openapi_router())
        .merge(passport_v1_openapi_router())
        .merge(client_v1_openapi_router())
        .merge(user_v1_openapi_router())
        .split_for_parts();
    let (_admin_router, admin_api) = admin_openapi_router().split_for_parts();
    api.merge(admin_api);
    api
}

/// Converts a `utoipa` OpenAPI 3.1 document into strict OpenAPI 3.0.3 JSON suitable for
/// frontend TypeScript code generators (`openapi-typescript`, `orval`, `swagger-ui`).
pub fn to_openapi_3_0(doc: &utoipa::openapi::OpenApi) -> Value {
    let mut root = serde_json::to_value(doc).unwrap_or_else(|_| Value::Object(Map::new()));
    if let Value::Object(ref mut obj) = root {
        obj.insert("openapi".to_string(), Value::String("3.0.3".to_string()));
        if let Some(Value::Object(info)) = obj.get_mut("info")
            && let Some(Value::Object(license)) = info.get_mut("license")
        {
            // `license.identifier` is OpenAPI 3.1-only; strip for strict OpenAPI 3.0.3 compliance.
            license.remove("identifier");
        }
    }
    normalize_openapi_3_0_value(&mut root, OpenApiNodeKind::NonSchema);
    root
}

/// Builds and returns the complete normalized OpenAPI 3.0.3 JSON specification.
pub fn build_openapi_3_0_json() -> Value {
    to_openapi_3_0(&build_openapi_doc())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenApiNodeKind {
    NonSchema,
    SchemaMap,
    Schema,
}

fn is_null_schema(val: &Value) -> bool {
    val.as_object().is_some_and(|obj| {
        obj.len() == 1 && obj.get("type").and_then(Value::as_str) == Some("null")
    })
}

fn normalize_openapi_3_0_value(val: &mut Value, kind: OpenApiNodeKind) {
    match val {
        Value::Array(items) => {
            for item in items.iter_mut() {
                normalize_openapi_3_0_value(item, kind);
            }
        }
        Value::Object(map) => {
            // Recurse into child entries first, distinguishing schema maps (`properties`, `schemas`)
            // from actual Schema objects so a DTO field named `"type"` or `"const"` is never mangled.
            for (k, v) in map.iter_mut() {
                let child_kind = match kind {
                    OpenApiNodeKind::SchemaMap => OpenApiNodeKind::Schema,
                    _ => match k.as_str() {
                        "schemas" | "properties" => OpenApiNodeKind::SchemaMap,
                        "schema" | "items" | "allOf" | "oneOf" | "anyOf" | "not" => {
                            OpenApiNodeKind::Schema
                        }
                        "additionalProperties" if v.is_object() => OpenApiNodeKind::Schema,
                        "paths" | "components" | "info" | "tags" | "servers" => {
                            OpenApiNodeKind::NonSchema
                        }
                        _ => OpenApiNodeKind::NonSchema,
                    },
                };
                normalize_openapi_3_0_value(v, child_kind);
            }

            if kind != OpenApiNodeKind::Schema {
                return;
            }

            // Object member names are always strings in JSON. OpenAPI 3.0
            // expresses a map's values through additionalProperties only.
            map.remove("$schema");
            if map
                .remove("propertyNames")
                .is_some_and(|keys| keys["type"] == "integer")
            {
                let description = map
                    .entry("description")
                    .or_insert_with(|| Value::String(String::new()));
                if let Value::String(text) = description {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str("Keys are integers written as decimal strings.");
                }
            }

            // 1. Convert `"type": ["T", "null"]` -> `"type": "T", "nullable": true`
            if let Some(Value::Array(types)) = map.get("type").cloned() {
                let mut has_null = false;
                let mut non_null: Vec<String> = Vec::new();
                for t in types {
                    if let Some(s) = t.as_str() {
                        if s == "null" {
                            has_null = true;
                        } else {
                            non_null.push(s.to_string());
                        }
                    }
                }
                if has_null {
                    map.insert("nullable".to_string(), Value::Bool(true));
                }
                match non_null.len() {
                    0 => {
                        map.remove("type");
                    }
                    1 => {
                        map.insert("type".to_string(), Value::String(non_null.remove(0)));
                    }
                    _ => {
                        map.remove("type");
                        let variants = non_null
                            .into_iter()
                            .map(|t| {
                                let mut m = Map::new();
                                m.insert("type".to_string(), Value::String(t));
                                Value::Object(m)
                            })
                            .collect();
                        map.insert("oneOf".to_string(), Value::Array(variants));
                    }
                }
            } else if map.get("type").and_then(Value::as_str) == Some("null") {
                map.remove("type");
                map.insert("nullable".to_string(), Value::Bool(true));
            }

            // 2. Collapse `oneOf` / `anyOf` containing `{ "type": "null" }` (or `{ "nullable": true }`)
            for combiner in ["oneOf", "anyOf"] {
                if let Some(Value::Array(branches)) = map.get(combiner).cloned() {
                    let mut has_null_branch = false;
                    let mut remaining = Vec::with_capacity(branches.len());
                    for branch in branches {
                        let is_empty_nullable = branch.as_object().is_some_and(|o| {
                            o.len() == 1 && o.get("nullable") == Some(&Value::Bool(true))
                        });
                        if is_null_schema(&branch) || is_empty_nullable {
                            has_null_branch = true;
                        } else {
                            remaining.push(branch);
                        }
                    }

                    if has_null_branch {
                        map.insert("nullable".to_string(), Value::Bool(true));
                        if remaining.len() == 1 {
                            map.remove(combiner);
                            let sole = remaining.remove(0);
                            if let Value::Object(sole_obj) = sole {
                                if sole_obj.contains_key("$ref") {
                                    // OpenAPI 3.0 forbids sibling keywords next to `$ref`; wrap in `allOf`.
                                    map.insert(
                                        "allOf".to_string(),
                                        Value::Array(vec![Value::Object(sole_obj)]),
                                    );
                                } else {
                                    for (sk, sv) in sole_obj {
                                        map.entry(sk).or_insert(sv);
                                    }
                                }
                            }
                        } else if !remaining.is_empty() {
                            map.insert(combiner.to_string(), Value::Array(remaining));
                        } else {
                            map.remove(combiner);
                        }
                    }
                }
            }

            // 3. Convert `"const": V` -> `"enum": [V]`
            if let Some(const_val) = map.remove("const") {
                map.insert("enum".to_string(), Value::Array(vec![const_val]));
            }

            // 4. Convert `"examples": [first, ...]` -> `"example": first`
            if let Some(Value::Array(mut examples)) = map.remove("examples")
                && !examples.is_empty()
            {
                map.entry("example".to_string())
                    .or_insert_with(|| examples.remove(0));
            }

            // 5. Convert numeric `exclusiveMinimum` / `exclusiveMaximum` (3.1) -> boolean (3.0)
            if let Some(num) = map.get("exclusiveMinimum").cloned()
                && num.is_number()
            {
                map.insert("minimum".to_string(), num);
                map.insert("exclusiveMinimum".to_string(), Value::Bool(true));
            }
            if let Some(num) = map.get("exclusiveMaximum").cloned()
                && num.is_number()
            {
                map.insert("maximum".to_string(), num);
                map.insert("exclusiveMaximum".to_string(), Value::Bool(true));
            }
        }
        _ => {}
    }
}

fn redact_request_uri_for_log(uri: &Uri) -> String {
    let raw = redact_uri_query(&uri.to_string());
    // Also redact short-link subscription tokens (`/{sub_path}/{32-hex-token}`)
    let (path_part, query_opt) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw.as_str(), None),
    };
    let segs: Vec<&str> = path_part.trim_start_matches('/').split('/').collect();
    let clean_path = if segs.len() == 2
        && segs[0] != "api"
        && segs[1].len() >= 16
        && segs[1].bytes().all(|b| b.is_ascii_hexdigit())
    {
        format!("/{}/[REDACTED]", segs[0])
    } else if segs.len() >= 3
        && segs[0] == "api"
        && segs[1] == "v2"
        && segs[2] != "passport"
        && segs[2] != "user"
        && segs[2] != "client"
        && segs[2] != "server"
    {
        let mut masked = vec!["api", "v2", "[secure_path]"];
        masked.extend_from_slice(&segs[3..]);
        format!("/{}", masked.join("/"))
    } else {
        path_part.to_string()
    };
    match query_opt {
        Some(q) => format!("{clean_path}?{q}"),
        None => clean_path,
    }
}

fn build_cors_layer(allowed_origins: Arc<Vec<String>>) -> CorsLayer {
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(
            move |origin: &HeaderValue, _parts| {
                let Ok(origin_str) = origin.to_str() else {
                    return false;
                };
                let trimmed = origin_str.trim().trim_end_matches('/');
                if trimmed.is_empty() || trimmed == "null" {
                    return false;
                }
                allowed_origins
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(trimmed))
            },
        ))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
            Method::HEAD,
        ])
        .allow_headers([
            AUTHORIZATION,
            CONTENT_TYPE,
            ACCEPT,
            IF_NONE_MATCH,
            X_REQUEST_ID,
        ])
        .max_age(Duration::from_secs(3600))
}

/// Builds the Axum HTTP + WebSocket router and generated OpenAPI document.
pub fn build_router_with_openapi(state: AppState) -> (Router, utoipa::openapi::OpenApi) {
    let (openapi_router, mut api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(health_handler))
        .merge(guest_openapi_router())
        .merge(passport_v1_openapi_router())
        .merge(user_v1_openapi_router())
        .split_for_parts();

    let (client_v1_router, client_v1_api) = client_v1_openapi_router().split_for_parts();
    api.merge(client_v1_api);

    let (admin_raw_router, admin_api) = admin_openapi_router().split_for_parts();
    api.merge(admin_api);

    let node_report_limit =
        GlobalConcurrencyLimitLayer::new(state.node_report_max_concurrency.max(2));
    let heavy_query_limit =
        GlobalConcurrencyLimitLayer::new(state.heavy_query_max_concurrency.max(2));

    // Axum clones layer state on the request path. Share one immutable
    // snapshot across middleware, keeping the public AppState struct intact.
    let shared_state = Arc::new(state.clone());
    let admin_router = admin_raw_router
        .layer(middleware::from_fn_with_state(
            Arc::clone(&shared_state),
            shared_admin_audit,
        ))
        .layer(heavy_query_limit.clone());

    let client_subscribe_router = client_v1_router
        .merge(client_v2_router())
        .layer(heavy_query_limit);

    let bounded_server_router = server_router().layer(node_report_limit);

    let ws_router = Router::new()
        .route("/ws", get(node_ws_upgrade))
        .route("/api/v2/server/ws", get(node_ws_upgrade));

    let cors_layer = build_cors_layer(Arc::clone(&state.cors_allowed_origins));
    let max_concurrency = state.max_concurrent_requests.max(16);

    let combined = openapi_router
        .merge(passport_v2_router())
        .merge(client_subscribe_router)
        .merge(user_v2_router())
        .merge(bounded_server_router)
        .merge(ws_router)
        .merge(admin_router)
        .fallback(spa_fallback_handler)
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            shared_state,
            shared_rate_limit,
        ))
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024)) // 16 MiB extractor cap
        .layer(RequestBodyLimitLayer::new(16 * 1024 * 1024)) // 16 MiB stream cap (`H1`)
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        // T5/P1-8: try-acquire, never queue unboundedly outside
        // the timeout layer. Excess load gets an immediate 503.
        .layer(middleware::from_fn({
            let sem = Arc::new(tokio::sync::Semaphore::new(max_concurrency));
            move |req: axum::http::Request<Body>, next: middleware::Next| {
                let sem = Arc::clone(&sem);
                async move {
                    match sem.try_acquire_owned() {
                        Ok(_permit) => next.run(req).await,
                        Err(_) => Response::builder()
                            .status(StatusCode::SERVICE_UNAVAILABLE)
                            .header(CONTENT_TYPE, "application/json")
                            .body(Body::from(r#"{"message":"server busy, please retry"}"#))
                            .unwrap_or_else(|_| Response::new(Body::empty())),
                    }
                }
            }
        }))
        .layer(cors_layer)
        .layer(SetResponseHeaderLayer::if_not_present(
            X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            REFERRER_POLICY,
            HeaderValue::from_static("strict-origin-when-cross-origin"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            X_PERMITTED_CROSS_DOMAIN_POLICIES,
            HeaderValue::from_static("none"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self' 'unsafe-inline' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; font-src 'self' data:; connect-src 'self' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; frame-src 'self' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; frame-ancestors 'none'; base-uri 'self'; object-src 'none'; form-action 'self'",
            ),
        ))
        .layer(CatchPanicLayer::custom(
            |err: Box<dyn std::any::Any + Send + 'static>| {
                let detail = if let Some(s) = err.downcast_ref::<&str>() {
                    (*s).to_string()
                } else if let Some(s) = err.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                tracing::error!(panic = %detail, "Caught handler panic in CatchPanicLayer");
                Response::builder()
                    .status(StatusCode::INTERNAL_SERVER_ERROR)
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"message":"Internal Server Error"}"#))
                    .unwrap_or_else(|_| Response::new(Body::empty()))
            },
        ))
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &axum::http::Request<_>| {
                let redacted_uri = redact_request_uri_for_log(request.uri());
                tracing::info_span!(
                    "http_request",
                    method = %request.method(),
                    uri = %redacted_uri,
                    version = ?request.version(),
                )
            },
        ))
        .layer(PropagateRequestIdLayer::new(X_REQUEST_ID))
        .layer(SetRequestIdLayer::new(X_REQUEST_ID, MakeRequestUuid));

    (combined, api)
}

/// Builds the Axum HTTP + WebSocket router ready to serve traffic.
pub fn build_router(state: AppState) -> Router {
    build_router_with_openapi(state).0
}
