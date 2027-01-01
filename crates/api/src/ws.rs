use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use xboard_core::auth::NodeAuthQuery;
use xboard_core::error::AppError;
use xboard_core::services::device::ClearOutcomeRound21;
use xboard_core::services::node_registry::{
    AckOutcome, InflightPrepareGuardRound29, PrepareTakeRound27, WS_CHANNEL_CAPACITY,
    WS_MAX_PENDING_BYTES, release_ws_pending_bytes,
};
use xboard_core::services::server::ServerNodeService;

use crate::state::AppState;

const AUTH_TIMEOUT_SECS: u64 = 10;
const PING_INTERVAL_SECS: u64 = 55;
const MAX_WS_MESSAGE_BYTES: usize = 1024 * 1024; // 1 MiB (`H8`)
const MAX_WS_FRAME_BYTES: usize = 256 * 1024; // 256 KiB (`H8`)
const MAX_REPORTED_USERS_PER_SNAPSHOT: usize = 10_000;
/// M28: raw IPs collected per user before canonical dedupe (device
/// layer dedupes first, then caps at 64) — collecting only 64 raw
/// strings let duplicates crowd out real devices.
const MAX_RAW_IPS_PER_USER: usize = 1024;
/// M26: alive marker TTL; refreshed on pong/inbound. Was WS_ALIVE_TTL_SECS, so
/// a dead node looked alive for a day.
const WS_ALIVE_TTL_SECS: u64 = 180;
/// M26: no inbound frame (pong/status/report) for this long => the
/// peer is dead (half-open TCP); close and clear devices.
const WS_INBOUND_DEADLINE_SECS: u64 = 130;
/// M29: machine node-set / disabled-state refresh cadence.
const WS_REFRESH_INTERVAL_SECS: u64 = 30;
/// R6 P1-9: a single outbound frame may block the writer at most
/// this long (half-open TCP / peer not reading) before the session
/// is torn down instead of leaking its slot forever.
const WS_WRITE_TIMEOUT_SECS: u64 = 10;
/// R6: cleanup waits at most this long for the writer, then aborts it.
const WS_WRITER_CLEANUP_TIMEOUT_SECS: u64 = 5;
/// R6 E-M13: consecutive refresh-query failures before a session is
/// closed (a single DB blip must not disconnect every node, a
/// permanently broken lookup must not keep a stale session alive).
const WS_REFRESH_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Per-connection inbound message rate limit (F-19). Node WS traffic is sparse
/// (alive/pong roughly once a minute, device reports on change), so a burst of 30
/// with a 2-per-second refill leaves ample headroom while a flooding client is cut off.
const WS_INBOUND_BURST: u32 = 30;
const WS_INBOUND_REFILL_PER_SEC: f64 = 2.0;

/// Round-7 B7-P1-3: budget scales with the machine's node count
/// (40+ nodes reporting alive/devices on one connection blew the
/// fixed burst=30 and got cut). Single node keeps 30/2s.
fn ws_inbound_budget(node_count: usize) -> (u32, f64) {
    let n = node_count.min(1000) as u32;
    (
        WS_INBOUND_BURST + 2 * n,
        WS_INBOUND_REFILL_PER_SEC + 0.25 * f64::from(n),
    )
}

fn ws_identity_node_count(identity: &WsSessionIdentity) -> usize {
    match identity {
        WsSessionIdentity::SingleNode { .. } => 1,
        WsSessionIdentity::Machine {
            node_ids,
            db_node_ids,
            ..
        } => node_ids.len().max(db_node_ids.len()).max(1),
    }
}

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

    /// B7-P1-3: grow/shrink budget when the machine node set
    /// changes; tokens clamp to the new burst.
    fn rescale(&mut self, burst: u32, refill_per_sec: f64) {
        // Round-8 B8-P1-1: growing the budget grants the delta as
        // fresh tokens -- newly bound nodes report immediately, and
        // the old (already-spent) bucket must not cut them off.
        if burst > self.burst {
            self.tokens += f64::from(burst - self.burst);
        }
        self.burst = burst;
        self.refill_per_sec = refill_per_sec;
        self.tokens = self.tokens.min(f64::from(burst));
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
    SingleNode {
        node_id: i64,
        /// R3 P1-8 (E3-M7): retained (memory only) so the refresh
        /// tick can re-verify the credential — rotating a node key
        /// (the standard response to a suspected leak) used to
        /// leave the old session receiving full config/users syncs
        /// until it happened to disconnect, because only the
        /// machine path re-checked its token.
        token: String,
        node_id_str: String,
    },
    Machine {
        machine_id: i64,
        /// Nodes actually BOUND to this connection — the dispatch
        /// allow-list (R6 E-M12).
        node_ids: Vec<i64>,
        /// Last node set read from the DB; refresh compares against
        /// this so a node bound to another live connection does not
        /// retrigger a full sync every tick.
        db_node_ids: Vec<i64>,
        /// Retained (memory only) so the M29 refresh tick can
        /// re-check the machine is still enabled.
        token: String,
    },
}

/// Axum WebSocket upgrade endpoint (`GET /ws` & `GET /api/v2/server/ws`),
/// replacing the standalone PHP Workerman `NodeWorker` process.
///
/// H05: `server_ws_enable=false` closes this endpoint too (it used
/// to only hide the URL in handshake). H02: when credentials ride
/// the query string they are verified BEFORE the upgrade, so a
/// wrong key is a plain HTTP 401 the IP-ban middleware counts —
/// previously every guess got a 101 (which even cleared the
/// counter) and failed inside the socket, uncounted.
pub async fn node_ws_upgrade(
    State(state): State<AppState>,
    Query(query): Query<NodeAuthQuery>,
    ws: WebSocketUpgrade,
) -> axum::response::Response {
    let Ok(srv_svc) = state.server_node_service().cloned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message": "server node service unavailable"})),
        )
            .into_response();
    };
    if srv_svc.registry().is_shutting_down() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message": "server shutting down"})),
        )
            .into_response();
    }
    // R6 B-L2/E-M13: fail CLOSED — a settings/DB error must not
    // silently re-enable a disabled WS endpoint.
    match srv_svc.is_ws_enabled().await {
        Ok(true) => {}
        Ok(false) => {
            // Round-11 B11-P2-2: 503, not 403 -- WS switched off
            // by the admin is not wrong-key guessing; a 403 on
            // the node path fed ip_ban and nodes stayed banned
            // after re-enabling.
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "websocket disabled"})),
            )
                .into_response();
        }
        Err(err) => {
            warn!(error = %err, "server_ws_enable lookup failed; refusing WS upgrade");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "websocket unavailable"})),
            )
                .into_response();
        }
    }
    if query.token.is_some() || query.machine_id.is_some() {
        // T5/B-L8: cheap concurrency slot BEFORE DB auth.
        let Some(_preauth_permit) = srv_svc.registry().try_acquire_unauth_ws_slot() else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"message": "too many active websocket connections"})),
            )
                .into_response();
        };
        match authenticate_ws_params(&state, &srv_svc, &query).await {
            Ok(preauth) => ws
                .max_message_size(MAX_WS_MESSAGE_BYTES)
                .max_frame_size(MAX_WS_FRAME_BYTES)
                .on_upgrade(move |socket| handle_node_socket(socket, state, Some(preauth))),
            Err((status, err_msg)) => (status, Json(json!({"message": err_msg}))).into_response(),
        }
    } else {
        // Legacy first-frame auth: upgrade first, authenticate on
        // the `auth` frame. A 101 no longer clears the wrong-key
        // counter (ip_ban), but in-socket failures still cannot be
        // counted by HTTP middleware — query auth is the counted
        // path nodes should use.
        ws.max_message_size(MAX_WS_MESSAGE_BYTES)
            .max_frame_size(MAX_WS_FRAME_BYTES)
            .on_upgrade(move |socket| handle_node_socket(socket, state, None))
    }
}

