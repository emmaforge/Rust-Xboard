use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderValue;
use axum::http::header::RETRY_AFTER;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::DefaultClock;
use governor::state::keyed::DashMapStateStore;
use governor::{Quota, RateLimiter};
use xboard_core::db::{pg_kv_del, pg_kv_get, pg_kv_incr_with_ttl, pg_kv_set};
use xboard_core::error::AppError;
use xboard_core::security::resolve_real_client_ip;
use xboard_core::services::ip_ban::{self, IpBanConfig};

use crate::response::ApiError;
use crate::state::AppState;

type KeyedLimiter = RateLimiter<String, DashMapStateStore<String>, DefaultClock>;

/// Two-tier per-IP GCRA rate limiter powered by `governor` (`H1`):
/// - `auth_limiter`: protects authentication, verification code, coupon, gift-card, and webhook endpoints.
/// - `general_limiter`: protects general user/guest/client endpoints against volumetric floods.
#[derive(Clone)]
pub struct ApiRateLimiter {
    auth_limiter: Arc<KeyedLimiter>,
    general_limiter: Arc<KeyedLimiter>,
}

impl Default for ApiRateLimiter {
    fn default() -> Self {
        Self::new(30, 60, 300, 1200)
    }
}

impl ApiRateLimiter {
    /// Constructs a two-tier keyed limiter:
    /// - `auth_burst` / `auth_per_minute`: burst & per-minute replenishment for sensitive endpoints.
    /// - `general_burst` / `general_per_minute`: burst & per-minute replenishment for general endpoints.
    pub fn new(
        auth_burst: u32,
        auth_per_minute: u32,
        general_burst: u32,
        general_per_minute: u32,
    ) -> Self {
        let auth_quota =
            Quota::per_minute(NonZeroU32::new(auth_per_minute.max(1)).expect("non-zero quota"))
                .allow_burst(NonZeroU32::new(auth_burst.max(1)).expect("non-zero burst"));

        let general_quota =
            Quota::per_minute(NonZeroU32::new(general_per_minute.max(1)).expect("non-zero quota"))
                .allow_burst(NonZeroU32::new(general_burst.max(1)).expect("non-zero burst"));

        Self {
            auth_limiter: Arc::new(RateLimiter::keyed(auth_quota)),
            general_limiter: Arc::new(RateLimiter::keyed(general_quota)),
        }
    }

    pub fn check_path(&self, ip_key: &str, path: &str) -> Result<(), u64> {
        // F-24: node endpoints (`/api/v1/server/*`, `/api/v2/server/*`, incl. the
        // WS upgrade) are NO LONGER exempt — they fall under the general tier below.
        // Nodes poll config/report on ~60 s cycles, far below 300 burst / 1200 per
        // min per IP, while a stolen node token can no longer flood unthrottled.
        // Per-node velocity caps (bytes vs link speed) remain an ops decision (F-21).
        let is_sensitive = path.starts_with("/api/v1/passport/")
            || path.starts_with("/api/v2/passport/")
            || path == "/api/v1/user/gift-card/redeem"
            || path == "/api/v1/user/gift-card/check"
            || path == "/api/v1/user/coupon/check"
            || path == "/api/v1/guest/telegram/webhook"
            // Password re-authentication endpoints (dynamic secure path,
            // so match the suffix): a stolen admin session must not get
            // the general-tier budget for password guessing.
            || path.ends_with("/config/nodeAuthRequireMachineToken")
            || path.ends_with("/twoFactor/global");

        // M34: aggregate IPv6 by /64 (and fold v4-mapped) exactly
        // like the ban keys — privacy-address rotation inside one
        // /64 must not mint a fresh budget per address.
        let key = ip_ban::normalize_ip_for_ban(ip_key);
        // L15: sensitive paths charge ONLY the auth tier (the
        // stricter one); charging general too double-counted every
        // login against the shared budget and burned auth budget on
        // requests the general tier then rejected.
        if is_sensitive {
            if self.auth_limiter.check_key(&key).is_err() {
                return Err(5);
            }
            return Ok(());
        }
        if self.general_limiter.check_key(&key).is_err() {
            return Err(2);
        }
        Ok(())
    }

    /// Evicts expired IP keys and shrinks backing DashMaps to bound long-term memory under IP churn (`Extra #11`).
    pub fn cleanup_stale(&self) {
        self.auth_limiter.retain_recent();
        self.auth_limiter.shrink_to_fit();
        self.general_limiter.retain_recent();
        self.general_limiter.shrink_to_fit();
    }
}

