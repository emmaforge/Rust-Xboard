use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use xboard_core::auth::NodeAuthQuery;
use xboard_core::services::node_registry::{
    WS_CHANNEL_CAPACITY, WS_MAX_PENDING_BYTES, release_ws_pending_bytes,
};
use xboard_core::services::server::ServerNodeService;

use crate::state::AppState;

const AUTH_TIMEOUT_SECS: u64 = 10;
const PING_INTERVAL_SECS: u64 = 55;
const MAX_WS_MESSAGE_BYTES: usize = 1024 * 1024; // 1 MiB (`H8`)
const MAX_WS_FRAME_BYTES: usize = 256 * 1024; // 256 KiB (`H8`)
const MAX_REPORTED_USERS_PER_SNAPSHOT: usize = 10_000;
const MAX_REPORTED_IPS_PER_USER: usize = 64;

/// Per-connection inbound message rate limit (F-19). Node WS traffic is sparse
/// (alive/pong roughly once a minute, device reports on change), so a burst of 30
/// with a 2-per-second refill leaves ample headroom while a flooding client is cut off.
const WS_INBOUND_BURST: u32 = 30;
const WS_INBOUND_REFILL_PER_SEC: f64 = 2.0;

/// Pure, testable token-bucket limiter for one WebSocket connection's inbound
/// messages. Counts raw messages (before JSON parsing) so a flood of garbage
/// frames is limited too.
#[derive(Debug)]
struct WsInboundRateLimiter {
    burst: u32,
    refill_per_sec: f64,
    tokens: f64,
    last_refill: Instant,
}

impl WsInboundRateLimiter {
    fn new(burst: u32, refill_per_sec: f64) -> Self {
        Self {
            burst,
            refill_per_sec,
            tokens: f64::from(burst),
            last_refill: Instant::now(),
        }
    }

    /// Returns true when the message is within budget, false when the connection
    /// has exceeded it and should be closed.
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(f64::from(self.burst));
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Deserialize)]
struct WsIncomingFrame {
    #[serde(default)]
    event: String,
    #[serde(default)]
    data: Value,
}

enum WsSessionIdentity {
    SingleNode { node_id: i64 },
    Machine { machine_id: i64, node_ids: Vec<i64> },
}

/// Axum WebSocket upgrade endpoint (`GET /ws` & `GET /api/v2/server/ws`),
/// replacing the standalone PHP Workerman `NodeWorker` process.
pub async fn node_ws_upgrade(
    State(state): State<AppState>,
    Query(query): Query<NodeAuthQuery>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| handle_node_socket(socket, state, query))
}

async fn authenticate_ws_params(
    state: &AppState,
    srv_svc: &ServerNodeService,
    params: &NodeAuthQuery,
) -> Result<(WsSessionIdentity, Vec<xboard_core::models::Server>), &'static str> {
    if let Some(machine_id) = params.machine_id {
        let token = params.token.as_deref().unwrap_or("");
        if machine_id <= 0 || token.is_empty() {
            return Err("invalid machine credentials");
        }
        let Some(machine) = srv_svc
            .store()
            .authenticate_machine(machine_id, token)
            .await
            .ok()
            .flatten()
        else {
            return Err("invalid machine credentials");
        };
        let nodes = srv_svc
            .store()
            .list_machine_nodes(machine.id)
            .await
            .unwrap_or_default();
        let node_ids = nodes.iter().map(|n| n.id).collect();
        return Ok((
            WsSessionIdentity::Machine {
                machine_id: machine.id,
                node_ids,
            },
            nodes,
        ));
    }

    // Single-node mode
    let token = params.token.as_deref().unwrap_or("");
    let node_id_str = params.node_id.as_deref().unwrap_or("");
    if token.is_empty() {
        return Err("invalid token");
    }

    let auth_res = state
        .auth
        .verify_node_v2(
            &NodeAuthQuery {
                token: Some(token.to_string()),
                node_id: Some(node_id_str.to_string()),
                node_type: None,
                machine_id: None,
            },
            false,
        )
        .await;

    match auth_res {
        Ok(auth_node) => match auth_node.node {
            Some(node) => {
                let nid = node.id;
                Ok((WsSessionIdentity::SingleNode { node_id: nid }, vec![node]))
            }
            None => Err("node not found"),
        },
        Err(xboard_core::error::AppError::Business { .. }) => Err("node not found"),
        Err(_) => Err("invalid token"),
    }
}

