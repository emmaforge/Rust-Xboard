use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::sync::{Arc, LazyLock};

use axum::Json;
use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HOST, USER_AGENT};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use tokio::sync::Semaphore;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::AppError;
use xboard_core::security::{IpCidr, resolve_trusted_scheme};
use xboard_core::services::client::{
    ClientAppVersionResponse, ClientService, ClientSubscribeQuery, ClientTokenQuery,
    ResolvedClientNode, RiskPrecheckOutcome, SubscribeAbuseEvent, SubscribeFetchMeta,
    SubscribeGuardDecision,
};
use xboard_core::services::telegram::escape_markdown;

use crate::extractors::{ClientIp, PeerIp};
use crate::response::{ApiEnvelope, ApiError};
use crate::state::AppState;
use xboard_protocols::{
    ClientProtocolFlag, NodeConfig, TemplateOverrides, UserSubscriptionInfo,
    clash::render_app_clash_config, render_subscription, render_subscription_headers,
    resolve_client_info,
};

/// Bounded concurrency cap for CPU-heavy YAML/JSON subscription rendering on `spawn_blocking`.
static SUBSCRIBE_RENDER_SEMAPHORE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cap = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .saturating_mul(2)
        .clamp(4, 32);
    Arc::new(Semaphore::new(cap))
});

fn is_heavy_subscription_render(node_count: usize, ua_or_flag: &str) -> bool {
    if node_count >= 64 {
        return true;
    }
    matches!(
        resolve_client_info(ua_or_flag.into()).protocol,
        ClientProtocolFlag::Clash
            | ClientProtocolFlag::ClashMeta
            | ClientProtocolFlag::Stash
            | ClientProtocolFlag::SingBox
    )
}

fn to_protocol_node(n: ResolvedClientNode) -> NodeConfig {
    NodeConfig {
        id: n.id,
        name: n.name,
        node_type: n.node_type,
        host: n.host,
        port: n.port,
        ports: n.ports,
        password: None,
        created_at: n.created_at,
        tags: n.tags,
        protocol_settings: n.protocol_settings,
    }
}

/// Builds the request origin used as the subscription-URL base when `app_url` /
/// `subscribe_url` are unset (B-L-10 / C-L3). The raw `Host` header is
/// attacker-controlled and validated here: the constructed origin must parse
/// as a bare `scheme://host[:port]` URL with no userinfo, path, query,
/// fragment or whitespace. An invalid origin is dropped (`None`) instead of
/// being embedded in subscription links, so a forged Host can never mint
/// links to an attacker domain. Note this is deliberately NOT the
/// public-URL validator: a self-hosted panel legitimately runs on a private
/// IP / localhost.
///
/// Audit #29: the scheme comes from `X-Forwarded-Proto` ONLY when the
/// direct TCP peer is a trusted proxy (`resolve_trusted_scheme`, same rule
/// as the `RequestOrigin`/`RequestHostOrigin` extractors) — trusting the
/// header unconditionally let any client mint `https://` subscription
/// links (or downgrade a real `https` deployment to `http`).
fn resolve_request_origin<'a>(
    headers: &'a HeaderMap,
    peer_ip: Option<IpAddr>,
    trusted_proxies: &[IpCidr],
) -> (Option<&'a str>, Option<String>) {
    let host = headers.get(HOST).and_then(|v| v.to_str().ok());
    let scheme = resolve_trusted_scheme(
        peer_ip,
        headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok()),
        trusted_proxies,
    );
    let origin = host.and_then(|h| {
        if h.is_empty()
            || h.bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            || h.contains('@')
            || h.contains('/')
            || h.contains('?')
            || h.contains('#')
        {
            return None;
        }
        let candidate = format!("{scheme}://{h}");
        let parsed = url::Url::parse(&candidate).ok()?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.path() != "/"
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return None;
        }
        Some(candidate)
    });
    (host, origin)
}

/// What a risk `Allow` carries for finalisation once the response is
/// known: the allow event id plus the burn arm info
/// `(user_id, token_hash, delay_seconds)` when burn is enabled.
type RiskAllowInfo = (i64, Option<(i64, String, i64)>);

/// M39: subscription payloads (and their errors) must never be
/// cached by intermediaries/browsers — they carry node credentials.
fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// M39: error exits from subscribe/getConfig carry no-store too —
/// `Err(ApiError)` would bypass the header (found on staging
/// 2026-12-28: token-error responses were cacheable).
fn no_store_err(err: ApiError) -> Response {
    no_store(err.into_response())
}