async fn authenticate_ws_params(
    state: &AppState,
    srv_svc: &ServerNodeService,
    params: &NodeAuthQuery,
) -> Result<(WsSessionIdentity, Vec<xboard_core::models::Server>), (StatusCode, &'static str)> {
    if let Some(machine_id) = params.machine_id {
        let token = params.token.as_deref().unwrap_or("");
        if machine_id <= 0 || token.is_empty() {
            return Err((StatusCode::UNAUTHORIZED, "invalid machine credentials"));
        }
        // Round-11 B11-P2-2: DB/internal errors are 503, never
        // compressed to a counted 401 (a DB flap during a
        // reconnect storm banned every node IP).
        let machine = match srv_svc
            .store()
            .authenticate_machine(machine_id, token)
            .await
        {
            Ok(Some(machine)) => machine,
            Ok(None) => {
                // Round-9 B9-P2-3: correct token, disabled machine is
                // not wrong-key guessing (403/403004 exempt in ip_ban).
                match srv_svc
                    .store()
                    .machine_disabled_with_valid_token(machine_id, token)
                    .await
                {
                    Ok(true) => {
                        return Err((StatusCode::FORBIDDEN, "403004 Machine is disabled"));
                    }
                    Ok(false) => {
                        return Err((StatusCode::UNAUTHORIZED, "invalid machine credentials"));
                    }
                    Err(_) => {
                        return Err((StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable"));
                    }
                }
            }
            Err(_) => {
                return Err((StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable"));
            }
        };
        // R6 E-M13: a failed node lookup rejects the auth instead
        // of succeeding with an empty node set.
        let nodes = srv_svc
            .store()
            .list_machine_nodes(machine.id)
            .await
            .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable"))?;
        let node_ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
        return Ok((
            WsSessionIdentity::Machine {
                machine_id: machine.id,
                db_node_ids: node_ids.clone(),
                node_ids,
                token: token.to_string(),
            },
            nodes,
        ));
    }

    // Single-node mode
    let token = params.token.as_deref().unwrap_or("");
    let node_id_str = params.node_id.as_deref().unwrap_or("");
    if token.is_empty() {
        return Err((StatusCode::UNAUTHORIZED, "invalid token"));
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

    // R6 E-M13: one generic error — distinguishing "node not
    // found" from "invalid token" is a node-existence oracle.
    // Round-10 B10-P2-2 exception: a CORRECT credential against a
    // disabled (403/403004) or missing (400) node is not wrong-key
    // guessing and must not feed ip_ban (machine WS + HTTP already
    // distinguish; single-node WS compressed both to 401). The
    // distinction only exists for valid credentials, so no oracle.
    match auth_res {
        Ok(auth_node) => match auth_node.node {
            Some(node) => {
                let nid = node.id;
                Ok((
                    WsSessionIdentity::SingleNode {
                        node_id: nid,
                        token: token.to_string(),
                        node_id_str: node_id_str.to_string(),
                    },
                    vec![node],
                ))
            }
            None => Err((StatusCode::UNAUTHORIZED, "invalid token")),
        },
        Err(err) if err.code() == 403004 => {
            // Policy rejections share 403004 (B11-P2-3); keep the
            // exempt marker, name the actual reason class.
            // B12观察②: require-machine messages say
            // "global server_token auth is disabled" (no
            // "machine token" substring) and were mislabeled.
            if err.to_string().contains("machine")
                || err.to_string().contains("global server_token")
            {
                Err((StatusCode::FORBIDDEN, "403004 machine token required"))
            } else {
                Err((StatusCode::FORBIDDEN, "403004 Node is disabled"))
            }
        }
        Err(err) if err.http_status_code() == 400 && err.code() == 400202 => {
            Err((StatusCode::BAD_REQUEST, "Server does not exist"))
        }
        // Round-11 B11-P2-2: internal/DB errors 503, not counted 401.
        Err(err) if err.http_status_code() >= 500 => {
            Err((StatusCode::SERVICE_UNAVAILABLE, "temporarily unavailable"))
        }
        Err(_) => Err((StatusCode::UNAUTHORIZED, "invalid token")),
    }
}

async fn send_error_and_close(socket: &mut WebSocket, msg: &str) {
    let err_payload = json!({
        "event": "error",
        "data": { "message": msg }
    })
    .to_string();
    let _ = tokio::time::timeout(
        Duration::from_secs(WS_WRITE_TIMEOUT_SECS),
        socket.send(Message::Text(err_payload.into())),
    )
    .await;
    let _ = tokio::time::timeout(Duration::from_secs(WS_WRITE_TIMEOUT_SECS), socket.close()).await;
}

/// Round-5 U3: one full-sync sequence for an already-gated node:
/// capture resync seq + outbox watermark, push snapshot to the
/// owning conn only, ack superseded rows, and open the gate ONLY
/// on a successful ack. Any failure keeps gate + resync flag so
/// the refresh tick retries; deltas never overtake the snapshot.
async fn full_sync_gated_node(
    srv_svc: &ServerNodeService,
    node: &xboard_core::models::Server,
    conn_id: u64,
) -> bool {
    let registry = srv_svc.registry();
    let seq = registry.resync_seq_snapshot();
    let Some(wm) = registry.outbox_watermark(node.id).await else {
        registry.mark_node_needs_resync_for(node.id, conn_id);
        return false;
    };
    let snapshot_seq = match srv_svc.push_full_sync_async(node, conn_id).await {
        Ok(Some(seq)) => seq,
        _ => {
            registry.mark_node_needs_resync_for(node.id, conn_id);
            return false;
        }
    };
    match registry
        .ack_expired_outbox_owned(node.id, wm, Some(conn_id), seq)
        .await
    {
        AckOutcome::Acked(_) => {
            registry.end_node_sync(node.id, conn_id);
            // Round-14 B14-P2-2: only if a broadcast landed
            // after the snapshot (seq moved, frame dropped by
            // the gate) heal with one fresh push; otherwise
            // the snapshot already is current (no dup frame).
            if srv_svc.current_device_sync_seq_round14() != snapshot_seq {
                // Round-16 B16-P2-2 (`round16_push_retry`):
                // bounded retry + needs_resync mark on final
                // failure, never silent stale device table.
                srv_svc
                    .push_device_state_to_node_retry_round16(node.id)
                    .await;
            }
            true
        }
        AckOutcome::NotOwner => false,
        AckOutcome::Failed => {
            registry.mark_node_needs_resync_for(node.id, conn_id);
            false
        }
    }
}

/// Round-6 V2 (B6-L4): re-announce the machine node set from the
/// tick. An admin sync.nodes dropped because another node was
/// syncing used to leave the client rediscovering via pull only.
fn send_sync_nodes_briefs(
    srv_svc: &ServerNodeService,
    machine_id: i64,
    nodes: &[xboard_core::models::Server],
    generation: u64,
    // Round-19 B19-P2-2 (`round19_pending_brief_allow_syncing`):
    // nodes this very refresh newly bound (gate closed by
    // the refresh itself) must be allow-listed, exactly as
    // the admin notify path does -- with `&[]` the pending
    // tick's brief was deterministically dropped by its own
    // syncing gate and full-sync preceded the brief.
    allow_syncing: &[i64],
) -> bool {
    // B15-P2-3 (`round15_brief_canonical_type`): brief type is
    // canonical, same source as build_node_config.
    let briefs: Vec<Value> = nodes
        .iter()
        .map(|n| {
            json!({"id": n.id, "type": xboard_core::models::ServerType::canonical_storage_type_round14(&n.server_type), "name": n.name})
        })
        .collect();
    srv_svc.registry().send_machine_brief_round15(
        machine_id,
        json!({ "nodes": briefs }),
        allow_syncing,
        generation,
    )
}

/// Round-19 B19-P2-1 (`round19_refresh_removed_cleanup`):
/// ONE removed-node收尾 for every refresh road (30s /
/// recheck / pending). Previously only the 30s road cleared
/// devices + broadcast; pending/recheck first-application
/// updated `db_node_ids` so the 30s road never recomputed
/// the removed set and cleanup waited for TTLs (devices
/// 300s, ws-alive 180s). Clears device rows only when the
/// node is not online elsewhere, drops the ws-alive marker
/// on the same condition, and broadcasts the cleared set
/// to same-group peers. Counting semantics (canonical /
/// dual-stack / TTL) untouched -- this only moves the
/// cleanup to the first-application moment.
async fn refresh_removed_cleanup_round19(srv_svc: &ServerNodeService, removed: &[i64]) {
    // Round-24 B24-P2-1 (`round24_direct_road_obligation_only`):
    // NEVER fabricate (ClearNeeded, Instant::now()) here --
    // the forged birth instant made HTTP rows reported
    // after the real unbind look "before recording" and
    // this road deleted them (plus wrote alive=false) even
    // after the obligation drain had freshness-downgraded.
    // Refresh/admin already recorded the obligation with
    // its true birth; this road only drains due entries
    // for the removed ids.
    let items = srv_svc
        .registry()
        .take_pending_cleanup_due_round24(Some(removed));
    if !items.is_empty() {
        refresh_removed_cleanup_round21(srv_svc, &items).await;
    }
}

/// Round-21 B21-P2-1 (`round21_clear_partial_affected`):
/// removed cleanup carrying each node's known affected set.
/// A half-successful clear (rows deleted, load/sync failed)
/// still broadcasts and re-records WITH the affected set;
/// a carried set is resynced even when this run's clear
/// finds nothing left to delete. Alive=false write failure
/// re-records instead of swallowing (B21-P2-1 form two).
async fn refresh_removed_cleanup_round21(
    srv_svc: &ServerNodeService,
    removed: &[(
        i64,
        Vec<i64>,
        xboard_core::services::node_registry::CleanupKindRound23,
        std::time::Instant,
        u32,
    )],
) {
    // Round-23: drain logic lives in core (shared with the
    // periodic drain); WS roads delegate.
    srv_svc.drain_cleanup_obligations_round23(removed).await;
}

/// Round-19 B19-P2-1: added/newly-bound node preparation
/// shared by the refresh roads -- clear the previous
/// incarnation's device rows (owner-checked) and write the
/// ws-alive marker BEFORE any full-sync snapshot reads the
/// device table.
/// Round-26 B26-P2-3 (`round26_prepare_backoff_all_roads`):
/// returns false when a prepare obligation is still in
/// backoff -- the caller must NOT full-sync/open the gate
/// (the node would report, freshness would block the later
/// prepare clear, previous-incarnation rows leak to TTL).
/// The resync mark is (re)asserted here so a later tick
/// finishes the gate once prepare is due.
async fn refresh_added_prepare_round19(
    srv_svc: &ServerNodeService,
    nid: i64,
    conn_id: u64,
) -> bool {
    // Round-27 B27-P2-2 (`round27_prepare_take_three_state`):
    // Blocked (backoff in EITHER set, or another conn's
    // entry) defers -- never forge birth=now and clear
    // directly. Taken merges prepare + due cleanup with the
    // true birth; only a genuine None is born now.
    let (carried, birth, attempts, kind, guard) = match srv_svc
        .registry()
        .take_pending_prepare_round27(nid, conn_id)
    {
        PrepareTakeRound27::Taken {
            users,
            recorded_at,
            attempts,
            kind,
            guard,
        } => (users, recorded_at, attempts, kind, guard),
        PrepareTakeRound27::None { guard } => (
            Vec::new(),
            std::time::Instant::now(),
            0,
            xboard_core::services::node_registry::CleanupKindRound23::ClearNeeded,
            guard,
        ),
        PrepareTakeRound27::Blocked { .. } => {
            srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
            return false;
        }
    };
    // Round-27 B27-P2-1 (`round27_prepare_gate_outcome`):
    // this road's OWN prepare outcome gates full-sync. A
    // Failed/Partial clear (or carried count-sync failure)
    // re-records with backoff and returns false, so the
    // caller does not open the gate and let reports block
    // the deferred clear via freshness.
    refresh_added_prepare_round21(
        srv_svc, nid, conn_id, &carried, birth, attempts, kind, guard,
    )
    .await
}

/// Round-21 B21-P2-1 (`round21_clear_partial_affected`):
/// prepare with a carried affected set; half-success
/// re-records prepare WITH the set (a bare re-prepare would
/// clear nothing and never resync counts).
#[allow(clippy::too_many_arguments)] // + RAII guard (round29)
async fn refresh_added_prepare_round21(
    srv_svc: &ServerNodeService,
    nid: i64,
    conn_id: u64,
    carried: &[i64],
    // Round-25 B25-P2-1/4: obligation birth (freshness
    // baseline for the direct clear + re-record identity) and
    // failure count (prepare backoff step).
    birth: std::time::Instant,
    attempts: u32,
    // Round-28 B28-P2-1: merged obligation kind, so an
    // owner-lost skip transfers it back unguessed.
    kind: xboard_core::services::node_registry::CleanupKindRound23,
    // Round-29 B29-P1-1: RAII in-flight guard; dropping
    // it at ANY exit (incl. cancellation) ends the gate.
    _guard: InflightPrepareGuardRound29,
) -> bool {
    // Round-27 B27-P2-1 (`round27_prepare_gate_outcome`):
    // false = gate stays closed (Failed ClearNeeded,
    // Partial ResyncOnly, or carried sync failure -- all
    // re-recorded with backoff + resync mark). Partial rows
    // are already deleted, but deferring full-sync until
    // the resync obligation discharges keeps one rule:
    // no full-sync while any prepare obligation is pending.
    // Round-28 B28-P2-3: landing watermark at obligation
    // birth; stale pre-birth reports landing later drop.
    srv_svc.registry().mark_device_report_at_round28(nid, birth);
    let mut ready = true;
    let mut affected_all: Vec<i64> = carried.to_vec();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let registry = srv_svc.registry().clone();
        match srv_svc
            .devices()
            // Round-25 B25-P2-1 form four: the direct prepare
            // clear joins the freshness guard -- HTTP rows
            // reported after the obligation birth (dual-report
            // node bound seconds ago) are current-incarnation
            // rows, not previous-incarnation litter.
            .clear_all_node_devices_if_round21(nid, move || {
                registry.node_owned_by(nid, conn_id)
                    && !registry.device_reported_after_round23(nid, birth)
            })
            .await
        {
            // Round-28 B28-P2-1 (`round28_clear_skipped`):
            // owner lost mid-clear -> transfer the merged
            // obligation back (true birth/kind/attempts),
            // gate stays closed. Freshness skip (report
            // after birth already landed) -> rows are
            // current-incarnation; ready so full-sync runs
            // and the node's snapshot replace discharges
            // stale rows (chosen side, B28-P2-2), resync
            // marked for roads without their own full-sync.
            ClearOutcomeRound21::Skipped => {
                if !srv_svc.registry().node_owned_by(nid, conn_id) {
                    srv_svc.registry().record_pending_prepare_at_round25(
                        nid,
                        conn_id,
                        &affected_all,
                        kind,
                        birth,
                        attempts,
                    );
                    ready = false;
                } else {
                    srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
                }
                break;
            }
            ClearOutcomeRound21::Done(affected) => {
                for uid in affected {
                    if !affected_all.contains(&uid) {
                        affected_all.push(uid);
                    }
                }
                break;
            }
            ClearOutcomeRound21::Partial { affected, error } => {
                warn!(node_id = nid, error = %error, "added-node clear half-succeeded; pending prepare re-recorded with affected set");
                for uid in affected {
                    if !affected_all.contains(&uid) {
                        affected_all.push(uid);
                    }
                }
                // Round-24 B24-P2-2: Partial = rows deleted,
                // resync-only kind carried, never guessed.
                srv_svc.registry().record_pending_prepare_at_round25(
                    nid,
                    conn_id,
                    &affected_all,
                    xboard_core::services::node_registry::CleanupKindRound23::ResyncOnly,
                    birth,
                    attempts + 1,
                );
                srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
                ready = false;
                break;
            }
            ClearOutcomeRound21::Failed(error) if attempt < 3 => {
                warn!(node_id = nid, attempt, error = %error, "added-node device clear failed; retrying");
                tokio::time::sleep(Duration::from_millis(50 * attempt)).await;
            }
            ClearOutcomeRound21::Failed(error) => {
                warn!(node_id = nid, error = %error, "added-node device clear failed; pending prepare re-recorded");
                // Round-24 B24-P2-2: Failed = rows still
                // present, clear-needed kind carried.
                srv_svc.registry().record_pending_prepare_at_round25(
                    nid,
                    conn_id,
                    &affected_all,
                    xboard_core::services::node_registry::CleanupKindRound23::ClearNeeded,
                    birth,
                    attempts + 1,
                );
                srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
                ready = false;
                break;
            }
        }
    }
    if ready
        && !carried.is_empty()
        && let Err(error) = srv_svc
            .devices()
            .sync_online_counts_for_users_round21(&affected_all)
            .await
    {
        warn!(node_id = nid, error = %error, "carried affected count resync failed; pending prepare re-recorded");
        // Carried count-sync failure: rows already deleted
        // by the clear above -- resync-only.
        srv_svc.registry().record_pending_prepare_at_round25(
            nid,
            conn_id,
            &affected_all,
            xboard_core::services::node_registry::CleanupKindRound23::ResyncOnly,
            birth,
            attempts + 1,
        );
        srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
        ready = false;
    }
    // Round-20 B20-P2-2 (`round20_alive_recheck`): do not
    // write the alive marker back for a node unbound /
    // disabled during the clear await.
    if ready && srv_svc.registry().node_owned_by(nid, conn_id) {
        let _ = srv_svc
            .store()
            .set_cache_json(
                &format!("node_ws_alive:{nid}"),
                &json!(true),
                WS_ALIVE_TTL_SECS,
            )
            .await;
    }
    // Round-29 B29-P1-1: guard drops on return, ending
    // the in-flight marker (generation-checked).
    ready
}

/// Round-20 B20-P2-1 (`round20_pending_cleanup`): consume
/// refresh-recorded obligations at tick start (machine
/// sessions) -- removed cleanup for transient bind/unbind
/// the db-snapshot diff cannot reconstruct, and prepare
/// for nodes bound since the last tick. Resync-segment
/// finishes additionally consume per node (see tick body),
/// covering binds that land DURING the tick.
async fn drain_pending_refresh_round20(srv_svc: &ServerNodeService, conn_id: u64) {
    // Round-28 B28-P2-1 (`round28_drain_no_steal`):
    // prepare first (it merges due cleanup with the true
    // birth); cleanup drain after, and its take excludes
    // prepare-pending nodes anyway.
    for (nid, _carried, _kind) in srv_svc.registry().pending_prepare_for_conn_round20(conn_id) {
        if srv_svc.registry().node_owned_by(nid, conn_id) {
            // Round-27 B27-P2-2: three-state take; Blocked
            // (cleanup backoff / race re-record) and None
            // (already discharged elsewhere) skip WITHOUT
            // forging birth=now.
            if let PrepareTakeRound27::Taken {
                users: carried,
                recorded_at: birth,
                attempts,
                kind,
                guard,
            } = srv_svc
                .registry()
                .take_pending_prepare_round27(nid, conn_id)
            {
                let _ready = refresh_added_prepare_round21(
                    srv_svc, nid, conn_id, &carried, birth, attempts, kind, guard,
                )
                .await;
            }
        } else if let PrepareTakeRound27::Taken {
            users: carried,
            kind,
            recorded_at,
            attempts,
            guard,
        } = srv_svc
            .registry()
            .take_pending_prepare_round27(nid, conn_id)
        {
            // Round-29 B29-P1-1 (`round29_inflight_raii_guard`):
            // transfer and gate-end are DECOUPLED. An empty
            // ResyncOnly take (newly_bound shape) has nothing
            // to transfer, but the guard must still drop --
            // the old shape only ended the marker inside the
            // transfer branch and bricked the node until
            // panel restart.
            if !carried.is_empty()
                || kind == xboard_core::services::node_registry::CleanupKindRound23::ClearNeeded
            {
                // Round-22 B22-P2-1 (`round22_carried_all_exits`):
                // not owned any more -- transfer the carried set
                // to cleanup instead of dropping it with the entry.
                // Round-24 B24-P2-2: with its OWN kind. Round-25:
                // and its OWN birth. Round-26: attempts ride along.
                srv_svc.registry().record_cleanup_transfer_round26(
                    nid,
                    &carried,
                    kind,
                    recorded_at,
                    attempts,
                    std::time::Instant::now(),
                );
            }
            drop(guard);
        }
    }
    let cleanup = srv_svc.registry().take_pending_cleanup_round20();
    if !cleanup.is_empty() {
        refresh_removed_cleanup_round21(srv_svc, &cleanup).await;
    }
}

async fn handle_node_socket(
    mut socket: WebSocket,
    state: AppState,
    preauth: Option<(WsSessionIdentity, Vec<xboard_core::models::Server>)>,
) {
    let Ok(srv_svc) = state.server_node_service().cloned() else {
        send_error_and_close(&mut socket, "server node service unavailable").await;
        return;
    };

    // R6 B-L1: legacy first-frame auth runs under a small separate
    // unauthenticated slot pool; the real connection slot is taken
    // only after authentication succeeds.
    let mut unauth_permit = None;
    if preauth.is_none() {
        match srv_svc.registry().try_acquire_unauth_ws_slot() {
            Some(permit) => unauth_permit = Some(permit),
            None => {
                send_error_and_close(&mut socket, "too many active websocket connections").await;
                return;
            }
        }
    }

    // Query credentials were already verified pre-upgrade (H02);
    // only the legacy first-frame path authenticates here.
    let (mut identity, mut bound_nodes) = match preauth {
        Some(pair) => pair,
        None => {
            let resolved_query =
                match tokio::time::timeout(Duration::from_secs(AUTH_TIMEOUT_SECS), socket.next())
                    .await
                {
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
                };
            match authenticate_ws_params(&state, &srv_svc, &resolved_query).await {
                Ok(pair) => pair,
                Err((_status, err_msg)) => {
                    send_error_and_close(&mut socket, err_msg).await;
                    return;
                }
            }
        }
    };
    drop(unauth_permit);
    let Some(_ws_permit) = srv_svc.registry().try_acquire_ws_slot() else {
        send_error_and_close(&mut socket, "too many active websocket connections").await;
        return;
    };

    let (mut ws_sink, mut ws_stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(WS_CHANNEL_CAPACITY);
    let pending_bytes = Arc::new(AtomicUsize::new(0));
    let conn_id = srv_svc.registry().allocate_conn_id();

    // Start the WebSocket writer BEFORE emitting `auth.success` and initial full sync so
    // multi-node machines stream frames smoothly instead of filling the bounded queue before drain.
    // R6 P1-9 (B-M3/E-H6): every socket write is time-bounded — a
    // half-open peer that never reads must not pin the writer (and
    // with it the session cleanup and connection slot) forever.
    let writer_pending_bytes = Arc::clone(&pending_bytes);
    let mut writer_task = tokio::spawn(async move {
        while let Some(outbound) = rx.recv().await {
            let len = outbound.len();
            let send_res = tokio::time::timeout(
                Duration::from_secs(WS_WRITE_TIMEOUT_SECS),
                ws_sink.send(Message::Text(outbound.into())),
            )
            .await;
            release_ws_pending_bytes(&writer_pending_bytes, len);
            match send_res {
                Ok(Ok(())) => {}
                Ok(Err(_)) => break,
                Err(_) => {
                    warn!("Node WebSocket writer timed out; closing session");
                    break;
                }
            }
        }
        // Round-5 U3: drop rx BEFORE the close handshake so
        // tx.is_closed() turns true immediately (no假在线 while
        // close waits up to the write timeout).
        drop(rx);
        let _ =
            tokio::time::timeout(Duration::from_secs(WS_WRITE_TIMEOUT_SECS), ws_sink.close()).await;
    });

    // Register session in `NodeRegistry`, clear stale devices, emit
    // `auth.success`, and stream full sync. R6 P1-9 (B-M4/E-H6):
    // auth.success and every full sync are time-bounded, and ANY
    // failure closes the session so the node reconnects and
    // re-syncs — the old code kept a registered-but-unsynced
    // session alive with its device counts already cleared.
    // R3 P1-7: id watermarks captured before registration/sync;
    // deltas enqueued after this point drain after the snapshot.
    // T5: watermark captured AFTER gate+register (below), so
    // deltas queued before the snapshot are acked as superseded
    // and deltas after it drain in order.
    let mut initial_sync_ok = true;
    let close_signal = match &mut identity {
        WsSessionIdentity::SingleNode {
            node_id,
            token,
            node_id_str,
        } => {
            let signal = srv_svc.registry().register_node_syncing(
                *node_id,
                conn_id,
                tx.clone(),
                Arc::clone(&pending_bytes),
            );
            // Round-17 B17-P2-2 (`round17_register_revalidate`):
            // the query-auth snapshot may predate a disable /
            // unbind / token reset whose evict found no handle.
            // Re-verify AFTER registering (evicts now land) and
            // BEFORE auth.success / full sync; failure or a DB
            // error closes without pushing config/users.
            match state
                .auth
                .verify_node_v2(
                    &NodeAuthQuery {
                        token: Some(token.clone()),
                        node_id: Some(node_id_str.clone()),
                        node_type: None,
                        machine_id: None,
                    },
                    false,
                )
                .await
            {
                Ok(auth_node)
                    if auth_node
                        .node
                        .as_ref()
                        .is_some_and(|n| n.id == *node_id && n.enabled != Some(false)) =>
                {
                    bound_nodes = vec![auth_node.node.unwrap()];
                }
                _ => {
                    warn!(
                        node_id,
                        "Node credential no longer valid at registration; closing"
                    );
                    initial_sync_ok = false;
                }
            }
            if initial_sync_ok {
                let _ = srv_svc
                    .store()
                    .set_cache_json(
                        &format!("node_ws_alive:{node_id}"),
                        &json!(true),
                        WS_ALIVE_TTL_SECS,
                    )
                    .await;
                // Round-22 B22-P2-2 (`round22_carried_all_exits`):
                // initial clear goes through the three-state
                // prepare helper -- Partial/Failed re-record
                // with the affected set instead of the old
                // signature discarding it.
                let nid = *node_id;
                // Round-26 B26-P2-3: initial road joins the
                // prepare backoff gate; deferred = no full-sync
                // yet, resync tick finishes after prepare.
                let prepared = refresh_added_prepare_round19(&srv_svc, nid, conn_id).await;

                let auth_ok = json!({
                    "event": "auth.success",
                    "data": { "node_id": node_id }
                })
                .to_string();
                let len = auth_ok.len();
                pending_bytes.fetch_add(len, Ordering::AcqRel);
                let auth_sent = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(WS_WRITE_TIMEOUT_SECS),
                        tx.send(auth_ok)
                    )
                    .await,
                    Ok(Ok(()))
                );
                if !auth_sent {
                    release_ws_pending_bytes(&pending_bytes, len);
                    initial_sync_ok = false;
                } else if prepared {
                    for node in &bound_nodes {
                        if !full_sync_gated_node(&srv_svc, node, conn_id).await {
                            initial_sync_ok = false;
                            break;
                        }
                    }
                }
            }
            signal
        }
        WsSessionIdentity::Machine {
            machine_id,
            node_ids,
            db_node_ids,
            token,
        } => {
            let signal = srv_svc.registry().register_machine_syncing(
                *machine_id,
                node_ids.clone(),
                conn_id,
                tx.clone(),
                Arc::clone(&pending_bytes),
            );
            // Round-17 B17-P2-2 (`round17_register_revalidate`):
            // same window as single-node -- re-authenticate and
            // re-list after registering, before auth.success /
            // full sync. Fresh set replaces the snapshot via a
            // generation-guarded refresh; a stale refresh (a
            // newer snapshot landed meanwhile) defers every
            // bound node's sync to the resync tick instead of
            // pushing possibly-old config now.
            let brief_gen = srv_svc.registry().begin_machine_brief_round15(*machine_id);
            let revalidated = match srv_svc
                .store()
                .authenticate_machine(*machine_id, token)
                .await
            {
                Ok(Some(_)) => srv_svc.store().list_machine_nodes(*machine_id).await.ok(),
                _ => None,
            };
            match revalidated {
                Some(nodes) => {
                    let fresh_ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
                    let (bound, _newly, applied) =
                        srv_svc.registry().refresh_machine_nodes_gen_round16(
                            *machine_id,
                            fresh_ids.clone(),
                            brief_gen,
                        );
                    if applied {
                        *db_node_ids = fresh_ids;
                        bound_nodes = nodes
                            .into_iter()
                            .filter(|n| bound.contains(&n.id))
                            .collect();
                    } else {
                        for nid in &bound {
                            srv_svc.registry().mark_node_needs_resync_for(*nid, conn_id);
                        }
                        bound_nodes = Vec::new();
                    }
                    *node_ids = bound;
                }
                None => {
                    warn!(
                        machine_id,
                        "Machine credential no longer valid at registration; closing"
                    );
                    srv_svc
                        .registry()
                        .mark_machine_snapshot_failed_round17(*machine_id, brief_gen);
                    initial_sync_ok = false;
                }
            }
            if initial_sync_ok {
                let alive_batch: Vec<(String, Value, u64)> = node_ids
                    .iter()
                    .map(|&nid| {
                        (
                            format!("node_ws_alive:{nid}"),
                            json!(true),
                            WS_ALIVE_TTL_SECS,
                        )
                    })
                    .collect();
                let _ = srv_svc.store().set_cache_json_batch(&alive_batch).await;
                let mut prepare_deferred: Vec<i64> = Vec::new();
                for nid in node_ids.iter().copied() {
                    // Round-22 B22-P2-2 + round-26 B26-P2-3:
                    // initial machine clear via the prepare
                    // helper (backoff gate included); deferred
                    // nodes skip full-sync until prepare is due.
                    if !refresh_added_prepare_round19(&srv_svc, nid, conn_id).await {
                        prepare_deferred.push(nid);
                    }
                }
                // Round-20 B20-P2-1: nodes the revalidate
                // refresh unbound get their removed cleanup
                // now, not at TTL.
                let pending_cleanup = srv_svc.registry().take_pending_cleanup_round20();
                if !pending_cleanup.is_empty() {
                    refresh_removed_cleanup_round21(&srv_svc, &pending_cleanup).await;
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
                let auth_sent = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(WS_WRITE_TIMEOUT_SECS),
                        tx.send(auth_ok)
                    )
                    .await,
                    Ok(Ok(()))
                );
                if !auth_sent {
                    release_ws_pending_bytes(&pending_bytes, len);
                    initial_sync_ok = false;
                } else {
                    for node in &bound_nodes {
                        if prepare_deferred.contains(&node.id) {
                            continue;
                        }
                        if !full_sync_gated_node(&srv_svc, node, conn_id).await {
                            initial_sync_ok = false;
                            break;
                        }
                    }
                }
            }
            signal
        }
    };

    if !initial_sync_ok {
        warn!(
            conn_id,
            "Node WebSocket initial sync failed; closing so the node reconnects"
        );
        // Round-30 B30-P2-2 (`round30_conn_owned_watermark`):
        // identity lags admin dynamic binding by a tick;
        // union with conn-owned ids (still owned-filtered
        // below) so a just-bound node is watermarked and
        // alive=false'd like identity ids. Taken-over ids
        // stay excluded by the ownership check.
        let mut failed_ids: Vec<i64> = match &identity {
            WsSessionIdentity::SingleNode { node_id, .. } => vec![*node_id],
            WsSessionIdentity::Machine { node_ids, .. } => node_ids.clone(),
        };
        for nid in srv_svc.registry().conn_owned_node_ids(conn_id) {
            if !failed_ids.contains(&nid) {
                failed_ids.push(nid);
            }
        }
        // Round-26 B26-P2-1 (`round26_birth_rerecord_exits`):
        // birth is the failure instant, captured BEFORE the
        // alive-write await -- re-recording at `now` after it
        // forged the baseline past HTTP rows reported during
        // the write and drain deleted them.
        let initial_fail_at = std::time::Instant::now();
        // Round-29 B29-P2-3 (`round29_initial_fail_watermark`):
        // stamp the landing watermark like disconnect does,
        // BEFORE unregistering, for ids this conn still owns
        // -- a report received before the failure but landing
        // after it used to resurrect rows with no later
        // clear (session closed, no obligation), leaking
        // to TTL. Taken-over ids are skipped so the new
        // owner's in-flight reports are not dropped; the
        // watermark value is the failure instant, so a
        // takeover owner's later-received reports pass.
        for nid in &failed_ids {
            if srv_svc.registry().node_owned_by(*nid, conn_id) {
                srv_svc
                    .registry()
                    .mark_device_report_at_round28(*nid, initial_fail_at);
            }
        }
        match &identity {
            WsSessionIdentity::SingleNode { node_id, .. } => {
                srv_svc.registry().unregister_node(*node_id, conn_id);
            }
            WsSessionIdentity::Machine { machine_id, .. } => {
                srv_svc.registry().unregister_machine(*machine_id, conn_id);
            }
        }
        for nid in failed_ids {
            if !srv_svc.registry().is_node_online(nid)
                && let Err(error) = srv_svc
                    .store()
                    .set_cache_json(&format!("node_ws_alive:{nid}"), &json!(false), 0)
                    .await
            {
                // Round-22 B22-P2-2 (`round22_carried_all_exits`):
                // alive=false write failure records cleanup;
                // the drain below retries it immediately.
                warn!(node_id = nid, error = %error, "initial-fail alive=false write failed; pending cleanup recorded");
                srv_svc
                    .registry()
                    .record_pending_cleanup_at_round25(nid, &[], initial_fail_at);
            }
        }
        // Round-21 B21-P2-2 (`round21_pending_exit_consume`):
        // the revalidate refresh may have recorded cleanup /
        // prepare obligations before auth/full-sync failed.
        // Unregister above already dropped this conn's
        // prepare entries; drain cleanup here instead of
        // leaving removed rows/markers to TTL with no session.
        let pending_cleanup = srv_svc.registry().take_pending_cleanup_round20();
        if !pending_cleanup.is_empty() {
            refresh_removed_cleanup_round21(&srv_svc, &pending_cleanup).await;
        }
        drop(tx);
        finish_writer(writer_task).await;
        return;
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
                // Round-5 U3: transient full queue skips this ping,
                // it does not kill heartbeat for the session.
                continue;
            }
            ping_pending_bytes.fetch_add(len, Ordering::AcqRel);
            if ping_tx.try_send(frame).is_err() {
                release_ws_pending_bytes(&ping_pending_bytes, len);
                if ping_tx.is_closed() {
                    break;
                }
            }
        }
    });

    // Inbound event loop (`pong`, `node.status`, `report.devices`,
    // `request.devices`). M26: any inbound frame refreshes the
    // liveness deadline; silence past it closes the half-open
    // socket. M27: registry eviction/takeover signals close.
    // M29: a 30s tick refreshes machine node sets and disconnects
    // disabled machines/nodes (and honours server_ws_enable being
    // switched off mid-session, H05).
    let (burst, refill) = ws_inbound_budget(ws_identity_node_count(&identity));
    let mut inbound_limiter = WsInboundRateLimiter::new(burst, refill);
    let mut last_inbound = Instant::now();
    // R6 E-H6: tick every 10s for the inbound deadline (the old
    // 30s-only check let a half-open session live 130-160s); the
    // heavier refresh work still runs every WS_REFRESH_INTERVAL_SECS.
    let mut refresh_interval = tokio::time::interval(Duration::from_secs(10));
    refresh_interval.tick().await; // skip immediate tick
    let mut ticks_since_refresh: u64 = 0;
    let mut refresh_failures: u32 = 0;
    'session: loop {
        let msg_res = tokio::select! {
            biased;
            // T5/P1-6: writer death closes the session (no假在线).
            _ = &mut writer_task => {
                warn!(conn_id, "Node WebSocket writer exited; closing session");
                break 'session;
            }
            _ = close_signal.notified() => {
                debug!("Node WebSocket closed by registry eviction/takeover");
                break 'session;
            }
            _ = refresh_interval.tick() => {
                let tick_start = Instant::now();
                if last_inbound.elapsed() > Duration::from_secs(WS_INBOUND_DEADLINE_SECS) {
                    warn!("Node WebSocket inbound deadline exceeded (no pong); closing");
                    break 'session;
                }
                if tx.is_closed() {
                    warn!(conn_id, "Node WebSocket outbound channel closed; closing session");
                    break 'session;
                }
                // Round-20 B20-P2-1 (`round20_pending_cleanup`):
                // every tick first discharges refresh-recorded
                // cleanup/prepare obligations, independent of
                // the db-snapshot diff below (transient
                // bind/unbind between ticks is invisible to it).
                drain_pending_refresh_round20(&srv_svc, conn_id).await;
                // T5/E4-M6 + round-5 U3: bound claim recheck even
                // when DB set unchanged. Trigger also when a DB node
                // is not owned (previously occupied, now free --
                // B5-L4), and full-sync every node this refresh
                // newly binds (E5-M3: gate was closed with nobody
                // pushing sync/ack/open).
                if let WsSessionIdentity::Machine { machine_id, node_ids, db_node_ids, .. } = &mut identity {
                    let owned: Vec<i64> = node_ids.iter().copied()
                        .filter(|nid| srv_svc.registry().node_owned_by(*nid, conn_id)).collect();
                    let db_all_owned = db_node_ids.iter()
                        .all(|nid| srv_svc.registry().node_owned_by(*nid, conn_id));
                    // Round-6 V2 (B6-M2): admin may have bound a
                    // db-known node directly (gate closed + marked)
                    // while identity still lacks it; that alone must
                    // trigger the finish-sync path below.
                    // Round-9 B9-P2-2: pure-addition binding -- the
                    // new node is in neither identity nor db snapshot
                    // yet, but the registry already owns it here.
                    let identity_missing_owned = db_node_ids.iter().any(|nid|
                        srv_svc.registry().node_owned_by(*nid, conn_id) && !node_ids.contains(nid))
                        || srv_svc.registry().conn_owned_node_ids(conn_id).iter()
                            .any(|nid| !node_ids.contains(nid));
                    if owned.len() != node_ids.len() || !db_all_owned || identity_missing_owned {
                        // Round-6 V2 (B6-M3): never rebind from the
                        // cached set -- admin may have unbound /
                        // disabled / transferred a node since. Only
                        // on mismatch, read the CURRENT db set; on
                        // lookup failure skip rebinding entirely.
                        let brief_gen = srv_svc
                            .registry()
                            .begin_machine_brief_round15(*machine_id);
                        match srv_svc.store().list_machine_nodes(*machine_id).await {
                            Ok(nodes) => {
                                let fresh_ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
                                // Round-19 B19-P2-1: removed set
                                // from the pre-refresh db snapshot.
                                let removed_round19: Vec<i64> = db_node_ids
                                    .iter()
                                    .copied()
                                    .filter(|id| !fresh_ids.contains(id))
                                    .collect();
                                let (bound, newly_bound, applied) = srv_svc.registry()
                                    .refresh_machine_nodes_gen_round16(*machine_id, fresh_ids.clone(), brief_gen);
                                // Round-16: stale snapshot must not
                                // regress identity db set either.
                                if applied {
                                    *db_node_ids = fresh_ids;
                                }
                                *node_ids = bound;
                                // Round-17 B17-P2-1
                                // (`round17_recheck_stale_gate`): a
                                // stale snapshot must not finish
                                // gates with its stale node objects
                                // (config/groups pushed old) nor
                                // send its brief. The newer
                                // snapshot's path (admin mark +
                                // resync tick) finishes instead.
                                if applied {
                                refresh_removed_cleanup_round19(
                                    &srv_svc,
                                    &removed_round19,
                                )
                                .await;
                                // Nodes admin bound+marked that this
                                // refresh did not newly bind still
                                // need their gate finished (B6-M2).
                                let mut finish: Vec<i64> = newly_bound;
                                for n in &nodes {
                                    if node_ids.contains(&n.id)
                                        && srv_svc.registry().node_owned_by(n.id, conn_id)
                                        && (srv_svc.registry().node_needs_resync_for(n.id, conn_id)
                                            || srv_svc.registry().node_is_syncing(n.id))
                                        && !finish.contains(&n.id)
                                    {
                                        finish.push(n.id);
                                    }
                                }
                                for nid in finish {
                                    if tx.is_closed() { break; }
                                    let node = nodes.iter().find(|n| n.id == nid).cloned();
                                    if let Some(node) = node.filter(|n| n.enabled != Some(false)) {
                                        if !srv_svc.registry().begin_node_sync(nid, conn_id) {
                                            continue;
                                        }
                                        if refresh_added_prepare_round19(
                                            &srv_svc, nid, conn_id,
                                        )
                                        .await
                                        {
                                            full_sync_gated_node(&srv_svc, &node, conn_id)
                                                .await;
                                        }
                                    } else {
                                        srv_svc.registry().mark_node_needs_resync_for(nid, conn_id);
                                    }
                                }
                                send_sync_nodes_briefs(&srv_svc, *machine_id, &nodes, brief_gen, &[]);
                                }
                            }
                            Err(err) => {
                                warn!(machine_id, error = %err, "bound recheck db lookup failed; not rebinding from cached set");
                                srv_svc
                                    .registry()
                                    .mark_machine_snapshot_failed_round17(*machine_id, brief_gen);
                                *node_ids = owned;
                            }
                        }
                    }
                }
                ticks_since_refresh += 1;
                if ticks_since_refresh * 10 < WS_REFRESH_INTERVAL_SECS {
                    continue 'session;
                }
                ticks_since_refresh = 0;
                // R6 B-L2/E-M13: fail closed on lookup error too.
                match srv_svc.is_ws_enabled().await {
                    Ok(true) => {}
                    Ok(false) => {
                        debug!("Node WebSocket closed: server_ws_enable switched off");
                        break 'session;
                    }
                    Err(err) => {
                        warn!(error = %err, "server_ws_enable lookup failed; closing Node WebSocket");
                        break 'session;
                    }
                }
                let mut refresh_failed = false;
                match &mut identity {
                    WsSessionIdentity::SingleNode {
                        node_id,
                        token,
                        node_id_str,
                    } => {
                        match srv_svc.store().find_server_by_id(*node_id).await {
                            Ok(Some(node)) if node.enabled != Some(false) => {}
                            Ok(_) => {
                                debug!(node_id, "Node disabled/removed; closing WebSocket");
                                break 'session;
                            }
                            Err(_) => refresh_failed = true,
                        }
                        // R3 P1-8: re-verify the credential itself,
                        // like the machine path always did. A rotated
                        // node key / changed server_token closes the
                        // old session within one refresh tick; a DB
                        // error only counts toward the bounded
                        // consecutive-failure close.
                        if !refresh_failed {
                            match state
                                .auth
                                .verify_node_v2(
                                    &NodeAuthQuery {
                                        token: Some(token.clone()),
                                        node_id: Some(node_id_str.clone()),
                                        node_type: None,
                                        machine_id: None,
                                    },
                                    false,
                                )
                                .await
                            {
                                Ok(auth_node)
                                    if auth_node.node.as_ref().map(|n| n.id)
                                        == Some(*node_id) => {}
                                Ok(_) => {
                                    debug!(node_id, "Node credential no longer resolves to this node; closing WebSocket");
                                    break 'session;
                                }
                                // Round-12 B12-P2-3: policy
                                // rejections (403/403004: node
                                // rebound to a machine, machine
                                // disabled, require-machine) and
                                // missing-node 400202 are
                                // credential/policy invalidation --
                                // close now, not after 3 refresh
                                // failures (~60-90s of delta leak).
                                Err(err)
                                    if err.code() == 403004
                                        || (err.http_status_code() == 400
                                            && err.code() == 400202) =>
                                {
                                    debug!(node_id, "Node credential policy-rejected; closing WebSocket");
                                    break 'session;
                                }
                                Err(
                                    AppError::Unauthorized(_)
                                    | AppError::Forbidden(_)
                                    | AppError::NotFound(_)
                                    | AppError::Validation { .. },
                                ) => {
                                    debug!(node_id, "Node credential revoked/rotated; closing WebSocket");
                                    break 'session;
                                }
                                Err(_) => refresh_failed = true,
                            }
                        }
                    }
                    WsSessionIdentity::Machine { machine_id, node_ids, db_node_ids, token } => {
                        match srv_svc.store().authenticate_machine(*machine_id, token).await {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                debug!(machine_id, "Machine disabled/removed; closing WebSocket");
                                break 'session;
                            }
                            Err(_) => refresh_failed = true,
                        }
                        // Round-16 B16-P2-1: claim generation
                        // BEFORE the DB snapshot on this path too.
                        let brief_gen = srv_svc
                            .registry()
                            .begin_machine_brief_round15(*machine_id);
                        match srv_svc.store().list_machine_nodes(*machine_id).await {
                            Ok(nodes) => {
                                let new_ids: Vec<i64> = nodes.iter().map(|n| n.id).collect();
                                if new_ids == *db_node_ids {
                                    // Round-17 B17-P2-1: observed
                                    // fresh set, unchanged -- advance
                                    // watermark so an older refresh
                                    // cannot land after it.
                                    srv_svc
                                        .registry()
                                        .observe_machine_snapshot_round17(*machine_id, brief_gen);
                                }
                                if new_ids != *db_node_ids {
                                    let removed: Vec<i64> = db_node_ids
                                        .iter()
                                        .copied()
                                        .filter(|id| !new_ids.contains(id))
                                        .collect();
                                    let added: Vec<_> = nodes
                                        .iter()
                                        .filter(|n| !db_node_ids.contains(&n.id))
                                        .cloned()
                                        .collect();
                                    // R6 E-M12: identity claims only
                                    // nodes actually bound here.
                                    let (bound, newly_bound, applied) = srv_svc
                                        .registry()
                                        .refresh_machine_nodes_gen_round16(*machine_id, new_ids.clone(), brief_gen);
                                    if applied {
                                        *db_node_ids = new_ids;
                                    }
                                    *node_ids = bound;
                                    // Round-17: stale snapshot side
                                    // effects (device clear / stale
                                    // full-sync) gated on applied,
                                    // same as the recheck path.
                                    if applied {
                                    refresh_removed_cleanup_round19(
                                        &srv_svc,
                                        &removed,
                                    )
                                    .await;
                                    // Round-5 U3: sync every node that
                                    // is newly in the DB set OR newly
                                    // bound by this refresh (was
                                    // occupied before); both start
                                    // gated and need the same finish.
                                    let sync_nodes: Vec<_> = nodes.iter()
                                        .filter(|n| node_ids.contains(&n.id)
                                            && (added.iter().any(|a| a.id == n.id)
                                                || newly_bound.contains(&n.id)))
                                        .cloned().collect();
                                    for node in &sync_nodes {
                                        if tx.is_closed() { break; }
                                        if refresh_added_prepare_round19(
                                            &srv_svc, node.id, conn_id,
                                        )
                                        .await
                                        {
                                            full_sync_gated_node(&srv_svc, node, conn_id)
                                                .await;
                                        }
                                    }
                                    }
                                }
                            }
                            Err(_) => {
                                srv_svc
                                    .registry()
                                    .mark_machine_snapshot_failed_round17(*machine_id, brief_gen);
                                refresh_failed = true;
                            }
                        }
                    }
                }
                if refresh_failed {
                    refresh_failures += 1;
                    if refresh_failures >= WS_REFRESH_MAX_CONSECUTIVE_FAILURES {
                        warn!("Node WebSocket refresh lookups failing repeatedly; closing");
                        break 'session;
                    }
                } else {
                    refresh_failures = 0;
                }
                // M16: expired outbox deltas left a hole in this
                // node's stream — push a full sync, then ack the
                // superseded rows. Failure keeps the flag set and
                // retries on the next refresh tick.
                // Round-6 V2 (B6-M2): candidates are identity UNION
                // db-known nodes this conn owns -- an admin-bound
                // node missing from identity must still finish.
                let resync_ids: Vec<i64> = match &identity {
                    WsSessionIdentity::SingleNode { node_id, .. } => vec![*node_id],
                    WsSessionIdentity::Machine { node_ids, db_node_ids, .. } => {
                        let mut ids = node_ids.clone();
                        for nid in db_node_ids {
                            if srv_svc.registry().node_owned_by(*nid, conn_id)
                                && !ids.contains(nid)
                            {
                                ids.push(*nid);
                            }
                        }
                        // Round-9 B9-P2-2: newly bound nodes missing
                        // from both snapshots still finish their gate.
                        for nid in srv_svc.registry().conn_owned_node_ids(conn_id) {
                            if !ids.contains(&nid) {
                                ids.push(nid);
                            }
                        }
                        ids
                    }
                };
                for nid in resync_ids {
                    if tx.is_closed() {
                        break 'session;
                    }
                    if (srv_svc.registry().node_needs_resync_for(nid, conn_id)
                        || srv_svc.registry().node_is_syncing(nid))
                        && srv_svc.registry().node_owned_by(nid, conn_id)
                        && let Ok(Some(node)) = srv_svc.store().find_server_by_id(nid).await
                        && node.enabled != Some(false)
                    {
                        // Round-20 B20-P2-1: a node bound
                        // DURING this tick (admin notify in
                        // the 30s await window) is finished
                        // here; its prepare obligation must
                        // run before this full-sync snapshot,
                        // not escape to TTL. Long-bound
                        // expired-outbox resyncs have no
                        // pending prepare and keep their
                        // no-clear semantics.
                        // Round-26 B26-P2-3 form one: prepare in
                        // backoff must block this full-sync --
                        // opening the gate first lets the node
                        // report, freshness then blocks the
                        // prepare clear and stale rows leak.
                        if srv_svc.registry().prepare_not_due_round26(nid) {
                            continue;
                        }
                        // Round-27 B27-P2-2: any-conn prepare /
                        // ClearNeeded cleanup obligation gates
                        // this road too (other-conn entries
                        // used to orphan while full-sync ran).
                        if srv_svc
                            .registry()
                            .has_prepare_gate_obligation_round27(nid)
                            && !refresh_added_prepare_round19(&srv_svc, nid, conn_id).await
                        {
                            continue;
                        }
                        // Round-5 U3: owner-checked begin; a stale
                        // session skips instead of stealing the gate.
                        if !srv_svc.registry().begin_node_sync(nid, conn_id) {
                            continue;
                        }
                        if full_sync_gated_node(&srv_svc, &node, conn_id).await {
                            if let WsSessionIdentity::Machine { node_ids, db_node_ids, .. } = &mut identity
                                && db_node_ids.contains(&nid)
                                && !node_ids.contains(&nid)
                            {
                                node_ids.push(nid);
                                node_ids.sort_unstable();
                            }
                            warn!(node_id = nid, "full sync pushed for expired outbox events");
                        } else {
                            warn!(node_id = nid, "full sync for expired outbox failed; will retry");
                        }
                    }
                }
                // Round-14 B14-P2-1: re-send a gate-dropped
                // sync.nodes brief once no owned node is syncing
                // (admin bind/edit during another node's sync).
                if let WsSessionIdentity::Machine { machine_id, node_ids, db_node_ids, .. } = &mut identity
                    && srv_svc.registry().machine_brief_pending_round14(*machine_id)
                    && !srv_svc
                        .registry()
                        .conn_owned_node_ids(conn_id)
                        .iter()
                        .any(|nid| srv_svc.registry().node_is_syncing(*nid))
                {
                    let machine_id = *machine_id;
                    let brief_gen = srv_svc
                        .registry()
                        .begin_machine_brief_round15(machine_id);
                    match srv_svc.store().list_machine_nodes(machine_id).await {
                        Ok(nodes) => {
                            // Round-18 B18-P2-1
                            // (`round18_pending_tick_refresh`):
                            // pending no longer implies refresh
                            // was applied (mark_failed records
                            // pending on list failure), so the
                            // tick must refresh generation-
                            // guarded FIRST and brief only when
                            // applied -- otherwise the client
                            // is briefed a fresh set while the
                            // registry still binds the old one
                            // (unbound/disabled nodes keep
                            // dispatching, new binds unusable).
                            // Newly bound nodes are marked for
                            // resync; the resync block above
                            // finishes their gate next tick.
                            let fresh_ids: Vec<i64> =
                                nodes.iter().map(|n| n.id).collect();
                            // Round-19 B19-P2-1: removed set
                            // from the pre-refresh db snapshot;
                            // first application here must run
                            // the same收尾 as the 30s road.
                            let removed_round19: Vec<i64> = db_node_ids
                                .iter()
                                .copied()
                                .filter(|id| !fresh_ids.contains(id))
                                .collect();
                            let (bound, newly_bound, applied) = srv_svc
                                .registry()
                                .refresh_machine_nodes_gen_round16(
                                    machine_id,
                                    fresh_ids.clone(),
                                    brief_gen,
                                );
                            if applied {
                                *db_node_ids = fresh_ids;
                                *node_ids = bound;
                                refresh_removed_cleanup_round19(
                                    &srv_svc,
                                    &removed_round19,
                                )
                                .await;
                                for &nid in &newly_bound {
                                    // Deferred prepare is fine here:
                                    // no full-sync on this road, the
                                    // resync mark below finishes it.
                                    let _ = refresh_added_prepare_round19(
                                        &srv_svc, nid, conn_id,
                                    )
                                    .await;
                                    srv_svc
                                        .registry()
                                        .mark_node_needs_resync_for(nid, conn_id);
                                }
                                // Round-19 B19-P2-2: allow this
                                // refresh's newly-bound (syncing)
                                // nodes, admin-notify shape.
                                send_sync_nodes_briefs(
                                    &srv_svc,
                                    machine_id,
                                    &nodes,
                                    brief_gen,
                                    &newly_bound,
                                );
                            }
                            // Stale: no brief; pending stays set
                            // and the newer snapshot's path (or
                            // the next tick) briefs the bound set.
                        }
                        Err(_) => {
                            srv_svc
                                .registry()
                                .mark_machine_snapshot_failed_round17(machine_id, brief_gen);
                        }
                    }
                }
                // Round-5 U3: a long refresh tick blocked inbound
                // processing; do not let the deadline kill a session
                // whose pongs were queued behind our own tick.
                if tick_start.elapsed() > Duration::from_secs(WS_INBOUND_DEADLINE_SECS / 2) {
                    last_inbound = Instant::now();
                }
                continue 'session;
            }
            msg = ws_stream.next() => msg,
        };
        let Some(msg_res) = msg_res else {
            break 'session;
        };
        // R6 P1-9 (B-L3/E-H6): EVERY frame type counts against the
        // inbound limiter and only a within-budget frame refreshes
        // the liveness deadline — Ping/Binary floods previously
        // bypassed the limiter and kept a half-dead session alive
        // forever. Close/error frames end the session regardless.
        // B7-P1-3 + round-8 B8-P1-1: budget follows the REGISTRY's
        // actual bound count (admin dynamic binding lands there
        // immediately), not only the identity snapshot that lags
        // to the next tick.
        let live_count = ws_identity_node_count(&identity)
            .max(srv_svc.registry().conn_bound_node_count(conn_id));
        let (burst, refill) = ws_inbound_budget(live_count);
        if inbound_limiter.burst != burst {
            inbound_limiter.rescale(burst, refill);
        }
        if !matches!(msg_res, Ok(Message::Close(_)) | Err(_)) && !inbound_limiter.allow() {
            warn!(
                identity = %match &identity {
                    WsSessionIdentity::SingleNode { node_id, .. } => format!("node:{node_id}"),
                    WsSessionIdentity::Machine { machine_id, .. } => format!("machine:{machine_id}"),
                },
                "WebSocket inbound message rate exceeded; closing connection"
            );
            break 'session;
        }
        last_inbound = Instant::now();
        let msg = match msg_res {
            Ok(Message::Text(t)) => t,
            Ok(Message::Close(_)) | Err(_) => break 'session,
            Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue 'session,
            Ok(_) => continue 'session,
        };

        let Ok(frame) = serde_json::from_str::<WsIncomingFrame>(&msg) else {
            continue 'session;
        };

        match &identity {
            WsSessionIdentity::Machine { node_ids, .. } => {
                if frame.event == "pong" {
                    // Round-6 V2 (B6-L5): only nodes this conn still
                    // owns get marked alive (stale identity must not
                    // resurrect a stolen/unbound node's marker).
                    let _ = node_ids;
                    let alive_batch: Vec<(String, Value, u64)> = srv_svc
                        .registry()
                        .conn_owned_node_ids(conn_id)
                        .iter()
                        .map(|&nid| {
                            (
                                format!("node_ws_alive:{nid}"),
                                json!(true),
                                WS_ALIVE_TTL_SECS,
                            )
                        })
                        .collect();
                    let _ = srv_svc.store().set_cache_json_batch(&alive_batch).await;
                    continue 'session;
                }
                let target_nid = frame
                    .data
                    .get("node_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                // Round-8 B8-P1-1: registry ownership is the
                // authority -- a node admin-bound seconds ago is
                // owned by this conn before identity catches up,
                // and its frames must not be dropped. (node_ids
                // kept for the pong alive batch below.)
                let _ = node_ids;
                if target_nid <= 0 || !srv_svc.registry().node_owned_by(target_nid, conn_id) {
                    continue 'session;
                }
                dispatch_ws_node_event(&srv_svc, target_nid, &frame.event, &frame.data).await;
            }
            WsSessionIdentity::SingleNode { node_id, .. } => {
                if srv_svc.registry().node_owned_by(*node_id, conn_id) {
                    dispatch_ws_node_event(&srv_svc, *node_id, &frame.event, &frame.data).await;
                }
            }
        }
    }

    // Cleanup on disconnect (`NodeWorker::onClose`): unregister first so registry releases its `tx`
    // clone before dropping local `tx` and awaiting `writer_task`.
    // Round-25 B25-P2-1 form four (`round25_birth_all_exits`):
    // disconnect instant is the freshness baseline for the
    // direct clears below -- HTTP rows reported after it
    // (node fell back to HTTP reporting during the writer
    // drain) must not be deleted by the disconnect clear.
    let disconnect_at = std::time::Instant::now();
    ping_task.abort();
    // Round-29 B29-P2-3: mark BEFORE unregistering (owned
    // ids only) so no landing window opens between the
    // unregister and the watermark.
    {
        // Round-30 B30-P2-2 (`round30_conn_owned_watermark`):
        // union identity with conn-owned (admin dynamic
        // binding lags identity a tick); owned-filtered.
        let mut identity_ids: Vec<i64> = match &identity {
            WsSessionIdentity::SingleNode { node_id, .. } => vec![*node_id],
            WsSessionIdentity::Machine { node_ids, .. } => node_ids.clone(),
        };
        for nid in srv_svc.registry().conn_owned_node_ids(conn_id) {
            if !identity_ids.contains(&nid) {
                identity_ids.push(nid);
            }
        }
        for nid in identity_ids {
            if srv_svc.registry().node_owned_by(nid, conn_id) {
                srv_svc
                    .registry()
                    .mark_device_report_at_round28(nid, disconnect_at);
            }
        }
    }
    let (single_node_owned, removed_machine_nodes) = match &identity {
        WsSessionIdentity::SingleNode { node_id, .. } => (
            srv_svc.registry().unregister_node(*node_id, conn_id),
            Vec::new(),
        ),
        WsSessionIdentity::Machine { machine_id, .. } => (
            false,
            srv_svc.registry().unregister_machine(*machine_id, conn_id),
        ),
    };
    drop(tx);
    finish_writer(writer_task).await;

    match identity {
        WsSessionIdentity::SingleNode { node_id, .. } => {
            // Only clear devices when this closing `conn_id` actually owned the registration AND
            // no newer session has re-registered `node_id` while `writer_task` was draining.
            // Round-22 B22-P2-2 (`round22_carried_all_exits`):
            // disconnect alive/clear exits are three-state --
            // Partial broadcasts + re-records with the
            // affected set, Failed re-records, alive=false
            // write failure re-records cleanup (drained
            // below). The old signature discarded Partial's
            // affected set and swallowed alive write errors.
            let mut alive_write_failed = false;
            if !srv_svc.registry().is_node_online(node_id)
                && !srv_svc
                    .registry()
                    .device_reported_after_round23(node_id, disconnect_at)
            {
                if let Err(error) = srv_svc
                    .store()
                    .set_cache_json(&format!("node_ws_alive:{node_id}"), &json!(false), 0)
                    .await
                {
                    warn!(node_id, error = %error, "disconnect alive=false write failed; pending cleanup recorded");
                    alive_write_failed = true;
                }
                // A new session may have registered between check
                // and write; restore its alive marker (B6-L5).
                // Restore failure self-heals via pong <=55s.
                if srv_svc.registry().is_node_online(node_id) {
                    let _ = srv_svc
                        .store()
                        .set_cache_json(
                            &format!("node_ws_alive:{node_id}"),
                            &json!(true),
                            WS_ALIVE_TTL_SECS,
                        )
                        .await;
                }
            }
            if alive_write_failed {
                // Round-26 B26-P2-1: re-record with the
                // disconnect birth, not the re-record instant.
                srv_svc
                    .registry()
                    .record_pending_cleanup_at_round25(node_id, &[], disconnect_at);
            }
            // Round-5 U3: online recheck inside the device lock.
            if single_node_owned {
                let registry = srv_svc.registry().clone();
                match srv_svc
                    .devices()
                    .clear_all_node_devices_if_round21(node_id, move || {
                        !registry.is_node_online(node_id)
                            && !registry.device_reported_after_round23(node_id, disconnect_at)
                    })
                    .await
                {
                    // Round-28 B28-P2-1: reconnected/fresh
                    // skip records the obligation instead of
                    // consuming it as Done(empty).
                    ClearOutcomeRound21::Skipped => {
                        srv_svc.registry().record_pending_cleanup_at_round25(
                            node_id,
                            &[],
                            disconnect_at,
                        );
                    }
                    ClearOutcomeRound21::Done(affected) => {
                        if !affected.is_empty() {
                            let srv_clone = srv_svc.clone();
                            tokio::spawn(async move {
                                srv_clone
                                    .broadcast_device_sync_for_node_ids_retry_round15(&[node_id])
                                    .await;
                            });
                        }
                    }
                    ClearOutcomeRound21::Partial { affected, error } => {
                        warn!(node_id, error = %error, "disconnect clear half-succeeded; broadcast + pending cleanup with affected set");
                        srv_svc.registry().record_pending_resync_at_round25(
                            node_id,
                            &affected,
                            disconnect_at,
                        );
                        if !affected.is_empty() {
                            let srv_clone = srv_svc.clone();
                            tokio::spawn(async move {
                                srv_clone
                                    .broadcast_device_sync_for_node_ids_retry_round15(&[node_id])
                                    .await;
                            });
                        }
                    }
                    ClearOutcomeRound21::Failed(error) => {
                        warn!(node_id, error = %error, "disconnect clear failed; pending cleanup recorded");
                        srv_svc.registry().record_pending_cleanup_at_round25(
                            node_id,
                            &[],
                            disconnect_at,
                        );
                    }
                }
            }
            // Round-21 B21-P2-2 (`round21_pending_exit_consume`):
            // both identities drain cleanup on disconnect.
            let pending_cleanup = srv_svc.registry().take_pending_cleanup_round20();
            if !pending_cleanup.is_empty() {
                refresh_removed_cleanup_round21(&srv_svc, &pending_cleanup).await;
            }
            debug!(
                node_id,
                owned_disconnect = single_node_owned,
                "Node WebSocket disconnected"
            );
        }
        WsSessionIdentity::Machine { machine_id, .. } => {
            let mut affected_nodes = Vec::new();
            for nid in &removed_machine_nodes {
                if !srv_svc.registry().is_node_online(*nid)
                    && !srv_svc
                        .registry()
                        .device_reported_after_round23(*nid, disconnect_at)
                {
                    // Round-22 B22-P2-2
                    // (`round22_carried_all_exits`): alive
                    // write failure records cleanup (drained
                    // below) instead of `let _` to the TTL.
                    if let Err(error) = srv_svc
                        .store()
                        .set_cache_json(&format!("node_ws_alive:{nid}"), &json!(false), 0)
                        .await
                    {
                        warn!(node_id = nid, error = %error, "disconnect alive=false write failed; pending cleanup recorded");
                        srv_svc.registry().record_pending_cleanup_at_round25(
                            *nid,
                            &[],
                            disconnect_at,
                        );
                    }
                    if srv_svc.registry().is_node_online(*nid) {
                        let _ = srv_svc
                            .store()
                            .set_cache_json(
                                &format!("node_ws_alive:{nid}"),
                                &json!(true),
                                WS_ALIVE_TTL_SECS,
                            )
                            .await;
                    }
                }
            }
            for nid in removed_machine_nodes {
                // Round-22: three-state disconnect clear.
                let registry = srv_svc.registry().clone();
                match srv_svc
                    .devices()
                    .clear_all_node_devices_if_round21(nid, move || {
                        !registry.is_node_online(nid)
                            && !registry.device_reported_after_round23(nid, disconnect_at)
                    })
                    .await
                {
                    ClearOutcomeRound21::Skipped => {
                        srv_svc.registry().record_pending_cleanup_at_round25(
                            nid,
                            &[],
                            disconnect_at,
                        );
                    }
                    ClearOutcomeRound21::Done(affected) => {
                        if !affected.is_empty() {
                            affected_nodes.push(nid);
                        }
                    }
                    ClearOutcomeRound21::Partial { affected, error } => {
                        warn!(node_id = nid, error = %error, "disconnect clear half-succeeded; broadcast + pending cleanup with affected set");
                        srv_svc.registry().record_pending_resync_at_round25(
                            nid,
                            &affected,
                            disconnect_at,
                        );
                        if !affected.is_empty() {
                            affected_nodes.push(nid);
                        }
                    }
                    ClearOutcomeRound21::Failed(error) => {
                        warn!(node_id = nid, error = %error, "disconnect clear failed; pending cleanup recorded");
                        srv_svc.registry().record_pending_cleanup_at_round25(
                            nid,
                            &[],
                            disconnect_at,
                        );
                    }
                }
            }
            if !affected_nodes.is_empty() {
                let srv_clone = srv_svc.clone();
                tokio::spawn(async move {
                    srv_clone
                        .broadcast_device_sync_for_node_ids_retry_round15(&affected_nodes)
                        .await;
                });
            }
            // Round-20 B20-P2-1: transient bind/unbind cleanup
            // obligations recorded while this session lived
            // must not wait for another machine's tick.
            let pending_cleanup = srv_svc.registry().take_pending_cleanup_round20();
            if !pending_cleanup.is_empty() {
                refresh_removed_cleanup_round21(&srv_svc, &pending_cleanup).await;
            }
            debug!(machine_id, "Machine WebSocket disconnected");
        }
    }
}

