//! IP brute-force ban blacklist log admin API (安全与风控 → IP 防爆破).
//!
//! List / manual-ban / unban over the `IP_BAN_*` keys in
//! `v2_ephemeral_kv`. Admin-only (`AdminUser` extractor + secure
//! path); POST mutations are audit-logged by the admin middleware.

use std::net::SocketAddr;

use axum::Json;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::{AppError, AppResult};
use xboard_core::security::resolve_real_client_ip;
use xboard_core::services::ip_ban::{self, IpBanConfig};

use crate::extractors::{AdminUser, FlexibleBody};
use crate::response::{ApiEnvelope, ApiResult};
use crate::state::AppState;

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct IpBanManualRequest {
    pub ip: String,
    #[serde(default)]
    pub note: Option<String>,
    /// Ban duration in minutes (default: configured ban minutes).
    #[serde(default)]
    pub minutes: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct IpBanUnbanRequest {
    pub ip: String,
}

fn core(state: &AppState) -> AppResult<&xboard_core::CoreContext> {
    state
        .core
        .as_deref()
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("CoreContext is not initialized")))
}

async fn requester_ip(
    state: &AppState,
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
) -> Option<String> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    resolve_real_client_ip(
        peer.map(|p| p.ip()),
        header("cf-connecting-ip"),
        header("x-forwarded-for"),
        header("x-real-ip"),
        &state.trusted_proxies,
        &state.cloudflare_proxies,
        state.real_ip_resolve_enabled().await,
    )
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/system/ip-ban/list",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses((status = 200, description = "Currently banned IPs", body = ApiEnvelope<Value>))
)]
pub async fn ip_ban_list(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let entries = ip_ban::list_bans(&core(&state)?.db, 500).await?;
    Ok(ApiEnvelope::success(json!({ "list": entries })))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/ip-ban/ban",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IpBanManualRequest,
    responses((status = 200, description = "Manual ban created", body = ApiEnvelope<Value>))
)]
pub async fn ip_ban_manual_ban(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    FlexibleBody(req): FlexibleBody<IpBanManualRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    let core = core(&state)?;
    let cfg = IpBanConfig::load(&core.settings).await;
    // Whitelist must be honoured even when the feature is disabled
    // (load() short-circuits to defaults then), so read it directly.
    let whitelist = if cfg.enabled {
        cfg.whitelist.clone()
    } else {
        let raw = core
            .settings
            .get_string(ip_ban::IP_BAN_WHITELIST_KEY, "")
            .await
            .unwrap_or_default();
        ip_ban::parse_whitelist(&raw)
    };
    let normalized = ip_ban::validate_manual_ban_ip(&req.ip, &whitelist)
        .map_err(|msg| AppError::validation(msg.to_string()))?;
    // Lockout guard: never ban the admin's own current address.
    if let Some(me) = requester_ip(&state, &headers, Some(peer)).await
        && ip_ban::normalize_ip_for_ban(&me) == normalized
    {
        return Err(
            AppError::validation("cannot ban your own current IP address".to_string()).into(),
        );
    }
    // cfg short-circuits to defaults while disabled; honour the
    // configured duration for manual bans either way.
    let configured_minutes = if cfg.enabled {
        cfg.ban_minutes
    } else {
        core.settings
            .get_i64(ip_ban::IP_BAN_MINUTES_KEY, ip_ban::DEFAULT_BAN_MINUTES)
            .await
            .unwrap_or(ip_ban::DEFAULT_BAN_MINUTES)
    };
    let minutes = req.minutes.unwrap_or(configured_minutes).clamp(1, 43_200);
    let note: String = req
        .note
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    ip_ban::manual_ban(&core.db, &normalized, minutes, note.trim()).await?;
    Ok(ApiEnvelope::success(
        json!({ "ip": normalized, "minutes": minutes }),
    ))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/system/ip-ban/unban",
    tag = "AdminSystem",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = IpBanUnbanRequest,
    responses((status = 200, description = "Ban lifted", body = ApiEnvelope<Value>))
)]
pub async fn ip_ban_unban(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
    FlexibleBody(req): FlexibleBody<IpBanUnbanRequest>,
) -> ApiResult<Json<ApiEnvelope<Value>>> {
    // Accept a plain IP or the list's IPv6 /64 form; anything else
    // must not reach the kv key space.
    let raw = req.ip.trim();
    let bare = raw.strip_suffix("/64").unwrap_or(raw);
    if bare.parse::<std::net::IpAddr>().is_err() {
        return Err(AppError::validation("invalid IP address".to_string()).into());
    }
    let normalized = ip_ban::normalize_ip_for_ban(bare);
    let existed = ip_ban::unban(&core(&state)?.db, &normalized).await?;
    Ok(ApiEnvelope::success(
        json!({ "ip": normalized, "existed": existed }),
    ))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(ip_ban_list))
        .routes(routes!(ip_ban_manual_ban))
        .routes(routes!(ip_ban_unban))
}