/// H03: shared risk gate for subscribe AND getConfig (v1/v2) — the
/// app-config endpoints used to bypass risk/guard/logging entirely.
/// `Err(response)` is the early-return response (already no-store).
async fn risk_gate(
    state: &AppState,
    client_svc: &ClientService,
    token: &str,
    real_ip: Option<String>,
    user_agent: Option<String>,
) -> Result<Option<RiskAllowInfo>, Box<Response>> {
    match client_svc
        .precheck_subscribe_risk(token, real_ip, user_agent)
        .await
    {
        Ok(RiskPrecheckOutcome::Skipped) => Ok(None),
        Ok(RiskPrecheckOutcome::Expired) => {
            let mut res = (StatusCode::FORBIDDEN, "订阅链接已失效，请重新获取").into_response();
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Err(Box::new(no_store(res)))
        }
        Ok(RiskPrecheckOutcome::Deny {
            reason,
            retry_after,
            ..
        }) => {
            let (status, message) = if reason == "rate_limit" {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    "订阅拉取过于频繁，请稍后重试",
                )
            } else {
                (StatusCode::FORBIDDEN, "订阅请求受到风控限制")
            };
            let mut res = (status, message).into_response();
            if let Some(retry) = retry_after
                && let Ok(v) = HeaderValue::from_str(&retry.to_string())
            {
                res.headers_mut().insert("retry-after", v);
            }
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Err(Box::new(no_store(res)))
        }
        Ok(RiskPrecheckOutcome::Allow { event_id, burn }) => Ok(Some((event_id, burn))),
        Err(err) => {
            tracing::error!(error = %err, "subscribe risk precheck failed; failing closed");
            spawn_subscribe_infra_alert(state, "风控预检", &err);
            let mut res = (
                StatusCode::SERVICE_UNAVAILABLE,
                "订阅服务暂时不可用，请稍后重试",
            )
                .into_response();
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            Err(Box::new(no_store(res)))
        }
    }
}

/// M37: guard recording AFTER a successful render — a pull that
/// fails to prepare/render is not recorded as a successful fetch
/// (it used to be recorded first, inflating sharing detection and
/// letting render errors still count). `Err(response)` = discard
/// the rendered body and return this instead (block / infra 503).
async fn record_guard_after_render(
    state: &AppState,
    client_svc: &ClientService,
    token: Option<&str>,
    real_ip: Option<String>,
    user_agent: Option<String>,
    risk: &Option<RiskAllowInfo>,
) -> Result<(), Box<Response>> {
    let meta = SubscribeFetchMeta {
        token: token.map(str::to_string),
        ip: real_ip,
        user_agent,
    };
    match client_svc.record_subscribe_fetch(meta).await {
        Ok(outcome) => {
            if let Some(event) = &outcome.abuse_event {
                spawn_subscribe_abuse_notify(state, event);
            }
            if outcome.decision == SubscribeGuardDecision::Block {
                if let Some((event_id, _)) = risk {
                    client_svc
                        .finalize_subscribe_risk(*event_id, false, 403)
                        .await;
                }
                let mut res = (StatusCode::FORBIDDEN, String::new()).into_response();
                res.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                return Err(Box::new(no_store(res)));
            }
            Ok(())
        }
        Err(err) => {
            let risk_off = client_svc
                .subscribe_risk_all_disabled()
                .await
                .unwrap_or(false);
            if risk_off {
                tracing::warn!(error = %err, "subscribe guard recording failed; risk fully off, serving without anti-sharing record");
                Ok(())
            } else {
                tracing::error!(error = %err, "subscribe guard recording failed; failing closed");
                spawn_subscribe_infra_alert(state, "防共享记录", &err);
                if let Some((event_id, _)) = risk {
                    client_svc
                        .finalize_subscribe_risk(*event_id, false, 503)
                        .await;
                }
                let mut res = (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "订阅服务暂时不可用，请稍后重试",
                )
                    .into_response();
                res.headers_mut().insert(
                    CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                Err(Box::new(no_store(res)))
            }
        }
    }
}

/// R6 P1-7 (B-M6): best-effort failure-row recording for pulls that
/// never reached a successful render (invalid token, banned /
/// expired / quota, render error). Never changes the response: the
/// original error/403 stands whatever recording does.
/// R3 P1-2 (E3-M1): independent, small in-flight quota for failure
/// recording. Excess failures are dropped (dedup makes most of them
/// no-ops anyway) rather than queueing behind — or ahead of — real
/// subscription pulls.
static GUARD_FAILURE_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(8)));

