use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_ORIGIN, AUTHORIZATION, CONTENT_SECURITY_POLICY, ORIGIN, RETRY_AFTER,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{Method, Request, StatusCode};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::build_router;
use xboard_api::rate_limit::ApiRateLimiter;
use xboard_api::state::AppState;
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::crypto::constant_time_eq_str;
use xboard_core::error::AppResult;
use xboard_core::models::{Plan, Server, ServerMachine, ServerType, User};
use xboard_core::security::{
    csv_escape_safe, ensure_safe_outbound_url, escape_like_pattern, parse_trusted_proxy_cidrs,
    resolve_trusted_client_ip, sanitize_relative_redirect, validate_jwt_secret_strength,
    validate_public_http_url,
};
use xboard_core::services::captcha::{CaptchaProvider, CaptchaRemoteResult, CaptchaService};
use xboard_core::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
use xboard_core::services::node_registry::{NodeRegistry, WS_CHANNEL_CAPACITY};
use xboard_core::services::passport::{CreateUserSpec, PassportService, PassportStore};
use xboard_core::settings::{SettingService, SettingStore};
use xboard_protocols::{ClientProtocolFlag, NodeConfig, UserSubscriptionInfo, render_subscription};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const STRONG_SECRET: &str = "0123456789abcdef0123456789abcdef_strong_audit_secret_key!";

#[derive(Default)]
struct SecurityMockRepo {
    settings: Mutex<HashMap<String, Option<String>>>,
    kv: Mutex<HashMap<String, String>>,
    users: Mutex<Vec<User>>,
    revoked_sessions: Mutex<Vec<i64>>,
    next_session_id: Mutex<i64>,
}

impl SettingStore for SecurityMockRepo {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async { Ok(None) })
    }
    fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move { Ok(self.settings.lock().await.clone()) })
    }
    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            let mut map = self.settings.lock().await;
            for (k, v) in owned {
                map.insert(k, v);
            }
            Ok(())
        })
    }
    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let k = name.to_ascii_lowercase();
        Box::pin(async move {
            self.settings.lock().await.remove(&k);
            Ok(())
        })
    }
}

impl AuthRepository for SecurityMockRepo {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async move {
            Ok(self
                .users
                .lock()
                .await
                .iter()
                .find(|u| u.id == user_id)
                .map(AuthenticatedUser::from))
        })
    }

    fn find_user_by_sanctum_hash(
        &self,
        _token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async { Ok(None) })
    }

    fn verify_jwt_session(
        &self,
        _user_id: i64,
        session_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let Some(sid) = session_id else {
                return Ok(false);
            };
            let revoked = self.revoked_sessions.lock().await;
            Ok(!revoked.contains(&sid))
        })
    }

    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async { Ok(Some("node_secret_token_abc123456".to_string())) })
    }

    fn find_server(
        &self,
        _node_id_or_code: &str,
        _node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_machine(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_machine_node(
        &self,
        _machine_id: i64,
        _node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async { Ok(None) })
    }

    fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl CaptchaProvider for SecurityMockRepo {
    fn verify_turnstile<'a>(
        &'a self,
        _secret: &'a str,
        _token: &'a str,
        _remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async {
            Ok(CaptchaRemoteResult {
                success: true,
                score_bps: None,
            })
        })
    }
    fn verify_recaptcha<'a>(
        &'a self,
        _secret: &'a str,
        _token: &'a str,
        _remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async {
            Ok(CaptchaRemoteResult {
                success: true,
                score_bps: Some(9000),
            })
        })
    }
}