async fn send_error_and_close(socket: &mut WebSocket, msg: &str) {
    let err_payload = json!({
        "event": "error",
        "data": { "message": msg }
    })
    .to_string();
    let _ = socket.send(Message::Text(err_payload.into())).await;
    let _ = socket.close().await;
}

async fn handle_node_socket(mut socket: WebSocket, state: AppState, initial_query: NodeAuthQuery) {
    let Ok(srv_svc) = state.server_node_service().cloned() else {
        send_error_and_close(&mut socket, "server node service unavailable").await;
        return;
    };

    let Some(_ws_permit) = srv_svc.registry().try_acquire_ws_slot() else {
        send_error_and_close(&mut socket, "too many active websocket connections").await;
        return;
    };

    // Authenticate via query string on WS upgrade (`NodeWorker::onWebSocketConnect`),
    // or allow an initial `"auth"` frame within `AUTH_TIMEOUT_SECS` if query params were omitted.
    let resolved_query = if initial_query.token.is_some() || initial_query.machine_id.is_some() {
        initial_query
    } else {
        match tokio::time::timeout(Duration::from_secs(AUTH_TIMEOUT_SECS), socket.next()).await {
            Ok(Some(Ok(Message::Text(txt)))) => {
                if let Ok(frame) = serde_json::from_str::<WsIncomingFrame>(&txt)
                    && frame.event == "auth"
                    && let Ok(q) = serde_json::from_value::<NodeAuthQuery>(frame.data)
                {
                    q
                } else {
                    send_error_and_close(&mut socket, "invalid token").await;
                    return;
                }
            }
            _ => {
                send_error_and_close(&mut socket, "auth timeout").await;
                return;
            }
        }
    };

    let (identity, bound_nodes) =
        match authenticate_ws_params(&state, &srv_svc, &resolved_query).await {
            Ok(pair) => pair,
            Err(err_msg) => {
                send_error_and_close(&mut socket, err_msg).await;
                return;
            }
        };

    let (mut ws_sink, mut ws_stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(WS_CHANNEL_CAPACITY);
    let pending_bytes = Arc::new(AtomicUsize::new(0));
    let conn_id = srv_svc.registry().allocate_conn_id();

    // Start the WebSocket writer BEFORE emitting `auth.success` and initial full sync so
    // multi-node machines stream frames smoothly instead of filling the bounded queue before drain.
    let writer_pending_bytes = Arc::clone(&pending_bytes);
    let writer_task = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            let len = outbound.len();
            let send_res = ws_sink.send(Message::Text(outbound.into())).await;
            release_ws_pending_bytes(&writer_pending_bytes, len);
            if send_res.is_err() {
                break;
            }
        }
        let _ = ws_sink.close().await;
    });

    // Register session in `NodeRegistry`, clear stale devices, emit `auth.success`, and stream full sync
    match &identity {
        WsSessionIdentity::SingleNode { node_id } => {
            srv_svc.registry().register_node_with_budget(
                *node_id,
                conn_id,
                tx.clone(),
                Arc::clone(&pending_bytes),
            );
            let _ = srv_svc
                .store()
                .set_cache_json(&format!("node_ws_alive:{node_id}"), &json!(true), 86_400)
                .await;
            let _ = srv_svc.devices().clear_all_node_devices(*node_id).await;

            let auth_ok = json!({
                "event": "auth.success",
                "data": { "node_id": node_id }
            })
            .to_string();
            let len = auth_ok.len();
            pending_bytes.fetch_add(len, Ordering::AcqRel);
            if tx.send(auth_ok).await.is_err() {
                release_ws_pending_bytes(&pending_bytes, len);
            } else {
                for node in &bound_nodes {
                    if !srv_svc.push_full_sync_async(node).await.unwrap_or(false) {
                        break;
                    }
                }
            }
        }
        WsSessionIdentity::Machine {
            machine_id,
            node_ids,
        } => {
            srv_svc.registry().register_machine_with_budget(
                *machine_id,
                node_ids.clone(),
                conn_id,
                tx.clone(),
                Arc::clone(&pending_bytes),
            );
            let alive_batch: Vec<(String, Value, u64)> = node_ids
                .iter()
                .map(|&nid| (format!("node_ws_alive:{nid}"), json!(true), 86_400))
                .collect();
            let _ = srv_svc.store().set_cache_json_batch(&alive_batch).await;
            for &nid in node_ids {
                let _ = srv_svc.devices().clear_all_node_devices(nid).await;
            }

            let auth_ok = json!({
                "event": "auth.success",
                "data": {
                    "machine_id": machine_id,
                    "node_ids": node_ids,
                }
            })
            .to_string();
            let len = auth_ok.len();
            pending_bytes.fetch_add(len, Ordering::AcqRel);
            if tx.send(auth_ok).await.is_err() {
                release_ws_pending_bytes(&pending_bytes, len);
            } else {
                for node in &bound_nodes {
                    if !srv_svc.push_full_sync_async(node).await.unwrap_or(false) {
                        break;
                    }
                }
            }
        }
    }

    // Periodic 55s server `ping` task (respecting the shared pending byte cap)
    let ping_tx = tx.clone();
    let ping_pending_bytes = Arc::clone(&pending_bytes);
    let ping_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(PING_INTERVAL_SECS));
        interval.tick().await; // skip immediate tick
        loop {
            interval.tick().await;
            let frame = r#"{"event":"ping"}"#.to_string();
            let len = frame.len();
            let cur = ping_pending_bytes.load(Ordering::Acquire);
            if cur > 0 && cur.saturating_add(len) > WS_MAX_PENDING_BYTES {
                break;
            }
            ping_pending_bytes.fetch_add(len, Ordering::AcqRel);
            if ping_tx.try_send(frame).is_err() {
                release_ws_pending_bytes(&ping_pending_bytes, len);
                break;
            }
        }
    });

    // Inbound event loop (`pong`, `node.status`, `report.devices`, `request.devices`)
    let mut inbound_limiter =
        WsInboundRateLimiter::new(WS_INBOUND_BURST, WS_INBOUND_REFILL_PER_SEC);
    while let Some(msg_res) = ws_stream.next().await {
        let msg = match msg_res {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };

        // F-19: rate-limit inbound messages per connection; a flooding node is
        // disconnected instead of being allowed to run the dispatch loop unbounded.
        if !inbound_limiter.allow() {
            warn!(
                identity = %match &identity {
                    WsSessionIdentity::SingleNode { node_id } => format!("node:{node_id}"),
                    WsSessionIdentity::Machine { machine_id, .. } => format!("machine:{machine_id}"),
                },
                "WebSocket inbound message rate exceeded; closing connection"
            );
            break;
        }

        let Ok(frame) = serde_json::from_str::<WsIncomingFrame>(&msg) else {
            continue;
        };

        match &identity {
            WsSessionIdentity::Machine { node_ids, .. } => {
                if frame.event == "pong" {
                    let alive_batch: Vec<(String, Value, u64)> = node_ids
                        .iter()
                        .map(|&nid| (format!("node_ws_alive:{nid}"), json!(true), 86_400))
                        .collect();
                    let _ = srv_svc.store().set_cache_json_batch(&alive_batch).await;
                    continue;
                }
                let target_nid = frame
                    .data
                    .get("node_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if target_nid <= 0 || !node_ids.contains(&target_nid) {
                    continue;
                }
                dispatch_ws_node_event(&srv_svc, target_nid, &frame.event, &frame.data).await;
            }
            WsSessionIdentity::SingleNode { node_id } => {
                dispatch_ws_node_event(&srv_svc, *node_id, &frame.event, &frame.data).await;
            }
        }
    }

    // Cleanup on disconnect (`NodeWorker::onClose`): unregister first so registry releases its `tx`
    // clone before dropping local `tx` and awaiting `writer_task`.
    ping_task.abort();
    let (single_node_owned, removed_machine_nodes) = match &identity {
        WsSessionIdentity::SingleNode { node_id } => (
            srv_svc.registry().unregister_node(*node_id, conn_id),
            Vec::new(),
        ),
        WsSessionIdentity::Machine { machine_id, .. } => (
            false,
            srv_svc.registry().unregister_machine(*machine_id, conn_id),
        ),
    };
    drop(tx);
    let _ = writer_task.await;

    match identity {
        WsSessionIdentity::SingleNode { node_id } => {
            // Only clear devices when this closing `conn_id` actually owned the registration AND
            // no newer session has re-registered `node_id` while `writer_task` was draining.
            if single_node_owned
                && !srv_svc.registry().is_node_online(node_id)
                && let Ok(affected) = srv_svc.devices().clear_all_node_devices(node_id).await
                && !affected.is_empty()
            {
                let srv_clone = srv_svc.clone();
                tokio::spawn(async move {
                    let _ = srv_clone
                        .broadcast_device_sync_for_node_ids(&[node_id])
                        .await;
                });
            }
            debug!(
                node_id,
                owned_disconnect = single_node_owned,
                "Node WebSocket disconnected"
            );
        }
        WsSessionIdentity::Machine { machine_id, .. } => {
            let mut affected_nodes = Vec::new();
            for nid in removed_machine_nodes {
                if !srv_svc.registry().is_node_online(nid)
                    && let Ok(affected) = srv_svc.devices().clear_all_node_devices(nid).await
                    && !affected.is_empty()
                {
                    affected_nodes.push(nid);
                }
            }
            if !affected_nodes.is_empty() {
                let srv_clone = srv_svc.clone();
                tokio::spawn(async move {
                    let _ = srv_clone
                        .broadcast_device_sync_for_node_ids(&affected_nodes)
                        .await;
                });
            }
            debug!(machine_id, "Machine WebSocket disconnected");
        }
    }
}