async fn record_guard_failure_best_effort(
    client_svc: Option<&ClientService>,
    token: Option<&str>,
    real_ip: Option<String>,
    user_agent: Option<String>,
) {
    let Some(client_svc) = client_svc else { return };
    // Fire-and-forget: the 403/error response must not wait on the
    // audit write, and an invalid-token flood must not be able to
    // stretch every response by a DB round-trip.
    let Ok(permit) = Arc::clone(&GUARD_FAILURE_SEMAPHORE).try_acquire_owned() else {
        tracing::debug!("subscribe guard failure recording dropped: quota full");
        return;
    };
    let client_svc = client_svc.clone();
    let meta = SubscribeFetchMeta {
        token: token.map(str::to_string),
        ip: real_ip,
        user_agent,
    };
    tokio::spawn(async move {
        let _permit = permit;
        if let Err(err) = client_svc.record_subscribe_fetch_failure(meta).await {
            tracing::warn!(error = %err, "subscribe guard failure-row recording failed");
        }
    });
}

/// M38: every error path after the risk gate finalises the allow
/// event as failed (it used to dangle unfinalised on prepare/render
/// errors, skewing risk statistics).
async fn finalize_risk_failed(
    client_svc: Option<&ClientService>,
    risk: &Option<RiskAllowInfo>,
    status: i64,
) {
    if let (Some(svc), Some((event_id, _))) = (client_svc, risk) {
        svc.finalize_subscribe_risk(*event_id, false, status).await;
    }
}