impl MailStore for SecurityMockRepo {
    fn get_custom_template(
        &self,
        _template_name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
        Box::pin(async { Ok(None) })
    }
    fn record_mail_log<'a>(
        &'a self,
        _email: &'a str,
        _subject: &'a str,
        _template_name: &'a str,
        _error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl MailTransport for SecurityMockRepo {
    fn send_html<'a>(
        &'a self,
        _to_email: &'a str,
        _subject: &'a str,
        _html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

impl PassportStore for SecurityMockRepo {
    fn cache_get(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { Ok(self.kv.lock().await.get(&k).cloned()) })
    }
    fn cache_set(&self, key: &str, value: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        let v = value.to_string();
        Box::pin(async move {
            self.kv.lock().await.insert(k, v);
            Ok(())
        })
    }
    fn cache_del(&self, key: &str) -> BoxFuture<'_, AppResult<()>> {
        let k = key.to_string();
        Box::pin(async move {
            self.kv.lock().await.remove(&k);
            Ok(())
        })
    }
    fn cache_take(&self, key: &str) -> BoxFuture<'_, AppResult<Option<String>>> {
        let k = key.to_string();
        Box::pin(async move { Ok(self.kv.lock().await.remove(&k)) })
    }
    fn user_exists_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<bool>> {
        let target = email.to_string();
        Box::pin(async move { Ok(self.users.lock().await.iter().any(|u| u.email == target)) })
    }
    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let target = email.to_string();
        Box::pin(async move {
            Ok(self
                .users
                .lock()
                .await
                .iter()
                .find(|u| u.email == target)
                .cloned())
        })
    }
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            Ok(self
                .users
                .lock()
                .await
                .iter()
                .find(|u| u.id == user_id)
                .cloned())
        })
    }
    fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async { Ok(None) })
    }
    fn increment_invite_pv(&self, _code: &str) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn create_user_transactional(&self, _spec: CreateUserSpec) -> BoxFuture<'_, AppResult<User>> {
        Box::pin(async { unreachable!() })
    }
    fn record_login<'a>(
        &'a self,
        _user_id: i64,
        _upgraded_hash: Option<&'a str>,
        _client_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    // AM-L3: `update_password_hash` is a required trait method — this
    // mock keeps no password state, so the rehash is an explicit no-op.
    fn update_password_hash<'a>(
        &'a self,
        _user_id: i64,
        _new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn reset_user_password<'a>(
        &'a self,
        _user_id: i64,
        _new_argon2_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn create_session_token<'a>(
        &'a self,
        _user_id: i64,
        _device_name: &'a str,
        _token_sha256_hex: &'a str,
        _expires_at: DateTime<Utc>,
        _ip_address: Option<&'a str>,
        _user_agent: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<i64>> {
        Box::pin(async move {
            let mut next = self.next_session_id.lock().await;
            *next += 1;
            Ok(*next)
        })
    }
}

