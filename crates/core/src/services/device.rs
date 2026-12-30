use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use dashmap::DashMap;
use moka::future::Cache;
use sqlx::PgPool;

use crate::error::AppResult;
use crate::redis_pool::RuntimeRedisCache;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const DEVICE_CACHE_PREFIX: &str = "device:cache:u:";
const DEVICE_TTL_SECS: i64 = 300;
/// Minimum age before refreshing `v2_user_node_device.last_seen_at` for an already-present IP
/// (safely below `DEVICE_TTL_SECS = 300` while avoiding redundant index-updating writes every report).
const DEVICE_HEARTBEAT_REFRESH_SECS: f64 = 60.0;
const DEVICE_REDIS_CACHE_TTL_SECS: u64 = 45;
const DEVICE_LOCAL_CACHE_TTL_SECS: u64 = 3;
const DB_THROTTLE_SECS: u64 = 10;

/// Canonical device identity for a reported source IP, or `None` when the
/// address must not count as a device:
///
/// - `:port` suffixes are stripped (`"1.2.3.4:12345"`, `"[2001:db8::1]:443"`);
/// - IPv4-mapped/compatible IPv6 folds back to IPv4
///   (`"::ffff:1.2.3.4"` -> `"1.2.3.4"`), so the same device reported in
///   either form is one device;
/// - IPv6 folds to its /64 network, so privacy-address rotation within one
///   subscriber prefix stays one device (matching node-side counting);
/// - loopback / private / link-local / CGNAT / unspecified / multicast /
///   broadcast sources return `None`: they are the node machine itself
///   (local tcping/health-check probes using a real user credential showed
///   up as a phantom `127.0.0.1` device) or a shared gateway, never a
///   user device;
/// - unparseable strings return `None` instead of counting as a device.
pub fn canonical_device_ip(raw: &str) -> Option<String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    let trimmed = raw.trim();
    let host = if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((ipv6, port_str)) = rest.rsplit_once("]:")
        && !port_str.is_empty()
        && port_str.bytes().all(|b| b.is_ascii_digit())
    {
        ipv6
    } else if let Some((ip_part, port_part)) = trimmed.rsplit_once(':')
        && !ip_part.contains(':')
        && ip_part.parse::<Ipv4Addr>().is_ok()
        && !port_part.is_empty()
        && port_part.bytes().all(|b| b.is_ascii_digit())
    {
        ip_part
    } else {
        trimmed
    };
    // Strip an IPv6 zone id (`fe80::1%eth0`); the address itself decides.
    let host = host.split('%').next().unwrap_or(host);

    fn countable_v4(ip: Ipv4Addr) -> Option<String> {
        let o = ip.octets();
        let cgnat = o[0] == 100 && (64..=127).contains(&o[1]);
        // L30: benchmarking / reserved ranges are never a real
        // device. Documentation ranges (TEST-NET, 2001:db8) stay
        // countable for now: node-side counting and the whole test
        // fixture corpus use them as stand-in public addresses, and
        // they never arrive from real traffic.
        let reserved = (o[0] == 192 && o[1] == 0 && o[2] == 0)
            || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
            || o[0] >= 240;
        if ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || cgnat
            || reserved
        {
            None
        } else {
            Some(ip.to_string())
        }
    }

    match host.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) => countable_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return countable_v4(v4);
            }
            let seg = ip.segments();
            if seg[..6] == [0; 6] && seg[6..] != [0, 0] && seg[6..] != [0, 1] {
                // Deprecated IPv4-compatible form `::1.2.3.4`.
                let v4 = Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return countable_v4(v4);
            }
            // L30: benchmarking 2001:2::/48 and discard-only
            // 100::/64 never count (documentation stays, see v4).
            let non_device = (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0);
            if ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || non_device
            {
                return None;
            }
            let network = Ipv6Addr::from([seg[0], seg[1], seg[2], seg[3], 0, 0, 0, 0]);
            Some(network.to_string())
        }
    }
}

/// Backwards-compatible wrapper: canonical device IP, or `""` when the
/// reported address must not count as a device (see [`canonical_device_ip`]).
pub fn normalize_device_ip(raw: &str) -> String {
    canonical_device_ip(raw).unwrap_or_default()
}

/// Device count for a set of canonical device IPs, pairing dual-stack
/// addresses: one physical device on a dual-stack network shows up as
/// one IPv4 address plus one IPv6 /64, and counting both made ordinary
/// users trip a 3-device limit with 3 real devices (one of them
/// dual-stack counted twice). IP data alone cannot prove which IPv4
/// and IPv6 addresses belong to the same device, so this is a bounded
/// heuristic, not an identity claim:
///
/// - IPv4 and IPv6 addresses pair up one-to-one, so the count is
///   `max(v4_count, v6_count)` (1 v4 + 1 v6 = 1 device,
///   3 v4 + 1 v6 = 3, 2 v4 + 2 v6 = 2);
/// - the count never drops below the larger single-stack count, so
///   single-stack sharing is unaffected (3 distinct IPv4 devices
///   still count 3) and at most half the addresses can ever be
///   discounted — exploiting it needs genuinely opposite-stack
///   devices, not just more devices;
/// - inputs must already be canonical ([`canonical_device_ip`]
///   output, deduplicated): IPv6 entries contain `:` and are /64
///   networks, IPv4 entries do not. The same rule is implemented in
///   the node-side gates (xbnode sing-box/xray, Aerion) so panel
///   display, alerts, `alivelist`, and node admission agree.
pub fn dual_stack_device_count<'a>(canonical_ips: impl IntoIterator<Item = &'a str>) -> u32 {
    let mut v4 = 0u32;
    let mut v6 = 0u32;
    for ip in canonical_ips {
        if ip.contains(':') {
            v6 = v6.saturating_add(1);
        } else {
            v4 = v4.saturating_add(1);
        }
    }
    v4.max(v6)
}

/// Storage backend for cross-node user device tracking (`v2_user_node_device` + optional Redis read cache).
pub trait DeviceStore: Send + Sync {
    /// Returns all `(field, unix_timestamp)` pairs for a user (`field` = `"{node_id}:{ip}"`).
    fn load_user_entries(&self, user_id: i64) -> BoxFuture<'_, AppResult<HashMap<String, i64>>>;

