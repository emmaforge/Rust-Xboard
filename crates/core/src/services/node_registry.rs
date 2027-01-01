use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use dashmap::DashMap;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Notify, mpsc};

pub const WS_CHANNEL_CAPACITY: usize = 256;
pub const WS_MAX_PENDING_BYTES: usize = 4 * 1024 * 1024; // 4 MiB per-connection pending byte cap
pub const MAX_ACTIVE_WS_CONNECTIONS: usize = 1024;
/// R6 B-L1: legacy first-frame-auth connections get their own small
/// slot pool so unauthenticated sockets cannot occupy the real
/// node connection slots while they sit in the 10s auth window.
pub const MAX_UNAUTH_WS_CONNECTIONS: usize = 128;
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

/// Until the channel accepts the frame, cancellation must return its byte budget.
struct PendingFrame<'a> {
    counter: Option<&'a AtomicUsize>,
    len: usize,
}

impl Drop for PendingFrame<'_> {
    fn drop(&mut self) {
        if let Some(counter) = self.counter {
            release_ws_pending_bytes(counter, self.len);
        }
    }
}

#[derive(Debug, Clone)]
struct NodeHandle {
    conn_id: u64,
    machine_id: Option<i64>,
    tx: mpsc::Sender<String>,
    pending_bytes: Option<Arc<AtomicUsize>>,
    /// M27: eviction/takeover closes the actual socket via this
    /// signal (the session task selects on it), instead of only
    /// dropping the registry entry while the node thinks it is
    /// still connected and never reconnects.
    close_signal: Arc<Notify>,
}

#[derive(Debug, Clone)]
struct MachineHandle {
    conn_id: u64,
    node_ids: Vec<i64>,
    tx: mpsc::Sender<String>,
    pending_bytes: Option<Arc<AtomicUsize>>,
    close_signal: Arc<Notify>,
}

/// High-concurrency in-process WebSocket node & machine connection registry backed by `DashMap`.
/// Uses bounded message + byte budgets (`H8`) and optional PostgreSQL `v2_ws_node_outbox`
/// (`LISTEN/NOTIFY` + fallback poll) for cross-instance event delivery.
/// node_id -> [(conn_id, seq)] resync marks (round-5 U3).
type ResyncMarks = HashMap<i64, Vec<(u64, u64)>>;

#[derive(Debug, Default, Clone, Copy)]
struct BriefGenRound15 {
    desired: u64,
    last_sent: u64,
    pending_gen: Option<u64>,
    /// Round-16 B16-P2-1 (`round16_refresh_generation`) +
    /// round-17 B17-P2-1 (`round17_observed_watermark`): last
    /// snapshot generation OBSERVED (applied, seen unchanged,
    /// briefed from the pending tick, attempted while offline,
    /// or attempted and failed to list). A stale snapshot
    /// refresh (gen below this) is skipped whole, so it cannot
    /// unbind a newly bound node or rebind an unbound one.
    /// Applied-only advancement leaked: a newer snapshot that
    /// was observed but not applied (offline / set unchanged /
    /// pending brief / list failure) left the watermark behind
    /// and an older refresh could still land late.
    last_observed_refresh_gen: u64,
}

// Round-24 B24-P2-2 (`round24_prepare_kind_carried`): prepare
// entries carry their kind + birth instant; transfers never
// guess (Partial=ResyncOnly, Failed=ClearNeeded).
struct PendingPrepareEntryRound24 {
    conn_id: u64,
    users: HashSet<i64>,
    kind: CleanupKindRound23,
    recorded_at: Instant,
    // Round-25 B25-P2-4 (`round25_prepare_backoff`): prepare
    // obligations carry the same attempts/next_attempt backoff
    // as cleanup obligations -- DB-failure prepare retries used
    // to run ~6 clears/10s/node with no退避 at all.
    attempts: u32,
    next_attempt: Instant,
}
type PendingPrepareRound21 = Arc<std::sync::Mutex<HashMap<i64, PendingPrepareEntryRound24>>>;

/// Round-23 B23-P2-1 (`round23_cleanup_obligation_kinds`):
/// obligations are kinded. Partial clears (rows deleted,
/// count sync failed) are RESYNC-ONLY: drain must never
/// re-clear or it deletes rows freshly re-reported over
/// HTTP (invisible to the WS online guard). Clear-needed
/// obligations still get a freshness check at drain: a
/// device report after recording downgrades to resync-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupKindRound23 {
    ClearNeeded,
    ResyncOnly,
}

impl CleanupKindRound23 {
    // A count-only resync can arrive before or after a clear. Its timestamp
    // never determines which device reports are newer than the clear.
    fn merge_birth(&mut self, birth: &mut Instant, other: Self, at: Instant) {
        if *self == other {
            *birth = (*birth).min(at);
        } else if other == Self::ClearNeeded {
            *self = other;
            *birth = at;
        }
    }
}

/// Round-27 B27-P2-2 (`round27_prepare_take_three_state`):
/// taking a prepare obligation has THREE outcomes, not
/// Option. `None` = no obligation in either set (direct
/// prepare is born now). `Blocked` = an obligation exists
/// but must not be discharged by this road yet (backoff in
/// either set, or another live conn's entry this caller
/// does not own) -- the caller defers full-sync and must
/// NOT forge birth=now and clear directly. `Taken` carries
/// the merged obligation (prepare + due cleanup) with its
/// true birth/attempts/kind/users; a due entry owned by a
/// previous conn is adopted by the current owner instead
/// of orphaning.
#[derive(Debug)]
pub enum PrepareTakeRound27 {
    Taken {
        users: Vec<i64>,
        kind: CleanupKindRound23,
        recorded_at: Instant,
        attempts: u32,
        // Round-29 B29-P1-1 (`round29_inflight_raii_guard`):
        // RAII ownership of the in-flight gate marker.
        // Dropping the guard (every exit incl. panic /
        // cancellation / empty-ResyncOnly non-owner drain)
        // ends ONLY this generation's marker.
        guard: InflightPrepareGuardRound29,
    },
    None {
        guard: InflightPrepareGuardRound29,
    },
    Blocked {
        owner_conn_id: Option<u64>,
        recorded_at: Instant,
        next_attempt: Instant,
    },
}

/// Round-29 B29-P1-1 (`round29_inflight_raii_guard` +
/// `round29_inflight_expiry`): in-flight prepare entry.
/// Ownership side chosen explicitly: RAII guard with a
/// generation token is the primary end mechanism (no
/// unconditional remove by node id in production); a
/// 300s expiry from discharge START is only a backstop
/// for a leaked/forgotten guard, so a marker can never
/// brick a node until panel restart. Expiry while a
/// discharge is still running opens the gate, but the
/// clear's freshness still_valid then skips and the
/// obligation is re-recorded -- safe direction.
#[derive(Debug, Clone, Copy)]
struct InflightPrepareRound29 {
    birth: Instant,
    started_at: Instant,
    generation: u64,
    // Round-30: tombstone retention removed the last
    // reader; kept for ownership debugging/future sweeps.
    #[allow(dead_code)]
    conn_id: u64,
}
const INFLIGHT_PREPARE_TTL_ROUND29: Duration = Duration::from_secs(300);
type InflightPrepareMapRound29 = Arc<std::sync::Mutex<HashMap<i64, InflightPrepareRound29>>>;

/// RAII guard ending one in-flight prepare marker.
/// Generation-checked: a stale guard can never remove
/// a newer discharge's marker for the same node.
pub struct InflightPrepareGuardRound29 {
    map: InflightPrepareMapRound29,
    node_id: i64,
    generation: u64,
}
impl std::fmt::Debug for InflightPrepareGuardRound29 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InflightPrepareGuardRound29")
            .field("node_id", &self.node_id)
            .field("generation", &self.generation)
            .finish()
    }
}
impl Drop for InflightPrepareGuardRound29 {
    fn drop(&mut self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        // Round-30 B30-P2-3 (`round30_expired_inflight_birth`):
        // an EXPIRED marker is a tombstone carrying the
        // obligation birth for the next take; the stale
        // guard's drop must not delete it (that re-forged
        // birth=now on the secondary take).
        if map.get(&self.node_id).is_some_and(|e| {
            e.generation == self.generation
                && Instant::now().duration_since(e.started_at) < INFLIGHT_PREPARE_TTL_ROUND29
        }) {
            map.remove(&self.node_id);
        }
    }
}
/// Live in-flight birth for `node_id`, lazily expiring a
/// marker older than the TTL backstop (round-29).
fn inflight_live_birth_round29(
    map: &mut HashMap<i64, InflightPrepareRound29>,
    node_id: i64,
    now: Instant,
) -> Option<Instant> {
    // Round-30 B30-P2-3 (`round30_expired_inflight_birth`):
    // expiry opens the gate but does NOT delete the entry:
    // it stays as a birth tombstone until a take consumes
    // it (insert overwrites) or the node is pruned.
    // Deleting it silently dropped the obligation birth
    // and the secondary take forged birth=now, clearing
    // rows legitimately reported after the gate opened.
    match map.get(&node_id) {
        Some(e) if now.duration_since(e.started_at) < INFLIGHT_PREPARE_TTL_ROUND29 => Some(e.birth),
        _ => None,
    }
}
/// Expired-marker tombstone birth (round-30 B30-P2-3).
fn inflight_expired_birth_round30(
    map: &HashMap<i64, InflightPrepareRound29>,
    node_id: i64,
    now: Instant,
) -> Option<Instant> {
    match map.get(&node_id) {
        Some(e) if now.duration_since(e.started_at) >= INFLIGHT_PREPARE_TTL_ROUND29 => {
            Some(e.birth)
        }
        _ => None,
    }
}
#[derive(Debug, Clone)]
struct PendingCleanupRound23 {
    users: HashSet<i64>,
    kind: CleanupKindRound23,
    recorded_at: Instant,
    // Round-24 B24-P2-3 (`round24_obligation_backoff`):
    // failure count + earliest next drain attempt. Merge of
    // a NEW event does not reset backoff (a failing DB must
    // not be hammered by re-records); only consumption does.
    attempts: u32,
    next_attempt: Instant,
    // Round-25 B25-P2-2 (`round25_retry_obligation_identity`)
    // + round-26 B26-P2-2 (`round26_event_generation`):
    // EVENT generation -- bumped on EVERY record/merge into
    // the entry, not just at creation. A bounded HTTP retry
    // captures the generation it was spawned for and may only
    // consume the obligation if no newer event merged into it
    // meanwhile (an admin unbind merging into the same entry
    // during the retry window used to share the entry
    // generation and be consumed by the old retry's
    // Done(empty), leaking rows to TTL).
    generation: u64,
}
impl Default for PendingCleanupRound23 {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            users: HashSet::new(),
            kind: CleanupKindRound23::ResyncOnly,
            recorded_at: now,
            attempts: 0,
            next_attempt: now,
            generation: 0,
        }
    }
}
impl PendingCleanupRound23 {
    // Round-24 B24-P2-1 (`round24_recorded_at_birth_only`):
    // recorded_at is the obligation BIRTH instant. Merge
    // keeps the earliest value and NEVER refreshes it -- a
    // refresh moved the freshness baseline past HTTP rows
    // reported in between, and drain then deleted them.
    fn merge(&mut self, users: impl IntoIterator<Item = i64>, kind: CleanupKindRound23) {
        self.merge_at(users, kind, Instant::now());
    }
    fn merge_at(
        &mut self,
        users: impl IntoIterator<Item = i64>,
        kind: CleanupKindRound23,
        recorded_at: Instant,
    ) {
        self.users.extend(users);
        self.kind
            .merge_birth(&mut self.recorded_at, kind, recorded_at);
    }
}

/// Round-24 B24-P2-3: exponential backoff 5s,10s,20s,40s,
/// capped 60s, plus deterministic per-node jitter <1s so a
/// fleet of obligations does not retry in lockstep.
fn cleanup_backoff_round24(node_id: i64, attempts: u32) -> Duration {
    let shift = attempts.saturating_sub(1).min(4);
    let base = (5u64 << shift).min(60);
    let jitter_ms = (node_id.unsigned_abs() ^ (attempts as u64).wrapping_mul(0x9E37_79B1)) % 1000;
    Duration::from_secs(base) + Duration::from_millis(jitter_ms)
}

#[derive(Clone, Default)]
pub struct NodeRegistry {
    next_conn_id: Arc<AtomicU64>,
    active_connections: Arc<AtomicUsize>,
    unauth_connections: Arc<AtomicUsize>,
    users_cache_epoch: Arc<AtomicU64>,
    config_cache_epoch: Arc<AtomicU64>,
    nodes: Arc<DashMap<i64, NodeHandle>>,
    machines: Arc<DashMap<i64, MachineHandle>>,
    outbox_db: Option<PgPool>,
    /// Unix seconds of the last expired-outbox log line (audit #25 throttle).
    last_expired_outbox_log_secs: Arc<AtomicU64>,
    /// M16: nodes with expired undelivered outbox events. Their delta
    /// stream has a hole, so the owning WS session must push a full
    /// sync (sync.config + sync.users) and only then ack the expired
    /// rows via `ack_expired_outbox`.
    /// Round-5 U3: (conn_id, seq) marks. conn 0 = unowned (marked
    /// while offline); ack clears only its own conn's marks at or
    /// below the seq captured when its sync began, so a mark raised
    /// DURING the sync (or by a newer session) survives the ack.
    needs_resync: Arc<std::sync::Mutex<ResyncMarks>>,
    resync_seq: Arc<AtomicU64>,
    /// Round-5 U3: set on shutdown; new registrations are refused
    /// (close signal pre-fired) instead of slipping past the
    /// close_all_sessions snapshot.
    shutting_down: Arc<AtomicBool>,
    /// R3 P1-6 (E3-M2): serialises every binding mutation
    /// (register / refresh / evict / unregister). DashMap shard
    /// locks alone made refresh's check-then-insert two steps: a
    /// concurrent takeover could interleave and the refresh would
    /// claim (and dispatch for) a node it no longer owned.
    /// Binding changes are rare; one mutex is not a hot path.
    mutation_lock: Arc<std::sync::Mutex<()>>,
    /// R3 P1-7 (E3-M3): nodes whose initial full sync has not
    /// completed. Delta/device frames for them are refused (the
    /// durable path enqueues to the outbox instead) so a delta can
    /// never overtake `auth.success` + `sync.config`/`sync.users`
    /// on the wire. Only the sync frames themselves pass.
    /// T5/P1-4: node_id -> owning conn_id. A stale session can
    /// never clear a newer session's gate.
    syncing: Arc<std::sync::Mutex<HashMap<i64, u64>>>,
    /// Round-7 B7-P1-2: per-node ack watermark of the last full
    /// sync snapshot. Drain rows claimed BEFORE the snapshot but
    /// sent after it (id <= watermark) are dropped instead of
    /// re-adding a user the snapshot removed.
    ack_watermarks: Arc<std::sync::Mutex<HashMap<i64, i64>>>,
    /// Round-9 B9-P2-10: conn_id -> bound node count, maintained at
    /// every binding mutation so the per-frame budget check is O(1)
    /// instead of scanning the whole nodes map per message.
    conn_node_counts: Arc<DashMap<u64, usize>>,
    /// Round-14 B14-P2-1 pending brief + Round-15 B15-P2-1
    /// (`round15_brief_generation`): per-machine brief
    /// generation state. Snapshot takers claim a generation
    /// BEFORE reading the DB; a brief whose generation is older
    /// than the last sent one is dropped at send time and never
    /// clears a newer pending generation. Leaf lock: taken
    /// before `syncing` only inside the brief send path, and
    /// alone elsewhere -- never while holding `syncing`.
    brief_state_round15: Arc<std::sync::Mutex<HashMap<i64, BriefGenRound15>>>,
    /// Round-20 B20-P2-1 (`round20_pending_cleanup`): nodes
    /// removed by an applied refresh whose device/alive
    /// cleanup has not run yet, and nodes newly bound by an
    /// applied refresh whose added-prepare has not run yet
    /// (node_id -> owning conn_id at bind time). Recorded at
    /// the refresh APPLICATION point (admin notify included),
    /// so a bind->unbind inside one tick interval -- invisible
    /// to the tick's db-snapshot diff -- still gets cleaned,
    /// and a bind finished by the resync segment still gets
    /// prepared before its full-sync. Leaf locks: taken alone
    /// or under `mutation_lock` (refresh), never held while
    /// taking another registry lock.
    // Round-21 B21-P2-1 (`round21_clear_partial_affected`):
    // obligations carry the affected user set from a
    // half-successful clear, so the retry resyncs their
    // online_count instead of clearing an empty set and
    // declaring success. Prepare: node -> (conn, affected).
    pending_cleanup_round20: Arc<std::sync::Mutex<HashMap<i64, PendingCleanupRound23>>>,
    last_device_report_round23: Arc<DashMap<i64, Instant>>,
    pending_prepare_round20: PendingPrepareRound21,
    // Round-24 B24-P2-3 (`round24_http_retry_dedupe`): at
    // most one in-flight HTTP retry task per (node, kind).
    retry_inflight_round24: Arc<std::sync::Mutex<HashSet<(i64, bool)>>>,
    /// Round-28 B28-P2-2 (`round28_inflight_prepare_gate`):
    /// node -> obligation birth while a prepare discharge
    /// is in flight (taken from both sets, clear await
    /// pending). The inbound gate must keep seeing the
    /// obligation until discharge finishes/re-records.
    inflight_prepare_round28: InflightPrepareMapRound29,
    // Round-25 B25-P2-2: obligation generation source.
    obligation_generation_round25: Arc<AtomicU64>,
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

/// Result of the atomic outbox-row send (B12-P2-1).
enum OutboxSend {
    Sent(Option<Arc<AtomicUsize>>),
    Superseded,
    Syncing,
    Failed,
}

/// Round-5 U3: three-state ack result (see ack_expired_outbox_owned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckOutcome {
    Acked(u64),
    NotOwner,
    Failed,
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