/// Core subscription execution shared by `GET`/`HEAD` `/api/v1/client/subscribe`,
/// `/api/v2/client/subscribe`, and `/{subscribe_path}/{token}`.
///
/// `real_ip` is the resolved client IP (CF-Connecting-IP > XFF > peer, via
/// the `ClientIp` extractor or the SPA fallback's equivalent resolution;
/// CF only from `CLOUDFLARE_TRUSTED_PROXIES`, R2-M1).
/// `peer_ip` is the direct TCP peer (the reverse proxy, when one is in
/// front) — it decides whether `X-Forwarded-Proto` may be trusted for the
/// subscription-URL origin (audit #29); it is NOT the client IP.
pub async fn execute_subscribe(
    state: &AppState,
    route_token: Option<&str>,
    query: &ClientSubscribeQuery,
    headers: &HeaderMap,
    real_ip: Option<String>,
    peer_ip: Option<IpAddr>,
    is_head: bool,
) -> Result<Response, ApiError> {
    let effective_token = route_token.or(query.token.as_deref());
    let user_agent = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // Subscription Risk Control runs first (shared gate, H03);
    // SubscriptionGuard recording happens after a successful
    // render (M37, see below) instead of before any work.
    let client_svc = state.client_service().ok();
    let mut risk: Option<RiskAllowInfo> = None;
    // R6 E-M6: HEAD never runs the risk gate. It delivers no body,
    // arms no burn and writes no guard row; running risk only
    // polluted event statistics (allow -> failed/200) and could
    // deny/burn on a metadata probe. Availability is still checked
    // by prepare_subscription_head.
    if !is_head && let Some(client_svc) = &client_svc {
        match risk_gate(
            state,
            client_svc,
            effective_token.unwrap_or(""),
            real_ip.clone(),
            user_agent.clone(),
        )
        .await
        {
            Ok(allow) => risk = allow,
            Err(res) => return Ok(*res),
        }
    }

    let (host_hdr, origin) = resolve_request_origin(headers, peer_ip, &state.trusted_proxies);

    let ua_or_flag = query
        .flag
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| headers.get(USER_AGENT).and_then(|v| v.to_str().ok()))
        .unwrap_or("");

    let svc = match state.client_service() {
        Ok(svc) => svc,
        Err(err) => return Ok(no_store_err(err.into())),
    };

    // Fast path for `HEAD` requests: skip loading plan, custom templates, node list, and body rendering.
    if is_head {
        let head_ctx = match svc
            .prepare_subscription_head(effective_token, host_hdr, origin.as_deref())
            .await
        {
            Ok(ctx) => ctx,
            Err(err) => {
                finalize_risk_failed(client_svc, &risk, 500).await;
                record_guard_failure_best_effort(
                    client_svc,
                    effective_token,
                    real_ip.clone(),
                    user_agent.clone(),
                )
                .await;
                return Ok(no_store_err(err.into()));
            }
        };
        let Some(ctx) = head_ctx else {
            record_guard_failure_best_effort(
                client_svc,
                effective_token,
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            if let (Some(client_svc), Some((event_id, _))) = (&client_svc, risk) {
                client_svc
                    .finalize_subscribe_risk(event_id, false, 403)
                    .await;
            }
            let mut res = (StatusCode::FORBIDDEN, String::new()).into_response();
            res.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            return Ok(no_store(res));
        };
        let user_info = UserSubscriptionInfo {
            uuid: ctx.uuid,
            token: ctx.token,
            upload_bytes: ctx.upload_bytes,
            download_bytes: ctx.download_bytes,
            total_bytes: ctx.total_bytes,
            expired_at: ctx.expired_at,
            reset_day: None,
            app_name: ctx.app_name,
            app_url: ctx.app_url,
            subscribe_url: Some(ctx.subscribe_url),
            subscribe_domain: ctx.subscribe_domain,
            show_info_to_server: false,
            show_protocol_to_server: false,
            types_filter: None,
            keywords_filter: None,
            custom_templates: TemplateOverrides::default(),
        };
        let (content_type, resp_headers) = render_subscription_headers(&user_info, ua_or_flag);
        let mut res = (StatusCode::OK, String::new()).into_response();
        if let Ok(ct_val) = HeaderValue::from_str(&content_type) {
            res.headers_mut().insert(CONTENT_TYPE, ct_val);
        }
        for (k, v) in resp_headers {
            if let (Ok(h_name), Ok(h_val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                res.headers_mut().insert(h_name, h_val);
            }
        }
        // M38: HEAD never arms burn and never counts as a
        // successful pull (no body was delivered); no guard record.
        if let Some(client_svc) = &client_svc {
            finalize_and_arm_risk(client_svc, risk, false, 200, false).await;
        }
        return Ok(no_store(res));
    }

    let prepared = match svc
        .prepare_subscription(effective_token, host_hdr, origin.as_deref())
        .await
    {
        Ok(ctx) => ctx,
        Err(err) => {
            finalize_risk_failed(client_svc, &risk, 500).await;
            record_guard_failure_best_effort(
                client_svc,
                effective_token,
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            return Ok(no_store_err(err.into()));
        }
    };
    let Some(ctx) = prepared else {
        record_guard_failure_best_effort(
            client_svc,
            effective_token,
            real_ip.clone(),
            user_agent.clone(),
        )
        .await;
        if let (Some(client_svc), Some((event_id, _))) = (&client_svc, risk) {
            client_svc
                .finalize_subscribe_risk(event_id, false, 403)
                .await;
        }
        let mut res = (StatusCode::FORBIDDEN, String::new()).into_response();
        res.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return Ok(no_store(res));
    };

    let custom_templates = TemplateOverrides {
        clash: ctx.custom_templates.get("clash").cloned(),
        clashmeta: ctx
            .custom_templates
            .get("clashmeta")
            .or_else(|| ctx.custom_templates.get("clash_meta"))
            .cloned(),
        stash: ctx.custom_templates.get("stash").cloned(),
        singbox: ctx
            .custom_templates
            .get("singbox")
            .or_else(|| ctx.custom_templates.get("sing-box"))
            .cloned(),
        surge: ctx.custom_templates.get("surge").cloned(),
        surfboard: ctx.custom_templates.get("surfboard").cloned(),
    };

    let user_info = UserSubscriptionInfo {
        uuid: ctx.uuid,
        token: ctx.token,
        upload_bytes: ctx.upload_bytes,
        download_bytes: ctx.download_bytes,
        total_bytes: ctx.total_bytes,
        expired_at: ctx.expired_at,
        reset_day: ctx.reset_day,
        app_name: ctx.app_name,
        app_url: ctx.app_url,
        subscribe_url: Some(ctx.subscribe_url),
        subscribe_domain: ctx.subscribe_domain,
        show_info_to_server: ctx.show_info_to_server,
        show_protocol_to_server: ctx.show_protocol_to_server,
        types_filter: query.types.clone(),
        keywords_filter: query.filter.clone(),
        custom_templates,
    };

    let nodes: Vec<NodeConfig> = ctx.nodes.into_iter().map(to_protocol_node).collect();
    let render_result: Result<
        (String, std::collections::BTreeMap<String, String>, String),
        ApiError,
    > = async {
        Ok(if is_heavy_subscription_render(nodes.len(), ua_or_flag) {
            let permit = Arc::clone(&SUBSCRIBE_RENDER_SEMAPHORE)
                .acquire_owned()
                .await
                .map_err(|_| {
                    ApiError(AppError::Internal(anyhow::anyhow!(
                        "Subscription render semaphore closed"
                    )))
                })?;
            let ua_owned = ua_or_flag.to_string();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                render_subscription(&user_info, nodes, ua_owned)
            })
            .await
            .map_err(|err| {
                ApiError(AppError::Internal(anyhow::anyhow!(
                    "Subscription render task panicked: {err}"
                )))
            })?
            .map_err(|err| AppError::Internal(anyhow::anyhow!("Protocol render error: {err}")))?
        } else {
            render_subscription(&user_info, nodes, ua_or_flag).map_err(|err| {
                AppError::Internal(anyhow::anyhow!("Protocol render error: {err}"))
            })?
        })
    }
    .await;
    let (content_type, resp_headers, body) = match render_result {
        Ok(rendered) => rendered,
        Err(err) => {
            finalize_risk_failed(client_svc, &risk, 500).await;
            record_guard_failure_best_effort(
                client_svc,
                effective_token,
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            return Ok(no_store_err(err));
        }
    };

    // M37: record the guard fetch now that rendering succeeded;
    // a Block discards the body.
    if let Some(client_svc) = &client_svc
        && let Err(res) = record_guard_after_render(
            state,
            client_svc,
            effective_token,
            real_ip.clone(),
            user_agent.clone(),
            &risk,
        )
        .await
    {
        return Ok(*res);
    }
    let body_non_empty = !body.is_empty();
    let mut res = (StatusCode::OK, body).into_response();
    if let Ok(ct_val) = HeaderValue::from_str(&content_type) {
        res.headers_mut().insert(CONTENT_TYPE, ct_val);
    }
    for (k, v) in resp_headers {
        if let (Ok(h_name), Ok(h_val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            res.headers_mut().insert(h_name, h_val);
        }
    }
    if let Some(client_svc) = &client_svc {
        // M38: burn arms only on a non-empty successful body.
        finalize_and_arm_risk(client_svc, risk, true, 200, body_non_empty).await;
    }
    Ok(no_store(res))
}

/// Finalises a risk allow event with the response status and, on a
/// successful (2xx) pull, arms the burn countdown (original
/// `BurnResponseMiddleware`: only 2xx non-empty responses arm/count;
/// a failed pull keeps its event record but never arms).
async fn finalize_and_arm_risk(
    client_svc: &ClientService,
    risk: Option<RiskAllowInfo>,
    successful: bool,
    status: i64,
    arm_burn: bool,
) {
    let Some((event_id, burn)) = risk else {
        return;
    };
    client_svc
        .finalize_subscribe_risk(event_id, successful, status)
        .await;
    if successful
        && arm_burn
        && let Some((user_id, token_hash, delay)) = burn
    {
        client_svc
            .arm_subscribe_risk(user_id, &token_hash, delay)
            .await;
    }
}

/// Dispatches `GET /{subscribe_path}/{token}` from the root dynamic router/fallback.
pub async fn handle_short_subscribe_request(
    state: &AppState,
    route_token: &str,
    uri: &Uri,
    headers: &HeaderMap,
    real_ip: Option<String>,
    peer_ip: Option<IpAddr>,
    is_head: bool,
) -> Response {
    let query = Query::<ClientSubscribeQuery>::try_from_uri(uri)
        .map(|q| q.0)
        .unwrap_or_default();
    match execute_subscribe(
        state,
        Some(route_token),
        &query,
        headers,
        real_ip,
        peer_ip,
        is_head,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => err.into_response(),
    }
}

/// Sends the SubscriptionGuard abuse alert to admins over Telegram
/// (mirrors the original plugin's `notifyAdmin` message). Fire-and-forget
/// on a spawned task so a slow Telegram API can never delay the
/// subscription response; failures are only logged. Silently skipped when
/// notifications are disabled or Telegram is not configured
/// (`send_message_with_admin` returns `Ok(0)` with no bot token).
fn spawn_subscribe_abuse_notify(state: &AppState, event: &SubscribeAbuseEvent) {
    if !event.notify_telegram {
        return;
    }
    let Some(telegram) = state.telegram.clone() else {
        return;
    };
    let event = event.clone();
    tokio::spawn(async move {
        let mut lines = vec![
            "🚨 *订阅共享告警*".to_string(),
            "━━━━━━━━━━━━━━━━━━━━".to_string(),
            format!(
                "📧 用户: `{}` (#{})",
                escape_markdown(&event.email),
                event.user_id
            ),
            format!("📊 独立IP数: *{}*", event.unique_ip_count),
            format!("⏰ 检测窗口: {}小时", event.window_hours),
            format!("⚡ 处理: *{}*", escape_markdown(&event.action)),
            "━━━━━━━━━━━━━━━━━━━━".to_string(),
            "📍 IP列表:".to_string(),
        ];
        for stat in event.ip_details.iter().take(10) {
            let region = stat.region.as_deref().unwrap_or("未知");
            lines.push(format!(
                "  `{}` ({}) x{}",
                escape_markdown(&stat.ip),
                escape_markdown(region),
                stat.pull_count
            ));
        }
        let text = lines.join("\n");
        if let Err(err) = telegram.send_message_with_admin(&text, true).await {
            tracing::warn!(error = %err, "subscribe guard Telegram alert failed");
        }
    });
}

/// Audit #14: best-effort Telegram alert when subscribe risk/guard
/// infrastructure fails and the pull is failed closed with 503. Same
/// fire-and-forget shape as `spawn_subscribe_abuse_notify`; failures are
/// only logged. R-M4: throttled to one alert per stage per 10 minutes.
/// R2-L6: one throttle bucket per stage NAME (a `HashMap` keyed by the
/// stage, not a two-way split where every future stage shares one
/// bucket) — a stage's alerts can never suppress another stage's.
/// Telegram is checked BEFORE the window is claimed, so a missing bot
/// configuration cannot swallow the first real alert for up to 10
/// minutes after Telegram is configured mid-run.
fn spawn_subscribe_infra_alert(
    state: &AppState,
    stage: &'static str,
    err: &xboard_core::error::AppError,
) {
    let Some(telegram) = state.telegram.clone() else {
        return;
    };
    static LAST_INFRA_ALERT_SECS: LazyLock<Mutex<HashMap<&'static str, u64>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    const INFRA_ALERT_INTERVAL_SECS: u64 = 600;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Check-and-set under one lock: concurrent failures in the same
    // window still alert exactly once.
    let mut buckets = LAST_INFRA_ALERT_SECS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = buckets.get(stage).copied().unwrap_or(0);
    if now.saturating_sub(prev) < INFRA_ALERT_INTERVAL_SECS {
        tracing::warn!(stage, "subscribe infra-failure Telegram alert throttled");
        return;
    }
    buckets.insert(stage, now);
    drop(buckets);
    let text = format!(
        "🚨 *订阅{stage}基础设施故障*\n订阅已暂停服务（fail-closed）以避免静默放行。\n错误：`{}`",
        escape_markdown(&err.to_string())
    );
    tokio::spawn(async move {
        if let Err(send_err) = telegram.send_message_with_admin(&text, true).await {
            tracing::warn!(error = %send_err, "subscribe infra-failure Telegram alert failed");
        }
    });
}

#[utoipa::path(
    get,
    path = "/api/v1/client/subscribe",
    operation_id = "client_subscribe",
    tag = "Client",
    params(
        ("token" = Option<String>, Query, description = "32-char hex subscription token"),
        ("flag" = Option<String>, Query, description = "Client protocol override (clash, meta, sing-box, surge, shadowrocket, quantumultx, loon, stash, surfboard, shadowsocks)"),
        ("types" = Option<String>, Query, description = "Pipe/comma separated server types filter (e.g. vless|hysteria)"),
        ("filter" = Option<String>, Query, description = "Keyword filter (<= 20 chars)")
    ),
    responses(
        (status = 200, description = "Rendered client subscription payload", body = String),
        (status = 403, description = "Invalid token or unavailable subscription")
    )
)]
pub async fn client_subscribe_v1(
    State(state): State<AppState>,
    method: Method,
    ClientIp(real_ip): ClientIp,
    PeerIp(peer_ip): PeerIp,
    Query(query): Query<ClientSubscribeQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    execute_subscribe(
        &state,
        None,
        &query,
        &headers,
        real_ip,
        peer_ip,
        method == Method::HEAD,
    )
    .await
}

