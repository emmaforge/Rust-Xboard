use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::Utc;
use dashmap::DashMap;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::mpsc;

pub const WS_CHANNEL_CAPACITY: usize = 256;
pub const WS_MAX_PENDING_BYTES: usize = 4 * 1024 * 1024; // 4 MiB per-connection pending byte cap
pub const MAX_ACTIVE_WS_CONNECTIONS: usize = 1024;
pub const WS_OUTBOX_CHANNEL: &str = "xboard_ws_node_events";

/// Decrements a per-connection pending byte counter without risking unsigned underflow.
pub fn release_ws_pending_bytes(counter: &AtomicUsize, bytes: usize) {
    let mut cur = counter.load(Ordering::Acquire);
    loop {
        let next = cur.saturating_sub(bytes);
        match counter.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

#[derive(Debug, Clone)]
struct NodeHandle {
    conn_id: u64,
    is_machine_mux: bool,
    tx: mpsc::Sender<String>,
    pending_bytes: Option<Arc<AtomicUsize>>,
}

#[derive(Debug, Clone)]
struct MachineHandle {
    conn_id: u64,
    node_ids: Vec<i64>,
    tx: mpsc::Sender<String>,
    pending_bytes: Option<Arc<AtomicUsize>>,
}

/// High-concurrency in-process WebSocket node & machine connection registry backed by `DashMap`.
/// Uses bounded message + byte budgets (`H8`) and optional PostgreSQL `v2_ws_node_outbox`
/// (`LISTEN/NOTIFY` + fallback poll) for cross-instance event delivery.
#[derive(Clone, Default)]
pub struct NodeRegistry {
    next_conn_id: Arc<AtomicU64>,
    active_connections: Arc<AtomicUsize>,
    users_cache_epoch: Arc<AtomicU64>,
    config_cache_epoch: Arc<AtomicU64>,
    nodes: Arc<DashMap<i64, NodeHandle>>,
    machines: Arc<DashMap<i64, MachineHandle>>,
    outbox_db: Option<PgPool>,
    /// Unix seconds of the last expired-outbox log line (audit #25 throttle).
    last_expired_outbox_log_secs: Arc<AtomicU64>,
}

/// RAII guard decrementing `active_connections` when a WebSocket session terminates.
pub struct WsConnectionPermit {
    counter: Arc<AtomicUsize>,
}

impl Drop for WsConnectionPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl NodeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a PostgreSQL pool enabling durable multi-instance WebSocket outbox forwarding
    /// (`v2_ws_node_outbox` + `LISTEN/NOTIFY`).
    pub fn with_pg_outbox(mut self, db: PgPool) -> Self {
        self.outbox_db = Some(db);
        self
    }

    /// Acquires a bounded WebSocket connection slot (`MAX_ACTIVE_WS_CONNECTIONS`, `H8`).
    pub fn try_acquire_ws_slot(&self) -> Option<WsConnectionPermit> {
        let mut current = self.active_connections.load(Ordering::Relaxed);
        loop {
            if current >= MAX_ACTIVE_WS_CONNECTIONS {
                return None;
            }
            match self.active_connections.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(WsConnectionPermit {
                        counter: Arc::clone(&self.active_connections),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    pub fn active_ws_count(&self) -> usize {
        self.active_connections.load(Ordering::Relaxed)
    }

    pub fn allocate_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Monotonic epoch bumped whenever user access/ban/quota/group state changes so
    /// `/UniProxy/user` serialized ETag snapshots invalidate immediately.
    pub fn users_cache_epoch(&self) -> u64 {
        self.users_cache_epoch.load(Ordering::Acquire)
    }

    pub fn bump_users_cache_epoch(&self) -> u64 {
        self.users_cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Monotonic epoch bumped whenever server config or routing rules change so
    /// `/UniProxy/config` serialized ETag snapshots invalidate immediately.
    pub fn config_cache_epoch(&self) -> u64 {
        self.config_cache_epoch.load(Ordering::Acquire)
    }

    pub fn bump_config_cache_epoch(&self) -> u64 {
        self.config_cache_epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Registers a single-node WebSocket session. Dropping the previous `tx` automatically
    /// signals any stale connection task for the same `node_id` to close cleanly.
    pub fn register_node(&self, node_id: i64, conn_id: u64, tx: mpsc::Sender<String>) {
        self.register_node_internal(node_id, conn_id, tx, None);
    }

    /// Registers a single-node WebSocket session with a shared outbound byte budget counter.
    pub fn register_node_with_budget(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) {
        self.register_node_internal(node_id, conn_id, tx, Some(pending_bytes));
    }

    fn register_node_internal(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Option<Arc<AtomicUsize>>,
    ) {
        self.nodes.insert(
            node_id,
            NodeHandle {
                conn_id,
                is_machine_mux: false,
                tx,
                pending_bytes,
            },
        );
    }

    /// Registers a multiplexed machine WebSocket session along with all its enabled `node_ids`.
    pub fn register_machine(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
    ) {
        self.register_machine_internal(machine_id, node_ids, conn_id, tx, None);
    }

    /// Registers a multiplexed machine WebSocket session with a shared outbound byte budget counter.
    pub fn register_machine_with_budget(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) {
        self.register_machine_internal(machine_id, node_ids, conn_id, tx, Some(pending_bytes));
    }

    fn register_machine_internal(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Option<Arc<AtomicUsize>>,
    ) {
        for &nid in &node_ids {
            self.nodes.insert(
                nid,
                NodeHandle {
                    conn_id,
                    is_machine_mux: true,
                    tx: tx.clone(),
                    pending_bytes: pending_bytes.clone(),
                },
            );
        }
        self.machines.insert(
            machine_id,
            MachineHandle {
                conn_id,
                node_ids,
                tx,
                pending_bytes,
            },
        );
    }

    /// Removes `node_id` only if it still belongs to `conn_id` (prevents race with newer reconnect).
    /// Returns `true` iff `conn_id` actually owned the registration and removed it.
    pub fn unregister_node(&self, node_id: i64, conn_id: u64) -> bool {
        self.nodes
            .remove_if(&node_id, |_, h| h.conn_id == conn_id)
            .is_some()
    }

    /// Removes `machine_id` and its associated `node_ids` only if still bound to `conn_id`.
    /// Returns only the `node_id`s that were still owned by `conn_id` and removed.
    pub fn unregister_machine(&self, machine_id: i64, conn_id: u64) -> Vec<i64> {
        let machine_nodes = match self
            .machines
            .remove_if(&machine_id, |_, m| m.conn_id == conn_id)
        {
            Some((_, handle)) => handle.node_ids,
            None => Vec::new(),
        };
        let mut removed_nodes = Vec::with_capacity(machine_nodes.len());
        for nid in machine_nodes {
            if self.unregister_node(nid, conn_id) {
                removed_nodes.push(nid);
            }
        }
        removed_nodes
    }

    /// Dynamically updates a machine's bound node set (`sync.nodes`).
    pub fn refresh_machine_nodes(&self, machine_id: i64, new_node_ids: Vec<i64>) {
        let Some(mut machine) = self.machines.get_mut(&machine_id) else {
            return;
        };
        let conn_id = machine.conn_id;
        let tx = machine.tx.clone();
        let pending_bytes = machine.pending_bytes.clone();
        let old_set: HashSet<i64> = machine.node_ids.iter().copied().collect();
        let new_set: HashSet<i64> = new_node_ids.iter().copied().collect();

        for removed in old_set.difference(&new_set) {
            self.unregister_node(*removed, conn_id);
        }
        for &added in &new_node_ids {
            self.nodes.insert(
                added,
                NodeHandle {
                    conn_id,
                    is_machine_mux: true,
                    tx: tx.clone(),
                    pending_bytes: pending_bytes.clone(),
                },
            );
        }
        machine.node_ids = new_node_ids;
    }

    pub fn is_node_online(&self, node_id: i64) -> bool {
        self.nodes.get(&node_id).is_some_and(|h| !h.tx.is_closed())
    }

    pub fn connected_node_ids(&self) -> Vec<i64> {
        self.nodes.iter().map(|r| *r.key()).collect()
    }

    pub fn online_node_ids(&self) -> Vec<i64> {
        self.connected_node_ids()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn machine_count(&self) -> usize {
        self.machines.len()
    }

    fn try_reserve_pending_bytes(counter: &AtomicUsize, frame_len: usize) -> bool {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            // Allow a single large frame when the queue is completely empty so a large `sync.users`
            // snapshot is still deliverable; reject queued bursts exceeding `WS_MAX_PENDING_BYTES`.
            if current > 0 && current.saturating_add(frame_len) > WS_MAX_PENDING_BYTES {
                return false;
            }
            match counter.compare_exchange_weak(
                current,
                current.saturating_add(frame_len),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    fn format_node_frame(node_id: i64, is_mux: bool, event: &str, mut data: Value) -> String {
        if is_mux
            && event != "sync.nodes"
            && let Value::Object(ref mut map) = data
            && !map.contains_key("node_id")
        {
            map.insert("node_id".to_string(), json!(node_id));
        }

        json!({
            "event": event,
            "data": data,
            "timestamp": Utc::now().timestamp(),
        })
        .to_string()
    }

    /// Sends an event frame to `node_id`. For machine-multiplexed sockets, injects `"node_id"`
    /// into `data` (matching `NodeRegistry.php` lines 77-79).
    /// Evicts lagged consumers if the bounded channel (`WS_CHANNEL_CAPACITY`) or pending byte cap
    /// (`WS_MAX_PENDING_BYTES`) overflows (`H8`).
    pub fn send_to_node(&self, node_id: i64, event: &str, data: Value) -> bool {
        let (conn_id, is_mux, tx, pending_bytes) = match self.nodes.get(&node_id) {
            Some(h) => (
                h.conn_id,
                h.is_machine_mux,
                h.tx.clone(),
                h.pending_bytes.clone(),
            ),
            None => return false,
        };

        let encoded = Self::format_node_frame(node_id, is_mux, event, data);
        let frame_len = encoded.len();

        if let Some(ref counter) = pending_bytes
            && !Self::try_reserve_pending_bytes(counter, frame_len)
        {
            self.unregister_node(node_id, conn_id);
            return false;
        }

        match tx.try_send(encoded) {
            Ok(()) => true,
            Err(_) => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                self.unregister_node(node_id, conn_id);
                false
            }
        }
    }

    /// Backpressured async send used during initial full sync so multi-node machines stream
    /// `sync.config` / `sync.users` smoothly through the active writer task without dropping frames.
    pub async fn send_to_node_async(&self, node_id: i64, event: &str, data: Value) -> bool {
        let (conn_id, is_mux, tx, pending_bytes) = match self.nodes.get(&node_id) {
            Some(h) => (
                h.conn_id,
                h.is_machine_mux,
                h.tx.clone(),
                h.pending_bytes.clone(),
            ),
            None => return false,
        };

        let encoded = Self::format_node_frame(node_id, is_mux, event, data);
        let frame_len = encoded.len();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

        if let Some(ref counter) = pending_bytes {
            while !Self::try_reserve_pending_bytes(counter, frame_len) {
                if tx.is_closed() || tokio::time::Instant::now() >= deadline {
                    self.unregister_node(node_id, conn_id);
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining.max(Duration::from_millis(10)), tx.send(encoded)).await
        {
            Ok(Ok(())) => true,
            _ => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                self.unregister_node(node_id, conn_id);
                false
            }
        }
    }

    /// Delivers `event` directly to a locally connected node, or persists it into PostgreSQL
    /// `v2_ws_node_outbox` + `NOTIFY` when the node may be connected to another API replica.
    pub async fn send_or_enqueue_node_event(&self, node_id: i64, event: &str, data: Value) -> bool {
        if self.send_to_node(node_id, event, data.clone()) {
            return true;
        }
        let Some(ref db) = self.outbox_db else {
            return false;
        };
        let inserted = sqlx::query(
            r#"
            INSERT INTO v2_ws_node_outbox (node_id, event, payload, created_at)
            VALUES ($1, $2, $3, NOW())
            "#,
        )
        .bind(node_id)
        .bind(event)
        .bind(sqlx::types::Json(data))
        .execute(db)
        .await;
        if let Err(err) = inserted {
            // `sqlx::Error` has no `log_detail()` (that is an `AppError`
            // method); Debug carries the underlying database cause.
            tracing::warn!(node_id, event, error = %err, detail = ?err, "Failed to enqueue WS outbox event");
            return false;
        }
        let _ = sqlx::query("SELECT pg_notify($1, $2)")
            .bind(WS_OUTBOX_CHANNEL)
            .bind(node_id.to_string())
            .execute(db)
            .await;
        true
    }

    /// Claims and delivers undelivered PostgreSQL outbox events targeting nodes currently
    /// connected to THIS process. Marks `delivered_at = NOW()` ONLY for events actually
    /// accepted into a live local WS send queue inside the same `FOR UPDATE SKIP LOCKED`
    /// transaction, so failed sends stay undelivered and claimable by subsequent sessions.
    pub async fn drain_outbox_for_connected_nodes(&self) -> usize {
        let Some(ref db) = self.outbox_db else {
            return 0;
        };
        let connected_ids = self.connected_node_ids();
        if connected_ids.is_empty() {
            return 0;
        }
        let mut tx = match db.begin().await {
            Ok(tx) => tx,
            Err(err) => {
                tracing::warn!(error = %err, detail = ?err, "Failed to begin WS outbox drain transaction");
                return 0;
            }
        };

        // Audit #25: events older than 5 minutes are never delivered (stale
        // by design) and the hourly janitor in jobs deletes them — previously
        // they vanished with no trace. Log the expired undelivered events
        // (count + node ids + event names) so a stuck node is visible, at
        // most once every 10 minutes so a persistently stuck node does not
        // spam the log on every 5s fallback tick. No Telegram alert here:
        // this registry has no dispatcher/bot handle; the structured log
        // line is the observable signal.
        const EXPIRED_OUTBOX_LOG_INTERVAL_SECS: u64 = 600;
        let now_secs = Utc::now().timestamp().max(0) as u64;
        if now_secs - self.last_expired_outbox_log_secs.load(Ordering::Relaxed)
            >= EXPIRED_OUTBOX_LOG_INTERVAL_SECS
        {
            match sqlx::query_as::<_, (i64, String, i64)>(
                r#"
                SELECT node_id, event, COUNT(*)
                FROM v2_ws_node_outbox
                WHERE delivered_at IS NULL
                  AND node_id = ANY($1)
                  AND created_at <= NOW() - INTERVAL '5 minutes'
                GROUP BY node_id, event
                ORDER BY node_id, event
                "#,
            )
            .bind(&connected_ids)
            .fetch_all(&mut *tx)
            .await
            {
                Ok(expired) if !expired.is_empty() => {
                    let total: i64 = expired.iter().map(|row| row.2).sum();
                    let detail: Vec<String> = expired
                        .iter()
                        .map(|(node_id, event, count)| format!("node {node_id}: {event} x{count}"))
                        .collect();
                    tracing::warn!(
                        total,
                        expired = detail.join("; "),
                        "WS outbox events expired undelivered (>5min) for connected nodes; node resyncs on reconnect"
                    );
                    self.last_expired_outbox_log_secs
                        .store(now_secs, Ordering::Relaxed);
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, detail = ?err, "Failed to count expired WS outbox rows");
                }
            }
        }

        let rows: Vec<(i64, i64, String, sqlx::types::Json<Value>)> = match sqlx::query_as(
            r#"
            SELECT id, node_id, event, payload
            FROM v2_ws_node_outbox
            WHERE delivered_at IS NULL
              AND node_id = ANY($1)
              AND created_at > NOW() - INTERVAL '5 minutes'
            ORDER BY id ASC
            LIMIT 200
            FOR UPDATE SKIP LOCKED
            "#,
        )
        .bind(&connected_ids)
        .fetch_all(&mut *tx)
        .await
        {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(error = %err, detail = ?err, "Failed to lock v2_ws_node_outbox rows");
                let _ = tx.rollback().await;
                return 0;
            }
        };

        if rows.is_empty() {
            let _ = tx.rollback().await;
            return 0;
        }

        let mut delivered_ids = Vec::with_capacity(rows.len());
        let mut bumped_users_epoch = false;
        for (id, node_id, event, payload) in rows {
            if self.send_to_node(node_id, &event, payload.0) {
                if event == "sync.user.delta" && !bumped_users_epoch {
                    self.bump_users_cache_epoch();
                    bumped_users_epoch = true;
                }
                delivered_ids.push(id);
            }
        }

        if delivered_ids.is_empty() {
            let _ = tx.rollback().await;
            return 0;
        }

        if let Err(err) = sqlx::query(
            r#"
            UPDATE v2_ws_node_outbox
            SET delivered_at = NOW()
            WHERE id = ANY($1)
            "#,
        )
        .bind(&delivered_ids)
        .execute(&mut *tx)
        .await
        {
            tracing::warn!(error = %err, detail = ?err, "Failed to mark delivered v2_ws_node_outbox rows");
            let _ = tx.rollback().await;
            return 0;
        }

        if let Err(err) = tx.commit().await {
            tracing::warn!(error = %err, detail = ?err, "Failed to commit WS outbox drain transaction");
            return 0;
        }

        delivered_ids.len()
    }

    /// Spawns a background PostgreSQL `LISTEN/NOTIFY` + 5s fallback poll task that forwards
    /// cross-instance `v2_ws_node_outbox` frames to nodes connected on this API replica.
    pub fn spawn_pg_outbox_listener(&self) {
        let Some(db) = self.outbox_db.clone() else {
            return;
        };
        let registry = self.clone();
        tokio::spawn(async move {
            loop {
                match sqlx::postgres::PgListener::connect_with(&db).await {
                    Ok(mut listener) => {
                        if let Err(err) = listener.listen(WS_OUTBOX_CHANNEL).await {
                            tracing::warn!(error = %err, detail = ?err, "Failed to LISTEN on WS outbox channel");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                        let mut fallback_tick = tokio::time::interval(Duration::from_secs(5));
                        fallback_tick.tick().await;
                        loop {
                            tokio::select! {
                                notif = listener.recv() => {
                                    match notif {
                                        Ok(n) => {
                                            let target_local = n
                                                .payload()
                                                .trim()
                                                .parse::<i64>()
                                                .map(|nid| registry.is_node_online(nid))
                                                .unwrap_or(true);
                                            if target_local {
                                                let _ = registry.drain_outbox_for_connected_nodes().await;
                                            }
                                        }
                                        Err(err) => {
                                            tracing::warn!(error = %err, detail = ?err, "PG WS outbox listener disconnected; reconnecting");
                                            break;
                                        }
                                    }
                                }
                                _ = fallback_tick.tick() => {
                                    if registry.node_count() > 0 {
                                        let _ = registry.drain_outbox_for_connected_nodes().await;
                                    }
                                }
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, detail = ?err, "Failed to connect PG WS outbox listener");
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    /// Sends a machine-scoped event frame (`sync.nodes`, etc.) directly to `machine_id`.
    pub fn send_to_machine(&self, machine_id: i64, event: &str, data: Value) -> bool {
        let (conn_id, tx, pending_bytes) = match self.machines.get(&machine_id) {
            Some(h) => (h.conn_id, h.tx.clone(), h.pending_bytes.clone()),
            None => return false,
        };
        let encoded = json!({
            "event": event,
            "data": data,
            "timestamp": Utc::now().timestamp(),
        })
        .to_string();
        let frame_len = encoded.len();
        if let Some(ref counter) = pending_bytes
            && !Self::try_reserve_pending_bytes(counter, frame_len)
        {
            self.unregister_machine(machine_id, conn_id);
            return false;
        }
        match tx.try_send(encoded) {
            Ok(()) => true,
            Err(_) => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                self.unregister_machine(machine_id, conn_id);
                false
            }
        }
    }

    /// Sends a raw `{"event":"ping"}` heartbeat once per unique underlying TCP/WS connection.
    pub fn broadcast_ping(&self) {
        let mut seen = HashSet::new();
        let frame = r#"{"event":"ping"}"#.to_string();
        let frame_len = frame.len();

        for entry in self.nodes.iter() {
            if seen.insert(entry.value().conn_id) {
                if let Some(ref counter) = entry.value().pending_bytes
                    && !Self::try_reserve_pending_bytes(counter, frame_len)
                {
                    continue;
                }
                if entry.value().tx.try_send(frame.clone()).is_err()
                    && let Some(ref counter) = entry.value().pending_bytes
                {
                    release_ws_pending_bytes(counter, frame_len);
                }
            }
        }
        for entry in self.machines.iter() {
            if seen.insert(entry.value().conn_id) {
                if let Some(ref counter) = entry.value().pending_bytes
                    && !Self::try_reserve_pending_bytes(counter, frame_len)
                {
                    continue;
                }
                if entry.value().tx.try_send(frame.clone()).is_err()
                    && let Some(ref counter) = entry.value().pending_bytes
                {
                    release_ws_pending_bytes(counter, frame_len);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_byte_budget_evicts_stalled_consumer_and_releases_safely() {
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(WS_CHANNEL_CAPACITY);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_with_budget(42, 1, tx, Arc::clone(&pending));

        // Fill near the 4 MiB byte cap with 1 MiB frames
        let big_payload = "x".repeat(1024 * 1024);
        assert!(registry.send_to_node(42, "sync.users", json!({ "blob": big_payload })));
        assert!(registry.send_to_node(42, "sync.users", json!({ "blob": big_payload })));
        assert!(registry.send_to_node(42, "sync.users", json!({ "blob": big_payload })));
        // 4th frame pushes total > 4 MiB -> stalled node evicted cleanly
        assert!(!registry.send_to_node(42, "sync.users", json!({ "blob": big_payload })));
        assert!(!registry.is_node_online(42));

        // Release cannot underflow below zero
        release_ws_pending_bytes(&pending, usize::MAX);
        assert_eq!(pending.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn ws_async_initial_sync_streams_beyond_channel_capacity_without_drops() {
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16); // deliberately small buffer
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_with_budget(7, 1, tx, Arc::clone(&pending));

        let drain_pending = Arc::clone(&pending);
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(frame) = rx.recv().await {
                release_ws_pending_bytes(&drain_pending, frame.len());
                count += 1;
            }
            count
        });

        for seq in 0..300 {
            let ok = registry
                .send_to_node_async(7, "sync.config", json!({ "seq": seq }))
                .await;
            assert!(
                ok,
                "frame {seq} should backpressure smoothly instead of dropping"
            );
        }
        assert!(registry.unregister_node(7, 1));
        let received = consumer.await.unwrap();
        assert_eq!(received, 300);
        assert_eq!(pending.load(Ordering::Acquire), 0);
    }

    #[test]
    fn unregister_node_and_machine_report_actual_ownership_on_reconnect_race() {
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(8);
        let (tx2, _rx2) = mpsc::channel::<String>(8);

        registry.register_node(11, 1, tx1);
        // Newer reconnect takes ownership of node 11 before conn_id=1 disconnects
        registry.register_node(11, 2, tx2);

        assert!(
            !registry.unregister_node(11, 1),
            "stale conn_id=1 must report false and leave newer conn_id=2 registered"
        );
        assert!(registry.is_node_online(11));
        assert!(
            registry.unregister_node(11, 2),
            "owning conn_id=2 must report true on disconnect"
        );
        assert!(!registry.is_node_online(11));

        // Machine unregister returns only node_ids still owned by that machine conn_id
        let (mtx1, _mrx1) = mpsc::channel::<String>(8);
        let (ntx2, _nrx2) = mpsc::channel::<String>(8);
        registry.register_machine(9, vec![21, 22], 10, mtx1);
        registry.register_node(22, 11, ntx2);
        let removed = registry.unregister_machine(9, 10);
        assert_eq!(removed, vec![21]);
        assert!(!registry.is_node_online(21));
        assert!(registry.is_node_online(22));
    }
}
