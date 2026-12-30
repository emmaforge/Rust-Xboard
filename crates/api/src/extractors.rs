use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRef, FromRequest, FromRequestParts, Query, Request};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN, REFERER};
use axum::http::request::Parts;
use serde::de::DeserializeOwned;
use xboard_core::auth::{AdminPrincipal, AuthenticatedNode, AuthenticatedUser, NodeAuthQuery};
use xboard_core::error::AppError;
use xboard_core::security::{
    resolve_real_client_ip, resolve_trusted_scheme, validate_public_http_url,
};

use crate::response::ApiError;
use crate::state::AppState;

/// Flexible request body extractor accepting both `application/json` and
/// `application/x-www-form-urlencoded` (ensuring compatibility with both modern SPAs and legacy clients),
/// converting deserialization failures into uniform `ApiEnvelope` validation errors.
#[derive(Debug, Clone)]
pub struct FlexibleBody<T>(pub T);

impl<S, T> FromRequest<S> for FlexibleBody<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_form = req
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("application/x-www-form-urlencoded"));

        if is_form {
            let axum::Form(val) =
                axum::Form::<T>::from_request(req, state)
                    .await
                    .map_err(|err| {
                        // E7-P2-19: detail to log, vague to client.
                        tracing::debug!(error = %err, "flexible body form parse failed");
                        ApiError(AppError::validation("请求参数格式不正确"))
                    })?;
            Ok(Self(val))
        } else {
            let axum::Json(val) =
                axum::Json::<T>::from_request(req, state)
                    .await
                    .map_err(|err| {
                        tracing::debug!(error = %err, "flexible body json parse failed");
                        ApiError(AppError::validation("请求参数格式不正确"))
                    })?;
            Ok(Self(val))
        }
    }
}

/// Direct TCP peer IP (the reverse proxy, when one is in front), if the
/// service was built with connect info. Never rejects; `None` when the
/// layer is absent (e.g. `oneshot` test apps) — callers fail closed on
/// `None` (audit #29: `X-Forwarded-Proto` is trusted only behind a
/// trusted proxy, so an unknown peer means `http`).
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerIp(pub Option<std::net::IpAddr>);

impl<S> FromRequestParts<S> for PeerIp
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip()),
        ))
    }
}

/// Extracts real client IP address strictly honoring `TRUSTED_PROXIES` (`H3`)
/// for `X-Forwarded-For` / `X-Real-IP`, and `CLOUDFLARE_TRUSTED_PROXIES`
/// (R2-M1) for `CF-Connecting-IP` — the CF header is never honoured from
/// a merely loopback-trusted peer, because a same-host reverse proxy
/// passes it through untouched.
/// Priority: `CF-Connecting-IP` -> `X-Forwarded-For` -> `X-Real-IP` -> direct
/// peer; every header is ignored unless the socket `ConnectInfo` matches a
/// trusted proxy CIDR (see `resolve_subscribe_client_ip`).
#[derive(Debug, Clone, Default)]
pub struct ClientIp(pub Option<String>);

impl<S> FromRequestParts<S> for ClientIp
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let peer_ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip());
        let cf_connecting_ip = parts
            .headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok());
        let xff = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok());
        let x_real_ip = parts.headers.get("x-real-ip").and_then(|v| v.to_str().ok());

        let enabled = app_state.real_ip_resolve_enabled().await;
        Ok(Self(resolve_real_client_ip(
            peer_ip,
            cf_connecting_ip,
            xff,
            x_real_ip,
            &app_state.trusted_proxies,
            &app_state.cloudflare_proxies,
            enabled,
        )))
    }
}

/// Extracts fallback base origin URL (`Origin`, `Referer`, or `Host` header),
/// strictly honoring `TRUSTED_PROXIES` for `X-Forwarded-Proto` (`H3`) and validating URL syntax (`H4`).
#[derive(Debug, Clone, Default)]
pub struct RequestOrigin(pub Option<String>);