pub async fn client_subscribe_v2(
    State(state): State<AppState>,
    method: Method,
    ClientIp(real_ip): ClientIp,
    PeerIp(peer_ip): PeerIp,
    Query(query): Query<ClientSubscribeQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    execute_subscribe(
        &state,
        None,
        &query,
        &headers,
        real_ip,
        peer_ip,
        method == Method::HEAD,
    )
    .await
}

#[utoipa::path(
    get,
    path = "/api/v1/client/app/getConfig",
    operation_id = "client_app_get_config",
    tag = "Client",
    params(
        ("token" = Option<String>, Query, description = "32-char hex subscription token")
    ),
    responses(
        (status = 200, description = "Rendered legacy App Clash YAML configuration", body = String),
        (status = 403, description = "Invalid subscription token")
    )
)]
pub async fn client_app_get_config_v1(
    State(state): State<AppState>,
    ClientIp(real_ip): ClientIp,
    headers: HeaderMap,
    Query(query): Query<ClientTokenQuery>,
) -> Result<Response, ApiError> {
    // H03: same risk/guard chain as subscribe — this endpoint
    // returns the full node list and used to bypass both.
    let client_svc = match state.client_service() {
        Ok(svc) => svc,
        Err(err) => return Ok(no_store_err(err.into())),
    };
    let user_agent = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let risk = match risk_gate(
        &state,
        client_svc,
        query.token.as_deref().unwrap_or(""),
        real_ip.clone(),
        user_agent.clone(),
    )
    .await
    {
        Ok(allow) => allow,
        Err(res) => return Ok(*res),
    };
    let prepared = client_svc
        .prepare_v1_app_config(query.token.as_deref())
        .await;
    let (user_uuid, raw_nodes, custom_tpl) = match prepared {
        Ok(v) => v,
        Err(err) => {
            finalize_risk_failed(Some(client_svc), &risk, 403).await;
            record_guard_failure_best_effort(
                Some(client_svc),
                query.token.as_deref(),
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            return Ok(no_store_err(err.into()));
        }
    };
    let nodes: Vec<NodeConfig> = raw_nodes.into_iter().map(to_protocol_node).collect();
    let yaml = match render_app_clash_config(&user_uuid, &nodes, custom_tpl.as_deref()) {
        Ok(yaml) => yaml,
        Err(err) => {
            finalize_risk_failed(Some(client_svc), &risk, 500).await;
            record_guard_failure_best_effort(
                Some(client_svc),
                query.token.as_deref(),
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            return Ok(no_store_err(
                AppError::Internal(anyhow::anyhow!("App Clash YAML render error: {err}")).into(),
            ));
        }
    };
    if let Err(res) = record_guard_after_render(
        &state,
        client_svc,
        query.token.as_deref(),
        real_ip,
        user_agent,
        &risk,
    )
    .await
    {
        return Ok(*res);
    }
    let body_non_empty = !yaml.is_empty();
    finalize_and_arm_risk(client_svc, risk, true, 200, body_non_empty).await;
    let mut res = (StatusCode::OK, yaml).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/yaml; charset=utf-8"),
    );
    Ok(no_store(res))
}

pub async fn client_app_get_config_v2(
    State(state): State<AppState>,
    ClientIp(real_ip): ClientIp,
    headers: HeaderMap,
    Query(query): Query<ClientTokenQuery>,
) -> Result<Response, ApiError> {
    // H03: minimised fields (core) + same risk/guard chain + no-store.
    let client_svc = match state.client_service() {
        Ok(svc) => svc,
        Err(err) => return Ok(no_store_err(err.into())),
    };
    let user_agent = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let risk = match risk_gate(
        &state,
        client_svc,
        query.token.as_deref().unwrap_or(""),
        real_ip.clone(),
        user_agent.clone(),
    )
    .await
    {
        Ok(allow) => allow,
        Err(res) => return Ok(*res),
    };
    let cfg = match client_svc.get_v2_app_config(query.token.as_deref()).await {
        Ok(cfg) => cfg,
        Err(err) => {
            finalize_risk_failed(Some(client_svc), &risk, 403).await;
            record_guard_failure_best_effort(
                Some(client_svc),
                query.token.as_deref(),
                real_ip.clone(),
                user_agent.clone(),
            )
            .await;
            return Ok(no_store_err(err.into()));
        }
    };
    if let Err(res) = record_guard_after_render(
        &state,
        client_svc,
        query.token.as_deref(),
        real_ip,
        user_agent,
        &risk,
    )
    .await
    {
        return Ok(*res);
    }
    finalize_and_arm_risk(client_svc, risk, true, 200, true).await;
    Ok(no_store(Json(json!({ "data": cfg })).into_response()))
}

#[utoipa::path(
    get,
    path = "/api/v1/client/app/getVersion",
    operation_id = "client_app_get_version",
    tag = "Client",
    params(
        ("token" = Option<String>, Query, description = "32-char hex subscription token")
    ),
    responses(
        (status = 200, description = "Client application version metadata", body = ApiEnvelope<ClientAppVersionResponse>),
        (status = 403, description = "Invalid subscription token")
    )
)]
pub async fn client_app_get_version_v1(
    State(state): State<AppState>,
    Query(query): Query<ClientTokenQuery>,
    headers: HeaderMap,
) -> Response {
    // R6 E-M7: no-store like every other token-gated client payload.
    let ua = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let result = async {
        state
            .client_service()?
            .get_app_version(query.token.as_deref(), ua)
            .await
    }
    .await;
    match result {
        Ok(data) => no_store(ApiEnvelope::success(data).into_response()),
        Err(err) => no_store_err(err.into()),
    }
}