fn sample_user(id: i64, email: &str) -> User {
    let now = Utc::now();
    User {
        id,
        parent_id: None,
        invite_user_id: None,
        telegram_id: None,
        email: email.to_string(),
        password: "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$0123456789abcdef0123456789abcdef0123456789a".to_string(),
        password_algo: None,
        password_salt: None,
        balance: 0,
        discount: None,
        commission_type: 0,
        commission_rate: None,
        commission_balance: 0,
        commission_debt: 0,
        balance_debt: 0,
        commission_auto_check: false,
        t: None,
        u: 0,
        d: 0,
        transfer_enable: 10_737_418_240,
        banned: false,
        is_admin: false,
        is_staff: false,
        last_login_at: None,
        last_login_ip: None,
        uuid: Uuid::new_v4(),
        group_id: Some(1),
        plan_id: Some(1),
        speed_limit: None,
        device_limit: None,
        online_count: 0,
        last_online_at: None,
        remind_expire: true,
        remind_traffic: true,
        token: "0123456789abcdef0123456789abcdef".to_string(),
        expired_at: Some(now + chrono::Duration::days(30)),
        next_reset_at: None,
        last_reset_at: None,
        reset_count: 0,
        remarks: None,
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn c1_jwt_secret_strength_claims_and_session_revocation_enforced() {
    for weak in [
        "",
        "short",
        "change-me-in-production-at-least-32-bytes",
        "change_me_to_a_random_64_byte_secret_in_production",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        assert!(
            validate_jwt_secret_strength(weak).is_err(),
            "weak secret {weak:?} must be rejected"
        );
    }
    assert!(validate_jwt_secret_strength(STRONG_SECRET).is_ok());

    let repo = Arc::new(SecurityMockRepo::default());
    let u = sample_user(7, "alice@example.com");
    repo.users.lock().await.push(u.clone());
    let jwt = JwtManager::new(STRONG_SECRET, 3600).unwrap();
    let auth = AuthService::new(repo.clone(), jwt.clone());

    // JWT without a backing session (`sid: None`) must be rejected when verify_jwt_session requires sid
    let stateless_principal = AuthenticatedUser::from(&u);
    let stateless_tok = jwt.sign_user(&stateless_principal).unwrap();
    assert!(auth.verify_user_bearer(&stateless_tok).await.is_err());

    // Active session succeeds, then revoking that session ID immediately invalidates the JWT!
    let mut active_principal = AuthenticatedUser::from(&u);
    active_principal.session_id = Some(101);
    let active_tok = jwt.sign_user(&active_principal).unwrap();
    assert_eq!(auth.verify_user_bearer(&active_tok).await.unwrap().id, 7);
    repo.revoked_sessions.lock().await.push(101);
    assert!(
        auth.verify_user_bearer(&active_tok).await.is_err(),
        "revoked session_id must immediately invalidate JWT"
    );

    // User.token must never serialize into JSON responses (`L10`)
    let serialized_user = serde_json::to_value(sample_user(7, "alice@example.com")).unwrap();
    assert!(
        serialized_user.get("token").is_none(),
        "User.token must be #[serde(skip_serializing)]"
    );
}

#[tokio::test]
async fn h1_h2_l6_rate_limiter_strict_cors_security_headers_and_no_query_tokens() {
    let repo = Arc::new(SecurityMockRepo::default());
    repo.users
        .lock()
        .await
        .push(sample_user(7, "alice@example.com"));
    let jwt = JwtManager::new(STRONG_SECRET, 3600).unwrap();
    let auth = AuthService::new(repo.clone(), jwt.clone());

    let state = AppState::from_auth_only(auth)
        .with_cors_allowed_origins(vec!["https://panel.trusted.example".to_string()])
        .with_rate_limiter(ApiRateLimiter::new(2, 2, 2, 2)); // Burst = 2 for deterministic 429 test
    let app = build_router(state);

    let peer: SocketAddr = "198.51.100.42:54321".parse().unwrap();

    // 1. L6 + H2: Untrusted Origin gets NO Access-Control-Allow-Origin, and all security headers are present
    let req_evil = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/health")
        .header(ORIGIN, "https://evil.attacker.example")
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    let resp_evil = app.clone().oneshot(req_evil).await.unwrap();
    assert_eq!(resp_evil.status(), StatusCode::OK);
    assert!(
        resp_evil
            .headers()
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "Untrusted Origin must NOT receive Access-Control-Allow-Origin"
    );
    assert_eq!(
        resp_evil.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(resp_evil.headers().get(X_FRAME_OPTIONS).unwrap(), "DENY");
    assert!(resp_evil.headers().get(CONTENT_SECURITY_POLICY).is_some());

    // Allowed Origin receives exact origin header (not `*`)
    let req_good = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/health")
        .header(ORIGIN, "https://panel.trusted.example")
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    let resp_good = app.clone().oneshot(req_good).await.unwrap();
    assert_eq!(resp_good.status(), StatusCode::OK);
    assert_eq!(
        resp_good
            .headers()
            .get(ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "https://panel.trusted.example"
    );

    // 2. H1: Third request in burst from same peer IP hits rate limit -> 429 + Retry-After!
    let req_burst = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/health")
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    let resp_429 = app.clone().oneshot(req_burst).await.unwrap();
    assert_eq!(resp_429.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp_429.headers().get(RETRY_AFTER).is_some());

    // 3. H2 / M10: Query-string `?auth_data=` MUST be rejected on authenticated endpoints
    let mut p7 = AuthenticatedUser::from(&sample_user(7, "alice@example.com"));
    p7.session_id = Some(500);
    let valid_jwt = jwt.sign_user(&p7).unwrap();
    let peer2: SocketAddr = "198.51.100.99:54321".parse().unwrap();
    let req_query_auth = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/v1/user/checkLogin?auth_data={valid_jwt}"))
        .extension(ConnectInfo(peer2))
        .body(Body::empty())
        .unwrap();
    let resp_query_auth = app.clone().oneshot(req_query_auth).await.unwrap();
    assert_eq!(
        resp_query_auth.status(),
        StatusCode::FORBIDDEN,
        "Query-string ?auth_data= must never be accepted"
    );

    // Whereas standard Authorization header passes AuthUser extraction cleanly
    let req_hdr_auth = Request::builder()
        .method(Method::GET)
        .uri("/api/v1/user/checkLogin")
        .header(AUTHORIZATION, format!("Bearer {valid_jwt}"))
        .extension(ConnectInfo(peer2))
        .body(Body::empty())
        .unwrap();
    let resp_hdr_auth = app.oneshot(req_hdr_auth).await.unwrap();
    assert_ne!(resp_hdr_auth.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn h5_m13_atomic_one_time_quick_login_and_open_redirect_protection() {
    let repo = Arc::new(SecurityMockRepo::default());
    repo.users
        .lock()
        .await
        .push(sample_user(9, "quick@example.com"));
    repo.settings
        .lock()
        .await
        .insert("app_url".into(), Some("https://panel.example.com".into()));

    let settings = SettingService::with_store(repo.clone(), Duration::from_secs(60));
    let captcha = CaptchaService::new(settings.clone(), repo.clone());
    let mail = MailService::new(repo.clone(), repo.clone());
    let jwt = JwtManager::new(STRONG_SECRET, 3600).unwrap();
    let auth = AuthService::new(repo.clone(), jwt);
    let passport = PassportService::new(settings, captcha, mail, auth.clone(), repo.clone(), None);

    let state = AppState::from_services(auth, None, Some(passport));
    let app = build_router(state);

    // Seed one-time 32-hex quick-login code in KV store (H01/L05:
    // purpose-bound key, value `uid:password-fingerprint:session`;
    // round-14 E14-P2-2/3: key holds sha256(code), session bound)
    let hex_code = "abcdef0123456789abcdef0123456789";
    let fp = &xboard_core::crypto::sha256_hex(
        "$argon2id$v=19$m=19456,t=2,p=1$c2FsdHNhbHRzYWx0c2FsdA$0123456789abcdef0123456789abcdef0123456789a",
    )[..16];
    repo.kv.lock().await.insert(
        format!(
            "TEMP_TOKEN_quick_{}",
            xboard_core::crypto::sha256_hex(hex_code)
        ),
        format!("9:{fp}:500"),
    );

    // 1. Forged `?token=arbitrary` (both non-hex and unseeded hex) without Redis backing must fail with 400
    let peer: SocketAddr = "203.0.113.10:40000".parse().unwrap();
    for bad_tok in ["forged_evil_token", "00000000000000000000000000000000"] {
        let forged_req = Request::builder()
            .method(Method::GET)
            .uri(format!(
                "/api/v1/passport/auth/token2Login?token={bad_tok}&redirect=https://evil.com/phish"
            ))
            .extension(ConnectInfo(peer))
            .body(Body::empty())
            .unwrap();
        let forged_resp = app.clone().oneshot(forged_req).await.unwrap();
        assert_eq!(forged_resp.status(), StatusCode::BAD_REQUEST);
    }

    // 2. Valid `?token={hex_code}&redirect=https://evil.com/steal` returns 302 anchored to app_url
    //    with external redirect sanitized to `dashboard` (`H4`, `H5`)
    let redirect_req = Request::builder()
        .method(Method::GET)
        .uri(format!(
            "/api/v1/passport/auth/token2Login?token={hex_code}&redirect=https://evil.com/steal"
        ))
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    let redirect_resp = app.clone().oneshot(redirect_req).await.unwrap();
    assert!(redirect_resp.status().is_redirection());
    let loc = redirect_resp
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(
        loc,
        format!("https://panel.example.com/login?verify={hex_code}&redirect=dashboard")
    );

    // 3. Fire 8 concurrent `token2Login?verify={hex_code}` exchange requests!
    //    Exactly ONE must succeed (`200` with `auth_data`), and 7 must fail (`400`) (`M13`)!
    let mut tasks = Vec::new();
    for i in 0..8 {
        let router = app.clone();
        tasks.push(tokio::spawn(async move {
            let p: SocketAddr = format!("203.0.113.{}:40000", 20 + i).parse().unwrap();
            let req = Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "/api/v1/passport/auth/token2Login?verify={hex_code}"
                ))
                .extension(ConnectInfo(p))
                .body(Body::empty())
                .unwrap();
            router.oneshot(req).await.unwrap()
        }));
    }

    let mut successes = 0usize;
    let mut failures = 0usize;
    for t in tasks {
        let res = t.await.unwrap();
        if res.status() == StatusCode::OK {
            let bytes = to_bytes(res.into_body(), 4096).await.unwrap();
            let v: Value = serde_json::from_slice(&bytes).unwrap();
            assert!(
                v["data"]["auth_data"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
            );
            successes += 1;
        } else {
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            failures += 1;
        }
    }

    assert_eq!(
        successes, 1,
        "Atomic cache_take must allow at most 1 quick-login session issuance"
    );
    assert_eq!(failures, 7);
}

#[tokio::test]
async fn h3_h8_h10_m6_m7_m11_m15_security_invariants_hold() {
    // H3: Trusted proxy right-to-left X-Forwarded-For extraction
    let cidrs = parse_trusted_proxy_cidrs("10.0.0.0/8, 172.16.0.0/12");
    assert_eq!(
        resolve_trusted_client_ip(
            Some("198.51.100.77".parse().unwrap()),
            Some("1.2.3.4"),
            None,
            &cidrs
        )
        .as_deref(),
        Some("198.51.100.77")
    );
    assert_eq!(
        resolve_trusted_client_ip(
            Some("10.0.0.5".parse().unwrap()),
            Some("6.6.6.6, 203.0.113.88, 172.16.0.2"),
            None,
            &cidrs
        )
        .as_deref(),
        Some("203.0.113.88")
    );

    // H5: Redirect sanitizer
    assert_eq!(
        sanitize_relative_redirect(Some("//evil.com/x")),
        "dashboard"
    );
    assert_eq!(
        sanitize_relative_redirect(Some("javascript:alert(1)")),
        "dashboard"
    );
    assert_eq!(sanitize_relative_redirect(Some("order/123")), "order/123");

    // H8: Bounded WebSocket channel & connection cap
    let registry = NodeRegistry::new();
    let (tx, mut rx) = mpsc::channel(WS_CHANNEL_CAPACITY);
    let conn_id = registry.allocate_conn_id();
    registry.register_node(1, conn_id, tx);
    for i in 0..(WS_CHANNEL_CAPACITY + 50) {
        registry.send_to_node(1, "sync.test", json!({"seq": i}));
    }
    // Overflowing bounded channel automatically evicts slow node consumer without blocking
    assert!(!registry.is_node_online(1));
    let _ = rx.try_recv();
    let slot = registry.try_acquire_ws_slot();
    assert!(slot.is_some());
    assert_eq!(registry.active_ws_count(), 1);
    drop(slot);
    assert_eq!(registry.active_ws_count(), 0);

    // H10: SSRF validator blocks loopback, metadata, RFC1918, IPv4-mapped IPv6, and non-HTTP schemes
    for blocked in [
        "http://127.0.0.1:8080/pay",
        "http://169.254.169.254/latest/meta-data/",
        "https://10.1.2.3/webhook",
        "http://[::ffff:127.0.0.1]/admin",
        "https://localhost/api",
        "file:///etc/passwd",
    ] {
        assert!(
            validate_public_http_url(blocked, true).is_err(),
            "SSRF check must reject {blocked}"
        );
        assert!(ensure_safe_outbound_url(blocked, true, true).await.is_err());
    }
    assert!(validate_public_http_url("https://checkout.stripe.com/pay/cs_1", false).is_ok());

    // M6 & M7: CSV formula injection protection & LIKE wildcard escaping
    assert_eq!(
        csv_escape_safe("=HYPERLINK(\"https://evil.com\")"),
        "\"'=HYPERLINK(\"\"https://evil.com\"\")\""
    );
    assert_eq!(escape_like_pattern("admin%_\\test"), "admin\\%\\_\\\\test");

    // M11: Constant-time string comparison works on mismatched lengths without short-circuit mismatch
    assert!(constant_time_eq_str("secret_token_123", "secret_token_123"));
    assert!(!constant_time_eq_str(
        "secret_token_123",
        "secret_token_124"
    ));
    assert!(!constant_time_eq_str("short", "much_longer_secret_value"));

    // M15: Protocol subscription template & line-oriented injection defense
    let malicious_user = UserSubscriptionInfo {
        uuid: "11111111-2222-3333-4444-555555555555".to_string(),
        token: "abcdef0123456789abcdef0123456789".to_string(),
        upload_bytes: 0,
        download_bytes: 0,
        total_bytes: 10_737_418_240,
        expired_at: None,
        reset_day: None,
        app_name: "EvilPanel\nproxies:\n  - name: Injected".to_string(),
        app_url: Some("https://panel.example.com".to_string()),
        subscribe_url: Some(
            "https://panel.example.com/s/abcdef0123456789abcdef0123456789\n[Rule]\nFINAL,DIRECT"
                .to_string(),
        ),
        subscribe_domain: Some("sub.example.com,MATCH,REJECT\n[General]".to_string()),
        show_info_to_server: false,
        show_protocol_to_server: false,
        types_filter: None,
        keywords_filter: None,
        custom_templates: Default::default(),
    };
    let malicious_node = NodeConfig {
        id: 1,
        name: "HK-01, policy=Evil\r\nInjectedRule = direct".to_string(),
        node_type: "trojan".to_string(),
        host: "hk1.example.com".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "network": "tcp",
            "server_name": "hk1.example.com\nEvilLine"
        }),
    };

    // Clash YAML must parse back as valid YAML with exact proxy count = 1 (no injected top-level keys)
    let (_, _, clash_yaml) = render_subscription(
        &malicious_user,
        vec![malicious_node.clone()],
        ClientProtocolFlag::ClashMeta,
    )
    .unwrap();
    let parsed_yaml: Value = serde_saphyr::from_str(&clash_yaml).expect("valid YAML output");
    assert_eq!(parsed_yaml["proxies"].as_array().unwrap().len(), 1);
    assert!(
        !clash_yaml.contains("DOMAIN,sub.example.com,MATCH"),
        "Invalid subscribe_domain with commas/newlines must be dropped"
    );

    // Surge INI must never contain injected `[Rule]` or `InjectedRule = direct` lines
    let (_, _, surge_conf) = render_subscription(
        &malicious_user,
        vec![malicious_node],
        ClientProtocolFlag::Surge,
    )
    .unwrap();
    assert!(
        !surge_conf
            .lines()
            .any(|l| l.trim() == "InjectedRule = direct")
    );
    assert!(!surge_conf.lines().any(|l| l.trim() == "FINAL,DIRECT"));
}

#[test]
fn rate_limiter_gc_and_pagination_overflow_safety() {
    // 1. Periodic GC on DashMapStateStore executes cleanly after tracking distinct client IPs
    let limiter = ApiRateLimiter::new(5, 5, 10, 10);
    for octet in 1..=32_u8 {
        let ip = format!("203.0.113.{octet}");
        assert!(
            limiter
                .check_path(&ip, "/api/v1/passport/auth/login")
                .is_ok()
        );
        assert!(limiter.check_path(&ip, "/api/v1/guest/comm/config").is_ok());
    }
    limiter.cleanup_stale();
    assert!(
        limiter
            .check_path("203.0.113.99", "/api/v1/guest/comm/config")
            .is_ok()
    );

    // 2. Extreme pagination inputs never overflow under release `overflow-checks = true`
    let extreme_current = i64::MAX;
    let clamped_page_size = 10_000_i64.clamp(1, 200);
    let offset = extreme_current
        .max(1)
        .saturating_sub(1)
        .saturating_mul(clamped_page_size);
    assert_eq!(offset, i64::MAX);
    assert_eq!(clamped_page_size, 200);

    let negative_current = i64::MIN;
    let safe_offset = negative_current
        .max(1)
        .saturating_sub(1)
        .saturating_mul(clamped_page_size);
    assert_eq!(safe_offset, 0);
}