    /// Batch-loads `(field, unix_timestamp)` pairs for multiple users using Redis cache or a single PG query.
    fn load_users_entries_batch(
        &self,
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<HashMap<i64, HashMap<String, i64>>>> {
        let ids = user_ids.to_vec();
        Box::pin(async move {
            let mut out = HashMap::with_capacity(ids.len());
            for uid in ids {
                let entries = self.load_user_entries(uid).await?;
                if !entries.is_empty() {
                    out.insert(uid, entries);
                }
            }
            Ok(out)
        })
    }

    /// Replaces `node_id`'s entries for a single `user_id` with `ips` at `now_ts`.
    fn replace_user_node_ips<'a>(
        &'a self,
        user_id: i64,
        node_id: i64,
        ips: &'a [String],
        now_ts: i64,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Batch-replaces `node_id`'s active IPs for many reported `(user_id, normalized_ips)` pairs
    /// in a single transaction (2 bulk SQL statements instead of 2N per-user queries).
    fn replace_users_node_ips_batch(
        &self,
        node_id: i64,
        batch: &[(i64, Vec<String>)],
        now_ts: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        let owned = batch.to_vec();
        Box::pin(async move {
            for (uid, ips) in &owned {
                self.replace_user_node_ips(*uid, node_id, ips, now_ts)
                    .await?;
            }
            Ok(())
        })
    }

    /// Atomically replaces the COMPLETE active device snapshot for `node_id` in one batch
    /// and returns ALL affected user IDs (both newly reported and removed from this node).
    fn replace_node_device_snapshot_batch(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
        now_ts: i64,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let owned = reported.to_vec();
        Box::pin(async move {
            let old = self.load_node_devices(node_id).await?;
            let reported_ids: BTreeSet<i64> = owned.iter().map(|(uid, _)| *uid).collect();
            let mut affected = reported_ids.clone();
            for &old_uid in old.keys() {
                if !reported_ids.contains(&old_uid) {
                    self.remove_user_node_ips(node_id, old_uid).await?;
                    affected.insert(old_uid);
                }
            }
            self.replace_users_node_ips_batch(node_id, &owned, now_ts)
                .await?;
            Ok(affected.into_iter().collect())
        })
    }

    /// Returns all active `{user_id -> [ip, ...]}` entries previously reported by `node_id`.
    fn load_node_devices(
        &self,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<BTreeMap<i64, Vec<String>>>>;

    /// Removes all entries belonging to `node_id` for `user_id`.
    fn remove_user_node_ips(&self, node_id: i64, user_id: i64) -> BoxFuture<'_, AppResult<()>>;

    /// Clears ALL device entries reported by `node_id` in one batch statement and returns affected user IDs.
    fn clear_node_devices_batch(&self, node_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        Box::pin(async move {
            let old = self.load_node_devices(node_id).await?;
            let affected: Vec<i64> = old.keys().copied().collect();
            for &uid in &affected {
                self.remove_user_node_ips(node_id, uid).await?;
            }
            Ok(affected)
        })
    }

    /// Updates `v2_user.online_count` and `last_online_at` (with optional throttle).
    fn sync_user_online_count(&self, user_id: i64, count: u32) -> BoxFuture<'_, AppResult<()>>;

    /// Batch-updates `v2_user.online_count` and `last_online_at` for multiple users using
    /// process-local throttling and a single PostgreSQL `UNNEST` `UPDATE`.
    fn sync_users_online_count_batch(&self, counts: &[(i64, u32)]) -> BoxFuture<'_, AppResult<()>> {
        let list = counts.to_vec();
        Box::pin(async move {
            for (uid, cnt) in list {
                self.sync_user_online_count(uid, cnt).await?;
            }
            Ok(())
        })
    }

    /// Round-26 B26-P2-4 (`round26_online_version_snapshot`):
    /// allocate the online_count write version BEFORE the
    /// caller loads its device-entry snapshot. Version order
    /// must be snapshot order, not write-call order: with
    /// concurrent drain, a stale snapshot whose write landed
    /// second used to receive the larger version and overwrite
    /// the fresher count (and the throttled pending entry,
    /// landing stale up to 60s later via the flusher).
    fn next_online_version_round26(&self) -> i64 {
        0
    }

    /// Batch sync carrying a version allocated before the
    /// snapshot load (see above). Default ignores it.
    fn sync_users_online_count_batch_versioned_round26(
        &self,
        counts: &[(i64, u32)],
        _version: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        self.sync_users_online_count_batch(counts)
    }
}

/// Production PostgreSQL-first + optional Redis read-cache implementation of `DeviceStore`.
///
/// - **Writes** always execute in batches against PostgreSQL `v2_user_node_device` (1–2 SQL
///   statements per node report, never per-user SQL loops), then invalidate affected cache keys.
/// - **Reads** use Redis `MGET` when Redis caching is enabled (falling back automatically to PG
///   on miss or disconnect), or a short 3s process-local `moka` cache when Redis is disabled.
// (count, version, queued_at) for a coalesced online_count write.
type OnlineCountPending = (u32, i64, std::time::Instant);

pub struct PgRedisDeviceStore {
    db: PgPool,
    redis: RuntimeRedisCache,
    local_cache: Cache<i64, HashMap<String, i64>>,
    db_sync_throttle: Cache<i64, u32>,
    /// M19: per-user cache generation, bumped on invalidate; a load
    /// that started before invalidation must not write stale entries
    /// back into local/Redis cache.
    cache_generations: Arc<DashMap<i64, u64>>,
    /// R6 E-M16: generation values come from this global sequence
    /// and are never reused. Clearing the map (size bound) resets a
    /// user to 0, which can never equal an in-flight load's captured
    /// non-zero generation — the old per-user counters reset to the
    /// same small values and let stale loads write back.
    cache_generation_seq: Arc<std::sync::atomic::AtomicU64>,
    /// R6 E-M15: per-process random low bits for online_count
    /// versions so two replicas starting in the same millisecond do
    /// not mint identical versions for different counts.
    online_version_offset: i64,
    /// M18: latest online_count awaiting DB write per user
    /// (count, version, queued_at). Throttled increases coalesce here
    /// and a background flusher writes them once the throttle window
    /// passes, instead of being dropped until some later report.
    online_pending: Arc<std::sync::Mutex<HashMap<i64, OnlineCountPending>>>,
    online_flusher_running: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic version source seeded from wall-clock millis so
    /// versions stay comparable across restarts/replicas (clock skew
    /// between replicas remains a bounded residual).
    online_version_seq: Arc<std::sync::atomic::AtomicI64>,
}

/// Round-22 staging merge (`round22_online_count_zero_flush`):
/// a zero count is terminal truth (unbind/disconnect cleanup)
/// and always flushes immediately. Before, zero compared
/// against the throttle cache: when an earlier increase was
/// still throttled (cache still 0), the cleanup zero was
/// `0 < 0` = false and itself throttled, so online_count
/// residual 1 survived >=70s after device rows cleared
/// (staging round-20 evidence). Decreases and first writes
/// also flush now; only increases throttle.
fn online_count_flush_now_round22(cnt: u32, prev: Option<u32>) -> bool {
    cnt == 0 || prev.is_none_or(|prev| cnt < prev)
}

impl PgRedisDeviceStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        let local_cache = Cache::builder()
            .max_capacity(32_768)
            .time_to_live(Duration::from_secs(DEVICE_LOCAL_CACHE_TTL_SECS))
            .build();
        let db_sync_throttle = Cache::builder()
            .max_capacity(65_536)
            .time_to_live(Duration::from_secs(DB_THROTTLE_SECS))
            .build();
        Self {
            db,
            redis,
            local_cache,
            db_sync_throttle,
            cache_generations: Arc::new(DashMap::new()),
            cache_generation_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            online_version_offset: {
                use std::collections::hash_map::RandomState;
                use std::hash::{BuildHasher, Hasher};
                (RandomState::new().build_hasher().finish() % 1024) as i64
            },
            online_pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
            online_flusher_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            online_version_seq: Arc::new(std::sync::atomic::AtomicI64::new(
                Utc::now().timestamp_millis().saturating_mul(1024),
            )),
        }
    }

    fn cache_generation(&self, user_id: i64) -> u64 {
        self.cache_generations
            .get(&user_id)
            .map(|g| *g)
            .unwrap_or(0)
    }

    fn next_online_version(&self) -> i64 {
        let now_based = Utc::now()
            .timestamp_millis()
            .saturating_mul(1024)
            .saturating_add(self.online_version_offset);
        self.online_version_seq
            .fetch_max(now_based, std::sync::atomic::Ordering::AcqRel);
        self.online_version_seq
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    fn cache_key(user_id: i64) -> String {
        format!("{DEVICE_CACHE_PREFIX}{user_id}")
    }

    async fn invalidate_user_caches(&self, user_ids: &[i64]) {
        if user_ids.is_empty() {
            return;
        }
        // M19: bump generations BEFORE deleting so in-flight loads
        // holding pre-invalidation data discard instead of rewriting.
        for &uid in user_ids {
            let generation = self
                .cache_generation_seq
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                + 1;
            self.cache_generations.insert(uid, generation);
        }
        if self.cache_generations.len() > 262_144 {
            // T5/B-M3: evict only old generations, never wholesale
            // clear (which reset in-flight loads to generation 0).
            let cutoff = self
                .cache_generation_seq
                .load(std::sync::atomic::Ordering::Acquire)
                .saturating_sub(100_000);
            self.cache_generations.retain(|_, g| *g > cutoff);
        }
        for &uid in user_ids {
            self.local_cache.invalidate(&uid).await;
        }
        if self.redis.is_enabled() {
            let keys: Vec<String> = user_ids.iter().map(|&uid| Self::cache_key(uid)).collect();
            self.redis.del_many(&keys).await;
        }
    }

    async fn fetch_users_entries_from_pg(
        &self,
        user_ids: &[i64],
    ) -> AppResult<HashMap<i64, HashMap<String, i64>>> {
        if user_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows: Vec<(i64, i64, String, i64)> = sqlx::query_as(
            r#"
            SELECT user_id, node_id, ip, EXTRACT(EPOCH FROM last_seen_at)::bigint
            FROM v2_user_node_device
            WHERE user_id = ANY($1)
              AND last_seen_at >= NOW() - make_interval(secs => $2)
            "#,
        )
        .bind(user_ids)
        .bind(DEVICE_TTL_SECS as f64)
        .fetch_all(&self.db)
        .await?;

        let mut out: HashMap<i64, HashMap<String, i64>> = HashMap::with_capacity(user_ids.len());
        for (uid, nid, ip, ts) in rows {
            out.entry(uid)
                .or_default()
                .insert(format!("{nid}:{ip}"), ts);
        }
        Ok(out)
    }
}