pub async fn api_rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    shared_rate_limit(State(Arc::new(state)), req, next).await
}

pub(crate) fn extract_client_ip(req: &Request, state: &AppState, enabled: bool) -> Option<String> {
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

pub(crate) async fn shared_rate_limit(
    State(state): State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Response {
    let enabled = state.real_ip_resolve_enabled().await;
    let ip_key =
        extract_client_ip(&req, &state, enabled).unwrap_or_else(|| "local-inproc".to_string());

    let path = req.uri().path().to_string();

    // IP brute-force ban (防爆破), default off. Config comes from the
    // cached settings store; the ban/counter state lives in PG
    // `v2_ephemeral_kv`. Only consulted when enabled, so the disabled
    // path costs one cached settings read. Machine callbacks
    // (payment notify / Telegram webhook) are exempt from panel-ban
    // enforcement and probe counting; node API paths are exempt from
    // the panel ban too but carry their own wrong-key counter/ban
    // (node paths only, see `ip_ban::is_node_key_failure`).
    let ip_ban_cfg = match &state.core {
        Some(core) => IpBanConfig::load(&core.settings).await,
        None => IpBanConfig::default(),
    };
    // Static shell assets skip ban enforcement/counting entirely:
    // the API stays blocked for a banned IP, and asset floods must
    // not each cost a ban-key DB lookup.
    let is_static_asset = path.starts_with("/assets/")
        || path.starts_with("/theme/")
        || path.starts_with("/uploads/")
        || path == "/favicon.ico";
    let ip_ban_active = ip_ban_cfg.enabled
        && !is_static_asset
        && !ip_ban::is_exempt_path(&path)
        && !ip_ban::is_exempt_ip(&ip_key, &ip_ban_cfg.whitelist);
    // L15: ban lookups fail open on DB error (availability), but
    // never silently — a broken ban store must be visible in logs.
    let panel_banned = if ip_ban_active && let Some(core) = &state.core {
        match pg_kv_get(&core.db, &ip_ban::ban_key(&ip_key)).await {
            Ok(v) => v.is_some(),
            Err(e) => {
                tracing::warn!(ip = %ip_key, error = %e, "IP ban lookup failed; failing open");
                false
            }
        }
    } else {
        false
    };
    if panel_banned {
        return ApiError(AppError::business(
            403,
            403001,
            "Your IP has been temporarily blocked due to suspicious activity.",
        ))
        .into_response();
    }
    // Node-key ban enforcement: only node paths, only its own ban
    // key. Checked before the handler so a banned IP's further
    // attempts neither reach auth nor re-count (no self-extending
    // ban). Whitelisted/private IPs are never counted or banned.
    let node_key_active = ip_ban_cfg.enabled
        && ip_ban::is_node_path(&path)
        && !ip_ban::is_exempt_ip(&ip_key, &ip_ban_cfg.whitelist);
    let node_key_banned = if node_key_active && let Some(core) = &state.core {
        match pg_kv_get(&core.db, &ip_ban::node_key_ban_key(&ip_key)).await {
            Ok(v) => v.is_some(),
            Err(e) => {
                tracing::warn!(ip = %ip_key, error = %e, "Node-key ban lookup failed; failing open");
                false
            }
        }
    } else {
        false
    };
    if node_key_banned {
        return ApiError(AppError::business(
            403,
            403001,
            "Your IP has been temporarily blocked due to suspicious activity.",
        ))
        .into_response();
    }

    if let Err(retry_secs) = state.rate_limiter.check_path(&ip_key, &path) {
        let mut resp = ApiError(AppError::TooManyRequests(
            "Too many requests, please slow down".to_string(),
        ))
        .into_response();
        if let Ok(val) = HeaderValue::from_str(&retry_secs.to_string()) {
            resp.headers_mut().insert(RETRY_AFTER, val);
        }
        return resp;
    }

    let mut response = next.run(req).await;
    // Round-7 B7-P2-6: a post-auth validation 422 (traffic report
    // shape etc.) is not wrong-key guessing. Only the legacy auth
    // 422 messages count; buffer the small error body to check.
    let mut node_auth_422 = true;
    // Round-8 B8-P2-2: correct credentials against a DISABLED
    // machine return 403/403004 -- that is not wrong-key guessing
    // and must not ban the node's IP (it would stay banned after
    // re-enable). Buffer 403 node-path bodies to tell them apart.
    let mut node_disabled_403 = false;
    if matches!(response.status().as_u16(), 403 | 422) && ip_ban::is_node_path(&path) {
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 64 * 1024)
            .await
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes);
        node_auth_422 = [
            "Invalid token",
            "token is required",
            "node_id is required",
            "node_id must be an integer",
            "machine_id is required",
            "Invalid server query parameters",
        ]
        .iter()
        .any(|m| text.contains(m));
        node_disabled_403 = text.contains("403004")
            || text.contains("Machine is disabled")
            || text.contains("Node is disabled");
        response = Response::from_parts(parts, axum::body::Body::from(bytes));
    }

    // Probe accounting: wrong-admin-secure-path guesses
    // (`/api/v2/{wrong}/...` 404) and scanner signatures accumulate
    // toward the ban threshold inside the counting window. Ordinary
    // user/client API 404s never count (see `ip_ban::is_probe`); the
    // real secure path is only resolved for 404s under `/api/v2/`,
    // the only shape that needs it to tell a guess from a correct-
    // path typo.
    let status = response.status().as_u16();
    // Node-key accounting: wrong node/machine keys (401/403 on node
    // paths) accumulate toward `ip_ban_node_key_threshold` inside
    // the counting window; a successful node request clears the
    // counter so a node with one stale endpoint but otherwise
    // correct reporting never bans itself.
    if node_key_active && let Some(core) = &state.core {
        if ip_ban::is_node_key_failure(&path, status)
            && (status != 422 || node_auth_422)
            && !node_disabled_403
        {
            if let Ok(count) = pg_kv_incr_with_ttl(
                &core.db,
                &ip_ban::node_key_fail_count_key(&ip_key),
                ip_ban_cfg.window_ttl_secs(),
            )
            .await
                && count >= ip_ban_cfg.node_key_threshold
            {
                let rec = ip_ban::BanRecord::new(
                    ip_ban::BAN_REASON_NODE_KEY,
                    count,
                    ip_ban_cfg.window_minutes,
                    "",
                );
                let _ = pg_kv_set(
                    &core.db,
                    &ip_ban::node_key_ban_key(&ip_key),
                    &rec.encode(),
                    ip_ban_cfg.ban_ttl_secs(),
                )
                .await;
                tracing::warn!(ip = %ip_key, count, ban_minutes = ip_ban_cfg.ban_minutes, "IP banned from node API: wrong node key threshold reached");
            }
        } else if ip_ban::is_node_key_success(&path, status) {
            let _ = pg_kv_del(&core.db, &ip_ban::node_key_fail_count_key(&ip_key)).await;
        }
    }
    // Cheap pre-check with a sentinel secure path that no real
    // segment can equal: legit segments and ordinary API 404s
    // return false here, so resolving the secure path / app_url /
    // subscribe path (settings reads) only happens for plausible
    // probes. The real check below re-runs with the resolved
    // values, which can only turn a candidate back off (correct
    // secure path, theme entry, subscribe path). M40: an empty
    // resolved secure path (settings failure) counts nothing.
    let probe_candidate = ip_ban_active
        && (status == 200 || status == 404)
        && ip_ban::is_probe(&path, status, "\u{0}unresolved", &[]);
    let secure_path = if probe_candidate {
        match &state.admin {
            Some(admin) => admin.resolve_secure_path().await.unwrap_or_default(),
            None => String::new(),
        }
    } else {
        String::new()
    };
    // Theme entry segment (from app_url path) and custom subscribe
    // path are legitimate top-level segments, never guesses.
    let mut extra_exempt: Vec<String> = Vec::new();
    if probe_candidate && !path.starts_with("/api/") {
        if let Some(core) = &state.core
            && let Ok(app_url) = core.settings.get_string("app_url", "").await
            && let Some(seg) = app_url
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split_once('/'))
                .map(|(_, p)| p.trim_matches('/').to_string())
            && !seg.is_empty()
        {
            // M40: full (possibly multi-segment) entry path.
            extra_exempt.push(seg);
        }
        if let Some(client) = &state.client
            && let Ok(sp) = client.resolve_subscribe_path().await
            && !sp.trim_matches('/').is_empty()
        {
            extra_exempt.push(sp.trim_matches('/').to_string());
        }
    }
    let extra_refs: Vec<&str> = extra_exempt.iter().map(String::as_str).collect();
    if ip_ban_active
        && ip_ban::is_probe(&path, status, &secure_path, &extra_refs)
        && let Some(core) = &state.core
        && let Ok(count) = pg_kv_incr_with_ttl(
            &core.db,
            &ip_ban::probe_count_key(&ip_key),
            ip_ban_cfg.window_ttl_secs(),
        )
        .await
        && count >= ip_ban_cfg.probe_threshold
    {
        let rec = ip_ban::BanRecord::new(
            ip_ban::BAN_REASON_PROBE,
            count,
            ip_ban_cfg.window_minutes,
            "",
        );
        let _ = pg_kv_set(
            &core.db,
            &ip_ban::ban_key(&ip_key),
            &rec.encode(),
            ip_ban_cfg.ban_ttl_secs(),
        )
        .await;
        tracing::warn!(ip = %ip_key, count, ban_minutes = ip_ban_cfg.ban_minutes, "IP banned: probe threshold reached");
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-24: node routes (config/user/report/push/status + WS upgrade) must hit the
    /// limiter and return 429 (`Err`) once the per-IP budget is exhausted.
    #[test]
    fn node_routes_are_rate_limited_after_budget_exhausted() {
        let limiter = ApiRateLimiter::new(30, 60, 2, 2);
        let node_paths = [
            "/api/v1/server/UniProxy/config",
            "/api/v1/server/UniProxy/user",
            "/api/v1/server/UniProxy/push",
            "/api/v1/server/UniProxy/status",
            "/api/v2/server/report",
            "/api/v2/server/config",
            "/api/v2/server/ws",
        ];
        // Burst of 2 is honoured across node paths for one IP.
        assert!(limiter.check_path("10.0.0.1", node_paths[0]).is_ok());
        assert!(limiter.check_path("10.0.0.1", node_paths[4]).is_ok());
        // Every further node request from the same IP is limited, on any node path.
        for path in node_paths {
            assert!(
                limiter.check_path("10.0.0.1", path).is_err(),
                "expected 429 for {path} after budget exhausted"
            );
        }
        // A different IP is unaffected (per-IP keying).
        assert!(limiter.check_path("10.0.0.2", node_paths[0]).is_ok());
    }

    #[test]
    fn sensitive_paths_charge_only_auth_tier() {
        // L15: no double charge — a login must not burn the general
        // budget, and the auth tier still caps logins.
        let limiter = ApiRateLimiter::new(1, 1, 1, 1);
        assert!(
            limiter
                .check_path("10.0.0.9", "/api/v1/passport/auth/login")
                .is_ok()
        );
        assert!(
            limiter
                .check_path("10.0.0.9", "/api/v1/passport/auth/login")
                .is_err()
        );
        assert!(
            limiter
                .check_path("10.0.0.9", "/api/v1/client/subscribe")
                .is_ok()
        );
    }

    #[test]
    fn ipv6_addresses_aggregate_by_slash64() {
        // M34: rotating privacy addresses in one /64 share a budget.
        let limiter = ApiRateLimiter::new(30, 60, 2, 2);
        assert!(
            limiter
                .check_path("2001:4860:1:2::1", "/api/v1/client/subscribe")
                .is_ok()
        );
        assert!(
            limiter
                .check_path("2001:4860:1:2:ffff::9", "/api/v1/client/subscribe")
                .is_ok()
        );
        assert!(
            limiter
                .check_path("2001:4860:1:2::3", "/api/v1/client/subscribe")
                .is_err()
        );
        // A different /64 is a different budget.
        assert!(
            limiter
                .check_path("2001:4860:1:3::1", "/api/v1/client/subscribe")
                .is_ok()
        );
    }

    #[test]
    fn password_reauth_endpoints_use_sensitive_tier() {
        let limiter = ApiRateLimiter::new(1, 1, 100, 100);
        assert!(
            limiter
                .check_path(
                    "10.0.0.10",
                    "/api/v2/example/config/nodeAuthRequireMachineToken"
                )
                .is_ok()
        );
        assert!(
            limiter
                .check_path(
                    "10.0.0.10",
                    "/api/v2/example/config/nodeAuthRequireMachineToken"
                )
                .is_err()
        );
    }
}