impl<S> FromRequestParts<S> for RequestOrigin
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        if let Some(origin) = parts
            .headers
            .get(ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            && !origin.is_empty()
            && origin != "null"
            && let Ok(parsed) = validate_public_http_url(origin, false)
            && let Some(host) = parsed.host_str()
        {
            let clean = match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
            return Ok(Self(Some(clean)));
        }

        if let Some(referer) = parts.headers.get(REFERER).and_then(|v| v.to_str().ok())
            && let Ok(parsed) = validate_public_http_url(referer, false)
            && let Some(host) = parsed.host_str()
        {
            let origin = match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
            return Ok(Self(Some(origin)));
        }

        if let Some(host) = parts
            .headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            && !host.is_empty()
        {
            let peer_ip = parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip());
            let xfp = parts
                .headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok());
            let proto = resolve_trusted_scheme(peer_ip, xfp, &app_state.trusted_proxies);
            let candidate = format!("{proto}://{host}");
            if validate_public_http_url(&candidate, false).is_ok() {
                return Ok(Self(Some(candidate)));
            }
        }

        Ok(Self(None))
    }
}

/// Host-derived request origin for checkout (audit #5): the `Host` header
/// plus the trusted-proxy-resolved scheme. Unlike `RequestOrigin` it NEVER
/// reads `Origin`/`Referer` — an attacker page must not be able to steer
/// `notify_url`/`return_url` by sending a checkout request with a forged
/// `Origin` header. Only `order_checkout` uses this extractor.
pub struct RequestHostOrigin(pub Option<String>);

impl<S> FromRequestParts<S> for RequestHostOrigin
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        if let Some(host) = parts
            .headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            && !host.is_empty()
        {
            let peer_ip = parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip());
            let xfp = parts
                .headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok());
            let proto = resolve_trusted_scheme(peer_ip, xfp, &app_state.trusted_proxies);
            let candidate = format!("{proto}://{host}");
            if validate_public_http_url(&candidate, false).is_ok() {
                return Ok(Self(Some(candidate)));
            }
        }

        Ok(Self(None))
    }
}

/// Extracts raw credential string strictly from the `Authorization` HTTP header (`H2`, `M10`).
/// Query-string `?auth_data=` / `?authorization=` credentials are rejected to prevent URL/Referer/log leakage.
fn extract_credential(parts: &Parts) -> Option<String> {
    if let Some(header_val) = parts.headers.get(AUTHORIZATION)
        && let Ok(text) = header_val.to_str()
        && !text.trim().is_empty()
    {
        return Some(text.to_string());
    }
    None
}

/// 1. Ordinary User JWT / Sanctum Session Extractor (`App\Http\Middleware\User`).
#[derive(Debug, Clone)]
pub struct AuthUser(pub AuthenticatedUser);

impl<S> FromRequestParts<S> for AuthUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let raw = extract_credential(parts)
            .ok_or_else(|| ApiError(AppError::Forbidden("未登录或登陆已过期".to_string())))?;
        let user = app_state.auth.verify_user_bearer(&raw).await?;
        Ok(Self(user))
    }
}

/// 2. Administrator Privilege Extractor (`App\Http\Middleware\Admin`).
#[derive(Debug, Clone)]
pub struct AdminUser(pub AdminPrincipal);

impl<S> FromRequestParts<S> for AdminUser
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let raw = extract_credential(parts)
            .ok_or_else(|| ApiError(AppError::Forbidden("Unauthorized".to_string())))?;
        let admin = app_state.auth.verify_admin_bearer(&raw).await?;
        Ok(Self(admin))
    }
}

/// 3A. V1 Node `ServerToken` Extractor (`/api/v1/server/UniProxy/*`).
#[derive(Debug, Clone)]
pub struct NodeAuthV1(pub AuthenticatedNode);

impl<S> FromRequestParts<S> for NodeAuthV1
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let Query(query) = Query::<NodeAuthQuery>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError(AppError::validation("Invalid server query parameters")))?;
        let node = app_state.auth.verify_node_v1(&query, None).await?;
        Ok(Self(node))
    }
}

/// 3B. V2 Node / Machine Token Extractor (`/api/v2/server/*`).
#[derive(Debug, Clone)]
pub struct NodeAuthV2(pub AuthenticatedNode);