impl DeviceStore for PgRedisDeviceStore {
    fn load_user_entries(&self, user_id: i64) -> BoxFuture<'_, AppResult<HashMap<String, i64>>> {
        Box::pin(async move {
            let mut map = self.load_users_entries_batch(&[user_id]).await?;
            Ok(map.remove(&user_id).unwrap_or_default())
        })
    }

    fn load_users_entries_batch(
        &self,
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<HashMap<i64, HashMap<String, i64>>>> {
        let mut unique_ids = user_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        Box::pin(async move {
            if unique_ids.is_empty() {
                return Ok(HashMap::new());
            }

            // 1. Optional shared Redis read-through cache when enabled & healthy
            if self.redis.is_enabled() {
                let keys: Vec<String> =
                    unique_ids.iter().map(|&uid| Self::cache_key(uid)).collect();
                if let Some(cached_vals) = self.redis.mget_strings(&keys).await {
                    let mut out: HashMap<i64, HashMap<String, i64>> =
                        HashMap::with_capacity(unique_ids.len());
                    let mut miss_ids = Vec::new();
                    for (&uid, raw_opt) in unique_ids.iter().zip(cached_vals) {
                        if let Some(raw) = raw_opt
                            && let Ok(parsed) = serde_json::from_str::<HashMap<String, i64>>(&raw)
                        {
                            if !parsed.is_empty() {
                                out.insert(uid, parsed);
                            }
                            continue;
                        }
                        miss_ids.push(uid);
                    }
                    if !miss_ids.is_empty() {
                        let gens: HashMap<i64, u64> = miss_ids
                            .iter()
                            .map(|&uid| (uid, self.cache_generation(uid)))
                            .collect();
                        let pg_map = self.fetch_users_entries_from_pg(&miss_ids).await?;
                        let mut to_cache = Vec::with_capacity(miss_ids.len());
                        for &uid in &miss_ids {
                            let entries = pg_map.get(&uid).cloned().unwrap_or_default();
                            if self.cache_generation(uid) == gens[&uid]
                                && let Ok(encoded) = serde_json::to_string(&entries)
                            {
                                to_cache.push((
                                    Self::cache_key(uid),
                                    encoded,
                                    DEVICE_REDIS_CACHE_TTL_SECS,
                                ));
                            }
                            if !entries.is_empty() {
                                out.insert(uid, entries);
                            }
                        }
                        self.redis.set_strings_ex_batch(&to_cache).await;
                    }
                    return Ok(out);
                }
            }

            // 2. PostgreSQL + short 3s process-local cache when Redis is disabled or in fallback
            let mut out: HashMap<i64, HashMap<String, i64>> =
                HashMap::with_capacity(unique_ids.len());
            let mut miss_ids = Vec::new();
            for &uid in &unique_ids {
                if let Some(entries) = self.local_cache.get(&uid).await {
                    if !entries.is_empty() {
                        out.insert(uid, entries);
                    }
                } else {
                    miss_ids.push(uid);
                }
            }
            if !miss_ids.is_empty() {
                let gens: HashMap<i64, u64> = miss_ids
                    .iter()
                    .map(|&uid| (uid, self.cache_generation(uid)))
                    .collect();
                let pg_map = self.fetch_users_entries_from_pg(&miss_ids).await?;
                for &uid in &miss_ids {
                    let entries = pg_map.get(&uid).cloned().unwrap_or_default();
                    if self.cache_generation(uid) == gens[&uid] {
                        self.local_cache.insert(uid, entries.clone()).await;
                    }
                    if !entries.is_empty() {
                        out.insert(uid, entries);
                    }
                }
            }
            Ok(out)
        })
    }

    fn replace_user_node_ips<'a>(
        &'a self,
        user_id: i64,
        node_id: i64,
        ips: &'a [String],
        now_ts: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        let owned = vec![(user_id, ips.to_vec())];
        Box::pin(async move {
            self.replace_users_node_ips_batch(node_id, &owned, now_ts)
                .await
        })
    }

    fn replace_users_node_ips_batch(
        &self,
        node_id: i64,
        batch: &[(i64, Vec<String>)],
        now_ts: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        // Coalesce duplicate user_ids and deduplicate IPs so ON CONFLICT DO UPDATE never collides
        let mut coalesced: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
        for (uid, ips) in batch {
            // R6 E-M14: duplicate uid entries (e.g. "10" and "010"
            // aliases) UNION instead of last-wins discarding the
            // earlier entry's devices.
            let set = coalesced.entry(*uid).or_default();
            for ip in ips {
                // T5/E4: cap AFTER alias union.
                if set.len() >= 64 && !set.contains(ip) {
                    continue;
                }
                set.insert(ip.clone());
            }
        }
        Box::pin(async move {
            if coalesced.is_empty() {
                return Ok(());
            }
            let reported_uids: Vec<i64> = coalesced.keys().copied().collect();
            let mut ins_uids = Vec::new();
            let mut ins_ips = Vec::new();
            for (&uid, ips) in &coalesced {
                for ip in ips {
                    ins_uids.push(uid);
                    ins_ips.push(ip.clone());
                }
            }

            let mut tx = self.db.begin().await?;
            let mut mutated_uids: BTreeSet<i64> = BTreeSet::new();
            if ins_uids.is_empty() {
                let del_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH del AS (
                        DELETE FROM v2_user_node_device
                        WHERE node_id = $1 AND user_id = ANY($2)
                        RETURNING user_id
                    )
                    SELECT DISTINCT user_id FROM del
                    "#,
                )
                .bind(node_id)
                .bind(&reported_uids)
                .fetch_all(&mut *tx)
                .await?;
                mutated_uids.extend(del_uids);
            } else {
                let del_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH del AS (
                        DELETE FROM v2_user_node_device d
                        WHERE d.node_id = $1
                          AND d.user_id = ANY($2::bigint[])
                          AND NOT EXISTS (
                              SELECT 1
                              FROM UNNEST($3::bigint[], $4::text[]) AS inc(uid, ip)
                              WHERE inc.uid = d.user_id AND inc.ip = d.ip
                          )
                        RETURNING d.user_id
                    )
                    SELECT DISTINCT user_id FROM del
                    "#,
                )
                .bind(node_id)
                .bind(&reported_uids)
                .bind(&ins_uids)
                .bind(&ins_ips)
                .fetch_all(&mut *tx)
                .await?;
                mutated_uids.extend(del_uids);

                // Debounce unchanged heartbeat writes: inserts happen immediately, while existing
                // `(node_id, user_id, ip)` rows only refresh `last_seen_at` once >= 60s stale.
                let upserted_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH upserted AS (
                        INSERT INTO v2_user_node_device (user_id, node_id, ip, last_seen_at)
                        SELECT inc.uid, $1, inc.ip, to_timestamp($4::double precision)
                        FROM UNNEST($2::bigint[], $3::text[]) AS inc(uid, ip)
                        ON CONFLICT (node_id, user_id, ip)
                        DO UPDATE SET last_seen_at = EXCLUDED.last_seen_at
                        WHERE v2_user_node_device.last_seen_at < EXCLUDED.last_seen_at - make_interval(secs => $5)
                        RETURNING user_id
                    )
                    SELECT DISTINCT user_id FROM upserted
                    "#,
                )
                .bind(node_id)
                .bind(&ins_uids)
                .bind(&ins_ips)
                .bind(now_ts as f64)
                .bind(DEVICE_HEARTBEAT_REFRESH_SECS)
                .fetch_all(&mut *tx)
                .await?;
                mutated_uids.extend(upserted_uids);
            }
            tx.commit().await?;

            if !mutated_uids.is_empty() {
                let invalidated: Vec<i64> = mutated_uids.into_iter().collect();
                self.invalidate_user_caches(&invalidated).await;
            }
            Ok(())
        })
    }

    fn replace_node_device_snapshot_batch(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
        now_ts: i64,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let mut coalesced: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
        for (uid, ips) in reported {
            let set = coalesced.entry(*uid).or_default();
            for ip in ips {
                set.insert(ip.clone());
            }
        }
        Box::pin(async move {
            let mut ins_uids = Vec::new();
            let mut ins_ips = Vec::new();
            for (&uid, ips) in &coalesced {
                for ip in ips {
                    ins_uids.push(uid);
                    ins_ips.push(ip.clone());
                }
            }

            let mut tx = self.db.begin().await?;
            let mut affected: BTreeSet<i64> = BTreeSet::new();
            if ins_uids.is_empty() {
                let removed_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH del AS (
                        DELETE FROM v2_user_node_device WHERE node_id = $1 RETURNING user_id
                    )
                    SELECT DISTINCT user_id FROM del
                    "#,
                )
                .bind(node_id)
                .fetch_all(&mut *tx)
                .await?;
                affected.extend(removed_uids);
            } else {
                let del_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH del AS (
                        DELETE FROM v2_user_node_device d
                        WHERE d.node_id = $1
                          AND NOT EXISTS (
                              SELECT 1
                              FROM UNNEST($2::bigint[], $3::text[]) AS inc(uid, ip)
                              WHERE inc.uid = d.user_id AND inc.ip = d.ip
                          )
                        RETURNING d.user_id
                    )
                    SELECT DISTINCT user_id FROM del
                    "#,
                )
                .bind(node_id)
                .bind(&ins_uids)
                .bind(&ins_ips)
                .fetch_all(&mut *tx)
                .await?;
                affected.extend(del_uids);

                // Debounce unchanged heartbeat writes (>= 60s refresh window) while applying new
                // connections immediately and returning only actually inserted/refreshed users.
                let upserted_uids: Vec<i64> = sqlx::query_scalar(
                    r#"
                    WITH upserted AS (
                        INSERT INTO v2_user_node_device (user_id, node_id, ip, last_seen_at)
                        SELECT inc.uid, $1, inc.ip, to_timestamp($4::double precision)
                        FROM UNNEST($2::bigint[], $3::text[]) AS inc(uid, ip)
                        ON CONFLICT (node_id, user_id, ip)
                        DO UPDATE SET last_seen_at = EXCLUDED.last_seen_at
                        WHERE v2_user_node_device.last_seen_at < EXCLUDED.last_seen_at - make_interval(secs => $5)
                        RETURNING user_id
                    )
                    SELECT DISTINCT user_id FROM upserted
                    "#,
                )
                .bind(node_id)
                .bind(&ins_uids)
                .bind(&ins_ips)
                .bind(now_ts as f64)
                .bind(DEVICE_HEARTBEAT_REFRESH_SECS)
                .fetch_all(&mut *tx)
                .await?;
                affected.extend(upserted_uids);
            }
            tx.commit().await?;

            let affected_vec: Vec<i64> = affected.into_iter().collect();
            if !affected_vec.is_empty() {
                self.invalidate_user_caches(&affected_vec).await;
            }
            Ok(affected_vec)
        })
    }

    fn load_node_devices(
        &self,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<BTreeMap<i64, Vec<String>>>> {
        Box::pin(async move {
            let rows: Vec<(i64, String)> = sqlx::query_as(
                r#"
                SELECT user_id, ip
                FROM v2_user_node_device
                WHERE node_id = $1
                  AND last_seen_at >= NOW() - make_interval(secs => $2)
                ORDER BY user_id ASC, ip ASC
                "#,
            )
            .bind(node_id)
            .bind(DEVICE_TTL_SECS as f64)
            .fetch_all(&self.db)
            .await?;

            let mut out: BTreeMap<i64, Vec<String>> = BTreeMap::new();
            for (uid, ip) in rows {
                out.entry(uid).or_default().push(ip);
            }
            Ok(out)
        })
    }

    fn remove_user_node_ips(&self, node_id: i64, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            sqlx::query("DELETE FROM v2_user_node_device WHERE node_id = $1 AND user_id = $2")
                .bind(node_id)
                .bind(user_id)
                .execute(&self.db)
                .await?;
            self.invalidate_user_caches(&[user_id]).await;
            Ok(())
        })
    }

    fn clear_node_devices_batch(&self, node_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        Box::pin(async move {
            let affected: Vec<i64> = sqlx::query_scalar(
                r#"
                WITH del AS (
                    DELETE FROM v2_user_node_device WHERE node_id = $1 RETURNING user_id
                )
                SELECT DISTINCT user_id FROM del
                "#,
            )
            .bind(node_id)
            .fetch_all(&self.db)
            .await?;
            self.invalidate_user_caches(&affected).await;
            Ok(affected)
        })
    }

    fn sync_user_online_count(&self, user_id: i64, count: u32) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.sync_users_online_count_batch(&[(user_id, count)])
                .await
        })
    }

    fn next_online_version_round26(&self) -> i64 {
        self.next_online_version()
    }

    fn sync_users_online_count_batch_versioned_round26(
        &self,
        counts: &[(i64, u32)],
        version: i64,
    ) -> BoxFuture<'_, AppResult<()>> {
        self.sync_users_online_count_batch_inner_round26(counts, Some(version))
    }

    fn sync_users_online_count_batch(&self, counts: &[(i64, u32)]) -> BoxFuture<'_, AppResult<()>> {
        self.sync_users_online_count_batch_inner_round26(counts, None)
    }
}