/// M28 strict `report.devices` parser. Returns `(reported,
/// truncated)` or `None` for any malformed shape: `devices` not an
/// object, a non-numeric/non-positive user id, a value that is not
/// an array of short strings. The legacy bare-map shape
/// (`data = {uid: [ips]}`) is accepted, skipping the machine
/// routing key `node_id`.
fn parse_report_devices(data: &Value) -> Option<(BTreeMap<i64, Vec<String>>, bool)> {
    let map = match data.get("devices") {
        Some(devices) => devices.as_object()?,
        None => data.as_object()?,
    };
    // Round-8 B8-P2-4: cap at MAX_REPORTED_USERS_PER_SNAPSHOT
    // (10k) with truncated=partial-upsert semantics. The old
    // *20 threshold (200k) was unreachable inside a 1 MiB frame,
    // so a 100k-user snapshot was parsed/queried/stored whole
    // with no cap (HTTP alive has MAX_ALIVE_REPORT_USERS).
    // Round-9 B9-P2-6: bare-map node_id routing key does not count
    // toward the cap, and an over-cap snapshot rotates its window
    // across frames instead of starving the tail forever.
    let entries: Vec<(&String, &Value)> = map
        .iter()
        .filter(|(k, _)| !(k.as_str() == "node_id" && data.get("devices").is_none()))
        .collect();
    let truncated = entries.len() > MAX_REPORTED_USERS_PER_SNAPSHOT;
    let start = if truncated {
        static WINDOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        WINDOW.fetch_add(
            MAX_REPORTED_USERS_PER_SNAPSHOT,
            std::sync::atomic::Ordering::Relaxed,
        ) % entries.len()
    } else {
        0
    };
    let mut reported: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for i in 0..entries.len().min(MAX_REPORTED_USERS_PER_SNAPSHOT) {
        let (k, v) = entries[(start + i) % entries.len()];
        let uid: i64 = k.trim().parse().ok()?;
        if uid <= 0 {
            return None;
        }
        let arr = v.as_array()?;
        let mut ips = Vec::new();
        for item in arr.iter().take(MAX_RAW_IPS_PER_USER) {
            let ip = item.as_str()?;
            if ip.len() > 64 {
                return None;
            }
            ips.push(ip.to_string());
        }
        // Round-5 U3: alias keys ("1" / "01") union, not overwrite.
        reported.entry(uid).or_default().extend(ips);
    }
    Some((reported, truncated))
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
                .set_cache_json(
                    &format!("node_ws_alive:{node_id}"),
                    &json!(true),
                    WS_ALIVE_TTL_SECS,
                )
                .await;
        }
        "node.status" => {
            // Round-9 B9-P2-7: disabled nodes refresh no runtime.
            if let Ok(Some(node)) = srv_svc.store().find_server_by_id(node_id).await
                && node.enabled != Some(false)
            {
                let _ = srv_svc.touch_node(&node).await;
                let empty_map = Map::new();
                let metrics_map = data.as_object().unwrap_or(&empty_map);
                if let Err(err) = srv_svc.update_metrics(&node, metrics_map).await {
                    warn!(node_id, error = %err, "Failed to update WS node metrics");
                }
            }
        }
        "report.devices" => {
            // M28: a malformed frame is rejected whole — it must
            // never be read as an empty snapshot that clears every
            // device. A valid empty object IS an empty snapshot.
            let Some((reported, truncated)) = parse_report_devices(data) else {
                warn!(node_id, "Malformed report.devices frame rejected");
                return;
            };
            let result = if truncated {
                // Truncated at the user cap: partial upsert only,
                // unreported users keep their devices.
                srv_svc.process_ws_device_partial(node_id, &reported).await
            } else {
                srv_svc.process_ws_device_snapshot(node_id, &reported).await
            };
            if let Ok(node_groups) = result
                && !node_groups.is_empty()
            {
                srv_svc.schedule_device_sync_broadcast(&node_groups);
            }
        }
        "request.devices" => {
            // Round-16: same retry wrapper (node asked because
            // its table may be stale; a swallowed failure left
            // it stale until the next report).
            srv_svc
                .push_device_state_to_node_retry_round16(node_id)
                .await;
        }
        _ => {}
    }
}