impl<S> FromRequestParts<S> for NodeAuthV2
where
    AppState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let app_state = AppState::from_ref(state);
        let is_handshake = parts.uri.path().ends_with("/server/handshake");
        let Query(query) = Query::<NodeAuthQuery>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError(AppError::validation("Invalid server query parameters")))?;
        let node = app_state.auth.verify_node_v2(&query, is_handshake).await?;
        Ok(Self(node))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use chrono::Utc;
    use serde_json::json;
    use sqlx::types::Json;
    use tower::ServiceExt;
    use uuid::Uuid;
    use xboard_core::auth::{AuthRepository, AuthService, JwtManager};
    use xboard_core::crypto::sha256_hex;
    use xboard_core::error::AppResult;
    use xboard_core::models::{Server, ServerMachine, ServerType};

    use super::*;
    use crate::response::ApiEnvelope;

    type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

    struct TestAuthRepo {
        users: Vec<AuthenticatedUser>,
        sanctum_tokens: HashMap<String, i64>,
        server_token: String,
        servers: Vec<Server>,
        machines: Vec<ServerMachine>,
    }

    impl AuthRepository for TestAuthRepo {
        fn find_user_by_id(
            &self,
            user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
            let found = self.users.iter().find(|u| u.id == user_id).cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_user_by_sanctum_hash(
            &self,
            token_sha256_hex: &str,
        ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
            let found = self
                .sanctum_tokens
                .get(token_sha256_hex)
                .and_then(|uid| self.users.iter().find(|u| u.id == *uid))
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
            let tok = self.server_token.clone();
            Box::pin(async move { Ok(Some(tok)) })
        }

        fn find_server(
            &self,
            node_id_or_code: &str,
            node_type: Option<ServerType>,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            let parsed_id = node_id_or_code.parse::<i64>().ok();
            let found = self
                .servers
                .iter()
                .filter(|s| {
                    node_type
                        .map(|nt| s.server_type == nt.as_str())
                        .unwrap_or(true)
                })
                .find(|s| s.code.as_deref() == Some(node_id_or_code) || parsed_id == Some(s.id))
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
            let found = self.machines.iter().find(|m| m.id == machine_id).cloned();
            Box::pin(async move { Ok(found) })
        }

        fn find_machine_node(
            &self,
            machine_id: i64,
            node_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<Server>>> {
            let found = self
                .servers
                .iter()
                .find(|s| {
                    s.id == node_id && s.machine_id == Some(machine_id) && s.enabled.unwrap_or(true)
                })
                .cloned();
            Box::pin(async move { Ok(found) })
        }

        fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn build_test_router() -> (Router, JwtManager, AuthenticatedUser, AuthenticatedUser) {
        let normal_user = AuthenticatedUser {
            id: 101,
            email: "member@example.com".to_string(),
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id: Some(1),
            is_admin: false,
            is_staff: false,
            banned: false,
            session_id: None,
        };

        let admin_user = AuthenticatedUser {
            id: 1,
            email: "admin@example.com".to_string(),
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id: Some(1),
            is_admin: true,
            is_staff: true,
            banned: false,
            session_id: None,
        };

        let now = Utc::now();
        let sample_server = Server {
            id: 7,
            server_type: "vless".to_string(),
            code: Some("hk-vless-01".to_string()),
            parent_id: None,
            machine_id: Some(3),
            group_ids: Json(vec![json!(1)]),
            route_ids: Json(vec![]),
            name: "HK VLESS Reality 01".to_string(),
            rate_bps: 10_000,
            rate_time_enable: false,
            rate_time_ranges: None,
            transfer_enable: None,
            u: 0,
            d: 0,
            tags: Json(vec!["HK".to_string()]),
            excludes: None,
            ips: None,
            host: "hk1.example.com".to_string(),
            port: "443".to_string(),
            server_port: 443,
            protocol_settings: Json(json!({"tls": 2})),
            custom_outbounds: None,
            custom_routes: None,
            cert_config: None,
            show: true,
            enabled: Some(true),
            sort: Some(1),
            config_version: 1,
            created_at: now,
            updated_at: now,
        };

        let sample_machine = ServerMachine {
            id: 3,
            name: "HK Dedicated Host".to_string(),
            token: "machine-secret-token-xyz".to_string(),
            notes: None,
            is_active: true,
            last_seen_at: None,
            load_status: None,
            created_at: now,
            updated_at: now,
        };

        let mut sanctum_tokens = HashMap::new();
        sanctum_tokens.insert(sha256_hex("sanctum-plain-secret-abc"), 101);

        let repo = Arc::new(TestAuthRepo {
            users: vec![normal_user.clone(), admin_user.clone()],
            sanctum_tokens,
            server_token: "global-node-token-999".to_string(),
            servers: vec![sample_server],
            machines: vec![sample_machine],
        });

        let jwt = JwtManager::new("unit-test-super-secret-jwt-key-32bytes!", 3600).unwrap();
        let auth_service = AuthService::new(repo, jwt.clone());
        let state = AppState::from_auth_only(auth_service);

        let router =
            Router::new()
                .route(
                    "/user/me",
                    get(|AuthUser(u): AuthUser| async move { ApiEnvelope::success(u.id) }),
                )
                .route(
                    "/admin/dashboard",
                    get(|AdminUser(a): AdminUser| async move { ApiEnvelope::success(a.user().id) }),
                )
                .route(
                    "/api/v1/server/UniProxy/config",
                    get(|NodeAuthV1(n): NodeAuthV1| async move {
                        ApiEnvelope::success(n.node.unwrap().id)
                    }),
                )
                .route(
                    "/api/v2/server/config",
                    get(|NodeAuthV2(n): NodeAuthV2| async move {
                        ApiEnvelope::success(n.node.unwrap().id)
                    }),
                )
                .with_state(state);

        (router, jwt, normal_user, admin_user)
    }

    #[tokio::test]
    async fn user_jwt_and_sanctum_session_extractors_succeed() {
        let (app, jwt, normal_user, _) = build_test_router();

        // 1. Stateless HS256 JWT
        let jwt_token = jwt.sign_user(&normal_user).unwrap();
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/user/me")
                    .header("Authorization", format!("Bearer {jwt_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        // 2. Legacy Sanctum `<id>|<plain>` session token
        let res_sanctum = app
            .oneshot(
                Request::builder()
                    .uri("/user/me")
                    .header("Authorization", "Bearer 42|sanctum-plain-secret-abc")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_sanctum.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_extractor_rejects_non_admin_and_allows_admin() {
        let (app, jwt, normal_user, admin_user) = build_test_router();

        let member_jwt = jwt.sign_user(&normal_user).unwrap();
        let forbidden = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/dashboard")
                    .header("Authorization", format!("Bearer {member_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let admin_jwt = jwt.sign_user(&admin_user).unwrap();
        let allowed = app
            .oneshot(
                Request::builder()
                    .uri("/admin/dashboard")
                    .header("Authorization", format!("Bearer {admin_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn node_v1_and_v2_machine_extractors_validate_tokens() {
        let (app, _, _, _) = build_test_router();

        // V1: node hk-vless-01 is bound to machine 3, so its machine token
        // authenticates it (F-05) while the global server token no longer does.
        let ok_v1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/server/UniProxy/config?token=machine-secret-token-xyz&node_id=hk-vless-01&node_type=v2node")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_v1.status(), StatusCode::OK);

        // V1 global server_token for a machine-bound node -> 403
        // policy rejection (F-05 + B11-P2-3: correct token, not
        // counted toward ip_ban)
        let global_v1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/server/UniProxy/config?token=global-node-token-999&node_id=hk-vless-01&node_type=v2node")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(global_v1.status(), StatusCode::FORBIDDEN);

        // V1 wrong token -> 422
        let bad_v1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/server/UniProxy/config?token=wrong&node_id=7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_v1.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // V2 machine_id + machine token
        let ok_v2_machine = app
            .oneshot(
                Request::builder()
                    .uri("/api/v2/server/config?machine_id=3&token=machine-secret-token-xyz&node_id=7")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_v2_machine.status(), StatusCode::OK);
    }
}