impl PgRedisDeviceStore {
    fn sync_users_online_count_batch_inner_round26(
        &self,
        counts: &[(i64, u32)],
        snapshot_version: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        let list = counts.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(());
            }
            let mut deduped: BTreeMap<i64, u32> = BTreeMap::new();
            for (uid, cnt) in list {
                deduped.insert(uid, cnt);
            }
            // M18: record latest value per user first (coalescing),
            // then flush what the throttle allows now; the rest stays
            // pending for the background flusher instead of being
            // dropped. Decreases always flush immediately.
            let mut flush_now: Vec<(i64, u32, i64)> = Vec::new();
            let mut has_throttled = false;
            for (uid, cnt) in deduped {
                let version = snapshot_version
                    .filter(|v| *v > 0)
                    .unwrap_or_else(|| self.next_online_version());
                if let Ok(mut pending) = self.online_pending.lock() {
                    // Round-26 B26-P2-4: a stale snapshot must
                    // not overwrite a newer pending entry (the
                    // flusher would land it up to 60s later).
                    let newer_pending = pending
                        .get(&uid)
                        .is_some_and(|(_, pending_version, _)| *pending_version > version);
                    if !newer_pending {
                        pending.insert(uid, (cnt, version, std::time::Instant::now()));
                    }
                }
                let prev = self.db_sync_throttle.get(&uid).await;
                if online_count_flush_now_round22(cnt, prev) {
                    flush_now.push((uid, cnt, version));
                } else {
                    has_throttled = true;
                }
            }
            if !flush_now.is_empty()
                && let Err(err) = self.flush_online_counts(&flush_now).await
            {
                // R6 E-M15: pending entries must not strand until
                // some later sync — hand them to the flusher even
                // when nothing was throttled, then report the error.
                self.ensure_online_flusher();
                return Err(err);
            }
            if has_throttled {
                self.ensure_online_flusher();
            }
            Ok(())
        })
    }
}

impl PgRedisDeviceStore {
    /// Writes online counts with a version guard (M18): an older
    /// coalesced write can never overwrite a newer one, in-process or
    /// cross-replica. Throttle state is recorded only AFTER the DB
    /// write succeeds, and pending entries are cleared only when
    /// their version is the one just written.
    async fn flush_online_counts(&self, rows: &[(i64, u32, i64)]) -> AppResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let uids: Vec<i64> = rows.iter().map(|r| r.0).collect();
        let cnts: Vec<i32> = rows
            .iter()
            .map(|r| i32::try_from(r.1).unwrap_or(i32::MAX))
            .collect();
        let vers: Vec<i64> = rows.iter().map(|r| r.2).collect();
        // R6 E-M15: RETURNING tells us which rows the version guard
        // actually applied. Throttle state is recorded only for
        // those; a rejected row means a newer write already landed
        // (its count wins), so the pending entry is obsolete and
        // dropped — but never silently recorded as if we wrote it.
        let applied: Vec<i64> = sqlx::query_scalar(
            r#"
            UPDATE v2_user AS u
            SET online_count = batch.cnt,
                online_count_version = batch.ver,
                last_online_at = CASE WHEN batch.cnt > 0 THEN NOW() ELSE u.last_online_at END
            FROM UNNEST($1::bigint[], $2::int4[], $3::bigint[]) AS batch(uid, cnt, ver)
            WHERE u.id = batch.uid
              AND u.online_count_version < batch.ver
            RETURNING u.id
            "#,
        )
        .bind(&uids)
        .bind(&cnts)
        .bind(&vers)
        .fetch_all(&self.db)
        .await?;
        let applied_set: std::collections::HashSet<i64> = applied.into_iter().collect();
        for &(uid, cnt, version) in rows {
            if applied_set.contains(&uid) {
                self.db_sync_throttle.insert(uid, cnt).await;
            }
            if let Ok(mut pending) = self.online_pending.lock()
                && pending.get(&uid).is_some_and(|(_, v, _)| *v == version)
            {
                pending.remove(&uid);
            }
        }
        Ok(())
    }

    /// Background flusher for throttled online_count increases (M18):
    /// wakes every second, writes pending entries whose throttle
    /// window has passed (or that decreased), and exits when the
    /// pending map drains.
    fn ensure_online_flusher(&self) {
        use std::sync::atomic::Ordering;
        if self
            .online_flusher_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let db = self.db.clone();
        let throttle = self.db_sync_throttle.clone();
        let pending = Arc::clone(&self.online_pending);
        let running = Arc::clone(&self.online_flusher_running);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let snapshot: Vec<(i64, u32, i64, std::time::Instant)> = match pending.lock() {
                    Ok(map) => map
                        .iter()
                        .map(|(&uid, &(cnt, ver, queued_at))| (uid, cnt, ver, queued_at))
                        .collect(),
                    Err(_) => Vec::new(),
                };
                if snapshot.is_empty() {
                    running.store(false, Ordering::Release);
                    // Re-check after clearing the flag: an insert that
                    // raced us must not be stranded.
                    let stranded = pending.lock().map(|m| !m.is_empty()).unwrap_or(false);
                    if stranded
                        && running
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        continue;
                    }
                    break;
                }
                let mut due = Vec::new();
                for (uid, cnt, ver, queued_at) in snapshot {
                    // R6 E-M15: queued over a minute => due regardless
                    // of the throttle cache state.
                    let long_queued = queued_at.elapsed() > Duration::from_secs(60);
                    let prev = throttle.get(&uid).await;
                    if long_queued || online_count_flush_now_round22(cnt, prev) {
                        due.push((uid, cnt, ver));
                    }
                }
                if due.is_empty() {
                    continue;
                }
                let uids: Vec<i64> = due.iter().map(|r| r.0).collect();
                let cnts: Vec<i32> = due
                    .iter()
                    .map(|r| i32::try_from(r.1).unwrap_or(i32::MAX))
                    .collect();
                let vers: Vec<i64> = due.iter().map(|r| r.2).collect();
                let res: Result<Vec<i64>, sqlx::Error> = sqlx::query_scalar(
                    r#"
                    UPDATE v2_user AS u
                    SET online_count = batch.cnt,
                        online_count_version = batch.ver,
                        last_online_at = CASE WHEN batch.cnt > 0 THEN NOW() ELSE u.last_online_at END
                    FROM UNNEST($1::bigint[], $2::int4[], $3::bigint[]) AS batch(uid, cnt, ver)
                    WHERE u.id = batch.uid
                      AND u.online_count_version < batch.ver
                    RETURNING u.id
                    "#,
                )
                .bind(&uids)
                .bind(&cnts)
                .bind(&vers)
                .fetch_all(&db)
                .await;
                match res {
                    Ok(applied) => {
                        let applied_set: std::collections::HashSet<i64> =
                            applied.into_iter().collect();
                        for &(uid, cnt, version) in &due {
                            if applied_set.contains(&uid) {
                                throttle.insert(uid, cnt).await;
                            }
                            if let Ok(mut map) = pending.lock()
                                && map.get(&uid).is_some_and(|(_, v, _)| *v == version)
                            {
                                map.remove(&uid);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "online_count background flush failed; retrying");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });
    }
}

