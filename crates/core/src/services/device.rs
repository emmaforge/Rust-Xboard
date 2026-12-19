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
        if ip.is_loopback()
            || ip.is_private()
            || ip.is_link_local()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || cgnat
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
            if ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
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
}

/// Production PostgreSQL-first + optional Redis read-cache implementation of `DeviceStore`.
///
/// - **Writes** always execute in batches against PostgreSQL `v2_user_node_device` (1–2 SQL
///   statements per node report, never per-user SQL loops), then invalidate affected cache keys.
/// - **Reads** use Redis `MGET` when Redis caching is enabled (falling back automatically to PG
///   on miss or disconnect), or a short 3s process-local `moka` cache when Redis is disabled.
pub struct PgRedisDeviceStore {
    db: PgPool,
    redis: RuntimeRedisCache,
    local_cache: Cache<i64, HashMap<String, i64>>,
    db_sync_throttle: Cache<i64, u32>,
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
        }
    }

    fn cache_key(user_id: i64) -> String {
        format!("{DEVICE_CACHE_PREFIX}{user_id}")
    }

    async fn invalidate_user_caches(&self, user_ids: &[i64]) {
        if user_ids.is_empty() {
            return;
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
                        let pg_map = self.fetch_users_entries_from_pg(&miss_ids).await?;
                        let mut to_cache = Vec::with_capacity(miss_ids.len());
                        for &uid in &miss_ids {
                            let entries = pg_map.get(&uid).cloned().unwrap_or_default();
                            if let Ok(encoded) = serde_json::to_string(&entries) {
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
                let pg_map = self.fetch_users_entries_from_pg(&miss_ids).await?;
                for &uid in &miss_ids {
                    let entries = pg_map.get(&uid).cloned().unwrap_or_default();
                    self.local_cache.insert(uid, entries.clone()).await;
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
            let set = coalesced.entry(*uid).or_default();
            set.clear();
            for ip in ips {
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
            set.clear();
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

    fn sync_users_online_count_batch(&self, counts: &[(i64, u32)]) -> BoxFuture<'_, AppResult<()>> {
        let list = counts.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(());
            }
            // Deduplicate and apply 10s per-user write throttle in process memory (zero Redis RTT)
            let mut deduped: BTreeMap<i64, u32> = BTreeMap::new();
            for (uid, cnt) in list {
                deduped.insert(uid, cnt);
            }

            let mut allowed_uids = Vec::with_capacity(deduped.len());
            let mut allowed_cnts = Vec::with_capacity(deduped.len());
            for (uid, cnt) in deduped {
                // Throttle repeat/increasing syncs, but a DECREASE (device
                // disconnect, empty-alive clear, IP switch) must land
                // immediately: otherwise `online_count` keeps showing the
                // old peak until some later report, and over-limit alerts
                // fire for users who already disconnected.
                let prev = self.db_sync_throttle.get(&uid).await;
                if prev.is_none_or(|prev| cnt < prev) {
                    self.db_sync_throttle.insert(uid, cnt).await;
                    allowed_uids.push(uid);
                    allowed_cnts.push(i32::try_from(cnt).unwrap_or(i32::MAX));
                }
            }

            if !allowed_uids.is_empty() {
                sqlx::query(
                    r#"
                    UPDATE v2_user AS u
                    SET online_count = batch.cnt, last_online_at = NOW()
                    FROM UNNEST($1::bigint[], $2::int4[]) AS batch(uid, cnt)
                    WHERE u.id = batch.uid
                    "#,
                )
                .bind(&allowed_uids)
                .bind(&allowed_cnts)
                .execute(&self.db)
                .await?;
            }
            Ok(())
        })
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

/// Cross-node online device state manager (`App\Services\DeviceStateService`).
#[derive(Clone)]
pub struct DeviceStateService {
    store: Arc<dyn DeviceStore>,
}

impl DeviceStateService {
    pub fn new(store: Arc<dyn DeviceStore>) -> Self {
        Self { store }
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
        let total = self.get_device_count(user_id).await?;
        self.store.sync_user_online_count(user_id, total).await
    }

    /// Clears all device records reported by `node_id` in one batch (invoked on WS connect/disconnect).
    pub async fn clear_all_node_devices(&self, node_id: i64) -> AppResult<Vec<i64>> {
        let affected = self.store.clear_node_devices_batch(node_id).await?;
        if affected.is_empty() {
            return Ok(affected);
        }
        let entries_map = self.store.load_users_entries_batch(&affected).await?;
        let now_ts = Utc::now().timestamp();
        let counts: Vec<(i64, u32)> = affected
            .iter()
            .map(|&uid| {
                let cnt = entries_map
                    .get(&uid)
                    .map(|m| Self::count_active_ips(m, now_ts))
                    .unwrap_or(0);
                (uid, cnt)
            })
            .collect();
        self.store.sync_users_online_count_batch(&counts).await?;
        Ok(affected)
    }

    /// Applies a full per-node device snapshot diff (`NodeEventHandlers::handleDeviceReport`)
    /// using single-transaction batch writes, batched reads, and a single bulk DB online-count update.
    pub async fn apply_node_device_snapshot(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
    ) -> AppResult<()> {
        let now_ts = Utc::now().timestamp();
        let normalized_batch: Vec<(i64, Vec<String>)> = reported
            .iter()
            .map(|(&uid, raw_ips)| (uid, Self::normalize_ip_slice(raw_ips)))
            .collect();
        let uid_list = self
            .store
            .replace_node_device_snapshot_batch(node_id, &normalized_batch, now_ts)
            .await?;
        if !uid_list.is_empty() {
            let entries_map = self.store.load_users_entries_batch(&uid_list).await?;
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
            self.store.sync_users_online_count_batch(&counts).await?;
        }
        Ok(())
    }

    /// Batch-updates active IPs for multiple users reported by HTTP `POST /UniProxy/alive`
    /// in a single transaction (2 bulk SQL statements total) + bulk online-count sync.
    pub async fn set_devices_batch(
        &self,
        node_id: i64,
        reported: &[(i64, Vec<String>)],
    ) -> AppResult<()> {
        if reported.is_empty() {
            return Ok(());
        }
        let now_ts = Utc::now().timestamp();
        let normalized_batch: Vec<(i64, Vec<String>)> = reported
            .iter()
            .map(|(uid, raw_ips)| (*uid, Self::normalize_ip_slice(raw_ips)))
            .collect();
        let uids: Vec<i64> = normalized_batch.iter().map(|(uid, _)| *uid).collect();
        self.store
            .replace_users_node_ips_batch(node_id, &normalized_batch, now_ts)
            .await?;
        let entries_map = self.store.load_users_entries_batch(&uids).await?;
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
        self.store.sync_users_online_count_batch(&counts).await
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
}