async fn finish_writer(mut writer_task: tokio::task::JoinHandle<()>) {
    // The session select may already have consumed the writer's result.
    if writer_task.is_finished() {
        return;
    }
    if tokio::time::timeout(
        Duration::from_secs(WS_WRITER_CLEANUP_TIMEOUT_SECS),
        &mut writer_task,
    )
    .await
    .is_err()
    {
        writer_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ws_cleanup_after_writer_won_select() {
        let mut writer = tokio::spawn(async {});
        (&mut writer).await.unwrap();
        finish_writer(writer).await;
    }

    #[tokio::test]
    async fn ws_cleanup_drains_or_aborts_writer() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        finish_writer(tokio::spawn(async move { tx.send(()).unwrap() })).await;
        rx.try_recv().unwrap();

        let (mut tx, rx) = tokio::sync::oneshot::channel::<()>();
        finish_writer(tokio::spawn(async move {
            let _ = rx.await;
        }))
        .await;
        tokio::time::timeout(Duration::from_secs(1), tx.closed())
            .await
            .unwrap();
    }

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

    /// M28: malformed report.devices never parses as empty snapshot.
    #[test]
    fn report_devices_strict_parse() {
        assert!(parse_report_devices(&json!({"devices": {"1": ["203.0.113.7"]}})).is_some());
        let (empty, truncated) = parse_report_devices(&json!({"devices": {}})).unwrap();
        assert!(empty.is_empty() && !truncated);
        assert!(parse_report_devices(&json!({"devices": "nope"})).is_none());
        assert!(parse_report_devices(&json!({"devices": {"x": []}})).is_none());
        assert!(parse_report_devices(&json!({"devices": {"0": []}})).is_none());
        assert!(parse_report_devices(&json!({"devices": {"1": "203.0.113.7"}})).is_none());
        assert!(parse_report_devices(&json!({"devices": {"1": [42]}})).is_none());
        // Legacy bare map with machine routing key.
        let (bare, _) = parse_report_devices(&json!({"node_id": 5, "7": ["203.0.113.9"]})).unwrap();
        assert_eq!(bare.len(), 1);
        assert!(bare.contains_key(&7));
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
    fn inbound_budget_scales_with_machine_nodes_b7() {
        assert_eq!(ws_inbound_budget(1), (32, 2.25));
        let (burst, refill) = ws_inbound_budget(40);
        assert_eq!(burst, 110);
        assert!(refill >= 12.0);
        // 40 nodes each reporting once in the same second fits.
        let mut limiter = WsInboundRateLimiter::new(burst, refill);
        for _ in 0..40 {
            assert!(limiter.allow());
        }
    }

    #[test]
    fn inbound_rate_limiter_production_budget_allows_normal_traffic() {
        let mut limiter = WsInboundRateLimiter::new(WS_INBOUND_BURST, WS_INBOUND_REFILL_PER_SEC);
        for _ in 0..10 {
            assert!(limiter.allow());
        }
    }
}