/// Lock-free `DashMap` in-memory implementation of `DeviceStore` for deterministic unit & WS tests.
#[derive(Default)]
pub struct InMemoryDeviceStore {
    /// `user_id -> ("{node_id}:{ip}" -> timestamp)`
    entries: DashMap<i64, HashMap<String, i64>>,
    pub online_counts: DashMap<i64, u32>,
}

impl DeviceStore for InMemoryDeviceStore {
    fn load_user_entries(&self, user_id: i64) -> BoxFuture<'_, AppResult<HashMap<String, i64>>> {
        let map = self
            .entries
            .get(&user_id)
            .map(|r| r.value().clone())
            .unwrap_or_default();
        Box::pin(async move { Ok(map) })
    }

    fn replace_user_node_ips<'a>(
        &'a self,
        user_id: i64,
        node_id: i64,
        ips: &'a [String],
        now_ts: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        let prefix = format!("{node_id}:");
        let mut entry = self.entries.entry(user_id).or_default();
        entry.retain(|k, _| !k.starts_with(&prefix));
        for ip in ips {
            entry.insert(format!("{node_id}:{ip}"), now_ts);
        }
        drop(entry);
        Box::pin(async { Ok(()) })
    }

    fn load_node_devices(
        &self,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<BTreeMap<i64, Vec<String>>>> {
        let prefix = format!("{node_id}:");
        let mut out = BTreeMap::new();
        for item in &self.entries {
            let uid = *item.key();
            let mut ips: Vec<String> = item
                .value()
                .keys()
                .filter_map(|f| f.strip_prefix(&prefix).map(str::to_string))
                .collect();
            ips.sort();
            if !ips.is_empty() {
                out.insert(uid, ips);
            }
        }
        Box::pin(async move { Ok(out) })
    }

    fn remove_user_node_ips(&self, node_id: i64, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let prefix = format!("{node_id}:");
        if let Some(mut entry) = self.entries.get_mut(&user_id) {
            entry.retain(|k, _| !k.starts_with(&prefix));
        }
        Box::pin(async { Ok(()) })
    }

    fn sync_user_online_count(&self, user_id: i64, count: u32) -> BoxFuture<'_, AppResult<()>> {
        self.online_counts.insert(user_id, count);
        Box::pin(async { Ok(()) })
    }
}

/// Round-21 B21-P2-1 (`round21_clear_partial_affected`):
/// clear outcome distinguishing "rows deleted, follow-up
/// failed" (affected set known, caller must broadcast +
/// re-record with it) from a clean failure (nothing deleted,
/// plain retry is correct).
pub enum ClearOutcomeRound21 {
    Done(Vec<i64>),
    /// Round-28 B28-P2-1 (`round28_clear_skipped`):
    /// still_valid was false inside the node lock --
    /// NOTHING was cleared. Callers must not consume the
    /// obligation (drain/retry/prepare used to read this
    /// as Done(empty) and drop the true birth/kind).
    Skipped,
    Partial {
        affected: Vec<i64>,
        error: crate::error::AppError,
    },
    Failed(crate::error::AppError),
}

/// Round-29 B29-P2-2 (`round29_snapshot_partial_outcome`):
/// snapshot/batch write outcome. `Partial` = rows already
/// replaced, count sync failed -- caller must record a
/// ResyncOnly obligation with the affected set, NEVER a
/// ClearNeeded (that cleared the current snapshot rows).
/// `Failed` = replace itself failed, nothing landed.
/// `Stale` = still_valid false inside the node lock.
pub enum SnapshotOutcomeRound29 {
    Done,
    Stale,
    Partial {
        affected: Vec<i64>,
        error: crate::error::AppError,
    },
    Failed(crate::error::AppError),
}

/// Cross-node online device state manager (`App\Services\DeviceStateService`).
#[derive(Clone)]
pub struct DeviceStateService {
    store: Arc<dyn DeviceStore>,
    /// T5/B-M3: per-node serialisation of clear vs snapshot/report
    /// (in-process; cross-replica remains last-writer by TTL).
    node_locks: Arc<DashMap<i64, Arc<tokio::sync::Mutex<()>>>>,
}

impl DeviceStateService {
    pub fn new(store: Arc<dyn DeviceStore>) -> Self {
        Self {
            store,
            node_locks: Arc::new(DashMap::new()),
        }
    }