pub async fn client_app_get_version_v2(
    State(state): State<AppState>,
    Query(query): Query<ClientTokenQuery>,
    headers: HeaderMap,
) -> Response {
    // R6 E-M7: no-store like every other token-gated client payload.
    let ua = headers.get(USER_AGENT).and_then(|v| v.to_str().ok());
    let result = async {
        state
            .client_service()?
            .get_app_version(query.token.as_deref(), ua)
            .await
    }
    .await;
    match result {
        Ok(data) => no_store(ApiEnvelope::success(data).into_response()),
        Err(err) => no_store_err(err.into()),
    }
}

pub fn client_v1_openapi_router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(client_subscribe_v1))
        .routes(routes!(client_app_get_config_v1))
        .routes(routes!(client_app_get_version_v1))
}

pub fn client_v2_router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/client/subscribe", get(client_subscribe_v2))
        .route(
            "/api/v2/client/app/getConfig",
            get(client_app_get_config_v2),
        )
        .route(
            "/api/v2/client/app/getVersion",
            get(client_app_get_version_v2),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::header::HeaderValue;

    fn headers_with(host: &str, xfp: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_str(host).unwrap());
        if let Some(proto) = xfp {
            headers.insert("x-forwarded-proto", HeaderValue::from_str(proto).unwrap());
        }
        headers
    }

    fn trusted_localhost() -> Vec<IpCidr> {
        vec![IpCidr::parse("127.0.0.1/32").unwrap()]
    }

    /// B-L-10 / C-L3: normal hosts and both schemes build a usable origin.
    /// `https` via XFP is honoured only behind a trusted proxy.
    #[test]
    fn request_origin_accepts_valid_host_and_scheme() {
        let headers = headers_with("panel.example.com", Some("https"));
        let (_, origin) = resolve_request_origin(
            &headers,
            Some("127.0.0.1".parse().unwrap()),
            &trusted_localhost(),
        );
        assert_eq!(origin.as_deref(), Some("https://panel.example.com"));

        let headers = headers_with("panel.example.com:8080", None);
        let (_, origin) = resolve_request_origin(&headers, None, &[]);
        assert_eq!(origin.as_deref(), Some("http://panel.example.com:8080"));
    }

    /// Audit #29: `X-Forwarded-Proto` is honoured ONLY when the direct TCP
    /// peer is a trusted proxy. A direct client claiming `https` gets `http`;
    /// the same header from a trusted proxy keeps `https`.
    #[test]
    fn request_origin_trusts_xfp_only_behind_trusted_proxy() {
        let headers = headers_with("panel.example.com", Some("https"));
        // Untrusted peer (public IP, empty trust list): downgraded to http.
        let (_, origin) =
            resolve_request_origin(&headers, Some("203.0.113.7".parse().unwrap()), &[]);
        assert_eq!(origin.as_deref(), Some("http://panel.example.com"));
        // No peer info at all: same fail-closed default.
        let (_, origin) = resolve_request_origin(&headers, None, &trusted_localhost());
        assert_eq!(origin.as_deref(), Some("http://panel.example.com"));
        // Trusted proxy peer: https honoured.
        let (_, origin) = resolve_request_origin(
            &headers,
            Some("127.0.0.1".parse().unwrap()),
            &trusted_localhost(),
        );
        assert_eq!(origin.as_deref(), Some("https://panel.example.com"));
    }

    /// B-L-10 / C-L3: forged Host / XFP values must not produce an origin that
    /// could be embedded in subscription links.
    #[test]
    fn request_origin_rejects_forged_host_and_scheme() {
        // userinfo smuggling
        let headers = headers_with("victim.com@attacker.com", Some("https"));
        assert!(resolve_request_origin(&headers, None, &[]).1.is_none());

        // path / query / fragment smuggling
        for host in [
            "panel.example.com/evil",
            "panel.example.com?x=1",
            "panel.example.com#frag",
        ] {
            let headers = headers_with(host, Some("https"));
            assert!(
                resolve_request_origin(&headers, None, &[]).1.is_none(),
                "{host} must not produce an origin"
            );
        }

        // whitespace smuggling (a CRLF in Host cannot even reach the handler:
        // hyper rejects it while parsing the request line, so a space is the
        // strongest whitespace case that can arrive here)
        let headers = headers_with("panel.example.com evil.com", Some("https"));
        assert!(resolve_request_origin(&headers, None, &[]).1.is_none());

        // non-http scheme in X-Forwarded-Proto falls back to http, never the
        // attacker-supplied scheme
        let headers = headers_with("panel.example.com", Some("javascript"));
        let (_, origin) = resolve_request_origin(&headers, None, &[]);
        assert_eq!(origin.as_deref(), Some("http://panel.example.com"));
    }
}