    /// M16: does this node have expired outbox events awaiting a
    /// full-sync supersede?
    pub fn node_needs_resync(&self, node_id: i64) -> bool {
        self.needs_resync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node_id)
            .is_some_and(|v| !v.is_empty())
    }

    /// Owner-scoped variant: marks for this conn or unowned (0).
    pub fn node_needs_resync_for(&self, node_id: i64, conn_id: u64) -> bool {
        self.needs_resync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node_id)
            .is_some_and(|v| v.iter().any(|(c, _)| *c == conn_id || *c == 0))
    }

    pub fn resync_seq_snapshot(&self) -> u64 {
        self.resync_seq.load(Ordering::Acquire)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// R3 P1-7 (E3-M3): outbox row-id watermark for `node_id`,
    /// captured BEFORE a full sync starts. Row ids are assigned by
    /// the database sequence, so the ack boundary no longer
    /// compares DB `created_at` (NOW()) against an application
    /// `Utc::now()` — clock skew between app and DB used to leave
    /// already-superseded deltas unacked (a removed user could be
    /// re-added after the sync) or ack deltas the snapshot never
    /// saw. Returns 0 (ack nothing) when there is no outbox or the
    /// query fails.
    /// Round-5 U3: `None` on query failure (sync must fail / keep
    /// its gate), `Some(0)` only when there is no outbox at all.
    pub async fn outbox_watermark(&self, node_id: i64) -> Option<i64> {
        let Some(ref db) = self.outbox_db else {
            return Some(0);
        };
        match sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(MAX(id), 0) FROM v2_ws_node_outbox WHERE node_id = $1",
        )
        .bind(node_id)
        .fetch_one(db)
        .await
        {
            Ok(w) => Some(w),
            Err(err) => {
                tracing::warn!(node_id, error = %err, "Failed to read WS outbox watermark; sync must not open its gate");
                None
            }
        }
    }

    /// M16/R6 E-M10+E-M11 + R3 P1-7: after a successful full sync,
    /// ack (mark delivered) every undelivered row at or below the
    /// pre-sync id `watermark` — the sync snapshot already reflects
    /// them, and delivering a stale delta after it could re-add a
    /// removed user. Rows enqueued DURING the sync (id above the
    /// watermark) stay deliverable and arrive after the snapshot.
    /// The resync flag is cleared ONLY after the ack write
    /// succeeds; on failure it stays set so the next refresh tick
    /// retries the sync+ack instead of silently losing the hole
    /// marker.
    pub async fn ack_expired_outbox(&self, node_id: i64, watermark: i64) -> u64 {
        match self
            .ack_expired_outbox_owned(node_id, watermark, None, u64::MAX)
            .await
        {
            AckOutcome::Acked(n) => n,
            _ => 0,
        }
    }

    /// T5 + round-5 U3: ack + clear resync only if `conn_id` (when
    /// given) still owns the node registration. Three-state result:
    /// callers must NOT open the delta gate on NotOwner/Failed.
    /// `clear_before_seq` bounds which resync marks this ack may
    /// clear (marks raised during the sync survive).
    pub async fn ack_expired_outbox_owned(
        &self,
        node_id: i64,
        watermark: i64,
        conn_id: Option<u64>,
        clear_before_seq: u64,
    ) -> AckOutcome {
        if let Some(conn) = conn_id
            && !self.node_owned_by(node_id, conn)
        {
            return AckOutcome::NotOwner;
        }
        let clear_marks = |registry: &Self| {
            let mut map = registry
                .needs_resync
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(marks) = map.get_mut(&node_id) {
                // Round-6 V2 (B6-M1/E6-M1): clear marks from ALL
                // conns at/below the seq snapshot. The snapshot
                // supersedes every reason a mark was raised before
                // it, including marks left by a dead previous
                // session -- clearing only our own left the old
                // mark forever and drain (any-conn filter) skipped
                // the node permanently. Seq still protects marks
                // raised DURING this sync.
                let _ = conn_id;
                marks.retain(|(_, seq)| *seq > clear_before_seq);
                if marks.is_empty() {
                    map.remove(&node_id);
                }
            }
        };
        let Some(ref db) = self.outbox_db else {
            clear_marks(self);
            return AckOutcome::Acked(0);
        };
        self.record_ack_watermark(node_id, watermark);
        match sqlx::query(
            "UPDATE v2_ws_node_outbox SET delivered_at = NOW() \
             WHERE node_id = $1 AND delivered_at IS NULL \
               AND id <= $2",
        )
        .bind(node_id)
        .bind(watermark)
        .execute(db)
        .await
        {
            Ok(res) => {
                clear_marks(self);
                AckOutcome::Acked(res.rows_affected())
            }
            Err(err) => {
                tracing::warn!(node_id, error = %err, detail = ?err, "Failed to ack superseded WS outbox rows after full sync; gate and resync flag kept");
                AckOutcome::Failed
            }
        }
    }

    pub fn record_ack_watermark(&self, node_id: i64, watermark: i64) {
        let mut map = self
            .ack_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(node_id).or_insert(0);
        *entry = (*entry).max(watermark);
    }

    /// True when outbox row `id` is superseded by a full-sync
    /// snapshot already acked for this node (B7-P1-2).
    pub fn outbox_row_superseded(&self, node_id: i64, id: i64) -> bool {
        self.ack_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node_id)
            .is_some_and(|w| id <= *w)
    }

    /// Round-5 U3: close the delta gate for `conn_id`'s sync, but
    /// ONLY if that conn still owns the node registration. A stale
    /// session can no longer steal a newer session's gate. Returns
    /// false when not owner (caller must skip its resync).
    pub fn begin_node_sync(&self, node_id: i64, conn_id: u64) -> bool {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.node_owned_by(node_id, conn_id) {
            return false;
        }
        self.begin_node_sync_locked(node_id, conn_id);
        true
    }

    fn begin_node_sync_locked(&self, node_id: i64, conn_id: u64) {
        self.syncing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node_id, conn_id);
    }

    /// Open the gate only if this connection owns it.
    pub fn end_node_sync(&self, node_id: i64, conn_id: u64) -> bool {
        let mut map = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&node_id) == Some(&conn_id) {
            map.remove(&node_id);
            return true;
        }
        false
    }

    pub fn node_is_syncing(&self, node_id: i64) -> bool {
        self.syncing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&node_id)
    }

    pub fn node_owned_by(&self, node_id: i64, conn_id: u64) -> bool {
        self.nodes
            .get(&node_id)
            .is_some_and(|h| h.conn_id == conn_id && !h.tx.is_closed())
    }

    /// Round-8 B8-P1-1: nodes ACTUALLY bound to this connection in
    /// the registry right now. Admin dynamic binding updates the
    /// registry immediately while the session's identity snapshot
    /// lags to the next tick; the inbound budget and dispatch must
    /// follow the registry, not the stale identity.
    pub fn conn_bound_node_count(&self, conn_id: u64) -> usize {
        self.conn_node_counts.get(&conn_id).map(|c| *c).unwrap_or(0)
    }

    fn bump_conn_count(&self, conn_id: u64, delta: i64) {
        if delta > 0 {
            *self.conn_node_counts.entry(conn_id).or_insert(0) += delta as usize;
        } else if delta < 0 {
            let remove = match self.conn_node_counts.get_mut(&conn_id) {
                Some(mut c) => {
                    *c = c.saturating_sub((-delta) as usize);
                    *c == 0
                }
                None => false,
            };
            if remove {
                self.conn_node_counts.remove(&conn_id);
            }
        }
    }

    pub fn conn_owned_node_ids(&self, conn_id: u64) -> Vec<i64> {
        self.nodes
            .iter()
            .filter(|e| e.value().conn_id == conn_id && !e.value().tx.is_closed())
            .map(|e| *e.key())
            .collect()
    }

    /// Round-8 B8-P2-1: immediately close a single-node session
    /// (disabled/deleted node). Machine-mux bindings are left to
    /// refresh_machine_nodes unbinding -- evicting the connection
    /// would kill every other node on that machine.
    pub fn evict_node_session(&self, node_id: i64) {
        // Round-9 B9-P2-1: do NOT prune ack watermarks here. Disable
        // is not delete: pruning dropped the supersede protection for
        // in-flight claimed rows and for a later re-enable. Callers
        // that truly delete use evict_node_session_and_prune AFTER
        // unbinding.
        if let Some(handle) = self.nodes.get(&node_id)
            && handle.machine_id.is_none()
        {
            let conn_id = handle.conn_id;
            drop(handle);
            self.evict_connection(conn_id);
        }
    }

    pub fn evict_node_session_and_prune(&self, node_id: i64) {
        self.evict_node_session(node_id);
        self.prune_node_state(node_id);
    }

    /// Round-9 B9-P2-4: close every single-node (non-mux) session,
    /// e.g. after the global server token rotates -- those sessions
    /// authenticated with the old value. Machine sessions use their
    /// own tokens and are untouched.
    pub fn evict_all_single_node_sessions(&self) {
        let conn_ids: std::collections::HashSet<u64> = self
            .nodes
            .iter()
            .filter(|e| e.value().machine_id.is_none())
            .map(|e| e.value().conn_id)
            .collect();
        for conn_id in conn_ids {
            self.evict_connection(conn_id);
        }
    }

    /// Round-8 B8-P2-1: immediately close a machine session
    /// (token reset / machine deactivated).
    pub fn evict_machine_session(&self, machine_id: i64) {
        if let Some(handle) = self.machines.get(&machine_id) {
            let conn_id = handle.conn_id;
            drop(handle);
            self.evict_connection(conn_id);
        }
    }

    /// Round-8 B8-P2-6: drop per-node process state for a node
    /// that is gone, so ack watermarks do not grow unboundedly
    /// across node churn. Resync marks for offline nodes are kept
    /// (they are the reconnect full-sync trigger).
    pub fn prune_node_state(&self, node_id: i64) {
        // Round-29 B29-P1-1: a pruned (deleted) node's
        // in-flight marker must not orphan; a still-live
        // guard's later drop is generation-checked no-op.
        self.inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node_id);
        self.ack_watermarks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node_id);
        // Round-21 B21-P2-2 (`round21_pending_exit_consume`):
        // a deleted node's prepare entry must not orphan.
        // Round-22 B22-P2-1 (`round22_carried_all_exits`):
        // but its carried affected set is an obligation, not
        // litter -- transfer it (and any cleanup set) into
        // cleanup so counts resync and peers broadcast on
        // the next drain instead of silently dropping.
        let carried = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node_id);
        let mut cleanup = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Round-24 B24-P2-2: kind + birth ride along; an
        // empty-users Failed (clear-needed) entry is a real
        // obligation too, not litter.
        if let Some(entry) = carried
            && (!entry.users.is_empty() || entry.kind == CleanupKindRound23::ClearNeeded)
        {
            let target = self.cleanup_entry_round25(&mut cleanup, node_id);
            self.merge_prepare_transfer_round26(target, entry);
        }
    }

    /// Round-21 B21-P2-2 (`round21_pending_exit_consume`):
    /// drop every prepare obligation owned by a departing
    /// connection. The next owner prepares via its initial
    /// registration clear; keeping the dead conn's entries
    /// only leaks the map (conn ids never reuse, so they can
    /// never be consumed or misfire).
    fn clear_pending_prepare_for_conn_round21(&self, conn_id: u64) {
        // Round-29 B29-P1-1: do NOT steal a live in-flight
        // marker owned by this conn's discharge guard --
        // the guard ends it on drop (cancellation incl.),
        // expiry backstops a leak. Only expired markers
        // for this conn are swept here.
        // Round-30 B30-P2-3 (`round30_expired_inflight_birth`):
        // expired markers are birth tombstones, not litter;
        // sweeping them on conn exit re-forged birth=now.
        // They are bounded by node count and removed by
        // prune / consumed by the next take's insert.
        // Round-22 B22-P2-1 (`round22_carried_all_exits`):
        // empty prepare obligations die with the conn, but a
        // carried affected set transfers to cleanup (any
        // tick drains it) instead of being deleted with the
        // entry -- disconnect/evict/takeover/initial-fail
        // used to drop the count/broadcast obligation.
        let mut transferred: Vec<(i64, PendingPrepareEntryRound24)> = Vec::new();
        {
            let mut prepare = self
                .pending_prepare_round20
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let owned: Vec<i64> = prepare
                .iter()
                .filter(|(_, e)| e.conn_id == conn_id)
                .map(|(nid, _)| *nid)
                .collect();
            for nid in owned {
                if let Some(entry) = prepare.remove(&nid)
                    && (!entry.users.is_empty() || entry.kind == CleanupKindRound23::ClearNeeded)
                {
                    transferred.push((nid, entry));
                }
            }
        }
        if !transferred.is_empty() {
            let mut cleanup = self
                .pending_cleanup_round20
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for (nid, entry) in transferred {
                let target = self.cleanup_entry_round25(&mut cleanup, nid);
                self.merge_prepare_transfer_round26(target, entry);
            }
        }
    }

    pub fn machine_owned_by(&self, machine_id: i64, conn_id: u64) -> bool {
        self.machines
            .get(&machine_id)
            .is_some_and(|h| h.conn_id == conn_id && !h.tx.is_closed())
    }

    /// T5/B-M5: close every registered session (shutdown).
    pub fn close_all_sessions(&self) {
        // Round-6 V2 (E6-M8/B6-L1): set the flag and snapshot under
        // the mutation lock; register rechecks the flag under the
        // same lock, so no session can slip past the snapshot.
        let conn_ids: HashSet<u64> = {
            let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
            self.shutting_down.store(true, Ordering::Release);
            self.nodes
                .iter()
                .map(|e| e.value().conn_id)
                .chain(self.machines.iter().map(|e| e.value().conn_id))
                .collect()
        };
        for conn_id in conn_ids {
            self.evict_connection(conn_id);
        }
    }

    /// R6: flag a node as needing a full sync (e.g. an outbox frame
    /// could not be confirmed written to its socket).
    pub fn mark_node_needs_resync(&self, node_id: i64) {
        let owner = self.nodes.get(&node_id).map(|h| h.conn_id).unwrap_or(0);
        self.mark_node_needs_resync_for(node_id, owner);
    }

    pub fn mark_node_needs_resync_for(&self, node_id: i64, conn_id: u64) {
        let seq = self.resync_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut map = self.needs_resync.lock().unwrap_or_else(|e| e.into_inner());
        let marks = map.entry(node_id).or_default();
        // Round-6 V2 (B6-L2): one mark per conn, seq refreshed to
        // the latest reason (an ack whose snapshot predates this
        // mark must not clear it). Expired-row scans mark on every
        // drain; the vec no longer grows with delta traffic.
        if let Some(existing) = marks.iter_mut().find(|(c, _)| *c == conn_id) {
            existing.1 = seq;
        } else {
            marks.push((conn_id, seq));
        }
    }

    /// Acquires a bounded WebSocket connection slot (`MAX_ACTIVE_WS_CONNECTIONS`, `H8`).
    pub fn try_acquire_ws_slot(&self) -> Option<WsConnectionPermit> {
        Self::try_acquire_slot(&self.active_connections, MAX_ACTIVE_WS_CONNECTIONS)
    }

    /// R6 B-L1: slot for a legacy connection still in first-frame
    /// auth. Released as soon as auth resolves (the session then
    /// takes a real slot), so unauthenticated sockets can never
    /// crowd out authenticated node reconnects.
    pub fn try_acquire_unauth_ws_slot(&self) -> Option<WsConnectionPermit> {
        Self::try_acquire_slot(&self.unauth_connections, MAX_UNAUTH_WS_CONNECTIONS)
    }

    fn try_acquire_slot(counter: &Arc<AtomicUsize>, cap: usize) -> Option<WsConnectionPermit> {
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if current >= cap {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(WsConnectionPermit {
                        counter: Arc::clone(counter),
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

    /// Registers a single-node WebSocket session. L14: if another
    /// live connection already owns the node, the takeover is logged
    /// and the old socket is closed (M27 signal) — a same-token
    /// second connection can no longer silently shadow the first.
    /// Returns the close signal the session task must select on.
    pub fn register_node(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
    ) -> Arc<Notify> {
        self.register_node_internal(node_id, conn_id, tx, None, false)
    }

    /// Registers a single-node WebSocket session with a shared outbound byte budget counter.
    pub fn register_node_with_budget(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) -> Arc<Notify> {
        self.register_node_internal(node_id, conn_id, tx, Some(pending_bytes), false)
    }

    fn register_node_internal(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Option<Arc<AtomicUsize>>,
        syncing: bool,
    ) -> Arc<Notify> {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Round-6 V2 (E6-M8): recheck inside the mutation lock,
        // atomic w.r.t. close_all_sessions flag+snapshot.
        if self.is_shutting_down() {
            let signal = Arc::new(Notify::new());
            signal.notify_one();
            return signal;
        }
        // T5: gate + handle insert atomic w.r.t. senders (they hold
        // the syncing lock across gate-check + handle clone).
        let mut sync_map = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        if syncing {
            sync_map.insert(node_id, conn_id);
        } else if sync_map.get(&node_id).is_some_and(|o| *o != conn_id) {
            // Non-syncing takeover must not inherit a stale gate.
            sync_map.remove(&node_id);
        }
        let close_signal = Arc::new(Notify::new());
        let replaced = self.nodes.insert(
            node_id,
            NodeHandle {
                conn_id,
                machine_id: None,
                tx,
                pending_bytes,
                close_signal: Arc::clone(&close_signal),
            },
        );
        match &replaced {
            None => self.bump_conn_count(conn_id, 1),
            Some(old) if old.conn_id != conn_id => {
                self.bump_conn_count(old.conn_id, -1);
                self.bump_conn_count(conn_id, 1);
            }
            Some(_) => {}
        }
        if let Some(old) = replaced
            && old.conn_id != conn_id
        {
            tracing::warn!(
                node_id,
                old_conn_id = old.conn_id,
                new_conn_id = conn_id,
                "Node WebSocket registration taken over by a newer connection; closing the old socket"
            );
            old.close_signal.notify_one();
        }
        close_signal
    }

    /// Like `register_node_with_budget`, but the node starts in
    /// the syncing state (R3 P1-7): delta frames are refused until
    /// the session clears it after the initial full sync.
    pub fn register_node_syncing(
        &self,
        node_id: i64,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) -> Arc<Notify> {
        self.register_node_internal(node_id, conn_id, tx, Some(pending_bytes), true)
    }

    /// Machine form of `register_node_syncing`.
    pub fn register_machine_syncing(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) -> Arc<Notify> {
        self.register_machine_internal(machine_id, node_ids, conn_id, tx, Some(pending_bytes), true)
    }

    /// Registers a multiplexed machine WebSocket session along with all its enabled `node_ids`.
    pub fn register_machine(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
    ) -> Arc<Notify> {
        self.register_machine_internal(machine_id, node_ids, conn_id, tx, None, false)
    }

    /// Registers a multiplexed machine WebSocket session with a shared outbound byte budget counter.
    pub fn register_machine_with_budget(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Arc<AtomicUsize>,
    ) -> Arc<Notify> {
        self.register_machine_internal(
            machine_id,
            node_ids,
            conn_id,
            tx,
            Some(pending_bytes),
            false,
        )
    }

    fn register_machine_internal(
        &self,
        machine_id: i64,
        node_ids: Vec<i64>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        pending_bytes: Option<Arc<AtomicUsize>>,
        syncing: bool,
    ) -> Arc<Notify> {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Round-6 V2 (E6-M8): recheck inside the mutation lock,
        // atomic w.r.t. close_all_sessions flag+snapshot.
        if self.is_shutting_down() {
            let signal = Arc::new(Notify::new());
            signal.notify_one();
            return signal;
        }
        let mut sync_map = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        // T5/E4: dedupe node_ids.
        let mut node_ids = node_ids;
        node_ids.sort_unstable();
        node_ids.dedup();
        for &nid in &node_ids {
            if syncing {
                sync_map.insert(nid, conn_id);
            } else if sync_map.get(&nid).is_some_and(|o| *o != conn_id) {
                sync_map.remove(&nid);
            }
        }
        let close_signal = Arc::new(Notify::new());
        for &nid in &node_ids {
            let replaced = self.nodes.insert(
                nid,
                NodeHandle {
                    conn_id,
                    machine_id: Some(machine_id),
                    tx: tx.clone(),
                    pending_bytes: pending_bytes.clone(),
                    close_signal: Arc::clone(&close_signal),
                },
            );
            match &replaced {
                None => self.bump_conn_count(conn_id, 1),
                Some(old) if old.conn_id != conn_id => {
                    self.bump_conn_count(old.conn_id, -1);
                    self.bump_conn_count(conn_id, 1);
                }
                Some(_) => {}
            }
            if let Some(old) = replaced
                && old.conn_id != conn_id
            {
                tracing::warn!(
                    node_id = nid,
                    machine_id,
                    old_conn_id = old.conn_id,
                    new_conn_id = conn_id,
                    "Node WebSocket registration taken over by a machine connection; closing the old socket"
                );
                old.close_signal.notify_one();
            }
        }
        if let Some(old) = self.machines.insert(
            machine_id,
            MachineHandle {
                conn_id,
                node_ids,
                tx,
                pending_bytes,
                close_signal: Arc::clone(&close_signal),
            },
        ) && old.conn_id != conn_id
        {
            tracing::warn!(
                machine_id,
                old_conn_id = old.conn_id,
                new_conn_id = conn_id,
                "Machine WebSocket registration taken over by a newer connection; closing the old socket"
            );
            old.close_signal.notify_one();
        }
        close_signal
    }

    /// M27: evicts every registration owned by `conn_id` AND signals
    /// its session task to close the socket, so the node reconnects
    /// (and re-syncs / clears devices) instead of sitting on a dead
    /// registration it believes is live.
    pub fn evict_connection(&self, conn_id: u64) {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut signals: Vec<Arc<Notify>> = Vec::new();
        let node_ids: Vec<i64> = self
            .nodes
            .iter()
            .filter(|e| e.value().conn_id == conn_id)
            .map(|e| *e.key())
            .collect();
        for nid in &node_ids {
            if let Some((_, handle)) = self.nodes.remove_if(nid, |_, h| h.conn_id == conn_id) {
                self.bump_conn_count(conn_id, -1);
                signals.push(handle.close_signal);
            }
        }
        let machine_ids: Vec<i64> = self
            .machines
            .iter()
            .filter(|e| e.value().conn_id == conn_id)
            .map(|e| *e.key())
            .collect();
        for mid in machine_ids {
            if let Some((_, handle)) = self.machines.remove_if(&mid, |_, m| m.conn_id == conn_id) {
                signals.push(handle.close_signal);
            }
        }
        for nid in &node_ids {
            self.end_node_sync(*nid, conn_id);
        }
        // Round-21 B21-P2-2 (`round21_pending_exit_consume`).
        self.clear_pending_prepare_for_conn_round21(conn_id);
        for signal in signals {
            signal.notify_one();
        }
    }

    /// Removes `node_id` only if it still belongs to `conn_id` (prevents race with newer reconnect).
    /// Returns `true` iff `conn_id` actually owned the registration and removed it.
    pub fn unregister_node(&self, node_id: i64, conn_id: u64) -> bool {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        let removed = self.unregister_node_locked(node_id, conn_id);
        // Round-21 B21-P2-2 (`round21_pending_exit_consume`).
        self.clear_pending_prepare_for_conn_round21(conn_id);
        removed
    }

    fn unregister_node_locked(&self, node_id: i64, conn_id: u64) -> bool {
        let removed = self
            .nodes
            .remove_if(&node_id, |_, h| h.conn_id == conn_id)
            .is_some();
        if removed {
            self.bump_conn_count(conn_id, -1);
            self.end_node_sync(node_id, conn_id);
        }
        removed
    }

    /// Removes `machine_id` and its associated `node_ids` only if still bound to `conn_id`.
    /// Returns only the `node_id`s that were still owned by `conn_id` and removed.
    pub fn unregister_machine(&self, machine_id: i64, conn_id: u64) -> Vec<i64> {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        let machine_nodes = match self
            .machines
            .remove_if(&machine_id, |_, m| m.conn_id == conn_id)
        {
            Some((_, handle)) => handle.node_ids,
            // Takeover replaced the machine handle but may have rebound only
            // a subset of its nodes. Even a closed sender still needs cleanup.
            None if self.conn_bound_node_count(conn_id) > 0 => {
                let mut remaining: Vec<_> = self
                    .nodes
                    .iter()
                    .filter(|h| h.conn_id == conn_id && h.machine_id == Some(machine_id))
                    .map(|h| *h.key())
                    .collect();
                if remaining.is_empty() {
                    return remaining;
                }
                remaining.sort_unstable();
                remaining
            }
            None => Vec::new(),
        };
        let mut removed_nodes = Vec::with_capacity(machine_nodes.len());
        for nid in machine_nodes {
            if self.unregister_node_locked(nid, conn_id) {
                removed_nodes.push(nid);
            }
        }
        // Round-21 B21-P2-2 (`round21_pending_exit_consume`):
        // disconnect / takeover exit consumes this conn's
        // prepare obligations instead of orphaning them.
        self.clear_pending_prepare_for_conn_round21(conn_id);
        removed_nodes
    }

    /// Dynamically updates a machine's bound node set (`sync.nodes`).
    /// Returns the node ids ACTUALLY bound to this connection.
    /// R6 E-M12: a node owned by another live connection is skipped
    /// AND excluded from the returned/stored set — previously the
    /// machine's identity still claimed it, so the machine could
    /// dispatch `report.devices`/`node.status` for a node it did
    /// not own. Callers must use the returned set as the dispatch
    /// allow-list.
    /// Round-5 U3: also returns nodes NEWLY bound by this call
    /// (gate closed for them); the caller must full-sync + ack +
    /// open each one, whichever path triggered the refresh.
    pub fn refresh_machine_nodes(
        &self,
        machine_id: i64,
        new_node_ids: Vec<i64>,
    ) -> (Vec<i64>, Vec<i64>) {
        // Legacy/test entry: claim a fresh generation (always
        // applies). Production snapshot paths pass the
        // generation claimed BEFORE their DB read.
        let generation = self.begin_machine_brief_round15(machine_id);
        let (bound, newly, _applied) =
            self.refresh_machine_nodes_gen_round16(machine_id, new_node_ids, generation);
        (bound, newly)
    }

    /// Round-16 B16-P2-1 (`round16_refresh_generation`):
    /// generation-guarded refresh. Returns (bound, newly_bound,
    /// applied). A stale generation returns the CURRENT bound
    /// set with applied=false and touches nothing.
    pub fn refresh_machine_nodes_gen_round16(
        &self,
        machine_id: i64,
        new_node_ids: Vec<i64>,
        generation: u64,
    ) -> (Vec<i64>, Vec<i64>, bool) {
        let _mutation = self.mutation_lock.lock().unwrap_or_else(|e| e.into_inner());
        // Generation check inside the mutation lock (lock order
        // mutation -> brief_state; brief_state is never held
        // while taking mutation elsewhere).
        {
            let mut map = self
                .brief_state_round15
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let entry = map.entry(machine_id).or_default();
            if generation < entry.last_observed_refresh_gen {
                let current = self
                    .machines
                    .get(&machine_id)
                    .map(|m| m.node_ids.clone())
                    .unwrap_or_default();
                return (current, Vec::new(), false);
            }
            // Observed even when the machine is offline: the
            // snapshot is newer than any older in-flight
            // refresh, which must not apply after the machine
            // re-registers with the fresh set.
            entry.last_observed_refresh_gen = entry.last_observed_refresh_gen.max(generation);
        }
        // Clone the handle fields and drop the DashMap guard before
        // touching the nodes map (no cross-map lock held).
        let (conn_id, tx, pending_bytes, close_signal, old_node_ids) =
            match self.machines.get(&machine_id) {
                Some(machine) => (
                    machine.conn_id,
                    machine.tx.clone(),
                    machine.pending_bytes.clone(),
                    Arc::clone(&machine.close_signal),
                    machine.node_ids.clone(),
                ),
                None => return (Vec::new(), Vec::new(), false),
            };
        let old_set: HashSet<i64> = old_node_ids.iter().copied().collect();
        let mut new_node_ids = new_node_ids;
        new_node_ids.sort_unstable();
        new_node_ids.dedup();
        let new_set: HashSet<i64> = new_node_ids.iter().copied().collect();

        for removed in old_set.difference(&new_set) {
            self.unregister_node_locked(*removed, conn_id);
        }
        let mut bound: Vec<i64> = Vec::with_capacity(new_node_ids.len());
        let mut newly_bound: Vec<i64> = Vec::new();
        for &added in &new_node_ids {
            // L14: refresh only ever (re)binds nodes this connection
            // may own — never steal a node a different live
            // connection currently owns.
            // Round-6 V2 (B6-M4/E6-M2): newly_bound is an OWNERSHIP
            // fact, not a stored-set fact. A node stolen by a
            // single-node conn and released within one tick is
            // still in old_set, but this conn does not own it and
            // its user table is stale: gate + full sync required.
            let owned_before = self
                .nodes
                .get(&added)
                .is_some_and(|h| h.conn_id == conn_id && !h.tx.is_closed());
            if let Some(existing) = self.nodes.get(&added)
                && existing.conn_id != conn_id
                && !existing.tx.is_closed()
            {
                // Expected while another live conn holds the node;
                // debug, not a 10s warn spam (B6-L3).
                tracing::debug!(
                    node_id = added,
                    machine_id,
                    owner_conn_id = existing.conn_id,
                    "refresh_machine_nodes skipped node owned by another live connection"
                );
                continue;
            }
            if !owned_before {
                self.begin_node_sync_locked(added, conn_id);
                newly_bound.push(added);
            }
            let replaced = self.nodes.insert(
                added,
                NodeHandle {
                    conn_id,
                    machine_id: Some(machine_id),
                    tx: tx.clone(),
                    pending_bytes: pending_bytes.clone(),
                    close_signal: Arc::clone(&close_signal),
                },
            );
            match &replaced {
                None => self.bump_conn_count(conn_id, 1),
                Some(old) if old.conn_id != conn_id => {
                    self.bump_conn_count(old.conn_id, -1);
                    self.bump_conn_count(conn_id, 1);
                }
                Some(_) => {}
            }
            bound.push(added);
        }
        // Final ownership recheck: if the machine registration was
        // taken over while we worked, claim nothing.
        // Round-13 B13-P1-1 hygiene: drop the machines guard
        // BEFORE unregister_node_locked takes the syncing lock
        // (machines -> syncing is the forbidden order; currently
        // unreachable under the mutation lock, keep it that way).
        let still_owner = match self.machines.get_mut(&machine_id) {
            Some(mut machine) if machine.conn_id == conn_id => {
                machine.node_ids = bound.clone();
                true
            }
            _ => false,
        };
        if !still_owner {
            for nid in &bound {
                self.unregister_node_locked(*nid, conn_id);
            }
            return (Vec::new(), Vec::new(), false);
        }
        // Round-20 B20-P2-1 (`round20_pending_cleanup`):
        // record cleanup/prepare obligations at the refresh
        // application point. The session tick's removed set
        // is rebuilt from its db snapshot, so a node bound
        // and unbound between ticks (admin notify applies
        // both immediately) never appeared in any snapshot
        // and its device rows/alive marker escaped cleanup
        // until TTL; a node bound during the tick and
        // finished by the resync segment escaped prepare.
        {
            let mut cleanup = self
                .pending_cleanup_round20
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut prepare = self
                .pending_prepare_round20
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for removed in old_set.difference(&new_set) {
                // Round-22 B22-P2-1 (`round22_carried_all_exits`):
                // prepare -> cleanup transfer keeps the carried
                // affected set (it was dropped, leaving count /
                // broadcast stale after a half-successful clear).
                // Round-24: unbind itself is clear-needed; the
                // birth instant is the earlier of the prepare
                // entry and this application.
                let carried = prepare.remove(removed);
                let entry = self.cleanup_entry_round25(&mut cleanup, *removed);
                match carried {
                    Some(mut c) => {
                        // Unbind itself is clear-needed; the
                        // carried backoff rides along (B26-P2-3).
                        // Round-30 B30-P2-1
                        // (`round30_clear_upgrade_birth`): if
                        // the carried entry was ResyncOnly, the
                        // clear event is THIS unbind, so its
                        // baseline is now -- not the old
                        // count-sync birth a receipt watermark
                        // could already sit past.
                        if c.kind != CleanupKindRound23::ClearNeeded {
                            c.recorded_at = Instant::now();
                        }
                        c.kind = CleanupKindRound23::ClearNeeded;
                        self.merge_prepare_transfer_round26(entry, c);
                    }
                    None => {
                        entry.merge([], CleanupKindRound23::ClearNeeded);
                        entry.generation = self.next_generation_round26();
                    }
                }
            }
            for &added in &newly_bound {
                // Round-22: rebind unions into any existing
                // entry instead of overwriting its carried set.
                let entry = prepare
                    .entry(added)
                    .or_insert_with(|| PendingPrepareEntryRound24 {
                        conn_id,
                        users: HashSet::new(),
                        kind: CleanupKindRound23::ResyncOnly,
                        recorded_at: Instant::now(),
                        attempts: 0,
                        next_attempt: Instant::now(),
                    });
                entry.conn_id = conn_id;
            }
        }
        (bound, newly_bound, true)
    }

    /// Round-20 B20-P2-1: drain pending removed-cleanup
    /// obligations (any session tick may run them; the
    /// cleanup itself is online-checked per node).
    /// Round-21: each entry carries its affected user set.
    /// Round-24: one drained obligation =
    /// (node, users, kind, recorded_at birth, attempts).
    pub fn take_pending_cleanup_round20(
        &self,
    ) -> Vec<(i64, Vec<i64>, CleanupKindRound23, Instant, u32)> {
        self.take_pending_cleanup_due_round24(None)
    }

    /// Round-24 B24-P2-1/3 (`round24_direct_road_obligation_only`,
    /// `round24_obligation_backoff`): take only DUE
    /// obligations (next_attempt reached), optionally only
    /// for `only_ids`. Not-yet-due entries stay recorded --
    /// every machine tick used to re-attempt a failing
    /// obligation (3 clears + alive write + warn each).
    pub fn take_pending_cleanup_due_round24(
        &self,
        only_ids: Option<&[i64]>,
    ) -> Vec<(i64, Vec<i64>, CleanupKindRound23, Instant, u32)> {
        let now = Instant::now();
        // Round-28 B28-P2-1 (`round28_drain_no_steal`):
        // never take a cleanup obligation for a node with a
        // prepare entry / in-flight prepare -- drain used to
        // steal it, Done(empty)-consume it online, and the
        // later prepare merged without the true birth.
        // Lock order cleanup -> prepare -> inflight.
        let mut map = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prepare = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut inflight = self
            .inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Round-29: expired in-flight markers do not
        // exclude drain (backstop, see guard docs).
        let inflight_keys: Vec<i64> = inflight.keys().copied().collect();
        let inflight_live: HashSet<i64> = inflight_keys
            .into_iter()
            .filter(|nid| inflight_live_birth_round29(&mut inflight, *nid, now).is_some())
            .collect();
        let due: Vec<i64> = map
            .iter()
            .filter(|(nid, e)| {
                e.next_attempt <= now
                    && only_ids.is_none_or(|ids| ids.contains(nid))
                    && !prepare.contains_key(nid)
                    && !inflight_live.contains(nid)
            })
            .map(|(nid, _)| *nid)
            .collect();
        let mut out: Vec<(i64, Vec<i64>, CleanupKindRound23, Instant, u32)> = due
            .into_iter()
            .filter_map(|nid| map.remove(&nid).map(|e| (nid, e)))
            .map(|(nid, e)| {
                let mut users: Vec<i64> = e.users.into_iter().collect();
                users.sort_unstable();
                (nid, users, e.kind, e.recorded_at, e.attempts)
            })
            .collect();
        out.sort_unstable_by_key(|(nid, _, _, _, _)| *nid);
        out
    }
    /// Round-25 B25-P2-2 (`round25_retry_obligation_identity`):
    /// the ONE cleanup-entry constructor -- every entry is born
    /// with a fresh generation so a retry can prove which
    /// obligation it discharged.
    fn cleanup_entry_round25<'a>(
        &self,
        map: &'a mut HashMap<i64, PendingCleanupRound23>,
        node_id: i64,
    ) -> &'a mut PendingCleanupRound23 {
        let generation = self
            .obligation_generation_round25
            .fetch_add(1, Ordering::AcqRel)
            + 1;
        map.entry(node_id).or_insert_with(|| PendingCleanupRound23 {
            generation,
            ..Default::default()
        })
    }
    fn next_generation_round26(&self) -> u64 {
        self.obligation_generation_round25
            .fetch_add(1, Ordering::AcqRel)
            + 1
    }
    /// Round-26 B26-P2-3 (`round26_prepare_transfer_backoff`):
    /// prepare -> cleanup transfer carries attempts +
    /// next_attempt too. Dropping them made the cleanup entry
    /// due immediately, so every transfer re-ran a just-failed
    /// DB operation at once (disconnect storm = drain storm).
    fn merge_prepare_transfer_round26(
        &self,
        entry: &mut PendingCleanupRound23,
        carried: PendingPrepareEntryRound24,
    ) {
        entry.merge_at(carried.users, carried.kind, carried.recorded_at);
        entry.attempts = entry.attempts.max(carried.attempts);
        if carried.next_attempt > entry.next_attempt {
            entry.next_attempt = carried.next_attempt;
        }
        entry.generation = self.next_generation_round26();
    }
    /// Record a clear-needed obligation; returns its generation
    /// (round-25 retry identity). Merging into an existing
    /// entry returns THAT entry's generation.
    pub fn record_pending_cleanup_round20(&self, node_id: i64, affected: &[i64]) -> u64 {
        self.record_cleanup_kind_round23(node_id, affected, CleanupKindRound23::ClearNeeded)
    }
    pub fn record_pending_resync_round23(&self, node_id: i64, affected: &[i64]) -> u64 {
        self.record_cleanup_kind_round23(node_id, affected, CleanupKindRound23::ResyncOnly)
    }
    /// Round-25 B25-P2-1 (`round25_birth_all_exits`): record
    /// with the obligation's ORIGINAL birth instant -- transfer
    /// exits (ws drain non-owned, prepare owner-guard fallback)
    /// must never re-birth at `now`, or HTTP rows reported
    /// after the true birth look "before recording" and drain
    /// deletes them.
    pub fn record_pending_cleanup_at_round25(
        &self,
        node_id: i64,
        affected: &[i64],
        recorded_at: Instant,
    ) -> u64 {
        self.record_cleanup_kind_at_round25(
            node_id,
            affected,
            CleanupKindRound23::ClearNeeded,
            recorded_at,
        )
        .0
    }
    pub fn record_pending_resync_at_round25(
        &self,
        node_id: i64,
        affected: &[i64],
        recorded_at: Instant,
    ) -> u64 {
        self.record_cleanup_kind_at_round25(
            node_id,
            affected,
            CleanupKindRound23::ResyncOnly,
            recorded_at,
        )
        .0
    }
    fn record_cleanup_kind_round23(
        &self,
        node_id: i64,
        affected: &[i64],
        kind: CleanupKindRound23,
    ) -> u64 {
        self.record_cleanup_kind_at_round25(node_id, affected, kind, Instant::now())
            .0
    }
    fn record_cleanup_kind_at_round25(
        &self,
        node_id: i64,
        affected: &[i64],
        kind: CleanupKindRound23,
        recorded_at: Instant,
    ) -> (u64, Instant) {
        let mut map = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = self.cleanup_entry_round25(&mut map, node_id);
        entry.merge_at(affected.iter().copied(), kind, recorded_at);
        // Round-26 B26-P2-2: every record is a new EVENT.
        entry.generation = self.next_generation_round26();
        // Round-27 B27-P2-3: return the ENTRY birth (earliest
        // merged), so a retry spawned for this record uses
        // the true freshness baseline, not the caller's
        // later snapshot instant.
        (entry.generation, entry.recorded_at)
    }
    /// Round-27 B27-P2-3 (`round27_http_clear_freshness`):
    /// record and return (generation, entry birth).
    pub fn record_pending_cleanup_at_round27(
        &self,
        node_id: i64,
        affected: &[i64],
        recorded_at: Instant,
    ) -> (u64, Instant) {
        self.record_cleanup_kind_at_round25(
            node_id,
            affected,
            CleanupKindRound23::ClearNeeded,
            recorded_at,
        )
    }
    pub fn record_pending_resync_at_round27(
        &self,
        node_id: i64,
        affected: &[i64],
        recorded_at: Instant,
    ) -> (u64, Instant) {
        self.record_cleanup_kind_at_round25(
            node_id,
            affected,
            CleanupKindRound23::ResyncOnly,
            recorded_at,
        )
    }
    /// Round-26 B26-P2-3: transfer record carrying the
    /// prepare entry's attempts/next_attempt (drain non-owned
    /// exit); returns the new event generation.
    pub fn record_cleanup_transfer_round26(
        &self,
        node_id: i64,
        affected: &[i64],
        kind: CleanupKindRound23,
        recorded_at: Instant,
        attempts: u32,
        next_attempt: Instant,
    ) -> u64 {
        let mut map = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = self.cleanup_entry_round25(&mut map, node_id);
        entry.merge_at(affected.iter().copied(), kind, recorded_at);
        entry.attempts = entry.attempts.max(attempts);
        if next_attempt > entry.next_attempt {
            entry.next_attempt = next_attempt;
        }
        entry.generation = self.next_generation_round26();
        entry.generation
    }
    /// Round-24 B24-P2-1/3: failure re-record carrying the
    /// ORIGINAL birth instant (never forged `now`) and the
    /// next backoff step. Rows reported during the failed
    /// attempt stay "after birth" and freshness-downgrade
    /// the next drain instead of being deleted.
    pub fn rerecording_cleanup_failed_round24(
        &self,
        node_id: i64,
        affected: &[i64],
        kind: CleanupKindRound23,
        recorded_at: Instant,
        attempts: u32,
    ) {
        let mut map = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = self.cleanup_entry_round25(&mut map, node_id);
        entry.merge_at(affected.iter().copied(), kind, recorded_at);
        entry.generation = self.next_generation_round26();
        entry.attempts = entry.attempts.max(attempts.saturating_add(1));
        let next = Instant::now() + cleanup_backoff_round24(node_id, entry.attempts);
        if next > entry.next_attempt {
            entry.next_attempt = next;
        }
    }
    /// Round-24 B24-P2-3 (`round24_retry_success_consumes`) +
    /// round-25 B25-P2-2 (`round25_retry_obligation_identity`):
    /// a successful bounded HTTP retry consumes the recorded
    /// obligation it discharged -- identified by GENERATION,
    /// not just (node, kind, users). If the drain already
    /// consumed that obligation and a new one (e.g. an admin
    /// unbind's empty-users ClearNeeded) was recorded during
    /// the retry window, the generations differ and this is a
    /// no-op: the old retry's Done(empty) freshness-skip must
    /// not silently consume the new obligation (rows would
    /// leak to TTL). Users recorded after the retry captured
    /// its set stay obligated.
    pub fn consume_cleanup_succeeded_round25(
        &self,
        node_id: i64,
        kind: CleanupKindRound23,
        succeeded_users: &[i64],
        generation: u64,
    ) {
        let mut map = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let remove = match map.get_mut(&node_id) {
            Some(entry) if entry.kind == kind && entry.generation == generation => {
                entry.users.retain(|u| !succeeded_users.contains(u));
                entry.users.is_empty()
            }
            _ => false,
        };
        if remove {
            map.remove(&node_id);
        }
    }
    /// Round-24 B24-P2-3: per-(node,kind) retry dedupe.
    pub fn try_acquire_retry_round24(&self, node_id: i64, clear: bool) -> bool {
        self.retry_inflight_round24
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((node_id, clear))
    }
    pub fn release_retry_round24(&self, node_id: i64, clear: bool) {
        self.retry_inflight_round24
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(node_id, clear));
    }
    pub fn mark_device_report_round23(&self, node_id: i64) {
        self.mark_device_report_at_round28(node_id, Instant::now());
    }
    /// Round-28 B28-P2-3 (`round28_report_receive_order`):
    /// monotonic landing watermark stamped with the report
    /// RECEIPT instant (or clear obligation birth), never
    /// regressing. A stale report whose receipt predates
    /// the watermark is dropped instead of resurrecting
    /// rows a newer snapshot/clear already removed.
    pub fn mark_device_report_at_round28(&self, node_id: i64, at: Instant) {
        self.last_device_report_round23
            .entry(node_id)
            .and_modify(|cur| {
                if at > *cur {
                    *cur = at;
                }
            })
            .or_insert(at);
    }
    /// Round-29 B29-P1-1: unconditional end is TEST-ONLY.
    /// Production ends markers only via the RAII guard
    /// (generation-checked), expiry, or prune -- an
    /// unconditional remove by node id could end a newer
    /// discharge's marker.
    #[cfg(test)]
    pub fn end_inflight_prepare_round28(&self, node_id: i64) {
        self.inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node_id);
    }
    /// Insert an in-flight marker into an already-locked
    /// map and return its RAII guard (round-29).
    fn insert_inflight_round29(
        &self,
        inflight: &mut HashMap<i64, InflightPrepareRound29>,
        node_id: i64,
        conn_id: u64,
        birth: Instant,
    ) -> InflightPrepareGuardRound29 {
        let generation = self.next_generation_round26();
        inflight.insert(
            node_id,
            InflightPrepareRound29 {
                birth,
                started_at: Instant::now(),
                generation,
                conn_id,
            },
        );
        InflightPrepareGuardRound29 {
            map: Arc::clone(&self.inflight_prepare_round28),
            node_id,
            generation,
        }
    }
    pub fn device_reported_after_round23(&self, node_id: i64, since: Instant) -> bool {
        self.last_device_report_round23
            .get(&node_id)
            .is_some_and(|at| *at > since)
    }

    /// Round-20 B20-P2-1: pending added-prepare obligations
    /// for one connection (peek; consume via
    /// `take_pending_prepare_round20` per node so a prepare
    /// failure can re-record). Round-24: kind rides along.
    /// Round-25 B25-P2-4 (`round25_prepare_backoff`): only DUE
    /// entries are listed -- a failed prepare in backoff is
    /// not retried by every tick/resync segment.
    pub fn pending_prepare_for_conn_round20(
        &self,
        conn_id: u64,
    ) -> Vec<(i64, Vec<i64>, CleanupKindRound23)> {
        let now = Instant::now();
        let map = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(i64, Vec<i64>, CleanupKindRound23)> = map
            .iter()
            .filter(|(_, e)| e.conn_id == conn_id && e.next_attempt <= now)
            .map(|(nid, e)| {
                let mut users: Vec<i64> = e.users.iter().copied().collect();
                users.sort_unstable();
                (*nid, users, e.kind)
            })
            .collect();
        out.sort_unstable_by_key(|(nid, _, _)| *nid);
        out
    }

    /// Round-20 B20-P2-1: consume one prepare obligation if
    /// it belongs to `conn_id`, returning (users, kind,
    /// recorded_at, attempts). Round-25: birth + attempts ride
    /// along so the prepare road can freshness-guard its clear
    /// and re-record failures with the SAME birth + next
    /// backoff step instead of resetting both to `now`/0.
    pub fn take_pending_prepare_round20(
        &self,
        node_id: i64,
        conn_id: u64,
    ) -> Option<(
        Vec<i64>,
        CleanupKindRound23,
        Instant,
        u32,
        InflightPrepareGuardRound29,
    )> {
        let mut map = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Round-26 B26-P2-3 (`round26_prepare_backoff_all_roads`):
        // direct roads take through here too -- a prepare in
        // backoff is NOT taken (the caller must defer its
        // full-sync; see `prepare_not_due_round26`).
        // Round-28 B28-P2-2: direct take joins the
        // in-flight gate like the three-state take.
        // Round-29 B29-P1-1: expiry-aware live check +
        // RAII guard return (this direct road used to
        // insert a marker with no end contract at all).
        let mut inflight = self
            .inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if inflight_live_birth_round29(&mut inflight, node_id, Instant::now()).is_some() {
            return None;
        }
        // Round-30 B30-P2-3 (`round30_expired_inflight_birth`):
        // direct take inherits the expired tombstone birth
        // as a floor instead of forging a fresher baseline.
        let expired_birth = inflight_expired_birth_round30(&inflight, node_id, Instant::now());
        if map
            .get(&node_id)
            .is_some_and(|e| e.conn_id == conn_id && e.next_attempt <= Instant::now())
        {
            let mut entry = map.remove(&node_id)?;
            if let Some(b) = expired_birth {
                // Clear baseline = earliest clear birth; a
                // ResyncOnly entry's birth never baselines it.
                if entry.kind != CleanupKindRound23::ClearNeeded || b < entry.recorded_at {
                    entry.recorded_at = b;
                }
                entry.kind = CleanupKindRound23::ClearNeeded;
            }
            let guard =
                self.insert_inflight_round29(&mut inflight, node_id, conn_id, entry.recorded_at);
            let mut users: Vec<i64> = entry.users.into_iter().collect();
            users.sort_unstable();
            Some((users, entry.kind, entry.recorded_at, entry.attempts, guard))
        } else {
            None
        }
    }

    /// Round-26 B26-P2-3: is there a prepare obligation for
    /// this node still in backoff (any conn)? Full-sync roads
    /// must not open the gate while it is pending: the node
    /// would start reporting, freshness would then block the
    /// prepare clear, and the previous incarnation's rows
    /// would leak to TTL.
    /// Round-27 B27-P2-2 (`round27_prepare_take_three_state`):
    /// the gate checks BOTH sets -- a ClearNeeded cleanup
    /// obligation in backoff (disconnect/admin unbind) blocks
    /// exactly like a prepare entry; reconnecting inside the
    /// backoff used to bypass it with birth=now.
    pub fn prepare_not_due_round26(&self, node_id: i64) -> bool {
        // Round-29 B29-P2-1 (`round29_gate_check_atomic`):
        // hold cleanup -> prepare -> inflight together
        // (same order as take) -- checking each set under
        // its own lock let a take slip between the checks
        // and the gate read as empty mid-discharge.
        let now = Instant::now();
        let cleanup = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prepare = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut inflight = self
            .inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if inflight_live_birth_round29(&mut inflight, node_id, now).is_some() {
            return true;
        }
        if prepare.get(&node_id).is_some_and(|e| e.next_attempt > now) {
            return true;
        }
        cleanup
            .get(&node_id)
            .is_some_and(|e| e.kind == CleanupKindRound23::ClearNeeded && e.next_attempt > now)
    }

    /// Round-27 B27-P2-2: does any gate obligation exist for
    /// this node (prepare entry any conn, or ClearNeeded
    /// cleanup entry)? Resync roads must discharge/defer it
    /// before full-sync instead of only looking at their own
    /// conn's prepare list (other-conn entries orphaned).
    pub fn has_prepare_gate_obligation_round27(&self, node_id: i64) -> bool {
        // Round-29 B29-P2-1 (`round29_gate_check_atomic`):
        // three locks held together, take's lock order.
        let cleanup = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prepare = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut inflight = self
            .inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if inflight_live_birth_round29(&mut inflight, node_id, Instant::now()).is_some() {
            return true;
        }
        if prepare.contains_key(&node_id) {
            return true;
        }
        cleanup
            .get(&node_id)
            .is_some_and(|e| e.kind == CleanupKindRound23::ClearNeeded)
    }

    /// Round-27 B27-P2-1/2 (`round27_prepare_gate_outcome` +
    /// `round27_prepare_take_three_state`): three-state take
    /// merging BOTH obligation sets. Due entries are taken
    /// (prepare adopted by the current owner even if recorded
    /// under a previous conn; due cleanup merged in); any
    /// not-due ClearNeeded/prepare entry, or a due prepare
    /// entry this caller does not own the node for, is
    /// Blocked and left recorded. A due ResyncOnly cleanup
    /// entry merges its users; a not-due one stays for drain
    /// (rows already deleted, gate may open).
    pub fn take_pending_prepare_round27(&self, node_id: i64, conn_id: u64) -> PrepareTakeRound27 {
        let now = Instant::now();
        // Lock order cleanup -> prepare (refresh road order).
        let mut cleanup = self
            .pending_cleanup_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut prepare = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut inflight = self
            .inflight_prepare_round28
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Round-28 B28-P2-2: another road is already
        // discharging this node's obligation; Blocked
        // instead of forging birth=now and clearing twice.
        if let Some(birth) = inflight_live_birth_round29(&mut inflight, node_id, now) {
            return PrepareTakeRound27::Blocked {
                owner_conn_id: None,
                recorded_at: birth,
                next_attempt: now + Duration::from_secs(1),
            };
        }
        if let Some(e) = prepare.get(&node_id) {
            if e.next_attempt > now {
                return PrepareTakeRound27::Blocked {
                    owner_conn_id: Some(e.conn_id),
                    recorded_at: e.recorded_at,
                    next_attempt: e.next_attempt,
                };
            }
            if e.conn_id != conn_id && !self.node_owned_by(node_id, conn_id) {
                return PrepareTakeRound27::Blocked {
                    owner_conn_id: Some(e.conn_id),
                    recorded_at: e.recorded_at,
                    next_attempt: e.next_attempt,
                };
            }
        }
        if let Some(e) = cleanup.get(&node_id)
            && e.kind == CleanupKindRound23::ClearNeeded
            && e.next_attempt > now
        {
            return PrepareTakeRound27::Blocked {
                owner_conn_id: None,
                recorded_at: e.recorded_at,
                next_attempt: e.next_attempt,
            };
        }
        let prep = prepare.remove(&node_id);
        // Round-28 B28-P2-2 (`round28_resync_only_birth`):
        // a not-due ResyncOnly cleanup entry merges too --
        // ignoring it forged birth=now and the direct clear
        // deleted HTTP rows reported after its true birth.
        // The freshness guard makes the merged clear safe.
        let clean = match cleanup.get(&node_id) {
            Some(e) if e.next_attempt <= now || e.kind == CleanupKindRound23::ResyncOnly => {
                cleanup.remove(&node_id)
            }
            _ => None,
        };
        // Round-30 B30-P2-3 (`round30_expired_inflight_birth`):
        // an expired in-flight tombstone is itself a
        // ClearNeeded obligation with its ORIGINAL birth;
        // the secondary take inherits it (freshness then
        // skips rows reported after the gate opened)
        // instead of forging birth=now and deleting them.
        let expired_birth = inflight_expired_birth_round30(&inflight, node_id, now);
        if prep.is_none() && clean.is_none() && expired_birth.is_none() {
            // Direct prepare born now is still in-flight
            // gated until the caller's guard drops.
            let guard = self.insert_inflight_round29(&mut inflight, node_id, conn_id, now);
            return PrepareTakeRound27::None { guard };
        }
        let mut users: HashSet<i64> = HashSet::new();
        let mut kind = CleanupKindRound23::ResyncOnly;
        let mut recorded_at = now;
        let mut attempts = 0u32;
        // Round-30 B30-P2-1 (`round30_clear_upgrade_birth`):
        // when the merged kind is ClearNeeded, the baseline
        // is the earliest CLEAR event birth -- a ResyncOnly
        // entry's older count-sync birth must not become
        // the clear baseline (receipt watermark poison).
        let mut clear_birth: Option<Instant> = None;
        let mut first = true;
        if let Some(e) = prep {
            users.extend(e.users);
            if e.kind == CleanupKindRound23::ClearNeeded {
                kind = CleanupKindRound23::ClearNeeded;
                clear_birth = Some(e.recorded_at);
            }
            recorded_at = e.recorded_at;
            attempts = attempts.max(e.attempts);
            first = false;
        }
        if let Some(e) = clean {
            users.extend(e.users);
            if e.kind == CleanupKindRound23::ClearNeeded {
                kind = CleanupKindRound23::ClearNeeded;
                clear_birth = Some(match clear_birth {
                    Some(b) if b < e.recorded_at => b,
                    _ => e.recorded_at,
                });
            }
            if first || e.recorded_at < recorded_at {
                recorded_at = e.recorded_at;
            }
            attempts = attempts.max(e.attempts);
        }
        if let Some(b) = expired_birth {
            kind = CleanupKindRound23::ClearNeeded;
            clear_birth = Some(match clear_birth {
                Some(cb) if cb < b => cb,
                _ => b,
            });
        }
        if let Some(cb) = clear_birth {
            recorded_at = cb;
        }
        let mut users: Vec<i64> = users.into_iter().collect();
        users.sort_unstable();
        let guard = self.insert_inflight_round29(&mut inflight, node_id, conn_id, recorded_at);
        PrepareTakeRound27::Taken {
            users,
            kind,
            recorded_at,
            attempts,
            guard,
        }
    }

    /// Round-20 B20-P2-2: re-record a prepare whose clear
    /// failed (next tick / resync retries before full-sync).
    /// Round-24 B24-P2-2: caller states the kind from the
    /// clear outcome (Partial=resync-only, Failed=
    /// clear-needed); the owner-guard fallback transfers
    /// THAT kind, never a guess.
    #[cfg(test)]
    pub fn record_pending_prepare_round24(
        &self,
        node_id: i64,
        conn_id: u64,
        affected: &[i64],
        kind: CleanupKindRound23,
    ) {
        self.record_pending_prepare_at_round25(node_id, conn_id, affected, kind, Instant::now(), 0);
    }
    /// Round-25 B25-P2-1/4 (`round25_birth_all_exits` +
    /// `round25_prepare_backoff`): re-record carrying the
    /// ORIGINAL birth and the failure count; the next attempt
    /// is backed off like cleanup obligations. The owner-guard
    /// fallback transfers kind AND birth to cleanup (it used
    /// to forge `now`, deleting HTTP rows reported during the
    /// prepare clear await).
    pub fn record_pending_prepare_at_round25(
        &self,
        node_id: i64,
        conn_id: u64,
        affected: &[i64],
        kind: CleanupKindRound23,
        recorded_at: Instant,
        attempts: u32,
    ) {
        let entry_owner = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node_id)
            .map(|e| e.conn_id);
        if entry_owner != Some(conn_id) && !self.node_owned_by(node_id, conn_id) {
            self.record_cleanup_transfer_round26(
                node_id,
                affected,
                kind,
                recorded_at,
                attempts,
                if attempts > 0 {
                    Instant::now() + cleanup_backoff_round24(node_id, attempts)
                } else {
                    Instant::now()
                },
            );
            return;
        }
        let mut map = self
            .pending_prepare_round20
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.get(&node_id).map(|e| e.conn_id) != Some(conn_id)
            && !self.node_owned_by(node_id, conn_id)
        {
            drop(map);
            self.record_cleanup_transfer_round26(
                node_id,
                affected,
                kind,
                recorded_at,
                attempts,
                if attempts > 0 {
                    Instant::now() + cleanup_backoff_round24(node_id, attempts)
                } else {
                    Instant::now()
                },
            );
            return;
        }
        let entry = map
            .entry(node_id)
            .or_insert_with(|| PendingPrepareEntryRound24 {
                conn_id,
                users: HashSet::new(),
                kind,
                recorded_at,
                attempts: 0,
                next_attempt: Instant::now(),
            });
        entry.conn_id = conn_id;
        entry.users.extend(affected.iter().copied());
        entry
            .kind
            .merge_birth(&mut entry.recorded_at, kind, recorded_at);
        if attempts > 0 {
            entry.attempts = entry.attempts.max(attempts);
            let next = Instant::now() + cleanup_backoff_round24(node_id, entry.attempts);
            if next > entry.next_attempt {
                entry.next_attempt = next;
            }
        }
    }
    /// Compat wrapper: unknown-outcome callers/tests default
    /// to clear-needed (the pre-round-24 guess, now explicit
    /// at this single point only).
    #[cfg(test)]
    pub fn record_pending_prepare_round20(&self, node_id: i64, conn_id: u64, affected: &[i64]) {
        self.record_pending_prepare_round24(
            node_id,
            conn_id,
            affected,
            CleanupKindRound23::ClearNeeded,
        );
    }

    pub fn is_node_online(&self, node_id: i64) -> bool {
        self.nodes.get(&node_id).is_some_and(|h| !h.tx.is_closed())
    }

    pub fn connected_node_ids(&self) -> Vec<i64> {
        // R6 E-M12: a handle whose channel is closed is not
        // connected, whatever the map still holds.
        self.nodes
            .iter()
            .filter(|r| !r.value().tx.is_closed())
            .map(|r| *r.key())
            .collect()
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
        self.send_to_node_tracked(node_id, event, data).is_some()
    }

    /// Like `send_to_node`, but on success returns the connection's
    /// pending-byte counter (when it has one). R6 B-M2: the outbox
    /// drain waits for that counter to drain to zero — the writer
    /// task only releases bytes AFTER `ws_sink.send()` completes —
    /// before marking a row delivered, so "delivered" means written
    /// to the socket, not merely queued in-process. Outer `None` =
    /// send failed; `Some(None)` = sent, no byte budget to confirm
    /// with (test handles).
    fn send_to_node_tracked(
        &self,
        node_id: i64,
        event: &str,
        data: Value,
    ) -> Option<Option<Arc<AtomicUsize>>> {
        // R3 P1-7: while a node is mid-initial-sync only the sync
        // frames themselves may pass; deltas are refused here so
        // the durable caller enqueues them to the outbox, from
        // where they drain after the snapshot (never before it).
        // T5: gate check + handle clone under the syncing lock, so
        // a concurrent register_syncing cannot slip a delta into a
        // fresh session ahead of its snapshot.
        let sync_guard = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        if sync_guard.contains_key(&node_id)
            && !matches!(event, "sync.config" | "sync.users" | "auth.success")
        {
            return None;
        }
        let h = self.nodes.get(&node_id)?;
        let (conn_id, is_mux, tx, pending_bytes) = (
            h.conn_id,
            h.machine_id.is_some(),
            h.tx.clone(),
            h.pending_bytes.clone(),
        );
        drop(h);
        // Round-13 B13-P2-1: keep the syncing guard across
        // format + reserve + try_send (same shape as
        // send_outbox_row_tracked). Dropping it after the gate
        // check let a preempted sync.devices frame land AFTER a
        // completed snapshot and overwrite the fresh device
        // table. try_send is non-blocking; eviction (mutation ->
        // syncing order) happens after the guard drops.
        let encoded = Self::format_node_frame(node_id, is_mux, event, data);
        let frame_len = encoded.len();

        if let Some(ref counter) = pending_bytes
            && !Self::try_reserve_pending_bytes(counter, frame_len)
        {
            drop(sync_guard);
            self.evict_connection(conn_id);
            return None;
        }

        match tx.try_send(encoded) {
            Ok(()) => Some(pending_bytes),
            Err(_) => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                drop(sync_guard);
                self.evict_connection(conn_id);
                None
            }
        }
    }

    /// Round-12 B12-P2-1: outbox-row send with the superseded +
    /// syncing re-check and the enqueue atomic under the syncing
    /// lock. The round-11 form read the two states under separate
    /// locks and dropped the gate lock before try_send, so a
    /// preempted drain thread could still enqueue an old-uuid
    /// removal AFTER a completed snapshot (ack watermark recorded,
    /// gate reopened) on the multi-threaded runtime. Holding the
    /// syncing lock across check+enqueue closes it: either the
    /// gate is still closed (drop + caller re-marks), or the gate
    /// already reopened -- which happens only after the ack
    /// watermark was recorded, so the superseded check under the
    /// same lock sees it and drops. try_send is non-blocking, so
    /// holding the lock is bounded; eviction (mutation -> syncing
    /// lock order) happens after the guard drops.
    fn send_outbox_row_tracked(
        &self,
        node_id: i64,
        event: &str,
        data: Value,
        row_id: i64,
    ) -> OutboxSend {
        let sync_guard = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        if self.outbox_row_superseded(node_id, row_id) {
            return OutboxSend::Superseded;
        }
        if sync_guard.contains_key(&node_id) {
            return OutboxSend::Syncing;
        }
        let Some(h) = self.nodes.get(&node_id) else {
            return OutboxSend::Failed;
        };
        let (conn_id, is_mux, tx, pending_bytes) = (
            h.conn_id,
            h.machine_id.is_some(),
            h.tx.clone(),
            h.pending_bytes.clone(),
        );
        drop(h);
        let encoded = Self::format_node_frame(node_id, is_mux, event, data);
        let frame_len = encoded.len();
        if let Some(ref counter) = pending_bytes
            && !Self::try_reserve_pending_bytes(counter, frame_len)
        {
            drop(sync_guard);
            self.evict_connection(conn_id);
            return OutboxSend::Failed;
        }
        match tx.try_send(encoded) {
            Ok(()) => OutboxSend::Sent(pending_bytes),
            Err(_) => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                drop(sync_guard);
                self.evict_connection(conn_id);
                OutboxSend::Failed
            }
        }
    }

    /// Backpressured async send used during initial full sync so multi-node machines stream
    /// `sync.config` / `sync.users` smoothly through the active writer task without dropping frames.
    #[allow(clippy::type_complexity)]
    fn gated_handle(
        &self,
        node_id: i64,
        event: &str,
        owner_conn: Option<u64>,
    ) -> Option<(u64, bool, mpsc::Sender<String>, Option<Arc<AtomicUsize>>)> {
        let sync_guard = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        // Round-9 B9-P1-1: full sync's trailing sync.devices is part
        // of the snapshot and must pass the gate for the OWNING conn
        // (round-8 added it to push_full_sync but not to this gate, so
        // any non-empty devices set dead-looped reconnects). A
        // non-owner / broadcast sync.devices stays gated.
        let owner_snapshot_frame = event == "sync.devices"
            && owner_conn.is_some_and(|c| sync_guard.get(&node_id) == Some(&c));
        if sync_guard.contains_key(&node_id)
            && !matches!(event, "sync.config" | "sync.users" | "auth.success")
            && !owner_snapshot_frame
        {
            return None;
        }
        let h = self.nodes.get(&node_id)?;
        // Round-5 U3: sync frames only ever go to the owning conn's
        // channel; a stale session cannot inject its snapshot into
        // the session that took over.
        if owner_conn.is_some_and(|c| c != h.conn_id) {
            return None;
        }
        Some((
            h.conn_id,
            h.machine_id.is_some(),
            h.tx.clone(),
            h.pending_bytes.clone(),
        ))
    }

    pub async fn send_to_node_async(&self, node_id: i64, event: &str, data: Value) -> bool {
        self.send_to_node_async_owned(node_id, None, event, data)
            .await
    }

    pub async fn send_to_node_async_owned(
        &self,
        node_id: i64,
        owner_conn: Option<u64>,
        event: &str,
        data: Value,
    ) -> bool {
        let Some((conn_id, is_mux, tx, pending_bytes)) =
            self.gated_handle(node_id, event, owner_conn)
        else {
            return false;
        };

        let encoded = Self::format_node_frame(node_id, is_mux, event, data);
        let frame_len = encoded.len();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);

        // Round-6 V2 (B6-M5): ownership is rechecked through the
        // whole wait, not just at gated_handle. If the node was
        // taken over while we waited for byte budget, the stale
        // frame must not enter the old channel and the old conn
        // must not be evicted for a node it no longer owns (that
        // used to take the whole machine session down with it).
        if let Some(ref counter) = pending_bytes {
            while !Self::try_reserve_pending_bytes(counter, frame_len) {
                if !self.node_owned_by(node_id, conn_id) {
                    return false;
                }
                if tx.is_closed() || tokio::time::Instant::now() >= deadline {
                    if self.node_owned_by(node_id, conn_id) {
                        self.evict_connection(conn_id);
                    }
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let mut frame = PendingFrame {
            counter: pending_bytes.as_deref(),
            len: frame_len,
        };
        if !self.node_owned_by(node_id, conn_id) {
            return false;
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Ok(permit)) =
            tokio::time::timeout(remaining.max(Duration::from_millis(10)), tx.reserve()).await
        else {
            if self.node_owned_by(node_id, conn_id) {
                self.evict_connection(conn_id);
            }
            return false;
        };
        // Keep ownership stable from the final check through the synchronous send.
        let Some(owner) = self.nodes.get(&node_id) else {
            return false;
        };
        if owner.conn_id != conn_id || !owner.tx.same_channel(&tx) || tx.is_closed() {
            return false;
        }
        permit.send(encoded);
        frame.counter = None; // The writer now releases these bytes after the socket write.
        true
    }

    /// Delivers `event` directly to a locally connected node, or persists it into PostgreSQL
    /// `v2_ws_node_outbox` + `NOTIFY` when the node may be connected to another API replica.
    pub async fn send_or_enqueue_node_event(&self, node_id: i64, event: &str, data: Value) -> bool {
        // T5/P1-5 (E4-M3): user deltas always go through the outbox
        // when a DB is attached, so direct sends can never overtake
        // queued older deltas (sync window / cross-replica). The
        // NOTIFY listener drains in row-id order; syncing/resync
        // nodes are skipped by drain until their snapshot lands.
        let delta_ordered = event == "sync.user.delta" && self.outbox_db.is_some();
        if !delta_ordered && self.send_to_node(node_id, event, data.clone()) {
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
    /// connected to THIS process.
    ///
    /// Semantics (R6 B-M1/B-M2/E-M10/E-M11, R3 P1-7/E3-M4):
    /// - the expired-row scan runs on EVERY drain; only its log line
    ///   is throttled;
    /// - nodes mid-initial-sync (`syncing`) are skipped: their queued
    ///   deltas are superseded by the in-flight snapshot. Nodes
    ///   flagged `needs_resync` (snapshot not yet started) still
    ///   receive `remove` deltas immediately (round-10 B10-P2-1
    ///   delta-first: reset/destroy enqueues removal then marks
    ///   resync, and the old skip-all rule meant the removal only
    ///   ever arrived via the <=30s tick snapshot); other events
    ///   for marked nodes wait for the snapshot, which reconciles
    ///   anything the early removal touched;
    /// - rows are CLAIMED with one atomic UPDATE (delivered_at set,
    ///   SKIP LOCKED) and the transaction ends immediately — the
    ///   old shape held the transaction, a pool connection, and the
    ///   row locks for up to 10s while waiting for socket writes
    ///   (E3-M4). Claim-before-confirm is safe because every loss
    ///   path has a full-sync supersede behind it: writer timeout
    ///   flags `needs_resync`, and a process crash drops the
    ///   session so the node reconnects into a full sync. A commit
    ///   failure after a confirmed write can still redeliver once —
    ///   delta frames are idempotent, exactly-once is not claimed.
    pub async fn drain_outbox_for_connected_nodes(&self) -> usize {
        let Some(ref db) = self.outbox_db else {
            return 0;
        };
        let connected_ids = self.connected_node_ids();
        if connected_ids.is_empty() {
            return 0;
        }

        // Expired (>5min) undelivered events are never delivered as
        // deltas; flag their nodes for full sync on every drain.
        const EXPIRED_OUTBOX_LOG_INTERVAL_SECS: u64 = 600;
        let now_secs = Utc::now().timestamp().max(0) as u64;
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
        .fetch_all(db)
        .await
        {
            Ok(expired) if !expired.is_empty() => {
                for (node_id, _, _) in &expired {
                    // Round-8 B8-P2-6: a node mid-full-sync (or
                    // already marked) must not get its resync seq
                    // refreshed by every drain -- that forced one
                    // extra full sync after every expired event.
                    if !self.node_is_syncing(*node_id) && !self.node_needs_resync(*node_id) {
                        self.mark_node_needs_resync(*node_id);
                    }
                }
                if now_secs - self.last_expired_outbox_log_secs.load(Ordering::Relaxed)
                    >= EXPIRED_OUTBOX_LOG_INTERVAL_SECS
                {
                    let total: i64 = expired.iter().map(|row| row.2).sum();
                    let detail: Vec<String> = expired
                        .iter()
                        .map(|(node_id, event, count)| format!("node {node_id}: {event} x{count}"))
                        .collect();
                    tracing::error!(
                        total,
                        expired = detail.join("; "),
                        "WS outbox events expired undelivered (>5min) for connected nodes; full sync scheduled"
                    );
                    self.last_expired_outbox_log_secs
                        .store(now_secs, Ordering::Relaxed);
                }
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, detail = ?err, "Failed to count expired WS outbox rows");
            }
        }

        // T5 + round-5 U3: fair claim (per-node cap via
        // row_number), bounded batches, stale-remove filtering.
        // Deliverable set is recomputed EVERY batch: a node that
        // entered syncing/resync mid-drain must stop being claimed.
        let mut total_delivered = 0usize;
        for _batch in 0..5 {
            // Round-10 B10-P2-1: clean nodes take every event;
            // resync-marked (not syncing) nodes take remove deltas
            // only, so a reset/destroy removal lands immediately
            // instead of being superseded by the tick snapshot.
            let connected = self.connected_node_ids();
            let clean_ids: Vec<i64> = connected
                .iter()
                .copied()
                .filter(|nid| !self.node_needs_resync(*nid) && !self.node_is_syncing(*nid))
                .collect();
            let remove_only_ids: Vec<i64> = connected
                .iter()
                .copied()
                .filter(|nid| self.node_needs_resync(*nid) && !self.node_is_syncing(*nid))
                .collect();
            if clean_ids.is_empty() && remove_only_ids.is_empty() {
                break;
            }
            type OutboxRow = (
                i64,
                i64,
                String,
                sqlx::types::Json<Value>,
                chrono::DateTime<Utc>,
            );
            let rows: Vec<OutboxRow> = match sqlx::query_as(
                r#"
                    WITH ranked AS (
                        SELECT id FROM (
                            SELECT id, ROW_NUMBER() OVER (PARTITION BY node_id ORDER BY id) AS rn
                            FROM v2_ws_node_outbox
                            WHERE delivered_at IS NULL
                              AND created_at > NOW() - INTERVAL '5 minutes'
                              AND (node_id = ANY($1)
                                   OR (node_id = ANY($2)
                                       AND event = 'sync.user.delta'
                                       AND payload ->> 'action' = 'remove'))
                        ) r WHERE rn <= 20
                        ORDER BY id ASC
                        LIMIT 200
                    ), claimed AS (
                        -- Lock in a separate query level: PostgreSQL
                        -- rejects FOR UPDATE alongside window
                        -- functions (round-4 staging: every drain
                        -- failed with 0A000, deltas never delivered).
                        SELECT id FROM v2_ws_node_outbox
                        WHERE id IN (SELECT id FROM ranked)
                          AND delivered_at IS NULL
                        FOR UPDATE SKIP LOCKED
                    )
                    UPDATE v2_ws_node_outbox o
                    SET delivered_at = NOW()
                    WHERE o.id IN (SELECT id FROM claimed)
                    RETURNING o.id, o.node_id, o.event, o.payload, o.created_at
                    "#,
            )
            .bind(&clean_ids)
            .bind(&remove_only_ids)
            .fetch_all(db)
            .await
            {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(error = %err, detail = ?err, "Failed to claim WS outbox rows");
                    return total_delivered;
                }
            };
            if rows.is_empty() {
                break;
            }
            let batch_len = rows.len();
            let mut rows = rows;
            rows.sort_by_key(|r| r.0);
            let mut delivered: Vec<(i64, i64, Option<Arc<AtomicUsize>>, usize)> = Vec::new();
            let mut bumped_users_epoch = false;
            for (id, node_id, event, payload, _created_at) in rows {
                // B7-P1-2: claimed before a full-sync snapshot,
                // would send after it -- superseded, drop.
                if self.outbox_row_superseded(node_id, id) {
                    total_delivered += 1;
                    continue;
                }
                let mut payload = payload.0;
                // Round-5 U3 stale remove: drop users who are
                // CURRENTLY available on this node, using the exact
                // fetch_available_users predicate (group included,
                // transfer_enable > 0). Current state is the truth:
                // a renewed/re-grouped user must not be kicked by an
                // old remove, and a no-quota user must not be kept
                // by a traffic-report updated_at bump. Query failure
                // or malformed ids: do not send the remove at all
                // (row stays claimed; resync snapshot supersedes).
                if event == "sync.user.delta"
                    && payload.get("action").and_then(Value::as_str) == Some("remove")
                {
                    let users = payload
                        .get("users")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let ids: Vec<i64> = users
                        .iter()
                        .filter_map(|u| u.get("id").and_then(Value::as_i64))
                        .collect();
                    if ids.len() != users.len() {
                        tracing::warn!(
                            node_id,
                            "remove delta with malformed user ids; holding for resync"
                        );
                        self.mark_node_needs_resync(node_id);
                        continue;
                    }
                    if !ids.is_empty() {
                        let fresh: Result<Vec<(i64, String)>, _> = sqlx::query_as(
                            "SELECT u.id, u.uuid::text FROM v2_user u \
                             WHERE u.id = ANY($1) \
                               AND u.banned = FALSE \
                               AND u.transfer_enable > 0 \
                               AND (u.u::numeric + u.d::numeric) < u.transfer_enable::numeric \
                               AND (u.expired_at IS NULL OR u.expired_at >= NOW()) \
                               AND EXISTS (SELECT 1 FROM v2_server s \
                                           WHERE s.id = $2 \
                                             AND (s.group_ids @> jsonb_build_array(u.group_id) \
                                                  OR s.group_ids @> jsonb_build_array(u.group_id::text)))",
                        )
                        .bind(&ids)
                        .bind(node_id)
                        .fetch_all(db)
                        .await;
                        match fresh {
                            Ok(fresh) if !fresh.is_empty() => {
                                // Round-9 B9-P1-2: a remove is stale
                                // only when the user is currently
                                // available UNDER THE SAME uuid. After
                                // a secret reset the id is available
                                // under a NEW uuid and the old-uuid
                                // removal must reach the node.
                                let kept: Vec<Value> = users
                                    .into_iter()
                                    .filter(|u| {
                                        let uid = u.get("id").and_then(Value::as_i64);
                                        let payload_uuid = u.get("uuid").and_then(Value::as_str);
                                        !uid.is_some_and(|uid| {
                                            fresh.iter().any(|(fid, fuuid)| {
                                                *fid == uid
                                                    && payload_uuid.is_none_or(|p| {
                                                        p.eq_ignore_ascii_case(fuuid)
                                                    })
                                            })
                                        })
                                    })
                                    .collect();
                                if kept.is_empty() {
                                    total_delivered += 1;
                                    continue;
                                }
                                if let Value::Object(ref mut map) = payload {
                                    map.insert("users".to_string(), Value::Array(kept));
                                }
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(node_id, error = %err, "stale-remove check failed; holding remove for resync");
                                self.mark_node_needs_resync(node_id);
                                continue;
                            }
                        }
                    }
                }
                // Round-11 B11-P2-1 + round-12 B12-P2-1: the
                // superseded/syncing re-check and the enqueue are
                // atomic under the syncing lock inside
                // send_outbox_row_tracked. Superseded -> drop
                // (snapshot is truth). Syncing -> drop + re-mark
                // (mark seq passes the snapshot's, so its ack
                // cannot clear it; the next snapshot reconciles
                // the old uuid away).
                let pending_before = self
                    .nodes
                    .get(&node_id)
                    .and_then(|h| h.pending_bytes.clone())
                    .map(|c| c.load(Ordering::Acquire))
                    .unwrap_or(0);
                match self.send_outbox_row_tracked(node_id, &event, payload, id) {
                    OutboxSend::Superseded => {
                        total_delivered += 1;
                        continue;
                    }
                    OutboxSend::Syncing => {
                        self.mark_node_needs_resync(node_id);
                        continue;
                    }
                    OutboxSend::Sent(pending) => {
                        if event == "sync.user.delta" && !bumped_users_epoch {
                            self.bump_users_cache_epoch();
                            bumped_users_epoch = true;
                        }
                        delivered.push((id, node_id, pending, pending_before));
                    }
                    OutboxSend::Failed => {
                        // Round-5 U3: do NOT unclaim. An unclaimed old
                        // row could drain after a newer snapshot/delta,
                        // breaking row-id order. The row stays claimed
                        // (superseded) and the owner is flagged for a
                        // full sync, whose snapshot reflects the state
                        // this delta carried; reconnect does the same.
                        tracing::warn!(node_id, row_id = id, event = %event, "WS outbox send failed; row superseded by resync");
                        self.mark_node_needs_resync(node_id);
                    }
                }
            }
            if !delivered.is_empty() {
                // Round-8 B8-P2-7: the pending-byte waterline also
                // counts LATER frames queued on the same connection
                // (sync.devices/ping/new deltas), so under load the
                // counter can stay above target long after OUR
                // frames were written -- the old fixed 10s deadline
                // then false-flagged resync, whose full sync queued
                // yet more frames. Only flag when the counter makes
                // NO progress for 3s (writer genuinely stuck).
                // Round-9 B9-P2-5: progress may extend the wait
                // only up to an absolute cap -- a slow-but-moving
                // writer otherwise held the single drain listener
                // (and every newer delta) indefinitely. Count each
                // connection counter once in the progress total.
                let absolute_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                let unique_total =
                    |delivered: &Vec<(i64, i64, Option<Arc<AtomicUsize>>, usize)>| {
                        let mut seen: Vec<*const AtomicUsize> = Vec::new();
                        let mut sum = 0usize;
                        for (_, _, c, _) in delivered {
                            if let Some(c) = c
                                && !seen.contains(&Arc::as_ptr(c))
                            {
                                seen.push(Arc::as_ptr(c));
                                sum += c.load(Ordering::Acquire);
                            }
                        }
                        sum
                    };
                let mut deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let mut last_total: usize = unique_total(&delivered);
                let mut last_progress = tokio::time::Instant::now();
                loop {
                    let pending_left = delivered.iter().any(|(_, _, counter, target)| {
                        counter
                            .as_ref()
                            .is_some_and(|c| c.load(Ordering::Acquire) > *target)
                    });
                    if !pending_left {
                        break;
                    }
                    let total: usize = unique_total(&delivered);
                    if total < last_total {
                        last_total = total;
                        last_progress = tokio::time::Instant::now();
                        deadline = (tokio::time::Instant::now() + Duration::from_secs(10))
                            .min(absolute_deadline);
                    }
                    if (tokio::time::Instant::now() >= deadline
                        && last_progress.elapsed() >= Duration::from_secs(3))
                        || tokio::time::Instant::now() >= absolute_deadline
                    {
                        tracing::warn!(
                            rows = delivered.len(),
                            "WS outbox frames not confirmed written within 10s; flagging nodes for full sync"
                        );
                        for (_, node_id, _, _) in &delivered {
                            self.mark_node_needs_resync(*node_id);
                        }
                        return total_delivered;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                total_delivered += delivered.len();
            }
            if batch_len < 200 {
                break;
            }
        }
        total_delivered
    }

    /// Spawns a background PostgreSQL `LISTEN/NOTIFY` + 5s fallback poll task that forwards
    /// cross-instance `v2_ws_node_outbox` frames to nodes connected on this API replica.
    pub fn spawn_pg_outbox_listener(&self) {
        let Some(db) = self.outbox_db.clone() else {
            return;
        };
        let registry = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = db.close_event() => {}
                _ = registry.listen_for_outbox(&db) => {}
            }
        });
    }

    async fn listen_for_outbox(&self, db: &PgPool) {
        loop {
            if let Err(err) = self.listen_once(db).await {
                tracing::warn!(error = %err, detail = ?err, "PG WS outbox listener failed; reconnecting");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn listen_once(&self, db: &PgPool) -> Result<(), sqlx::Error> {
        let mut listener = sqlx::postgres::PgListener::connect_with(db).await?;
        listener.listen(WS_OUTBOX_CHANNEL).await?;
        let mut fallback = tokio::time::interval(Duration::from_secs(5));
        fallback.tick().await;
        loop {
            let should_drain = tokio::select! {
                notif = listener.recv() => notif?.payload().trim().parse::<i64>()
                    .map(|nid| self.is_node_online(nid)).unwrap_or(true),
                _ = fallback.tick() => self.node_count() > 0,
            };
            if should_drain {
                self.drain_outbox_for_connected_nodes().await;
            }
        }
    }

    /// Round-14 B14-P2-1: was a sync.nodes brief for this
    /// machine dropped by the syncing gate and not yet re-sent?
    pub fn machine_brief_pending_round14(&self, machine_id: i64) -> bool {
        self.brief_state_round15
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&machine_id)
            .is_some_and(|g| g.pending_gen.is_some())
    }

    /// B15-P2-1 (`round15_brief_generation`): claim the next
    /// brief generation BEFORE snapshotting the DB node set.
    pub fn begin_machine_brief_round15(&self, machine_id: i64) -> u64 {
        let mut map = self
            .brief_state_round15
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(machine_id).or_default();
        entry.desired = entry.desired.saturating_add(1);
        entry.desired
    }

    /// Round-17 B17-P2-1 (`round17_observed_watermark`): a
    /// fresh snapshot was observed under `generation` but not
    /// applied as a refresh (set unchanged on the 30s tick, or
    /// briefed from the pending tick). Advance the observed
    /// watermark so an older in-flight refresh cannot land
    /// after it and roll the binding back.
    pub fn observe_machine_snapshot_round17(&self, machine_id: i64, generation: u64) {
        let mut map = self
            .brief_state_round15
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(machine_id).or_default();
        entry.last_observed_refresh_gen = entry.last_observed_refresh_gen.max(generation);
    }

    /// Round-17 B17-P2-1: listing the fresh set failed under
    /// `generation` (a change happened but could not be read).
    /// Advance the watermark (older snapshots are known-stale)
    /// and mark the brief pending so the tick re-reads and
    /// re-sends a fresh set; the registry stays on the last
    /// applied set (fail-closed) until then.
    pub fn mark_machine_snapshot_failed_round17(&self, machine_id: i64, generation: u64) {
        let mut map = self
            .brief_state_round15
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(machine_id).or_default();
        entry.last_observed_refresh_gen = entry.last_observed_refresh_gen.max(generation);
        entry.pending_gen = Some(entry.pending_gen.map_or(generation, |p| p.max(generation)));
    }

    /// Send a sync.nodes brief snapshotted under `generation`.
    /// A stale generation (a newer brief already landed) is
    /// dropped and does not clear pending.
    pub fn send_machine_brief_round15(
        &self,
        machine_id: i64,
        data: Value,
        allow_syncing: &[i64],
        generation: u64,
    ) -> bool {
        self.send_to_machine_inner_round15(
            machine_id,
            "sync.nodes",
            data,
            allow_syncing,
            Some(generation),
        )
    }

    /// Sends a machine-scoped event frame (`sync.nodes`, etc.) directly to `machine_id`.
    pub fn send_to_machine(&self, machine_id: i64, event: &str, data: Value) -> bool {
        self.send_to_machine_allowing_syncing(machine_id, event, data, &[])
    }

    /// Like `send_to_machine`, but syncing nodes in `allow_syncing`
    /// (just newly bound by this very change) do not block the
    /// sync.nodes frame that announces them.
    pub fn send_to_machine_allowing_syncing(
        &self,
        machine_id: i64,
        event: &str,
        data: Value,
        allow_syncing: &[i64],
    ) -> bool {
        self.send_to_machine_inner_round15(machine_id, event, data, allow_syncing, None)
    }

    fn send_to_machine_inner_round15(
        &self,
        machine_id: i64,
        event: &str,
        data: Value,
        allow_syncing: &[i64],
        generation: Option<u64>,
    ) -> bool {
        // B15-P2-1: brief generation gate held across check+send
        // so two briefs cannot interleave out of generation
        // order. Lock order brief_state -> syncing (brief_state
        // is never taken while holding syncing elsewhere).
        let mut brief_guard = if event == "sync.nodes" {
            Some(
                self.brief_state_round15
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
            )
        } else {
            None
        };
        let generation = if event == "sync.nodes" {
            let map = brief_guard.as_mut().expect("brief guard");
            let entry = map.entry(machine_id).or_default();
            let generation_no = generation.unwrap_or_else(|| {
                entry.desired = entry.desired.saturating_add(1);
                entry.desired
            });
            if generation_no < entry.last_sent {
                // Stale snapshot: a newer brief already landed.
                // Drop without clearing newer pending.
                return false;
            }
            Some(generation_no)
        } else {
            None
        };
        // Round-5 U3 + Round-13: syncing lock first, check +
        // handle clone + try_send inside it; eviction after drop.
        let sync_guard = self.syncing.lock().unwrap_or_else(|e| e.into_inner());
        let (conn_id, tx, pending_bytes) = match self.machines.get(&machine_id) {
            Some(h) => {
                if event == "sync.nodes"
                    && h.node_ids
                        .iter()
                        .any(|nid| !allow_syncing.contains(nid) && sync_guard.contains_key(nid))
                {
                    // Gate-dropped: pending at this generation;
                    // tick re-sends a fresh snapshot later.
                    if let (Some(map), Some(generation_no)) = (brief_guard.as_mut(), generation) {
                        let entry = map.entry(machine_id).or_default();
                        entry.pending_gen = Some(
                            entry
                                .pending_gen
                                .map_or(generation_no, |p| p.max(generation_no)),
                        );
                    }
                    return false;
                }
                (h.conn_id, h.tx.clone(), h.pending_bytes.clone())
            }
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
            if let (Some(map), Some(generation_no)) = (brief_guard.as_mut(), generation) {
                let entry = map.entry(machine_id).or_default();
                entry.pending_gen = Some(
                    entry
                        .pending_gen
                        .map_or(generation_no, |p| p.max(generation_no)),
                );
            }
            drop(sync_guard);
            drop(brief_guard);
            self.evict_connection(conn_id);
            return false;
        }
        match tx.try_send(encoded) {
            Ok(()) => {
                if let (Some(map), Some(generation_no)) = (brief_guard.as_mut(), generation) {
                    let entry = map.entry(machine_id).or_default();
                    entry.last_sent = entry.last_sent.max(generation_no);
                    if entry.pending_gen.is_some_and(|p| p <= generation_no) {
                        entry.pending_gen = None;
                    }
                }
                true
            }
            Err(_) => {
                if let Some(ref counter) = pending_bytes {
                    release_ws_pending_bytes(counter, frame_len);
                }
                if let (Some(map), Some(generation_no)) = (brief_guard.as_mut(), generation) {
                    let entry = map.entry(machine_id).or_default();
                    entry.pending_gen = Some(
                        entry
                            .pending_gen
                            .map_or(generation_no, |p| p.max(generation_no)),
                    );
                }
                drop(sync_guard);
                drop(brief_guard);
                self.evict_connection(conn_id);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outbox_listener_and_redis_reconciler_exit_on_pool_close() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let db = PgPool::connect(&url).await.unwrap();
        let registry = NodeRegistry::new().with_pg_outbox(db.clone());
        let weak = Arc::downgrade(&registry.nodes);
        registry.spawn_pg_outbox_listener();
        let task = tokio::spawn(crate::reconcile_redis(
            db.clone(),
            crate::redis_pool::RuntimeRedisCache::disabled(),
            false,
        ));
        drop(registry);
        tokio::time::timeout(Duration::from_secs(4), async {
            while db.size() == 0 || db.num_idle() == db.size() as usize {
                tokio::task::yield_now().await;
            }
            db.close().await;
            task.await.unwrap();
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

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
    async fn ws_cleanup_cancelled_send_returns_only_its_bytes() {
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel(1);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_with_budget(7, 1, tx, pending.clone());
        assert!(registry.send_to_node(7, "sync.config", json!({})));
        let first = pending.load(Ordering::Acquire);
        let mut send = Box::pin(registry.send_to_node_async(7, "sync.users", json!({})));
        assert!(futures_util::poll!(&mut send).is_pending());
        drop(send);
        assert_eq!(pending.load(Ordering::Acquire), first);
        assert_eq!(rx.try_recv().unwrap().len(), first);
        release_ws_pending_bytes(&pending, first);
        assert!(
            registry
                .send_to_node_async(7, "sync.users", json!({}))
                .await
        );
        release_ws_pending_bytes(&pending, rx.try_recv().unwrap().len());
        assert_eq!(pending.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn ws_cleanup_takeover_while_channel_full_drops_stale_frame() {
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel(1);
        tx.try_send(String::new()).unwrap();
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_machine_with_budget(9, vec![1, 2], 100, tx, pending.clone());
        let mut send =
            Box::pin(registry.send_to_node_async_owned(1, Some(100), "sync.users", json!({})));
        assert!(futures_util::poll!(&mut send).is_pending());
        let (replacement, mut new_rx) = mpsc::channel(1);
        registry.register_node(1, 200, replacement);
        rx.try_recv().unwrap();
        assert!(!send.await);
        assert!(rx.is_empty() && new_rx.try_recv().is_err());
        assert_eq!(pending.load(Ordering::Acquire), 0);
        assert!(registry.node_owned_by(2, 100));
        assert!(registry.node_owned_by(1, 200));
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

    #[tokio::test]
    async fn eviction_and_takeover_signal_socket_close() {
        // M27/L14: overflow eviction and registration takeover both
        // fire the old session's close signal.
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(1);
        let close1 = registry.register_node(31, 1, tx1);
        let waiter = tokio::spawn(async move { close1.notified().await });
        // Fill the 1-slot channel, next send evicts + signals.
        assert!(registry.send_to_node(31, "sync.test", json!({})));
        assert!(!registry.send_to_node(31, "sync.test", json!({})));
        assert!(!registry.is_node_online(31));
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("eviction must signal close")
            .unwrap();

        let (tx2, _rx2) = mpsc::channel::<String>(8);
        let close2 = registry.register_node(32, 2, tx2);
        let waiter2 = tokio::spawn(async move { close2.notified().await });
        let (tx3, _rx3) = mpsc::channel::<String>(8);
        let _close3 = registry.register_node(32, 3, tx3);
        tokio::time::timeout(Duration::from_secs(1), waiter2)
            .await
            .expect("takeover must signal old socket close")
            .unwrap();
        assert!(registry.is_node_online(32));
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

    #[test]
    fn r6_refresh_machine_only_binds_owned_and_unauth_cap() {
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(16);
        let (tx2, _rx2) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1, 2], 100, tx1);
        // Another live connection owns node 2.
        registry.register_node(2, 200, tx2);
        let (bound, _newly) = registry.refresh_machine_nodes(9, vec![1, 2, 3]);
        assert_eq!(bound, vec![1, 3]);

        // Unauth slot pool is bounded.
        let mut permits = Vec::new();
        for _ in 0..MAX_UNAUTH_WS_CONNECTIONS {
            permits.push(registry.try_acquire_unauth_ws_slot().expect("slot"));
        }
        assert!(registry.try_acquire_unauth_ws_slot().is_none());
        drop(permits.pop());
        assert!(registry.try_acquire_unauth_ws_slot().is_some());
    }

    #[test]
    fn r3_syncing_gate_holds_deltas_until_initial_sync() {
        // P1-7: deltas must not overtake auth+full sync; sync
        // frames themselves pass; clearing reopens the gate.
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_syncing(7, 1, tx, pending);
        assert!(!registry.send_to_node(7, "sync.user.delta", json!({})));
        assert!(!registry.send_to_node(7, "sync.devices", json!({})));
        assert!(registry.send_to_node(7, "sync.config", json!({})));
        assert!(registry.send_to_node(7, "sync.users", json!({})));
        assert!(registry.end_node_sync(7, 1));
        assert!(registry.send_to_node(7, "sync.user.delta", json!({})));
        let mut frames = Vec::new();
        while let Ok(f) = rx.try_recv() {
            frames.push(f);
        }
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert!(frames[2].contains("sync.user.delta"));
    }

    #[tokio::test]
    async fn round9_full_sync_nonempty_devices_passes_owner_gate() {
        // B9-P1-1 regression: initial sync = config + users +
        // NON-EMPTY sync.devices from the owning conn must all pass
        // while syncing; a non-owner sync.devices stays gated.
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_syncing(7, 1, tx, pending);
        assert!(
            registry
                .send_to_node_async_owned(7, Some(1), "sync.config", json!({}))
                .await
        );
        assert!(
            registry
                .send_to_node_async_owned(7, Some(1), "sync.users", json!({}))
                .await
        );
        assert!(
            registry
                .send_to_node_async_owned(
                    7,
                    Some(1),
                    "sync.devices",
                    json!({"users": {"42": ["203.0.113.7"]}}),
                )
                .await
        );
        assert!(
            !registry
                .send_to_node_async_owned(7, Some(99), "sync.devices", json!({}))
                .await
        );
        assert!(!registry.send_to_node(7, "sync.devices", json!({})));
        assert_eq!(registry.conn_bound_node_count(1), 1);
        assert!(registry.end_node_sync(7, 1));
        let mut frames = Vec::new();
        while let Ok(f) = rx.try_recv() {
            frames.push(f);
        }
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert!(frames[2].contains("sync.devices"));
        assert!(registry.unregister_node(7, 1));
        assert_eq!(registry.conn_bound_node_count(1), 0);
    }

    #[test]
    fn r3_refresh_newly_bound_node_starts_syncing() {
        // P1-6/P1-7: refresh claims exactly the bound set, and a
        // newly bound node is syncing until its full sync lands.
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(16);
        let (tx2, _rx2) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx1);
        registry.register_node(2, 200, tx2);
        let (bound, _newly) = registry.refresh_machine_nodes(9, vec![1, 2, 3]);
        assert_eq!(bound, vec![1, 3]);
        assert!(!registry.node_is_syncing(1));
        assert!(registry.node_is_syncing(3));
        assert!(!registry.send_to_node(3, "sync.user.delta", json!({})));
        assert!(registry.end_node_sync(3, 100));
        assert!(registry.send_to_node(3, "sync.user.delta", json!({})));
    }

    #[test]
    fn round5_begin_sync_owner_checked_and_resync_scoped() {
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(16);
        let (tx2, mut rx2) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_node_syncing(7, 1, tx1, Arc::clone(&pending));
        // Takeover by conn 2 (also syncing).
        registry.register_node_syncing(7, 2, tx2, pending);
        // Stale conn 1 cannot steal/open conn 2's gate.
        assert!(!registry.begin_node_sync(7, 1));
        assert!(registry.node_is_syncing(7));
        assert!(!registry.end_node_sync(7, 1));
        assert!(registry.node_is_syncing(7));
        // Owner can begin/end.
        assert!(registry.begin_node_sync(7, 2));
        assert!(registry.end_node_sync(7, 2));
        // Resync marks are conn+seq scoped.
        let seq_before = registry.resync_seq_snapshot();
        registry.mark_node_needs_resync_for(7, 2);
        registry.mark_node_needs_resync_for(7, 99);
        assert!(registry.node_needs_resync_for(7, 2));
        assert!(!registry.node_needs_resync_for(7, 1));
        // Ack clearing only up to seq_before keeps both new marks;
        // exercised via the no-DB ack path in the async test below.
        assert!(registry.resync_seq_snapshot() > seq_before);
        let _ = rx2.try_recv();
    }

    #[tokio::test]
    async fn round5_ack_clears_only_own_marks_up_to_seq() {
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_node(8, 5, tx);
        let seq_before = registry.resync_seq_snapshot();
        registry.mark_node_needs_resync_for(8, 5);
        // Mark raised during sync (after seq_before) survives ack.
        let outcome = registry
            .ack_expired_outbox_owned(8, 0, Some(5), seq_before)
            .await;
        assert_eq!(outcome, AckOutcome::Acked(0));
        assert!(registry.node_needs_resync_for(8, 5));
        // Next ack with fresh seq clears it.
        let seq_now = registry.resync_seq_snapshot();
        registry
            .ack_expired_outbox_owned(8, 0, Some(5), seq_now)
            .await;
        assert!(!registry.node_needs_resync(8));
        // Not-owner ack is distinct.
        assert_eq!(
            registry
                .ack_expired_outbox_owned(8, 0, Some(6), seq_now)
                .await,
            AckOutcome::NotOwner
        );
        // Watermark: no DB = Some(0), never a fake failure.
        assert_eq!(registry.outbox_watermark(8).await, Some(0));
    }

    #[test]
    fn round5_refresh_reports_newly_bound_and_shutdown_refuses_register() {
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx1);
        let (bound, newly) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert_eq!(bound, vec![1, 2]);
        assert_eq!(newly, vec![2]);
        assert!(registry.node_is_syncing(2));
        // Second refresh binds nothing new.
        let (_bound, newly) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert!(newly.is_empty());
        registry.close_all_sessions();
        assert!(registry.is_shutting_down());
        let (tx2, _rx2) = mpsc::channel::<String>(16);
        registry.register_node(3, 200, tx2);
        assert!(!registry.is_node_online(3));
    }

    #[test]
    fn r6_closed_handle_not_online() {
        let registry = NodeRegistry::new();
        let (tx, rx) = mpsc::channel::<String>(16);
        registry.register_node(5, 1, tx);
        assert!(registry.is_node_online(5));
        drop(rx);
        assert!(!registry.is_node_online(5));
        assert!(registry.online_node_ids().is_empty());
    }

    #[tokio::test]
    async fn round6_ack_clears_dead_conn_marks_and_mark_dedupes() {
        // B6-M1: old conn marks, disconnects; new conn sync ack
        // must clear the dead conn's mark or drain skips forever.
        let registry = NodeRegistry::new();
        let (tx1, _rx1) = mpsc::channel::<String>(16);
        registry.register_node(8, 5, tx1);
        registry.mark_node_needs_resync_for(8, 5);
        registry.mark_node_needs_resync_for(8, 5);
        registry.unregister_node(8, 5);
        let (tx2, _rx2) = mpsc::channel::<String>(16);
        registry.register_node(8, 6, tx2);
        let seq = registry.resync_seq_snapshot();
        assert_eq!(
            registry.ack_expired_outbox_owned(8, 0, Some(6), seq).await,
            AckOutcome::Acked(0)
        );
        assert!(!registry.node_needs_resync(8));
    }

    #[test]
    fn round6_steal_and_release_is_newly_bound() {
        // B6-M4: machine owns 1, single conn steals and releases
        // within one tick; refresh must gate + report newly.
        let registry = NodeRegistry::new();
        let (txm, _rxm) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, txm);
        let (txs, _rxs) = mpsc::channel::<String>(16);
        registry.register_node(1, 200, txs);
        assert!(registry.unregister_node(1, 200));
        let (bound, newly) = registry.refresh_machine_nodes(9, vec![1]);
        assert_eq!(bound, vec![1]);
        assert_eq!(newly, vec![1]);
        assert!(registry.node_is_syncing(1));
    }

    #[tokio::test]
    async fn round6_async_send_takeover_does_not_evict_old_machine() {
        // B6-M5: pending-budget wait, node taken over mid-wait:
        // send fails, old machine's other node stays registered.
        let registry = NodeRegistry::new();
        let (txm, _rxm) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(WS_MAX_PENDING_BYTES));
        registry.register_machine_with_budget(9, vec![1, 2], 100, txm, Arc::clone(&pending));
        let reg2 = registry.clone();
        let send = tokio::spawn(async move {
            reg2.send_to_node_async_owned(1, Some(100), "sync.users", json!({"x": 1}))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (txs, _rxs) = mpsc::channel::<String>(16);
        registry.register_node(1, 200, txs);
        assert!(!send.await.unwrap());
        assert!(registry.node_owned_by(2, 100));
        assert!(registry.node_owned_by(1, 200));
    }

    #[test]
    fn round13_machine_send_lock_order_no_deadlock() {
        // B13-P1-1/B13-P2-1: takeover register (syncing ->
        // machines) racing sync.nodes sends (must be syncing ->
        // machines too) plus gated sync.devices sends. The old
        // machines-guard -> node_is_syncing order deadlocked this
        // pair; completion within the timeout is the assertion.
        use std::sync::Barrier;
        let registry = NodeRegistry::new();
        let (tx0, _rx0) = mpsc::channel::<String>(4096);
        let pending0 = Arc::new(AtomicUsize::new(0));
        registry.register_machine_syncing(9, vec![1, 2, 3], 100, tx0, Arc::clone(&pending0));
        // Gated while syncing; allow-listed node passes.
        assert!(!registry.send_to_machine(9, "sync.nodes", json!({})));
        assert!(registry.send_to_machine_allowing_syncing(9, "sync.nodes", json!({}), &[1, 2, 3]));
        assert!(!registry.send_to_node(1, "sync.devices", json!({})));

        let barrier = Arc::new(Barrier::new(3));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        for worker in 0..2 {
            let reg = registry.clone();
            let bar = Arc::clone(&barrier);
            let done = done_tx.clone();
            std::thread::spawn(move || {
                bar.wait();
                for i in 0..1500u64 {
                    if worker == 0 {
                        let (tx, _rx) = mpsc::channel::<String>(4096);
                        let pending = Arc::new(AtomicUsize::new(0));
                        reg.register_machine_syncing(9, vec![1, 2, 3], 1000 + i, tx, pending);
                    } else {
                        let _ = reg.send_to_machine(9, "sync.nodes", json!({"i": i}));
                        let _ = reg.send_to_node(1, "sync.devices", json!({}));
                        let _ = reg.refresh_machine_nodes(9, vec![1, 2, 3]);
                    }
                }
                let _ = done.send(());
            });
        }
        drop(done_tx);
        barrier.wait();
        for _ in 0..2 {
            done_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("lock-order deadlock: worker did not finish");
        }
    }

    #[test]
    fn dropped_sync_nodes_brief_pending_and_resent_round14() {
        // B14-P2-1: brief dropped while a node syncs is marked
        // pending; after the gate opens the re-send succeeds and
        // clears the mark (tick drives the re-send in ws.rs).
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_machine_syncing(9, vec![1, 2], 100, tx, pending);
        assert!(!registry.send_to_machine(9, "sync.nodes", json!({"nodes": [1, 2]})));
        assert!(registry.machine_brief_pending_round14(9));
        registry.end_node_sync(1, 100);
        // Node 2 still syncing: still dropped, still pending.
        assert!(!registry.send_to_machine(9, "sync.nodes", json!({"nodes": [1, 2]})));
        assert!(registry.machine_brief_pending_round14(9));
        registry.end_node_sync(2, 100);
        assert!(registry.send_to_machine(9, "sync.nodes", json!({"nodes": [1, 2]})));
        assert!(!registry.machine_brief_pending_round14(9));
        let frame = rx.try_recv().unwrap();
        assert!(frame.contains("sync.nodes"), "{frame}");
    }

    #[test]
    fn stale_brief_generation_dropped_pending_kept_round15() {
        // B15-P2-1: stale snapshot brief must not land after a
        // newer one, nor clear newer pending.
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16);
        let pending = Arc::new(AtomicUsize::new(0));
        registry.register_machine_with_budget(9, vec![1], 100, tx, pending);
        let stale_gen = registry.begin_machine_brief_round15(9);
        let new_gen = registry.begin_machine_brief_round15(9);
        assert!(registry.send_machine_brief_round15(
            9,
            json!({"nodes": [{"id": 1, "type": "hysteria", "name": "new"}]}),
            &[],
            new_gen,
        ));
        assert!(!registry.send_machine_brief_round15(
            9,
            json!({"nodes": [{"id": 1, "type": "hysteria", "name": "stale"}]}),
            &[],
            stale_gen,
        ));
        let frame = rx.try_recv().unwrap();
        assert!(frame.contains("new"), "{frame}");
        assert!(rx.try_recv().is_err(), "stale frame must not land");
        // Canonical type helper parity (B15-P2-3).
        assert_eq!(
            crate::models::ServerType::canonical_storage_type_round14(" hysteria2 "),
            "hysteria"
        );
        assert_eq!(
            crate::models::ServerType::canonical_storage_type_round14("v2ray"),
            "vmess"
        );
    }

    #[test]
    fn round16_stale_refresh_generation_never_unbinds_or_rebinds() {
        // B16-P2-1: snapshot claimed before a newer refresh must
        // not unbind nodes the newer refresh bound, nor rebind
        // nodes a newer refresh unbound.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx);
        let stale_gen = registry.begin_machine_brief_round15(9);
        let new_gen = registry.begin_machine_brief_round15(9);
        let (bound, _newly, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], new_gen);
        assert!(applied);
        assert_eq!(bound, vec![1, 2]);
        // Stale snapshot (old set [1]) lands late: no unbind of 2.
        let (bound, newly, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1], stale_gen);
        assert!(!applied, "stale generation must not apply");
        assert!(newly.is_empty());
        assert_eq!(bound, vec![1, 2], "current bound set returned");
        assert!(registry.is_node_online(2));
        // Newer refresh unbinds 2; stale rebind attempt refused.
        let newer_gen = registry.begin_machine_brief_round15(9);
        let (bound, _n, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1], newer_gen);
        assert!(applied);
        assert_eq!(bound, vec![1]);
        assert!(!registry.is_node_online(2));
        let (bound, _n, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], new_gen);
        assert!(!applied);
        assert_eq!(bound, vec![1]);
        assert!(!registry.is_node_online(2), "stale refresh must not rebind");
    }

    #[test]
    fn round17_observed_watermark_blocks_late_stale_refresh() {
        // B17-P2-1 four observed-not-applied shapes: offline
        // refresh, set-unchanged observation, pending-brief
        // observation, list failure. In each, an older refresh
        // landing afterwards must not apply.
        // Offline: gen2 refresh while unregistered, then
        // register fresh set, gen1 must not roll it back.
        let registry = NodeRegistry::new();
        let stale_gen = registry.begin_machine_brief_round15(9);
        let offline_gen = registry.begin_machine_brief_round15(9);
        let (_b, _n, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], offline_gen);
        assert!(!applied, "offline refresh does not apply");
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1, 2], 100, tx);
        let (bound, _n, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1], stale_gen);
        assert!(!applied, "older refresh after offline observation");
        assert_eq!(bound, vec![1, 2]);
        assert!(registry.is_node_online(2));
        // Observed unchanged / pending brief.
        let stale2 = registry.begin_machine_brief_round15(9);
        let observed = registry.begin_machine_brief_round15(9);
        registry.observe_machine_snapshot_round17(9, observed);
        let (_b, _n, applied) = registry.refresh_machine_nodes_gen_round16(9, vec![1], stale2);
        assert!(!applied, "older refresh after observation");
        assert!(registry.is_node_online(2));
        // List failure: watermark advances + brief pending.
        let stale3 = registry.begin_machine_brief_round15(9);
        let failed = registry.begin_machine_brief_round15(9);
        registry.mark_machine_snapshot_failed_round17(9, failed);
        assert!(registry.machine_brief_pending_round14(9));
        let (_b, _n, applied) = registry.refresh_machine_nodes_gen_round16(9, vec![1], stale3);
        assert!(!applied, "older refresh after list failure");
        assert!(registry.is_node_online(2));
    }
    #[test]
    fn round18_pending_tick_refresh_binds_before_brief() {
        // B18-P2-1: mark_failed pending (refresh never
        // applied) -> pending tick refresh with a different
        // set must bind the fresh set (unbind removed, bind
        // added as newly_bound for resync) before briefing;
        // a stale generation must not apply or brief.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1, 2], 100, tx);
        let failed = registry.begin_machine_brief_round15(9);
        registry.mark_machine_snapshot_failed_round17(9, failed);
        assert!(registry.machine_brief_pending_round14(9));
        assert!(registry.is_node_online(1), "old set still bound pre-tick");
        // Pending tick: claim gen, list succeeds with [2, 3].
        let tick_gen = registry.begin_machine_brief_round15(9);
        let (bound, newly, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![2, 3], tick_gen);
        assert!(applied);
        assert_eq!(bound, vec![2, 3], "brief set == bound set");
        assert_eq!(newly, vec![3], "new bind marked for resync");
        assert!(!registry.is_node_online(1), "removed node unbound");
        assert!(registry.is_node_online(3));
        // Stale tick generation: no apply, binding unchanged.
        let (bound, newly, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], failed);
        assert!(!applied);
        assert!(newly.is_empty());
        assert_eq!(bound, vec![2, 3]);
        assert!(!registry.is_node_online(1));
    }

    #[test]
    fn round19_pending_newly_bound_brief_allow_syncing() {
        // B19-P2-2: pending tick refresh newly binds node 2
        // (gate closed by the refresh itself). Briefing with
        // allow_syncing=&[] (old pending shape) is dropped
        // and re-pended; briefing with &newly_bound (the
        // round-19 pending shape, admin-notify parity) lands
        // in the same tick and clears pending. Another
        // syncing node NOT in the allow list still blocks.
        let registry = NodeRegistry::new();
        let (tx, mut rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx);
        let tick_gen = registry.begin_machine_brief_round15(9);
        let (bound, newly, applied) =
            registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], tick_gen);
        assert!(applied);
        assert_eq!(bound, vec![1, 2]);
        assert_eq!(newly, vec![2]);
        assert!(registry.node_is_syncing(2), "refresh closed the gate");
        // Old shape: dropped by its own gate.
        assert!(!registry.send_machine_brief_round15(
            9,
            json!({"nodes": [{"id": 1}, {"id": 2}]}),
            &[],
            tick_gen,
        ));
        assert!(registry.machine_brief_pending_round14(9));
        assert!(rx.try_recv().is_err(), "no brief frame landed");
        // Round-19 shape: lands, pending cleared.
        assert!(registry.send_machine_brief_round15(
            9,
            json!({"nodes": [{"id": 1}, {"id": 2}]}),
            &newly,
            tick_gen,
        ));
        assert!(!registry.machine_brief_pending_round14(9));
        let frame = rx.try_recv().expect("brief frame queued");
        assert!(frame.contains("sync.nodes"), "{frame}");
    }

    #[test]
    fn round20_transient_bind_unbind_records_pending_cleanup() {
        // B20-P2-1: admin bind->unbind inside one tick
        // interval. The tick db snapshot never contained
        // node 2, so only the refresh-recorded obligation
        // can drive its cleanup.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx);
        // Bind 2 (admin notify refresh): prepare obligation.
        let (_b, newly) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert_eq!(newly, vec![2]);
        assert_eq!(
            registry.pending_prepare_for_conn_round20(100),
            vec![(2, vec![], CleanupKindRound23::ResyncOnly)]
        );
        assert!(registry.pending_prepare_for_conn_round20(999).is_empty());
        // Unbind 2 before any tick: prepare cancelled,
        // cleanup obligation recorded.
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1]);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![])]
        );
        assert!(registry.take_pending_cleanup_round20().is_empty());
        // Clear-failure re-record (B20-P2-2) drains next tick;
        // round-21: the affected set rides along.
        registry.record_pending_cleanup_round20(2, &[7, 8]);
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![7, 8])]
        );
        // Prepare consume is conn-scoped; failure re-records.
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert!(registry.take_pending_prepare_round20(2, 999).is_none());
        assert_eq!(
            registry
                .take_pending_prepare_round20(2, 100)
                .map(|(u, k, _, _, _guard)| (u, k)),
            Some((vec![], CleanupKindRound23::ResyncOnly))
        );
        registry.record_pending_prepare_round20(2, 100, &[7]);
        assert_eq!(
            registry.pending_prepare_for_conn_round20(100),
            vec![(2, vec![7], CleanupKindRound23::ClearNeeded)]
        );
        // Stale-generation refresh records nothing.
        let stale = registry.begin_machine_brief_round15(9);
        let newer = registry.begin_machine_brief_round15(9);
        let (_b, _n, applied) = registry.refresh_machine_nodes_gen_round16(9, vec![1, 2], newer);
        assert!(applied);
        let (_b, _n, applied) = registry.refresh_machine_nodes_gen_round16(9, vec![1], stale);
        assert!(!applied);
        assert!(registry.take_pending_cleanup_round20().is_empty());
    }

    #[test]
    fn round21_pending_prepare_exit_consume() {
        // B21-P2-2: bind records prepare for conn A; A
        // disconnects (unregister) before any tick -- the
        // obligation must not orphan. Same for evict and
        // prune (both sets).
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx.clone());
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert_eq!(registry.pending_prepare_for_conn_round20(100).len(), 1);
        registry.unregister_machine(9, 100);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        // Evict path.
        registry.register_machine(9, vec![1], 101, tx.clone());
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        assert_eq!(registry.pending_prepare_for_conn_round20(101).len(), 1);
        registry.evict_connection(101);
        assert!(registry.pending_prepare_for_conn_round20(101).is_empty());
        // Prune: prepare entry dies, but round-22 carried
        // sets transfer to cleanup instead of vanishing.
        registry.record_pending_cleanup_round20(2, &[7]);
        registry.record_pending_prepare_round20(2, 102, &[8]);
        registry.prune_node_state(2);
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![7, 8])]
        );
        assert!(registry.pending_prepare_for_conn_round20(102).is_empty());
    }

    #[test]
    fn round22_carried_set_transfers_all_exits() {
        // B22-P2-1 injection at the set level: a carried
        // affected set must survive unbind, disconnect,
        // rebind, prune, and an in-flight re-record after
        // unregister (no dead-conn resurrection, no stealing
        // a newer conn's entry).
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1], 100, tx.clone());
        // Bind 2, half-successful prepare carries {7}.
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        registry.record_pending_prepare_round20(2, 100, &[7]);
        assert_eq!(
            registry.pending_prepare_for_conn_round20(100),
            vec![(2, vec![7], CleanupKindRound23::ClearNeeded)]
        );
        // Unbind before tick: set transfers to cleanup.
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1]);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![7])]
        );
        // Rebind, carry {8}, then disconnect: transfers.
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        registry.record_pending_prepare_round20(2, 100, &[8]);
        registry.unregister_machine(9, 100);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![8])]
        );
        // In-flight helper re-records after unregister: no
        // dead-conn prepare entry; set lands in cleanup.
        registry.record_pending_prepare_round20(2, 100, &[9]);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![9])]
        );
        // New conn binds 2 and records prepare; the old
        // conn's late re-record must not steal the entry.
        registry.register_machine(9, vec![1], 101, tx.clone());
        let (_b, _n) = registry.refresh_machine_nodes(9, vec![1, 2]);
        registry.record_pending_prepare_round20(2, 101, &[10]);
        registry.record_pending_prepare_round20(2, 100, &[11]);
        assert_eq!(
            registry.pending_prepare_for_conn_round20(101),
            vec![(2, vec![10], CleanupKindRound23::ClearNeeded)]
        );
        // Round-28 B28-P2-1 (`round28_drain_no_steal`):
        // cleanup drain must not take {11} while the new
        // conn's prepare entry is pending -- prepare merges
        // it with the true birth instead.
        assert!(registry.take_pending_cleanup_round20().is_empty());
        // Prune transfers the carried set to cleanup,
        // merging with the held {11}.
        registry.prune_node_state(2);
        assert!(registry.pending_prepare_for_conn_round20(101).is_empty());
        assert_eq!(
            registry
                .take_pending_cleanup_round20()
                .into_iter()
                .map(|(n, u, _, _, _)| (n, u))
                .collect::<Vec<_>>(),
            vec![(2, vec![10, 11])]
        );
    }

    #[test]
    fn round23_cleanup_kinds_freshness_and_owner_none_form() {
        // B23-P2-1: Partial obligation is resync-only and a
        // later clear-needed merge dominates; resync merge
        // never downgrades clear-needed.
        let registry = NodeRegistry::new();
        registry.record_pending_resync_round23(2, &[7]);
        let out = registry.take_pending_cleanup_round20();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].2, CleanupKindRound23::ResyncOnly);
        registry.record_pending_resync_round23(2, &[7]);
        registry.record_pending_cleanup_round20(2, &[8]);
        registry.record_pending_resync_round23(2, &[9]);
        let out = registry.take_pending_cleanup_round20();
        assert_eq!(out[0].1, vec![7, 8, 9]);
        assert_eq!(out[0].2, CleanupKindRound23::ClearNeeded);
        // Freshness: report after recording is visible.
        registry.record_pending_cleanup_round20(3, &[7]);
        let out = registry.take_pending_cleanup_round20();
        assert!(!registry.device_reported_after_round23(3, out[0].3));
        registry.mark_device_report_round23(3);
        assert!(registry.device_reported_after_round23(3, out[0].3));
        // B23-P2-2 None form: entry cleared by unregister
        // between peek and lock -- simulate by recording for
        // a conn that owns nothing and has no entry; the set
        // must land in cleanup, never a dead prepare entry.
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1, 2], 100, tx);
        registry.unregister_machine(9, 100);
        registry.record_pending_prepare_round20(2, 100, &[11]);
        assert!(registry.pending_prepare_for_conn_round20(100).is_empty());
        let out = registry.take_pending_cleanup_round20();
        assert!(out.iter().any(|(n, u, _, _, _)| *n == 2 && u.contains(&11)));
    }

    #[test]
    fn round24_obligation_birth_backoff_kind_and_retry_dedupe() {
        // B24-P2-1 injection: merge/re-record must NOT move
        // recorded_at past a report that landed in between.
        let registry = NodeRegistry::new();
        registry.record_pending_cleanup_round20(2, &[7]);
        let birth = registry.take_pending_cleanup_round20()[0].3;
        registry.record_pending_cleanup_round20(2, &[7]);
        std::thread::sleep(Duration::from_millis(5));
        registry.mark_device_report_round23(2);
        // Repeated recording after the report (the old
        // merge refreshed recorded_at to now, making the
        // fresh row "before recording" and deletable).
        registry.record_pending_cleanup_round20(2, &[8]);
        registry.record_pending_resync_round23(2, &[9]);
        let out = registry.take_pending_cleanup_round20();
        assert_eq!(out.len(), 1);
        assert!(
            registry.device_reported_after_round23(2, out[0].3),
            "freshness must still see the report after re-records"
        );
        assert!(out[0].3 <= birth + Duration::from_millis(50));
        // Failure re-record carries birth + backoff: not due
        // immediately, attempts advance.
        registry.rerecording_cleanup_failed_round24(
            2,
            &[7],
            CleanupKindRound23::ClearNeeded,
            out[0].3,
            out[0].4,
        );
        assert!(
            registry.take_pending_cleanup_round20().is_empty(),
            "backoff: failing obligation is not re-due at once"
        );
        // B24-P2-2 both directions: Partial prepare
        // transfers resync-only; Failed transfers
        // clear-needed (empty users included).
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![1, 2, 3], 100, tx);
        registry.record_pending_prepare_round24(2, 100, &[7], CleanupKindRound23::ResyncOnly);
        registry.record_pending_prepare_round24(3, 100, &[], CleanupKindRound23::ClearNeeded);
        registry.unregister_machine(9, 100);
        // Node 2's cleanup entry is in backoff; use fresh
        // nodes for the kind assertion instead.
        let registry2 = NodeRegistry::new();
        let (tx2, _rx2) = mpsc::channel::<String>(16);
        registry2.register_machine(9, vec![1, 2, 3], 100, tx2);
        registry2.record_pending_prepare_round24(2, 100, &[7], CleanupKindRound23::ResyncOnly);
        registry2.record_pending_prepare_round24(3, 100, &[], CleanupKindRound23::ClearNeeded);
        registry2.unregister_machine(9, 100);
        let out = registry2.take_pending_cleanup_round20();
        let kind_of = |nid: i64| out.iter().find(|(n, _, _, _, _)| *n == nid).map(|e| e.2);
        assert_eq!(kind_of(2), Some(CleanupKindRound23::ResyncOnly));
        assert_eq!(kind_of(3), Some(CleanupKindRound23::ClearNeeded));
        // Owner-guard fallback keeps the stated kind.
        registry2.record_pending_prepare_round24(4, 999, &[7], CleanupKindRound23::ResyncOnly);
        let out = registry2.take_pending_cleanup_round20();
        assert_eq!(out[0].2, CleanupKindRound23::ResyncOnly);
        // B24-P2-3: retry dedupe + success consumption.
        assert!(registry2.try_acquire_retry_round24(5, false));
        assert!(!registry2.try_acquire_retry_round24(5, false));
        assert!(registry2.try_acquire_retry_round24(5, true));
        registry2.release_retry_round24(5, false);
        assert!(registry2.try_acquire_retry_round24(5, false));
        let generation = registry2.record_pending_resync_round23(5, &[7, 8]);
        registry2.consume_cleanup_succeeded_round25(
            5,
            CleanupKindRound23::ResyncOnly,
            &[7],
            generation,
        );
        let out = registry2.take_pending_cleanup_round20();
        assert_eq!(out.len(), 1, "unconsumed user stays obligated");
        assert_eq!(out[0].1, vec![8]);
        let generation = registry2.record_pending_resync_round23(5, &[7]);
        registry2.consume_cleanup_succeeded_round25(
            5,
            CleanupKindRound23::ResyncOnly,
            &[7],
            generation,
        );
        assert!(registry2.take_pending_cleanup_round20().is_empty());
    }

    #[test]
    fn round25_birth_identity_prepare_backoff() {
        // B25-P2-1 form one/three: prepare birth survives
        // take -> re-record -> transfer; a report after birth
        // stays visible to freshness at every exit.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![2, 3], 100, tx);
        registry.record_pending_prepare_round24(2, 100, &[], CleanupKindRound23::ClearNeeded);
        let (_, _, birth, attempts, _guard) =
            registry.take_pending_prepare_round20(2, 100).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        registry.mark_device_report_round23(2);
        // Prepare failure re-record with the SAME birth.
        registry.record_pending_prepare_at_round25(
            2,
            100,
            &[],
            CleanupKindRound23::ClearNeeded,
            birth,
            attempts + 1,
        );
        // B25-P2-4: prepare backoff -- not listed as due.
        assert!(
            registry.pending_prepare_for_conn_round20(100).is_empty(),
            "failed prepare in backoff must not be re-due at once"
        );
        // Transfer exit (conn departs) keeps birth. Round-26
        // B26-P2-3: it ALSO carries the prepare backoff, so
        // drain does not take it immediately (disconnect storm
        // must not become a drain storm).
        registry.unregister_machine(9, 100);
        assert!(
            registry.take_pending_cleanup_round20().is_empty(),
            "transferred obligation keeps its backoff"
        );
        {
            let map = registry.pending_cleanup_round20.lock().unwrap();
            let entry = map.get(&2).expect("obligation transferred");
            assert_eq!(entry.recorded_at, birth, "transfer must not re-birth");
            assert!(entry.attempts >= 1 && entry.next_attempt > Instant::now());
        }
        assert!(
            registry.device_reported_after_round23(2, birth),
            "freshness must see the report after birth"
        );
        // B25-P2-1 form two: owner-guard fallback keeps birth.
        let registry2 = NodeRegistry::new();
        let old_birth = Instant::now() - Duration::from_secs(60);
        registry2.record_pending_prepare_at_round25(
            4,
            999,
            &[7],
            CleanupKindRound23::ClearNeeded,
            old_birth,
            1,
        );
        // Round-26: fallback also carries attempts/backoff.
        assert!(registry2.take_pending_cleanup_round20().is_empty());
        {
            let map = registry2.pending_cleanup_round20.lock().unwrap();
            let entry = map.get(&4).expect("fallback obligation");
            assert_eq!(entry.recorded_at, old_birth, "fallback must not forge now");
            assert!(entry.next_attempt > Instant::now());
        }
        // B25-P2-2: retry identity. Record, drain-consume,
        // record a NEW empty-users obligation, then the old
        // retry's Done(empty) consume must be a no-op.
        let gen_old = registry2.record_pending_cleanup_round20(5, &[]);
        let _ = registry2.take_pending_cleanup_round20();
        let gen_new = registry2.record_pending_cleanup_round20(5, &[]);
        assert_ne!(gen_old, gen_new);
        registry2.consume_cleanup_succeeded_round25(
            5,
            CleanupKindRound23::ClearNeeded,
            &[],
            gen_old,
        );
        let out = registry2.take_pending_cleanup_round20();
        assert_eq!(out.len(), 1, "new obligation must survive old retry");
        // Same-generation consume still discharges.
        let generation = registry2.record_pending_cleanup_round20(5, &[]);
        registry2.consume_cleanup_succeeded_round25(
            5,
            CleanupKindRound23::ClearNeeded,
            &[],
            generation,
        );
        assert!(registry2.take_pending_cleanup_round20().is_empty());
        // Resync identity form: old retry must not strip users
        // from a replacement obligation.
        let gen_old = registry2.record_pending_resync_round23(6, &[7]);
        let _ = registry2.take_pending_cleanup_round20();
        registry2.record_pending_resync_round23(6, &[7, 8]);
        registry2.consume_cleanup_succeeded_round25(
            6,
            CleanupKindRound23::ResyncOnly,
            &[7],
            gen_old,
        );
        let out = registry2.take_pending_cleanup_round20();
        assert_eq!(out[0].1, vec![7, 8], "replacement users stay obligated");
    }

    #[test]
    fn round26_event_generation_and_prepare_gate() {
        // B26-P2-2: merge into the SAME entry during a retry
        // window is a new event; the old retry's Done(empty)
        // must not consume it.
        let registry = NodeRegistry::new();
        let gen_retry = registry.record_pending_cleanup_round20(5, &[]);
        // Admin unbind merges into the same entry meanwhile.
        let gen_admin = registry.record_pending_cleanup_round20(5, &[]);
        assert_ne!(gen_retry, gen_admin, "merge is a new event");
        registry.consume_cleanup_succeeded_round25(
            5,
            CleanupKindRound23::ClearNeeded,
            &[],
            gen_retry,
        );
        assert_eq!(
            registry.take_pending_cleanup_round20().len(),
            1,
            "admin obligation survives the old retry"
        );
        // B26-P2-3: prepare in backoff is not taken directly
        // and reports not-due to full-sync roads.
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![2], 100, tx);
        let birth = Instant::now() - Duration::from_secs(30);
        registry.record_pending_prepare_at_round25(
            2,
            100,
            &[],
            CleanupKindRound23::ClearNeeded,
            birth,
            1,
        );
        assert!(registry.prepare_not_due_round26(2));
        assert!(
            registry.take_pending_prepare_round20(2, 100).is_none(),
            "direct roads must not take a backed-off prepare"
        );
        // Due prepare takes normally.
        registry.record_pending_prepare_at_round25(
            2,
            100,
            &[],
            CleanupKindRound23::ClearNeeded,
            birth,
            0,
        );
        // attempts 0 re-record does not clear an existing
        // backoff by itself; force due via map for the take
        // assertion (production due-ness is time-based).
        {
            let mut map = registry.pending_prepare_round20.lock().unwrap();
            map.get_mut(&2).unwrap().next_attempt = Instant::now();
        }
        assert!(!registry.prepare_not_due_round26(2));
        assert!(registry.take_pending_prepare_round20(2, 100).is_some());
    }

    #[test]
    fn round27_prepare_take_three_state_and_cleanup_gate() {
        // B27-P2-2 (`round27_prepare_take_three_state`):
        // cleanup-set backoff blocks prepare; due cleanup
        // merges; other-conn due entry adopts to owner;
        // None is distinct from Blocked.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![2, 3, 4], 100, tx);
        let guard = match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::None { guard } => guard,
            other => panic!("expected None, got {other:?}"),
        };
        // Round-28/29: direct prepare is in-flight gated
        // until the caller's guard drops.
        assert!(registry.has_prepare_gate_obligation_round27(2));
        drop(guard);
        assert!(!registry.has_prepare_gate_obligation_round27(2));
        // Cleanup ClearNeeded in backoff (disconnect failure).
        let birth = Instant::now() - Duration::from_secs(30);
        registry.rerecording_cleanup_failed_round24(
            2,
            &[7],
            CleanupKindRound23::ClearNeeded,
            birth,
            0,
        );
        assert!(registry.prepare_not_due_round26(2), "cleanup set gates too");
        assert!(registry.has_prepare_gate_obligation_round27(2));
        match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::Blocked { recorded_at, .. } => {
                assert_eq!(recorded_at, birth)
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        // Force due: take merges cleanup users/birth/attempts.
        {
            let mut map = registry.pending_cleanup_round20.lock().unwrap();
            map.get_mut(&2).unwrap().next_attempt = Instant::now();
        }
        let guard = match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::Taken {
                users,
                kind,
                recorded_at,
                attempts,
                guard,
            } => {
                assert_eq!(users, vec![7]);
                assert_eq!(kind, CleanupKindRound23::ClearNeeded);
                assert_eq!(recorded_at, birth);
                assert!(attempts >= 1);
                guard
            }
            other => panic!("expected Taken, got {other:?}"),
        };
        drop(guard);
        // Other-conn due prepare entry: current owner adopts
        // with true birth instead of forging now / orphaning.
        registry.record_pending_prepare_at_round25(
            3,
            999,
            &[8],
            CleanupKindRound23::ClearNeeded,
            birth,
            0,
        );
        // record under non-owner conn falls back to cleanup;
        // insert a true other-conn prepare entry directly.
        {
            let mut map = registry.pending_prepare_round20.lock().unwrap();
            map.insert(
                3,
                PendingPrepareEntryRound24 {
                    conn_id: 999,
                    users: [9].into_iter().collect(),
                    kind: CleanupKindRound23::ClearNeeded,
                    recorded_at: birth,
                    attempts: 2,
                    next_attempt: Instant::now(),
                },
            );
        }
        match registry.take_pending_prepare_round27(3, 100) {
            PrepareTakeRound27::Taken {
                users,
                recorded_at,
                attempts,
                ..
            } => {
                assert!(users.contains(&8) && users.contains(&9));
                assert_eq!(recorded_at, birth);
                assert_eq!(attempts, 2);
            }
            other => panic!("expected adopted Taken, got {other:?}"),
        }
        // guard dropped with the match above (round-29 RAII).
        // Due prepare entry for a node this caller does not
        // own: Blocked, entry stays.
        {
            let mut map = registry.pending_prepare_round20.lock().unwrap();
            map.insert(
                42,
                PendingPrepareEntryRound24 {
                    conn_id: 999,
                    users: HashSet::new(),
                    kind: CleanupKindRound23::ClearNeeded,
                    recorded_at: birth,
                    attempts: 0,
                    next_attempt: Instant::now(),
                },
            );
        }
        assert!(matches!(
            registry.take_pending_prepare_round27(42, 100),
            PrepareTakeRound27::Blocked { .. }
        ));
        assert!(registry.has_prepare_gate_obligation_round27(42));
        // B27-P2-3: record returns entry birth (earliest).
        let (_gen, entry_birth) =
            registry.record_pending_cleanup_at_round27(4, &[], Instant::now());
        let earlier = Instant::now() - Duration::from_secs(90);
        let (_gen2, entry_birth2) = registry.record_pending_cleanup_at_round27(4, &[], earlier);
        assert!(entry_birth2 <= entry_birth);
        assert_eq!(entry_birth2, earlier);
    }

    #[test]
    fn round28_inflight_gate_resync_birth_and_drain_exclusion() {
        // B28-P2-1/2/3 (`round28_inflight_prepare_gate` +
        // `round28_resync_only_birth` + `round28_drain_no_steal`
        // + `round28_report_receive_order`).
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![2, 3, 4], 100, tx);
        let birth = Instant::now() - Duration::from_secs(30);
        // Not-due ResyncOnly cleanup merges with true birth
        // instead of forging now.
        registry.rerecording_cleanup_failed_round24(
            2,
            &[7],
            CleanupKindRound23::ResyncOnly,
            birth,
            0,
        );
        let guard = match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::Taken {
                users,
                kind,
                recorded_at,
                guard,
                ..
            } => {
                assert_eq!(users, vec![7]);
                assert_eq!(kind, CleanupKindRound23::ResyncOnly);
                assert_eq!(recorded_at, birth);
                guard
            }
            other => panic!("expected Taken, got {other:?}"),
        };
        // In-flight: gate visible, second take Blocked,
        // cleanup take excluded.
        assert!(registry.has_prepare_gate_obligation_round27(2));
        assert!(registry.prepare_not_due_round26(2));
        assert!(matches!(
            registry.take_pending_prepare_round27(2, 100),
            PrepareTakeRound27::Blocked { .. }
        ));
        registry.record_pending_cleanup_at_round25(2, &[], birth);
        assert!(
            registry.take_pending_cleanup_round20().is_empty(),
            "drain must not steal prepare-pending cleanup"
        );
        drop(guard);
        // Prepare entry present: cleanup take still excluded.
        registry.record_pending_prepare_at_round25(
            2,
            100,
            &[],
            CleanupKindRound23::ClearNeeded,
            birth,
            0,
        );
        assert!(registry.take_pending_cleanup_round20().is_empty());
        // Watermark monotonic: stale receipt detected.
        let t1 = Instant::now() - Duration::from_secs(10);
        let t2 = Instant::now() - Duration::from_secs(5);
        registry.mark_device_report_at_round28(3, t2);
        registry.mark_device_report_at_round28(3, t1);
        assert!(registry.device_reported_after_round23(3, t1));
        assert!(!registry.device_reported_after_round23(3, t2));
    }

    #[test]
    fn round29_inflight_guard_no_leak_expiry_generation() {
        // B29-P1-1 (`round29_inflight_raii_guard` +
        // `round29_inflight_expiry`): the drain non-owner
        // empty-ResyncOnly shape (newly_bound prepare,
        // takeover mid-drain, nothing to transfer) must
        // not leak the in-flight marker.
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![2, 3, 4], 100, tx);
        registry.record_pending_prepare_at_round25(
            2,
            100,
            &[],
            CleanupKindRound23::ResyncOnly,
            Instant::now(),
            0,
        );
        // Drain take succeeds (entry conn == drain conn)
        // even though the node is no longer owned; the
        // transfer condition is false, guard drop is the
        // only end -- gate must open again.
        match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::Taken {
                users, kind, guard, ..
            } => {
                assert!(users.is_empty());
                assert_eq!(kind, CleanupKindRound23::ResyncOnly);
                assert!(registry.has_prepare_gate_obligation_round27(2));
                drop(guard);
            }
            other => panic!("expected Taken, got {other:?}"),
        }
        assert!(
            !registry.has_prepare_gate_obligation_round27(2),
            "empty ResyncOnly drain must not brick the gate"
        );
        assert!(!registry.prepare_not_due_round26(2));
        // New owner can take immediately (not Blocked).
        let guard = match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::None { guard } => guard,
            other => panic!("expected None after leak shape, got {other:?}"),
        };
        // Expiry backstop: backdate discharge start past
        // TTL; gate reads open and a fresh take succeeds
        // even though the old guard was never dropped.
        {
            let mut map = registry.inflight_prepare_round28.lock().unwrap();
            map.get_mut(&2).unwrap().started_at =
                Instant::now() - INFLIGHT_PREPARE_TTL_ROUND29 - Duration::from_secs(1);
        }
        assert!(!registry.has_prepare_gate_obligation_round27(2));
        // Round-30 B30-P2-3: secondary take inherits the
        // expired tombstone as Taken/ClearNeeded with the
        // ORIGINAL birth, never None/birth=now.
        let guard2 = match registry.take_pending_prepare_round27(2, 100) {
            PrepareTakeRound27::Taken {
                kind,
                recorded_at,
                guard,
                ..
            } => {
                assert_eq!(kind, CleanupKindRound23::ClearNeeded);
                assert!(recorded_at <= Instant::now());
                guard
            }
            other => panic!("expected Taken after expiry, got {other:?}"),
        };
        // Generation ownership: dropping the stale guard
        // must not end the newer marker.
        drop(guard);
        assert!(registry.has_prepare_gate_obligation_round27(2));
        // Prune clears the marker; guard2 drop is no-op.
        registry.prune_node_state(2);
        assert!(!registry.has_prepare_gate_obligation_round27(2));
        drop(guard2);
        assert!(!registry.has_prepare_gate_obligation_round27(2));
    }

    #[test]
    fn takeover_releases_only_remaining_nodes_owned_by_departing_machine() {
        let registry = NodeRegistry::new();
        let (old, mut old_rx) = mpsc::channel(4);
        let (new, _new_rx) = mpsc::channel(4);
        let (single, _single_rx) = mpsc::channel(4);
        registry.register_machine_syncing(
            9,
            vec![2, 1, 4, 1],
            100,
            old,
            Arc::new(AtomicUsize::new(0)),
        );
        registry.register_node(4, 300, single);
        registry.register_machine_syncing(9, vec![2, 3], 200, new, Arc::new(AtomicUsize::new(0)));
        assert!(registry.unregister_machine(10, 100).is_empty());
        assert!(registry.node_owned_by(1, 100));
        assert_eq!(registry.unregister_machine(9, 100), vec![1]);
        assert!(!registry.is_node_online(1));
        assert!(!registry.node_is_syncing(1));
        assert_eq!(registry.conn_bound_node_count(100), 0);
        assert!(matches!(
            old_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert!(registry.machine_owned_by(9, 200));
        assert_eq!(registry.conn_bound_node_count(200), 2);
        for node in [2, 3] {
            assert!(registry.node_owned_by(node, 200));
            assert!(registry.node_is_syncing(node));
        }
        assert!(registry.node_owned_by(4, 300));
        assert!(registry.unregister_machine(9, 100).is_empty());
        assert_eq!(registry.unregister_machine(9, 200), vec![2, 3]);
    }

    #[test]
    fn takeover_cleans_refreshed_nodes_even_after_both_channels_close() {
        let registry = NodeRegistry::new();
        let (old, old_rx) = mpsc::channel(4);
        let (new, new_rx) = mpsc::channel(4);
        registry.register_machine(9, vec![], 100, old);
        registry.refresh_machine_nodes(9, vec![5, 1]);
        registry.record_pending_prepare_round20(5, 100, &[42]);
        registry.register_machine(9, vec![], 200, new);
        drop((old_rx, new_rx));
        assert!(registry.unregister_machine(9, 200).is_empty());
        assert!(registry.unregister_machine(10, 100).is_empty());
        assert!(registry.take_pending_cleanup_round20().is_empty());
        assert_eq!(registry.unregister_machine(9, 100), [1, 5]);
        assert_eq!(registry.conn_bound_node_count(100), 0);
        let pending = registry.take_pending_cleanup_round20();
        assert_eq!(pending.len(), 1);
        assert_eq!((pending[0].0, pending[0].1.as_slice()), (5, &[42][..]));
    }

    #[test]
    fn late_resync_does_not_backdate_cleanup() {
        let registry = NodeRegistry::new();
        let receipt = Instant::now();
        let old = receipt - Duration::from_secs(60);
        registry.mark_device_report_at_round28(7, receipt);
        let (first, _) = registry.record_pending_cleanup_at_round27(7, &[2], receipt);
        let (next, birth) = registry.record_pending_resync_at_round27(7, &[1], old);
        assert!(next > first);
        assert_eq!(birth, receipt);
        assert!(!registry.device_reported_after_round23(7, birth));
        assert_eq!(
            registry.take_pending_cleanup_round20(),
            vec![(7, vec![1, 2], CleanupKindRound23::ClearNeeded, receipt, 0)]
        );
    }

    #[test]
    fn late_resync_does_not_backdate_prepare() {
        use CleanupKindRound23::{ClearNeeded, ResyncOnly};
        let registry = NodeRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        registry.register_machine(9, vec![7], 100, tx);
        let birth = Instant::now();
        let earlier = birth - Duration::from_secs(10);
        let old = birth - Duration::from_secs(60);
        for (uid, kind, at) in [
            (2, ClearNeeded, birth),
            (1, ResyncOnly, old),
            (3, ClearNeeded, earlier),
        ] {
            registry.record_pending_prepare_at_round25(7, 100, &[uid], kind, at, 0);
        }
        let PrepareTakeRound27::Taken {
            users,
            kind,
            recorded_at,
            ..
        } = registry.take_pending_prepare_round27(7, 100)
        else {
            panic!("merged prepare must be available")
        };
        assert_eq!(users, [1, 2, 3]);
        assert_eq!(kind, ClearNeeded);
        assert_eq!(recorded_at, earlier);
    }

    #[test]
    fn round30_clear_upgrade_birth_and_expired_tombstone() {
        // B30-P2-1 (`round30_clear_upgrade_birth`):
        // ResyncOnly entry + receipt watermark + Failed
        // upgrade at receipt: entry birth must become the
        // clear event birth, not stay at the old
        // count-sync birth the watermark sits past.
        let registry = NodeRegistry::new();
        let old = Instant::now() - Duration::from_secs(60);
        registry.record_pending_resync_at_round25(7, &[1], old);
        let receipt = Instant::now();
        registry.mark_device_report_at_round28(7, receipt);
        let (_gen, entry_birth) = registry.record_pending_cleanup_at_round27(7, &[2], receipt);
        assert_eq!(entry_birth, receipt, "upgrade re-baselines");
        assert!(
            !registry.device_reported_after_round23(7, entry_birth),
            "watermark must not poison discharge"
        );
        // Same-kind merge keeps earliest birth (round-24).
        let later = Instant::now();
        let (_g, b2) = registry.record_pending_cleanup_at_round27(7, &[3], later);
        assert_eq!(b2, receipt);
        // B30-P2-3 (`round30_expired_inflight_birth`):
        // expire a discharge, report lands after gate
        // opens, secondary take inherits original birth
        // so freshness skips the current rows.
        let (tx, _rx) = mpsc::channel::<String>(16);
        registry.register_machine(9, vec![8], 200, tx);
        let birth0 = Instant::now() - Duration::from_secs(400);
        registry.record_pending_prepare_at_round25(
            8,
            200,
            &[],
            CleanupKindRound23::ClearNeeded,
            birth0,
            0,
        );
        let guard = match registry.take_pending_prepare_round27(8, 200) {
            PrepareTakeRound27::Taken {
                recorded_at, guard, ..
            } => {
                assert_eq!(recorded_at, birth0);
                guard
            }
            other => panic!("expected Taken, got {other:?}"),
        };
        {
            let mut map = registry.inflight_prepare_round28.lock().unwrap();
            map.get_mut(&8).unwrap().started_at =
                Instant::now() - INFLIGHT_PREPARE_TTL_ROUND29 - Duration::from_secs(1);
        }
        // Gate open; a current report lands and marks.
        assert!(!registry.has_prepare_gate_obligation_round27(8));
        registry.mark_device_report_at_round28(8, Instant::now());
        // Stale guard drop must not delete the tombstone.
        drop(guard);
        match registry.take_pending_prepare_round27(8, 200) {
            PrepareTakeRound27::Taken {
                kind,
                recorded_at,
                guard,
                ..
            } => {
                assert_eq!(kind, CleanupKindRound23::ClearNeeded);
                assert_eq!(recorded_at, birth0, "no forged birth=now");
                assert!(
                    registry.device_reported_after_round23(8, recorded_at),
                    "freshness skips current rows"
                );
                drop(guard);
            }
            other => panic!("expected Taken tombstone, got {other:?}"),
        }
    }
}