async fn dispatch_ws_node_event(
    srv_svc: &ServerNodeService,
    node_id: i64,
    event: &str,
    data: &Value,
) {
    match event {
        "pong" => {
            let _ = srv_svc
                .store()
                .set_cache_json(&format!("node_ws_alive:{node_id}"), &json!(true), 86_400)
                .await;
        }
        "node.status" => {
            if let Ok(Some(node)) = srv_svc.store().find_server_by_id(node_id).await {
                let _ = srv_svc.touch_node(&node).await;
                let empty_map = Map::new();
                let metrics_map = data.as_object().unwrap_or(&empty_map);
                if let Err(err) = srv_svc.update_metrics(&node, metrics_map).await {
                    warn!(node_id, error = %err, "Failed to update WS node metrics");
                }
            }
        }
        "report.devices" => {
            let devices_obj = data
                .get("devices")
                .and_then(Value::as_object)
                .or_else(|| data.as_object());

            let mut reported = BTreeMap::new();
            if let Some(map) = devices_obj {
                for (k, v) in map.iter().take(MAX_REPORTED_USERS_PER_SNAPSHOT) {
                    if let Ok(uid) = k.trim().parse::<i64>()
                        && uid > 0
                        && let Some(arr) = v.as_array()
                    {
                        let ips: Vec<String> = arr
                            .iter()
                            .take(MAX_REPORTED_IPS_PER_USER)
                            .filter_map(Value::as_str)
                            .filter(|s| s.len() <= 64)
                            .map(str::to_string)
                            .collect();
                        reported.insert(uid, ips);
                    }
                }
            }

            if let Ok(node_groups) = srv_svc.process_ws_device_snapshot(node_id, &reported).await
                && !node_groups.is_empty()
            {
                srv_svc.schedule_device_sync_broadcast(&node_groups);
            }
        }
        "request.devices" => {
            let _ = srv_svc.push_device_state_to_node(node_id).await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-19: the burst is consumed, then further messages are refused.
    #[test]
    fn inbound_rate_limiter_blocks_after_burst() {
        let mut limiter = WsInboundRateLimiter::new(3, 1000.0);
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(
            !limiter.allow(),
            "4th message in a burst of 3 must be refused"
        );
        assert!(!limiter.allow());
    }

    /// F-19: tokens refill over time — after ~1s at 2/sec the connection may
    /// send again (uses a large refill rate so the test does not sleep).
    #[test]
    fn inbound_rate_limiter_refills_over_time() {
        let mut limiter = WsInboundRateLimiter::new(1, 10_000.0);
        assert!(limiter.allow());
        assert!(!limiter.allow());
        std::thread::sleep(Duration::from_millis(5));
        assert!(limiter.allow(), "tokens must refill over time");
    }

    /// F-19: the production budget (30 burst / 2 per sec) absorbs normal node
    /// traffic (a handful of messages) without throttling.
    #[test]
    fn inbound_rate_limiter_production_budget_allows_normal_traffic() {
        let mut limiter = WsInboundRateLimiter::new(WS_INBOUND_BURST, WS_INBOUND_REFILL_PER_SEC);
        for _ in 0..10 {
            assert!(limiter.allow());
        }
    }
}