    fn node_lock(&self, node_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        // Round-8 B8-P2-6: opportunistic prune so the map does not
        // grow unboundedly across node churn (locks nobody holds
        // besides the map itself are dropped).
        if self.node_locks.len() > 4096 {
            self.node_locks
                .retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        self.node_locks
            .entry(node_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn from_pg_redis(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self::new(Arc::new(PgRedisDeviceStore::new(db, redis)))
    }

    /// Records the active IP set of `user_id` on `node_id` (used by single-user updates).
    /// Enforces `<= 64` unique IPs per user/node and `<= 64` bytes per IP string (`H8`).
    pub async fn set_devices(
        &self,
        user_id: i64,
        node_id: i64,
        raw_ips: &[String],
    ) -> AppResult<()> {
        self.set_devices_batch(node_id, &[(user_id, raw_ips.to_vec())])
            .await
    }

    pub async fn get_node_devices(&self, node_id: i64) -> AppResult<BTreeMap<i64, Vec<String>>> {
        self.store.load_node_devices(node_id).await
    }

    pub async fn remove_node_devices(&self, node_id: i64, user_id: i64) -> AppResult<()> {
        self.store.remove_user_node_ips(node_id, user_id).await?;
        // Round-26 B26-P2-4: version before the snapshot load.
        let version = self.store.next_online_version_round26();
        let total = self.get_device_count(user_id).await?;
        self.store
            .sync_users_online_count_batch_versioned_round26(&[(user_id, total)], version)
            .await
    }

    /// Clears all device records reported by `node_id` in one batch (invoked on WS connect/disconnect).
    pub async fn clear_all_node_devices(&self, node_id: i64) -> AppResult<Vec<i64>> {
        self.clear_all_node_devices_if(node_id, || true).await
    }

    /// Round-5 U3: clear only if `still_valid` holds INSIDE the
    /// per-node lock. The old shape checked ownership/online in
    /// ws.rs, then awaited the lock; a reconnect could register and
    /// report fresh devices in between and the stale clear then
    /// deleted them. Callers pass e.g. "still owned by my conn" or
    /// "node still offline".
    pub async fn clear_all_node_devices_if(
        &self,
        node_id: i64,
        still_valid: impl FnOnce() -> bool,
    ) -> AppResult<Vec<i64>> {
        match self
            .clear_all_node_devices_if_round21(node_id, still_valid)
            .await
        {
            ClearOutcomeRound21::Done(affected) => Ok(affected),
            ClearOutcomeRound21::Skipped => Ok(Vec::new()),
            ClearOutcomeRound21::Partial { error, .. } => Err(error),
            ClearOutcomeRound21::Failed(error) => Err(error),
        }
    }

    /// Round-21 B21-P2-1 (`round21_clear_partial_affected`):
    /// the delete commits before load/sync run, so a failure
    /// there used to surface as a plain Err and the caller's
    /// retry read an empty affected set as success -- the
    /// peer broadcast and online_count sync were silently
    /// lost and the pending obligation already consumed.
    /// Load/sync now retry bounded INSIDE the clear (affected
    /// retained across steps), and a still-failing partial
    /// carries the affected user set back to the caller so it
    /// can broadcast and re-record the obligation WITH the
    /// affected set (a bare re-run would clear nothing and
    /// never resync counts).
    pub async fn clear_all_node_devices_if_round21(
        &self,
        node_id: i64,
        still_valid: impl FnOnce() -> bool,
    ) -> ClearOutcomeRound21 {
        let lock = self.node_lock(node_id);
        let _guard = lock.lock().await;
        if !still_valid() {
            return ClearOutcomeRound21::Skipped;
        }
        let affected = match self.store.clear_node_devices_batch(node_id).await {
            Ok(affected) => affected,
            Err(error) => return ClearOutcomeRound21::Failed(error),
        };
        if affected.is_empty() {
            return ClearOutcomeRound21::Done(affected);
        }
        match self.sync_online_counts_for_users_round21(&affected).await {
            Ok(()) => ClearOutcomeRound21::Done(affected),
            Err(error) => ClearOutcomeRound21::Partial { affected, error },
        }
    }

    /// Round-21 B21-P2-1 (`round21_clear_partial_affected`):
    /// recompute + sync online_count for a known affected set,
    /// bounded retry. Used by the clear above and by pending
    /// obligations re-recorded with their affected set.
    pub async fn sync_online_counts_for_users_round21(&self, user_ids: &[i64]) -> AppResult<()> {
        if user_ids.is_empty() {
            return Ok(());
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = async {
                // Round-26 B26-P2-4: version BEFORE snapshot.
                let version = self.store.next_online_version_round26();
                let entries_map = self.store.load_users_entries_batch(user_ids).await?;
                let now_ts = Utc::now().timestamp();
                let counts: Vec<(i64, u32)> = user_ids
                    .iter()
                    .map(|&uid| {
                        let cnt = entries_map
                            .get(&uid)
                            .map(|m| Self::count_active_ips(m, now_ts))
                            .unwrap_or(0);
                        (uid, cnt)
                    })
                    .collect();
                self.store
                    .sync_users_online_count_batch_versioned_round26(&counts, version)
                    .await
            }
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(error) if attempt < 3 => {
                    tokio::time::sleep(std::time::Duration::from_millis(50 * attempt)).await;
                    let _ = error;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Applies a full per-node device snapshot diff (`NodeEventHandlers::handleDeviceReport`)
    /// using single-transaction batch writes, batched reads, and a single bulk DB online-count update.
    pub async fn apply_node_device_snapshot(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
    ) -> AppResult<()> {
        self.apply_node_device_snapshot_if_round28(node_id, reported, || true)
            .await
            .map(|_| ())
    }

    /// Round-28 B28-P2-3 (`round28_report_receive_order`):
    /// still_valid is re-checked INSIDE the node lock, so a
    /// stale report that queued behind a newer snapshot /
    /// clear is dropped (Ok(false)) instead of landing last
    /// and resurrecting removed rows.
    pub async fn apply_node_device_snapshot_if_round28(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
        still_valid: impl FnOnce() -> bool,
    ) -> AppResult<bool> {
        match self
            .apply_node_device_snapshot_if_round29(node_id, reported, still_valid)
            .await
        {
            SnapshotOutcomeRound29::Done => Ok(true),
            SnapshotOutcomeRound29::Stale => Ok(false),
            SnapshotOutcomeRound29::Partial { error, .. } => Err(error),
            SnapshotOutcomeRound29::Failed(error) => Err(error),
        }
    }

    /// Round-29 B29-P2-2: three-state snapshot apply.
    pub async fn apply_node_device_snapshot_if_round29(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
        still_valid: impl FnOnce() -> bool,
    ) -> SnapshotOutcomeRound29 {
        let lock = self.node_lock(node_id);
        let _guard = lock.lock().await;
        if !still_valid() {
            return SnapshotOutcomeRound29::Stale;
        }
        let now_ts = Utc::now().timestamp();
        let normalized_batch: Vec<(i64, Vec<String>)> = reported
            .iter()
            .map(|(&uid, raw_ips)| (uid, Self::normalize_ip_slice(raw_ips)))
            .collect();
        let affected = match self
            .store
            .replace_node_device_snapshot_batch(node_id, &normalized_batch, now_ts)
            .await
        {
            Ok(affected) => affected,
            Err(error) => return SnapshotOutcomeRound29::Failed(error),
        };
        // R6 E-M14: sync reported + affected.
        let mut uid_list: Vec<i64> = reported.keys().copied().collect();
        uid_list.extend(affected);
        uid_list.sort_unstable();
        uid_list.dedup();
        if !uid_list.is_empty() {
            let version = self.store.next_online_version_round26();
            let entries_map = match self.store.load_users_entries_batch(&uid_list).await {
                Ok(map) => map,
                Err(error) => {
                    return SnapshotOutcomeRound29::Partial {
                        affected: uid_list,
                        error,
                    };
                }
            };
            let counts: Vec<(i64, u32)> = uid_list
                .iter()
                .map(|&uid| {
                    let cnt = entries_map
                        .get(&uid)
                        .map(|m| Self::count_active_ips(m, now_ts))
                        .unwrap_or(0);
                    (uid, cnt)
                })
                .collect();
            if let Err(error) = self
                .store
                .sync_users_online_count_batch_versioned_round26(&counts, version)
                .await
            {
                return SnapshotOutcomeRound29::Partial {
                    affected: uid_list,
                    error,
                };
            }
        }
        SnapshotOutcomeRound29::Done
    }

    /// Batch-updates active IPs for multiple users reported by HTTP `POST /UniProxy/alive`
    /// in a single transaction (2 bulk SQL statements total) + bulk online-count sync.
    pub async fn set_devices_batch(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
    ) -> AppResult<()> {
        self.set_devices_batch_if_round28(node_id, reported, || true)
            .await
            .map(|_| ())
    }

    /// Round-28 B28-P2-3: see snapshot variant.
    pub async fn set_devices_batch_if_round28(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
        still_valid: impl FnOnce() -> bool,
    ) -> AppResult<bool> {
        match self
            .set_devices_batch_if_round29(node_id, reported, still_valid)
            .await
        {
            SnapshotOutcomeRound29::Done => Ok(true),
            SnapshotOutcomeRound29::Stale => Ok(false),
            SnapshotOutcomeRound29::Partial { error, .. } => Err(error),
            SnapshotOutcomeRound29::Failed(error) => Err(error),
        }
    }

    /// Round-29 B29-P2-2: three-state batch upsert.
    pub async fn set_devices_batch_if_round29(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
        still_valid: impl FnOnce() -> bool,
    ) -> SnapshotOutcomeRound29 {
        if reported.is_empty() {
            return SnapshotOutcomeRound29::Done;
        }
        let lock = self.node_lock(node_id);
        let _guard = lock.lock().await;
        if !still_valid() {
            return SnapshotOutcomeRound29::Stale;
        }
        let now_ts = Utc::now().timestamp();
        let normalized_batch: Vec<(i64, Vec<String>)> = reported
            .iter()
            .map(|(uid, raw_ips)| (*uid, Self::normalize_ip_slice(raw_ips)))
            .collect();
        let uids: Vec<i64> = normalized_batch.iter().map(|(uid, _)| *uid).collect();
        if let Err(error) = self
            .store
            .replace_users_node_ips_batch(node_id, &normalized_batch, now_ts)
            .await
        {
            return SnapshotOutcomeRound29::Failed(error);
        }
        let version = self.store.next_online_version_round26();
        let entries_map = match self.store.load_users_entries_batch(&uids).await {
            Ok(map) => map,
            Err(error) => {
                return SnapshotOutcomeRound29::Partial {
                    affected: uids,
                    error,
                };
            }
        };
        let counts: Vec<(i64, u32)> = uids
            .iter()
            .map(|&uid| {
                let cnt = entries_map
                    .get(&uid)
                    .map(|m| Self::count_active_ips(m, now_ts))
                    .unwrap_or(0);
                (uid, cnt)
            })
            .collect();
        if let Err(error) = self
            .store
            .sync_users_online_count_batch_versioned_round26(&counts, version)
            .await
        {
            return SnapshotOutcomeRound29::Partial {
                affected: uids,
                error,
            };
        }
        SnapshotOutcomeRound29::Done
    }

    fn normalize_ip_slice(raw_ips: &[String]) -> Vec<String> {
        // Dedupe/canonicalize BEFORE the 64-device cap: truncating the raw
        // list first let 64 copies of one address (or 64 loopback probes)
        // crowd out real devices. The raw scan itself stays bounded.
        let mut deduped = BTreeSet::new();
        for ip in raw_ips.iter().take(1024) {
            if ip.len() <= 64
                && let Some(norm) = canonical_device_ip(ip)
            {
                deduped.insert(norm);
            }
        }
        deduped.into_iter().take(64).collect()
    }

    fn count_active_ips(entries: &HashMap<String, i64>, now_ts: i64) -> u32 {
        // Canonicalize on read too, so rows stored before this normalization
        // existed (full IPv6, `::ffff:` forms, loopback probes) dedupe and
        // filter correctly without a data migration.
        let mut unique_ips = BTreeSet::new();
        for (field, &ts) in entries {
            if now_ts.saturating_sub(ts) <= DEVICE_TTL_SECS
                && let Some((_, ip)) = field.split_once(':')
                && let Some(norm) = canonical_device_ip(ip)
            {
                unique_ips.insert(norm);
            }
        }
        // Dual-stack pairing: one device's v4+v6 pair is one device
        // (see `dual_stack_device_count` for the bounded heuristic).
        dual_stack_device_count(unique_ips.iter().map(String::as_str))
    }

    /// Deduplicated active IP count across all nodes within the 300s TTL window.
    pub async fn get_device_count(&self, user_id: i64) -> AppResult<u32> {
        let entries = self.store.load_user_entries(user_id).await?;
        let now_ts = Utc::now().timestamp();
        Ok(Self::count_active_ips(&entries, now_ts))
    }

    /// Builds the `alive` map for `GET alivelist` (batched load across all `user_ids`).
    pub async fn get_alive_list(&self, user_ids: &[i64]) -> AppResult<BTreeMap<String, u32>> {
        if user_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let entries_map = self.store.load_users_entries_batch(user_ids).await?;
        let now_ts = Utc::now().timestamp();
        let mut out = BTreeMap::new();
        for &uid in user_ids {
            if let Some(entries) = entries_map.get(&uid) {
                let cnt = Self::count_active_ips(entries, now_ts);
                if cnt > 0 {
                    out.insert(uid.to_string(), cnt);
                }
            }
        }
        Ok(out)
    }

    /// Builds `{user_id -> [ip1, ip2, ...]}` for WS `sync.devices` broadcasts (batched load).
    pub async fn get_users_devices(
        &self,
        user_ids: &[i64],
    ) -> AppResult<BTreeMap<String, Vec<String>>> {
        if user_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let entries_map = self.store.load_users_entries_batch(user_ids).await?;
        let now_ts = Utc::now().timestamp();
        let mut out = BTreeMap::new();

        for &uid in user_ids {
            let Some(entries) = entries_map.get(&uid) else {
                continue;
            };
            let mut ips = BTreeSet::new();
            for (field, &ts) in entries {
                if now_ts.saturating_sub(ts) <= DEVICE_TTL_SECS
                    && let Some((_, ip)) = field.split_once(':')
                    && let Some(norm) = canonical_device_ip(ip)
                {
                    ips.insert(norm);
                }
            }
            if !ips.is_empty() {
                out.insert(uid.to_string(), ips.into_iter().collect());
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn round22_online_count_zero_flushes_immediately() {
        // Staging shape: increase throttled (cache 0), cleanup
        // zero must not throttle behind it.
        assert!(online_count_flush_now_round22(0, Some(0)));
        assert!(online_count_flush_now_round22(0, Some(1)));
        assert!(online_count_flush_now_round22(0, None));
        assert!(online_count_flush_now_round22(1, Some(2)));
        assert!(online_count_flush_now_round22(1, None));
        assert!(!online_count_flush_now_round22(2, Some(1)));
        assert!(!online_count_flush_now_round22(1, Some(1)));
    }

    #[derive(Default)]
    struct CountingDeviceStore {
        inner: InMemoryDeviceStore,
        single_replace_calls: AtomicUsize,
        batch_replace_calls: AtomicUsize,
        snapshot_batch_calls: AtomicUsize,
        clear_batch_calls: AtomicUsize,
        batch_load_calls: AtomicUsize,
        batch_sync_calls: AtomicUsize,
    }

    impl DeviceStore for CountingDeviceStore {
        fn load_user_entries(
            &self,
            user_id: i64,
        ) -> BoxFuture<'_, AppResult<HashMap<String, i64>>> {
            self.inner.load_user_entries(user_id)
        }

        fn load_users_entries_batch(
            &self,
            user_ids: &[i64],
        ) -> BoxFuture<'_, AppResult<HashMap<i64, HashMap<String, i64>>>> {
            self.batch_load_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.load_users_entries_batch(user_ids)
        }

        fn replace_user_node_ips<'a>(
            &'a self,
            user_id: i64,
            node_id: i64,
            ips: &'a [String],
            now_ts: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            self.single_replace_calls.fetch_add(1, Ordering::SeqCst);
            self.inner
                .replace_user_node_ips(user_id, node_id, ips, now_ts)
        }

        fn replace_users_node_ips_batch(
            &self,
            node_id: i64,
            batch: &[(i64, Vec<String>)],
            now_ts: i64,
        ) -> BoxFuture<'_, AppResult<()>> {
            self.batch_replace_calls.fetch_add(1, Ordering::SeqCst);
            let owned = batch.to_vec();
            Box::pin(async move {
                for (uid, ips) in &owned {
                    self.inner
                        .replace_user_node_ips(*uid, node_id, ips, now_ts)
                        .await?;
                }
                Ok(())
            })
        }

        fn replace_node_device_snapshot_batch(
            &self,
            node_id: i64,
            reported: &[(i64, Vec<String>)],
            now_ts: i64,
        ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
            self.snapshot_batch_calls.fetch_add(1, Ordering::SeqCst);
            let owned = reported.to_vec();
            Box::pin(async move {
                let old = self.inner.load_node_devices(node_id).await?;
                let reported_ids: BTreeSet<i64> = owned.iter().map(|(uid, _)| *uid).collect();
                let mut affected = reported_ids.clone();
                for &old_uid in old.keys() {
                    if !reported_ids.contains(&old_uid) {
                        self.inner.remove_user_node_ips(node_id, old_uid).await?;
                        affected.insert(old_uid);
                    }
                }
                for (uid, ips) in &owned {
                    self.inner
                        .replace_user_node_ips(*uid, node_id, ips, now_ts)
                        .await?;
                }
                Ok(affected.into_iter().collect())
            })
        }

        fn load_node_devices(
            &self,
            node_id: i64,
        ) -> BoxFuture<'_, AppResult<BTreeMap<i64, Vec<String>>>> {
            self.inner.load_node_devices(node_id)
        }

        fn remove_user_node_ips(&self, node_id: i64, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            self.inner.remove_user_node_ips(node_id, user_id)
        }

        fn clear_node_devices_batch(&self, node_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>> {
            self.clear_batch_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.clear_node_devices_batch(node_id)
        }

        fn sync_user_online_count(&self, user_id: i64, count: u32) -> BoxFuture<'_, AppResult<()>> {
            self.inner.sync_user_online_count(user_id, count)
        }

        fn sync_users_online_count_batch(
            &self,
            counts: &[(i64, u32)],
        ) -> BoxFuture<'_, AppResult<()>> {
            self.batch_sync_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.sync_users_online_count_batch(counts)
        }
    }

    #[tokio::test]
    async fn device_reports_and_clears_execute_in_batches_never_per_user_loops() {
        let store = Arc::new(CountingDeviceStore::default());
        let svc = DeviceStateService::new(store.clone());

        // 1. Batch HTTP /alive report for 25 users => 1 batch write + 1 batch read + 1 batch online sync
        let report: Vec<(i64, Vec<String>)> = (1..=25)
            .map(|uid| (uid, vec![format!("198.51.100.{uid}:54321")]))
            .collect();
        svc.set_devices_batch(10, &report).await.unwrap();
        assert_eq!(store.single_replace_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.batch_replace_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.batch_load_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.batch_sync_calls.load(Ordering::SeqCst), 1);

        // 2. WS full snapshot diff removing users 11..=25 => 1 snapshot batch write
        let snapshot: BTreeMap<i64, Vec<String>> = (1..=10)
            .map(|uid| (uid, vec![format!("198.51.100.{uid}")]))
            .collect();
        svc.apply_node_device_snapshot(10, &snapshot).await.unwrap();
        assert_eq!(store.single_replace_calls.load(Ordering::SeqCst), 0);
        assert_eq!(store.snapshot_batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.inner.online_counts.get(&1).map(|v| *v), Some(1));
        assert_eq!(store.inner.online_counts.get(&25).map(|v| *v), Some(0));

        // 3. Disconnect clear => 1 batch clear for the entire node
        let affected = svc.clear_all_node_devices(10).await.unwrap();
        assert_eq!(affected.len(), 10);
        assert_eq!(store.clear_batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(store.inner.online_counts.get(&1).map(|v| *v), Some(0));
    }

    #[test]
    fn canonical_device_ip_filters_phantoms_and_folds_forms() {
        // Node-local probes / gateways never count as a device.
        for raw in [
            "127.0.0.1",
            "127.0.0.1:51000",
            "::1",
            "[::1]:443",
            "10.0.0.5",
            "172.16.1.2",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.1.1",
            "0.0.0.0",
            "fd00::1",
            "fe80::1%eth0",
            "::ffff:127.0.0.1",
            "not-an-ip",
            "",
        ] {
            assert_eq!(canonical_device_ip(raw), None, "{raw}");
        }
        // Same device in different forms folds to one identity.
        assert_eq!(
            canonical_device_ip("198.51.100.7:54321").as_deref(),
            Some("198.51.100.7")
        );
        assert_eq!(
            canonical_device_ip("::ffff:198.51.100.7").as_deref(),
            Some("198.51.100.7")
        );
        // IPv6 privacy rotation within one /64 is one device.
        assert_eq!(
            canonical_device_ip("[2001:db8:1:2:3:4:5:6]:443").as_deref(),
            Some("2001:db8:1:2::")
        );
        assert_eq!(
            canonical_device_ip("2001:db8:1:2:aaaa:bbbb:cccc:dddd").as_deref(),
            Some("2001:db8:1:2::")
        );
    }

    #[tokio::test]
    async fn loopback_probe_does_not_inflate_online_count() {
        let store = Arc::new(InMemoryDeviceStore::default());
        let svc = DeviceStateService::new(store.clone());
        svc.set_devices_batch(
            10,
            &[(
                1,
                vec![
                    "127.0.0.1".to_string(),
                    "198.51.100.7".to_string(),
                    "::ffff:198.51.100.7".to_string(),
                    "2001:db8:1:2::1".to_string(),
                    "2001:db8:1:2::2".to_string(),
                ],
            )],
        )
        .await
        .unwrap();
        // 1 IPv4 + 1 IPv6 /64 = one dual-stack device, not two.
        assert_eq!(svc.get_device_count(1).await.unwrap(), 1);
        assert_eq!(store.online_counts.get(&1).map(|v| *v), Some(1));
    }

    #[test]
    fn dual_stack_pairing_counts_one_device_per_v4_v6_pair() {
        let count = |ips: &[&str]| dual_stack_device_count(ips.iter().copied());
        assert_eq!(count(&[]), 0);
        assert_eq!(count(&["198.51.100.1"]), 1);
        assert_eq!(count(&["2001:db8:1:2::"]), 1);
        // One dual-stack device.
        assert_eq!(count(&["198.51.100.1", "2001:db8:1:2::"]), 1);
        // Three devices, one dual-stack: the reported over-limit case.
        assert_eq!(
            count(&[
                "198.51.100.1",
                "198.51.100.2",
                "198.51.100.3",
                "2001:db8:1:2::"
            ]),
            3
        );
        // Two dual-stack devices.
        assert_eq!(
            count(&[
                "198.51.100.1",
                "198.51.100.2",
                "2001:db8:1:2::",
                "2001:db8:3:4::"
            ]),
            2
        );
        // Single-stack sharing is unaffected: no discount without the
        // opposite stack, and the count never drops below the larger
        // single-stack count.
        assert_eq!(count(&["198.51.100.1", "198.51.100.2", "198.51.100.3"]), 3);
        assert_eq!(count(&["2001:db8:1::", "2001:db8:2::", "2001:db8:3::"]), 3);
        assert_eq!(
            count(&[
                "198.51.100.1",
                "2001:db8:1::",
                "2001:db8:2::",
                "2001:db8:3::"
            ]),
            3
        );
    }

    /// Round-21 B21-P2-1 fault seam: load/sync fail a bounded
    /// number of times AFTER the delete has committed.
    #[derive(Default)]
    struct FaultyDeviceStore {
        inner: InMemoryDeviceStore,
        fail_loads: AtomicUsize,
        fail_syncs: AtomicUsize,
    }

    impl DeviceStore for FaultyDeviceStore {
        fn load_user_entries(
            &self,
            user_id: i64,
        ) -> BoxFuture<'_, AppResult<HashMap<String, i64>>> {
            self.inner.load_user_entries(user_id)
        }
        fn load_users_entries_batch(
            &self,
            user_ids: &[i64],
        ) -> BoxFuture<'_, AppResult<HashMap<i64, HashMap<String, i64>>>> {
            if self
                .fail_loads
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Box::pin(async {
                    Err(crate::error::AppError::Internal(anyhow::anyhow!(
                        "injected load failure"
                    )))
                });
            }
            self.inner.load_users_entries_batch(user_ids)
        }
        fn replace_user_node_ips<'a>(
            &'a self,
            user_id: i64,
            node_id: i64,
            ips: &'a [String],
            now_ts: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            self.inner
                .replace_user_node_ips(user_id, node_id, ips, now_ts)
        }
        fn load_node_devices(
            &self,
            node_id: i64,
        ) -> BoxFuture<'_, AppResult<BTreeMap<i64, Vec<String>>>> {
            self.inner.load_node_devices(node_id)
        }
        fn remove_user_node_ips(&self, node_id: i64, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            self.inner.remove_user_node_ips(node_id, user_id)
        }
        fn sync_user_online_count(&self, user_id: i64, count: u32) -> BoxFuture<'_, AppResult<()>> {
            self.inner.sync_user_online_count(user_id, count)
        }
        fn sync_users_online_count_batch(
            &self,
            counts: &[(i64, u32)],
        ) -> BoxFuture<'_, AppResult<()>> {
            if self
                .fail_syncs
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Box::pin(async {
                    Err(crate::error::AppError::Internal(anyhow::anyhow!(
                        "injected sync failure"
                    )))
                });
            }
            self.inner.sync_users_online_count_batch(counts)
        }
    }

    #[tokio::test]
    async fn round21_clear_partial_failure_carries_affected() {
        // Form 1: load fails twice after delete, third attempt
        // inside the clear succeeds -- affected retained, count
        // synced, no caller retry needed.
        let store = Arc::new(FaultyDeviceStore::default());
        let svc = DeviceStateService::new(store.clone());
        svc.set_devices_batch(10, &[(1, vec!["198.51.100.7".to_string()])])
            .await
            .unwrap();
        store.fail_loads.store(2, Ordering::SeqCst);
        match svc.clear_all_node_devices_if_round21(10, || true).await {
            ClearOutcomeRound21::Done(affected) => assert_eq!(affected, vec![1]),
            _ => panic!("expected Done after in-clear retry"),
        }
        assert_eq!(store.inner.online_counts.get(&1).map(|v| *v), Some(0));
        // Form 2: sync keeps failing past the bounded retry --
        // Partial carries the affected set (rows already gone),
        // never an empty-set success.
        svc.set_devices_batch(10, &[(1, vec!["198.51.100.7".to_string()])])
            .await
            .unwrap();
        store.fail_syncs.store(99, Ordering::SeqCst);
        let carried = match svc.clear_all_node_devices_if_round21(10, || true).await {
            ClearOutcomeRound21::Partial { affected, .. } => affected,
            _ => panic!("expected Partial with affected set"),
        };
        assert_eq!(carried, vec![1]);
        assert!(svc.get_node_devices(10).await.unwrap().is_empty());
        // Form 3: carried set resyncs counts on the retry even
        // though a re-clear would delete nothing.
        store.fail_syncs.store(0, Ordering::SeqCst);
        svc.sync_online_counts_for_users_round21(&carried)
            .await
            .unwrap();
        assert_eq!(store.inner.online_counts.get(&1).map(|v| *v), Some(0));
        // Form 4: load keeps failing -- same Partial shape.
        svc.set_devices_batch(10, &[(2, vec!["198.51.100.8".to_string()])])
            .await
            .unwrap();
        store.fail_loads.store(99, Ordering::SeqCst);
        match svc.clear_all_node_devices_if_round21(10, || true).await {
            ClearOutcomeRound21::Partial { affected, .. } => {
                assert_eq!(affected, vec![2])
            }
            _ => panic!("expected Partial on load failure"),
        }
    }

    #[tokio::test]
    async fn dual_stack_device_across_nodes_counts_once() {
        // Same device: IPv4 on one node, IPv6 on another (the prod
        // shape that tripped the alerts).
        let store = Arc::new(InMemoryDeviceStore::default());
        let svc = DeviceStateService::new(store.clone());
        svc.set_devices_batch(10, &[(1, vec!["198.51.100.7".to_string()])])
            .await
            .unwrap();
        svc.set_devices_batch(11, &[(1, vec!["2001:db8:1:2::1".to_string()])])
            .await
            .unwrap();
        assert_eq!(svc.get_device_count(1).await.unwrap(), 1);
        assert_eq!(store.online_counts.get(&1).map(|v| *v), Some(1));
        // A second IPv4-only device makes two.
        svc.set_devices_batch(12, &[(1, vec!["198.51.100.8".to_string()])])
            .await
            .unwrap();
        assert_eq!(svc.get_device_count(1).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn round29_snapshot_batch_partial_outcome() {
        // B29-P2-2 (`round29_snapshot_partial_outcome`):
        // replace succeeds, count sync injected-fails ->
        // Partial with affected, current rows STAND (the
        // caller records ResyncOnly, never ClearNeeded).
        let store = Arc::new(FaultyDeviceStore::default());
        let svc = DeviceStateService::new(store.clone());
        let reported: BTreeMap<i64, Vec<String>> = [(1, vec!["198.51.100.7".to_string()])]
            .into_iter()
            .collect();
        store.fail_syncs.store(1, Ordering::SeqCst);
        match svc
            .apply_node_device_snapshot_if_round29(10, &reported, || true)
            .await
        {
            SnapshotOutcomeRound29::Partial { affected, .. } => {
                assert_eq!(affected, vec![1])
            }
            _ => panic!("expected snapshot Partial"),
        }
        assert_eq!(
            svc.get_node_devices(10)
                .await
                .unwrap()
                .get(&1)
                .map(|v| v.len()),
            Some(1),
            "current snapshot rows must stand after Partial"
        );
        // Batch shape, same classification.
        store.fail_syncs.store(1, Ordering::SeqCst);
        match svc
            .set_devices_batch_if_round29(10, &[(2, vec!["198.51.100.8".to_string()])], || true)
            .await
        {
            SnapshotOutcomeRound29::Partial { affected, .. } => {
                assert_eq!(affected, vec![2])
            }
            _ => panic!("expected batch Partial"),
        }
        assert!(svc.get_node_devices(10).await.unwrap().contains_key(&2));
        // Stale still_valid: nothing lands.
        match svc
            .apply_node_device_snapshot_if_round29(10, &reported, || false)
            .await
        {
            SnapshotOutcomeRound29::Stale => {}
            _ => panic!("expected Stale"),
        }
    }
}
