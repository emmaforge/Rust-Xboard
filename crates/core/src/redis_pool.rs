use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use chrono::Utc;
use futures_util::StreamExt;
use redis::aio::ConnectionManager;
use redis::cluster_async::ClusterConnection;
use redis::cluster_routing::Slot;
use redis::{AsyncCommands, Pipeline};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::{info, warn};
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const CACHE_OP_TIMEOUT: Duration = Duration::from_millis(800);
const CIRCUIT_BREAKER_COOLDOWN_MS: i64 = 15_000;
const REDIS_BATCH_CHUNK_SIZE: usize = 256;
const REDIS_BATCH_CONCURRENCY: usize = 8;
const PUBSUB_CONNECT_CONCURRENCY: usize = 4;
/// Recovery replays pending invalidations in bounded batches instead of one huge `DEL`.
const RECOVERY_BATCH_SIZE: usize = 256;
const RECOVERY_BATCH_CONCURRENCY: usize = 4;
const RECOVERY_MAX_ROUNDS: usize = 16;

/// Admin-facing runtime status for optional Redis caching (`GET/POST /system/redisCache`).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct RedisCacheStatusDto {
    /// Whether the currently selected mode has connection info (`REDIS_URL` or `REDIS_NODES`).
    pub configured: bool,
    /// Whether the PostgreSQL `redis_cache_enable` switch is currently enabled.
    pub enabled: bool,
    /// Whether this instance currently has a healthy active Redis connection.
    pub connected: bool,
    /// Whether the runtime connects in native Redis Cluster mode (`redis_cluster_enable`).
    pub cluster: bool,
    /// Whether `REDIS_NODES` provides Cluster seed nodes for the admin Cluster switch.
    pub cluster_configured: bool,
    /// Whether `REDIS_URL` provides a standalone node for the admin Cluster switch.
    pub standalone_configured: bool,
    /// One of `"disabled"`, `"active"`, or `"fallback"`.
    pub state: String,
    /// Human-readable status summary displayed in the admin panel.
    pub message: String,
    /// Optional last redacted connection/runtime error when in `"fallback"` state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Strips embedded passwords from any `redis://user:pass@host` or `rediss://...` substrings
/// before logging or surfacing diagnostics to the admin UI.
pub fn redact_redis_error(raw: &str) -> String {
    let mut out = raw.to_string();
    for scheme in ["redis://", "rediss://"] {
        let mut search_from = 0;
        while let Some(rel_idx) = out[search_from..].find(scheme) {
            let start = search_from + rel_idx + scheme.len();
            let rest = &out[start..];
            let end_rel = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ','))
                .unwrap_or(rest.len());
            let authority_and_path = &rest[..end_rel];
            if let Some(at_idx) = authority_and_path.find('@') {
                out.replace_range(start..(start + at_idx), "***");
                search_from = start + 4;
            } else {
                search_from = start + end_rel;
            }
        }
    }
    out
}

#[derive(Clone)]
pub enum RedisConnection {
    Single(ConnectionManager),
    Cluster(ClusterConnection),
}

impl redis::aio::ConnectionLike for RedisConnection {
    fn req_packed_command<'a>(
        &'a mut self,
        cmd: &'a redis::Cmd,
    ) -> redis::RedisFuture<'a, redis::Value> {
        match self {
            Self::Single(conn) => conn.req_packed_command(cmd),
            Self::Cluster(conn) => conn.req_packed_command(cmd),
        }
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> redis::RedisFuture<'a, Vec<redis::Value>> {
        match self {
            Self::Single(conn) => conn.req_packed_commands(cmd, offset, count),
            Self::Cluster(conn) => conn.req_packed_commands(cmd, offset, count),
        }
    }

    fn get_db(&self) -> i64 {
        match self {
            Self::Single(conn) => conn.get_db(),
            Self::Cluster(conn) => conn.get_db(),
        }
    }
}

/// Shared async Redis connection supporting both standalone and native Cluster deployments.
#[derive(Clone)]
pub struct RedisPool {
    pubsub_clients: Vec<redis::Client>,
    connection: RedisConnection,
    namespace: Option<Arc<str>>,
}

fn normalize_namespace(namespace: Option<String>) -> Option<Arc<str>> {
    namespace.and_then(|namespace| {
        let normalized = namespace.trim().trim_end_matches(':');
        if normalized.is_empty() {
            None
        } else {
            Some(Arc::from(normalized))
        }
    })
}

pub fn validate_cluster_node_urls(nodes: &[String]) -> AppResult<()> {
    for node in nodes {
        let parsed = url::Url::parse(node).map_err(|err| {
            AppError::validation(format!(
                "Redis 节点地址 {} 无效：{err}",
                redact_redis_error(node)
            ))
        })?;
        let raw_db = parsed.path().trim_start_matches('/');
        let db = if raw_db.is_empty() {
            0
        } else {
            raw_db.parse::<i64>().map_err(|_| {
                AppError::validation(format!(
                    "Redis Cluster 节点 {} 的数据库编号无效",
                    redact_redis_error(node)
                ))
            })?
        };
        if db != 0 {
            return Err(AppError::validation(format!(
                "Redis Cluster 仅支持 DB 0，节点 {} 配置了 DB {db}",
                redact_redis_error(node)
            )));
        }
    }
    Ok(())
}

impl RedisPool {
    pub async fn connect(redis_url: &str) -> AppResult<Self> {
        Self::connect_with_namespace(redis_url, None).await
    }

    pub async fn connect_with_namespace(
        redis_url: &str,
        namespace: Option<String>,
    ) -> AppResult<Self> {
        let client = redis::Client::open(redis_url)?;
        let manager = tokio::time::timeout(CONNECT_TIMEOUT, ConnectionManager::new(client.clone()))
            .await
            .map_err(|_| anyhow::anyhow!("Redis connection timed out after 3s"))??;
        let pool = Self {
            pubsub_clients: vec![client],
            connection: RedisConnection::Single(manager),
            namespace: normalize_namespace(namespace),
        };
        let _ = tokio::time::timeout(CONNECT_TIMEOUT, pool.ping())
            .await
            .map_err(|_| anyhow::anyhow!("Redis PING timed out after 3s"))??;
        info!("Redis async ConnectionManager initialized");
        Ok(pool)
    }

    pub async fn connect_cluster(nodes: &[String]) -> AppResult<Self> {
        Self::connect_cluster_with_namespace(nodes, None).await
    }

    pub async fn connect_cluster_with_namespace(
        nodes: &[String],
        namespace: Option<String>,
    ) -> AppResult<Self> {
        if nodes.is_empty() {
            return Err(AppError::validation("REDIS_NODES 至少需要一个集群节点"));
        }
        validate_cluster_node_urls(nodes)?;
        let pubsub_clients = nodes
            .iter()
            .cloned()
            .map(redis::Client::open)
            .collect::<Result<Vec<_>, _>>()?;
        let client = redis::cluster::ClusterClient::new(nodes.to_vec())?;
        let connection = tokio::time::timeout(CONNECT_TIMEOUT, client.get_async_connection())
            .await
            .map_err(|_| anyhow::anyhow!("Redis cluster connection timed out after 3s"))??;
        let pool = Self {
            pubsub_clients,
            connection: RedisConnection::Cluster(connection),
            namespace: normalize_namespace(namespace),
        };
        let _ = tokio::time::timeout(CONNECT_TIMEOUT, pool.ping())
            .await
            .map_err(|_| anyhow::anyhow!("Redis cluster PING timed out after 3s"))??;
        info!(
            nodes = nodes.len(),
            "Redis async ClusterConnection initialized"
        );
        Ok(pool)
    }

    pub async fn get_async_pubsub(&self) -> AppResult<redis::aio::PubSub> {
        let mut attempts = futures_util::stream::iter(self.pubsub_clients.clone())
            .map(|client: redis::Client| async move { client.get_async_pubsub().await })
            .buffer_unordered(PUBSUB_CONNECT_CONCURRENCY);
        let mut last_error = None;
        while let Some(result) = attempts.next().await {
            match result {
                Ok(pubsub) => return Ok(pubsub),
                Err(err) => last_error = Some(err),
            }
        }
        match last_error {
            Some(err) => Err(err.into()),
            None => Err(AppError::validation("没有可用的 Redis Pub/Sub 节点")),
        }
    }

    pub fn connection(&self) -> RedisConnection {
        self.connection.clone()
    }

    pub fn key(&self, key: &str) -> String {
        match &self.namespace {
            Some(namespace) => format!("{namespace}:{key}"),
            None => key.to_string(),
        }
    }

    pub fn channel(&self, channel: &str) -> String {
        self.key(channel)
    }

    fn is_cluster(&self) -> bool {
        matches!(&self.connection, RedisConnection::Cluster(_))
    }

    pub async fn ping(&self) -> AppResult<String> {
        let mut conn = self.connection();
        let pong: String = redis::cmd("PING").query_async(&mut conn).await?;
        Ok(pong)
    }

    pub async fn get_string(&self, key: &str) -> AppResult<Option<String>> {
        let mut conn = self.connection();
        let key = self.key(key);
        let val: Option<String> = conn.get(&key).await?;
        Ok(val)
    }

    pub async fn set_string(&self, key: &str, value: &str, ttl_secs: Option<u64>) -> AppResult<()> {
        let mut conn = self.connection();
        let key = self.key(key);
        match ttl_secs {
            Some(ttl) => {
                let _: () = conn.set_ex(&key, value, ttl.max(1)).await?;
            }
            None => {
                let _: () = conn.set(&key, value).await?;
            }
        }
        Ok(())
    }

    pub async fn del(&self, key: &str) -> AppResult<()> {
        let mut conn = self.connection();
        let key = self.key(key);
        let _: usize = conn.del(&key).await?;
        Ok(())
    }

    /// Atomically remove only the observed value, preserving concurrent replacements.
    pub async fn del_if_value(&self, key: &str, expected: &str) -> AppResult<bool> {
        let mut conn = self.connection();
        let deleted: bool = redis::Script::new(
            "if redis.call('GET', KEYS[1]) == ARGV[1] then return redis.call('DEL', KEYS[1]) end; return 0",
        )
        .key(self.key(key))
        .arg(expected)
        .invoke_async(&mut conn)
        .await?;
        Ok(deleted)
    }

    pub async fn get_del(&self, key: &str) -> AppResult<Option<String>> {
        let mut conn = self.connection();
        let key = self.key(key);
        let val: Option<String> = redis::Script::new(
            "local v = redis.call('GET', KEYS[1]); if v then redis.call('DEL', KEYS[1]) end; return v",
        )
        .key(&key)
        .invoke_async(&mut conn)
        .await?;
        Ok(val)
    }

    pub async fn incr_with_ttl(&self, key: &str, ttl_secs: u64) -> AppResult<i64> {
        let mut conn = self.connection();
        let key = self.key(key);
        let count: i64 = redis::Script::new(
            "local c = redis.call('INCR', KEYS[1]); if c == 1 then redis.call('EXPIRE', KEYS[1], ARGV[1]) end; return c",
        )
        .key(&key)
        .arg(ttl_secs)
        .invoke_async(&mut conn)
        .await?;
        Ok(count)
    }

    pub async fn mget_strings(&self, keys: &[String]) -> AppResult<Vec<Option<String>>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let namespaced_keys;
        let keys = if self.namespace.is_some() {
            namespaced_keys = keys.iter().map(|key| self.key(key)).collect::<Vec<_>>();
            namespaced_keys.as_slice()
        } else {
            keys
        };
        let mut conn = self.connection();
        if !self.is_cluster() {
            let vals: Vec<Option<String>> =
                redis::cmd("MGET").arg(keys).query_async(&mut conn).await?;
            return Ok(vals);
        }
        let chunks = grouped_chunk_indices(keys, |key| Slot::for_key(key.as_bytes()));
        let mut requests = futures_util::stream::iter(chunks.into_iter().map(|indices| {
            let mut task_conn = conn.clone();
            async move {
                let group_keys: Vec<&str> =
                    indices.iter().map(|&index| keys[index].as_str()).collect();
                let group_vals: Vec<Option<String>> = redis::cmd("MGET")
                    .arg(&group_keys)
                    .query_async(&mut task_conn)
                    .await?;
                if group_vals.len() != indices.len() {
                    return Err(anyhow::anyhow!("Redis MGET response length mismatch").into());
                }
                Ok::<_, AppError>((indices, group_vals))
            }
        }))
        .buffer_unordered(REDIS_BATCH_CONCURRENCY);
        let mut vals = vec![None; keys.len()];
        while let Some(result) = requests.next().await {
            let (indices, group_vals) = result?;
            for (&index, value) in indices.iter().zip(group_vals) {
                vals[index] = value;
            }
        }
        Ok(vals)
    }

    pub async fn set_strings_ex_batch(&self, entries: &[(String, String, u64)]) -> AppResult<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let namespaced_entries;
        let entries = if self.namespace.is_some() {
            namespaced_entries = entries
                .iter()
                .map(|(key, value, ttl)| (self.key(key), value.clone(), *ttl))
                .collect::<Vec<_>>();
            namespaced_entries.as_slice()
        } else {
            entries
        };
        let mut conn = self.connection();
        if self.is_cluster() {
            let chunks = grouped_chunk_indices(entries, |entry| Slot::for_key(entry.0.as_bytes()));
            let mut requests = futures_util::stream::iter(chunks.into_iter().map(|indices| {
                let mut task_conn = conn.clone();
                async move {
                    let _: () = set_ex_pipeline(indices.iter().map(|&index| &entries[index]))
                        .query_async(&mut task_conn)
                        .await?;
                    Ok::<(), AppError>(())
                }
            }))
            .buffer_unordered(REDIS_BATCH_CONCURRENCY);
            while let Some(result) = requests.next().await {
                result?;
            }
            return Ok(());
        }

        for chunk in entries.chunks(REDIS_BATCH_CHUNK_SIZE) {
            let _: () = set_ex_pipeline(chunk.iter()).query_async(&mut conn).await?;
        }
        Ok(())
    }

    pub async fn del_many(&self, keys: &[String]) -> AppResult<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let namespaced_keys;
        let keys = if self.namespace.is_some() {
            namespaced_keys = keys.iter().map(|key| self.key(key)).collect::<Vec<_>>();
            namespaced_keys.as_slice()
        } else {
            keys
        };
        let mut conn = self.connection();
        if !self.is_cluster() {
            let _: usize = redis::cmd("DEL").arg(keys).query_async(&mut conn).await?;
            return Ok(());
        }

        let chunks = grouped_chunk_indices(keys, |key| Slot::for_key(key.as_bytes()));
        let mut requests = futures_util::stream::iter(chunks.into_iter().map(|indices| {
            let mut task_conn = conn.clone();
            async move {
                let group_keys: Vec<&str> =
                    indices.iter().map(|&index| keys[index].as_str()).collect();
                let _: usize = redis::cmd("DEL")
                    .arg(&group_keys)
                    .query_async(&mut task_conn)
                    .await?;
                Ok::<(), AppError>(())
            }
        }))
        .buffer_unordered(REDIS_BATCH_CONCURRENCY);
        while let Some(result) = requests.next().await {
            result?;
        }
        Ok(())
    }

    pub async fn set_nx_ex(&self, key: &str, value: &str, ttl_secs: u64) -> AppResult<bool> {
        let mut conn = self.connection();
        let key = self.key(key);
        let res: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg(value)
            .arg("NX")
            .arg("EX")
            .arg(ttl_secs.max(1))
            .query_async(&mut conn)
            .await?;
        Ok(res.as_deref() == Some("OK"))
    }
}

fn group_indices_by_slot<T>(
    items: &[T],
    mut slot_for: impl FnMut(&T) -> Slot,
) -> HashMap<Slot, Vec<usize>> {
    let mut groups: HashMap<Slot, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        groups.entry(slot_for(item)).or_default().push(index);
    }
    groups
}

fn grouped_chunk_indices<T>(items: &[T], slot_for: impl FnMut(&T) -> Slot) -> Vec<Vec<usize>> {
    group_indices_by_slot(items, slot_for)
        .into_values()
        .flat_map(|indices| {
            indices
                .chunks(REDIS_BATCH_CHUNK_SIZE)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn set_ex_pipeline<'a>(entries: impl IntoIterator<Item = &'a (String, String, u64)>) -> Pipeline {
    let mut pipe = redis::pipe();
    for (key, value, ttl) in entries {
        pipe.cmd("SET")
            .arg(key)
            .arg(value)
            .arg("EX")
            .arg((*ttl).max(1))
            .ignore();
    }
    pipe
}

#[derive(Clone)]
struct RedisConnectionConfig {
    nodes: Vec<String>,
    cluster: bool,
    namespace: Option<String>,
}

struct RuntimeRedisInner {
    standalone: Option<RedisConnectionConfig>,
    cluster: Option<RedisConnectionConfig>,
    cluster_mode: AtomicBool,
    enabled: AtomicBool,
    pool: ArcSwap<Option<Arc<RedisPool>>>,
    unhealthy_until_ms: AtomicI64,
    last_error: std::sync::RwLock<Option<String>>,
    pending_invalidations: std::sync::Mutex<HashMap<String, u64>>,
    /// Monotonic per-process version source; never reset when a pending entry is removed,
    /// so a stale in-flight `DEL` can never match a newer invalidation of the same key.
    version_seq: AtomicU64,
    last_version: AtomicU64,
    /// Durable pending-invalidation journal shared by all panel replicas.
    db: std::sync::RwLock<Option<PgPool>>,
    connect_lock: Mutex<()>,
    /// Bumped by disable()/mode switch; an in-flight activation that
    /// started under an older generation must not store its pool.
    // Serialize the final generation check and publication with mode changes.
    // No guard is held across network or database I/O.
    runtime_generation: std::sync::Mutex<u64>,
}

/// Optional, hot-toggleable Redis read-cache runtime with automatic PostgreSQL fallback.
///
/// - Defaults to disabled (`PostgreSQL + in-process cache only`) with zero startup Redis dependency.
/// - Admins can toggle `redis_cache_enable` live without restarting any panel replica.
/// - If Redis temporarily disconnects while enabled, a 15s circuit breaker immediately falls back
///   to PostgreSQL with 0ms penalty and recovers automatically once Redis responds to `PING`.
#[derive(Clone)]
pub struct RuntimeRedisCache {
    inner: Arc<RuntimeRedisInner>,
}

impl RuntimeRedisCache {
    pub fn new(configured_url: Option<String>) -> Self {
        Self::new_with_namespace(configured_url, None)
    }

    pub fn new_with_namespace(configured_url: Option<String>, namespace: Option<String>) -> Self {
        Self::with_deployment_modes(configured_url, Vec::new(), namespace, false)
    }

    pub fn with_cluster_nodes(nodes: Vec<String>) -> Self {
        Self::with_cluster_nodes_and_namespace(nodes, None)
    }

    pub fn with_cluster_nodes_and_namespace(nodes: Vec<String>, namespace: Option<String>) -> Self {
        Self::with_deployment_modes(None, nodes, namespace, true)
    }

    /// Builds a runtime that can serve BOTH standalone and Cluster connection configs, so admins
    /// can flip `redis_cluster_enable` live without restarting the panel.
    pub fn with_deployment_modes(
        configured_url: Option<String>,
        nodes: Vec<String>,
        namespace: Option<String>,
        cluster_mode: bool,
    ) -> Self {
        let standalone = configured_url
            .map(|url| url.trim().to_string())
            .filter(|url| !url.is_empty())
            .map(|url| RedisConnectionConfig {
                nodes: vec![url],
                cluster: false,
                namespace: namespace.clone(),
            });
        let nodes: Vec<String> = nodes
            .into_iter()
            .map(|node| node.trim().to_string())
            .filter(|node| !node.is_empty())
            .collect();
        let cluster = if nodes.is_empty() {
            None
        } else {
            Some(RedisConnectionConfig {
                nodes,
                cluster: true,
                namespace,
            })
        };
        Self::from_config(standalone, cluster, cluster_mode)
    }

    fn from_config(
        standalone: Option<RedisConnectionConfig>,
        cluster: Option<RedisConnectionConfig>,
        cluster_mode: bool,
    ) -> Self {
        Self {
            inner: Arc::new(RuntimeRedisInner {
                standalone,
                cluster,
                cluster_mode: AtomicBool::new(cluster_mode),
                enabled: AtomicBool::new(false),
                pool: ArcSwap::from_pointee(None),
                unhealthy_until_ms: AtomicI64::new(0),
                last_error: std::sync::RwLock::new(None),
                pending_invalidations: std::sync::Mutex::new(HashMap::new()),
                version_seq: AtomicU64::new(0),
                last_version: AtomicU64::new(0),
                db: std::sync::RwLock::new(None),
                connect_lock: Mutex::new(()),
                runtime_generation: std::sync::Mutex::new(0),
            }),
        }
    }

    /// Disabled cache handle for PostgreSQL-only deployments and unit tests.
    pub fn disabled() -> Self {
        Self::new(None)
    }

    /// Attaches the PostgreSQL pool used to journal pending invalidations across restarts/replicas.
    pub fn attach_db(&self, db: PgPool) {
        if let Ok(mut guard) = self.inner.db.write() {
            *guard = Some(db);
        }
    }

    fn db(&self) -> Option<PgPool> {
        self.inner.db.read().ok().and_then(|guard| guard.clone())
    }

    pub fn cluster_mode(&self) -> bool {
        self.inner.cluster_mode.load(Ordering::Acquire)
    }

    pub fn cluster_configured(&self) -> bool {
        self.inner.cluster.is_some()
    }

    pub fn standalone_configured(&self) -> bool {
        self.inner.standalone.is_some()
    }

    fn active_config(&self) -> Option<RedisConnectionConfig> {
        if self.cluster_mode() {
            self.inner.cluster.clone()
        } else {
            self.inner.standalone.clone()
        }
    }

    fn generation(&self) -> std::sync::MutexGuard<'_, u64> {
        self.inner
            .runtime_generation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Switches between standalone and Cluster configs, dropping any live pool so the next
    /// reconciliation reconnects with the selected mode after replaying pending invalidations.
    pub fn set_cluster_mode(&self, cluster: bool) {
        let mut generation = self.generation();
        if self.cluster_mode() == cluster {
            return;
        }
        *generation = generation.wrapping_add(1);
        self.inner.cluster_mode.store(cluster, Ordering::Release);
        self.inner.pool.store(Arc::new(None));
        self.inner.unhealthy_until_ms.store(0, Ordering::Release);
        if let Ok(mut guard) = self.inner.last_error.write() {
            *guard = None;
        }
        drop(generation);
        info!(cluster, "Redis connection mode switched");
    }

    pub fn is_configured(&self) -> bool {
        self.active_config().is_some()
    }

    async fn connect(config: &RedisConnectionConfig) -> AppResult<RedisPool> {
        if config.cluster {
            RedisPool::connect_cluster_with_namespace(&config.nodes, config.namespace.clone()).await
        } else {
            RedisPool::connect_with_namespace(&config.nodes[0], config.namespace.clone()).await
        }
    }

    /// Strictly monotonic version source: versions are never reused, even after the pending
    /// entry for a key was removed, so an old in-flight `DEL` cannot clear a newer mark.
    fn next_invalidation_version(&self) -> u64 {
        let millis = Utc::now().timestamp_millis().max(0) as u64;
        let seq = self.inner.version_seq.fetch_add(1, Ordering::Relaxed) & 0xFFF;
        let candidate = (millis << 12) | seq;
        let mut current = self.inner.last_version.load(Ordering::Acquire);
        loop {
            let next = candidate.max(current.saturating_add(1));
            match self.inner.last_version.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    fn mark_invalidation(&self, key: &str) -> Option<u64> {
        if !self.is_configured() {
            return None;
        }
        let mut pending = self
            .inner
            .pending_invalidations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let version = self.next_invalidation_version();
        pending.insert(key.to_string(), version);
        Some(version)
    }

    fn mark_invalidations(&self, keys: &[String]) -> Vec<(String, u64)> {
        if !self.is_configured() {
            return Vec::new();
        }
        // An INSERT ... ON CONFLICT cannot update the same key twice.
        let mut unique: Vec<_> = keys.iter().collect();
        unique.sort_unstable();
        unique.dedup();
        let mut pending = self
            .inner
            .pending_invalidations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        unique
            .into_iter()
            .map(|key| {
                let version = self.next_invalidation_version();
                pending.insert(key.clone(), version);
                (key.clone(), version)
            })
            .collect()
    }

    fn clear_invalidation(&self, key: &str, version: u64) {
        let mut pending = self
            .inner
            .pending_invalidations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending.get(key).is_some_and(|current| *current == version) {
            pending.remove(key);
        }
    }

    fn clear_invalidations(&self, marked: &[(String, u64)]) {
        let mut pending = self
            .inner
            .pending_invalidations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (key, version) in marked {
            if pending.get(key).is_some_and(|current| current == version) {
                pending.remove(key);
            }
        }
    }

    fn merge_pending_snapshot(&self, rows: &[(String, u64)]) {
        let mut pending = self
            .inner
            .pending_invalidations
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (key, version) in rows {
            let entry = pending.entry(key.clone()).or_insert(*version);
            *entry = (*entry).max(*version);
        }
    }

    /// Journals pending invalidations in PostgreSQL so a restart or another replica can replay
    /// them. Best-effort: the in-memory mark is already authoritative for this process.
    async fn persist_marks(&self, marked: &[(String, u64)]) {
        if marked.is_empty() {
            return;
        }
        let Some(db) = self.db() else {
            return;
        };
        let keys: Vec<&str> = marked.iter().map(|(key, _)| key.as_str()).collect();
        let versions: Vec<i64> = marked.iter().map(|(_, version)| *version as i64).collect();
        let query = sqlx::query(
            "INSERT INTO v2_cache_pending_invalidation AS p (cache_key, version, updated_at) \
             SELECT k, v, NOW() FROM UNNEST($1::text[], $2::bigint[]) AS t(k, v) \
             ON CONFLICT (cache_key) DO UPDATE \
             SET version = GREATEST(p.version, EXCLUDED.version), updated_at = NOW()",
        )
        .bind(keys)
        .bind(versions);
        match tokio::time::timeout(CACHE_OP_TIMEOUT, query.execute(&db)).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(error = %err, "Failed to journal Redis pending invalidations in PostgreSQL")
            }
            Err(_) => warn!("Journaling Redis pending invalidations timed out"),
        }
    }

    /// Removes journaled rows only up to the replayed version, keeping newer marks written by
    /// this or other replicas during recovery.
    async fn delete_persisted_marks(&self, marked: &[(String, u64)]) {
        if marked.is_empty() {
            return;
        }
        let Some(db) = self.db() else {
            return;
        };
        let keys: Vec<&str> = marked.iter().map(|(key, _)| key.as_str()).collect();
        let versions: Vec<i64> = marked.iter().map(|(_, version)| *version as i64).collect();
        let query = sqlx::query(
            "DELETE FROM v2_cache_pending_invalidation AS p \
             USING (SELECT k, v FROM UNNEST($1::text[], $2::bigint[]) AS t(k, v)) AS m \
             WHERE p.cache_key = m.k AND p.version <= m.v",
        )
        .bind(keys)
        .bind(versions);
        match tokio::time::timeout(CACHE_OP_TIMEOUT, query.execute(&db)).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(error = %err, "Failed to clear journaled Redis pending invalidations")
            }
            Err(_) => warn!("Clearing journaled Redis pending invalidations timed out"),
        }
    }

    async fn merge_persisted_invalidations(&self) {
        let Some(db) = self.db() else {
            return;
        };
        let fetched = tokio::time::timeout(
            CONNECT_TIMEOUT,
            sqlx::query_as::<_, (String, i64)>(
                "SELECT cache_key, version FROM v2_cache_pending_invalidation",
            )
            .fetch_all(&db),
        )
        .await;
        match fetched {
            Ok(Ok(rows)) => {
                let rows: Vec<(String, u64)> = rows
                    .into_iter()
                    .map(|(key, version)| (key, version.max(0) as u64))
                    .collect();
                self.merge_pending_snapshot(&rows);
            }
            Ok(Err(err)) => {
                warn!(error = %err, "Failed to load journaled Redis pending invalidations")
            }
            Err(_) => warn!("Loading journaled Redis pending invalidations timed out"),
        }
    }

    /// Replays one recovery snapshot in bounded batches with limited concurrency, so a huge
    /// backlog no longer trips a single whole-batch timeout.
    async fn replay_invalidations(
        &self,
        pool: &Arc<RedisPool>,
        marked: &[(String, u64)],
    ) -> AppResult<()> {
        let chunks: Vec<Vec<(String, u64)>> = marked
            .chunks(RECOVERY_BATCH_SIZE)
            .map(ToOwned::to_owned)
            .collect();
        let mut tasks = futures_util::stream::iter(chunks.into_iter().map(|chunk| {
            let pool = pool.clone();
            async move {
                let keys: Vec<String> = chunk.iter().map(|(key, _)| key.clone()).collect();
                tokio::time::timeout(CONNECT_TIMEOUT, pool.del_many(&keys))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!("Redis pending invalidation batch timed out after 3s")
                    })??;
                Ok::<Vec<(String, u64)>, AppError>(chunk)
            }
        }))
        .buffer_unordered(RECOVERY_BATCH_CONCURRENCY);

        let mut first_error: Option<AppError> = None;
        while let Some(result) = tasks.next().await {
            match result {
                Ok(done) => {
                    self.clear_invalidations(&done);
                    self.delete_persisted_marks(&done).await;
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    async fn activate_pool(&self, pool: Arc<RedisPool>, generation: u64) -> AppResult<()> {
        if *self.generation() != generation {
            return Err(
                anyhow::anyhow!("Redis runtime changed during connection; pool discarded").into(),
            );
        }
        // Replay this replica's marks plus everything journaled by other replicas/restarts.
        self.merge_persisted_invalidations().await;
        for _ in 0..RECOVERY_MAX_ROUNDS {
            let marked = {
                let pending = self
                    .inner
                    .pending_invalidations
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let current = self.generation();
                if *current != generation {
                    return Err(anyhow::anyhow!(
                        "Redis runtime changed during activation; pool discarded"
                    )
                    .into());
                }
                if pending.is_empty() {
                    self.inner.pool.store(Arc::new(Some(pool)));
                    self.inner.enabled.store(true, Ordering::Release);
                    self.inner.unhealthy_until_ms.store(0, Ordering::Release);
                    if let Ok(mut guard) = self.inner.last_error.write() {
                        *guard = None;
                    }
                    return Ok(());
                }
                pending
                    .iter()
                    .map(|(key, version)| (key.clone(), *version))
                    .collect::<Vec<_>>()
            };
            self.replay_invalidations(&pool, &marked).await?;
        }
        Err(anyhow::anyhow!("Redis pending invalidations kept changing during recovery").into())
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    fn is_circuit_open(&self) -> bool {
        let until = self.inner.unhealthy_until_ms.load(Ordering::Acquire);
        until > 0 && Utc::now().timestamp_millis() < until
    }

    /// Returns the live `RedisPool` ONLY when enabled, connected, and not tripped by the circuit breaker.
    pub fn active_pool(&self) -> Option<Arc<RedisPool>> {
        if !self.is_enabled() || self.inner.unhealthy_until_ms.load(Ordering::Acquire) != 0 {
            return None;
        }
        self.inner.pool.load_full().as_ref().clone()
    }

    /// Returns the connection used by Redis Pub/Sub independently of the cache circuit breaker.
    /// A cache command timeout must not suppress auth invalidation or delay subscription recovery.
    pub fn pubsub_pool(&self) -> Option<Arc<RedisPool>> {
        if !self.is_enabled() {
            return None;
        }
        self.inner.pool.load_full().as_ref().clone()
    }

    /// Records a runtime Redis failure and opens the 15s circuit breaker so subsequent requests
    /// immediately fall back to PostgreSQL without waiting for timeouts.
    pub fn report_failure(&self, err: &dyn std::fmt::Display) {
        let redacted = redact_redis_error(&err.to_string());
        let until = Utc::now().timestamp_millis() + CIRCUIT_BREAKER_COOLDOWN_MS;
        let prev = self.inner.unhealthy_until_ms.swap(until, Ordering::AcqRel);
        if let Ok(mut guard) = self.inner.last_error.write() {
            *guard = Some(redacted.clone());
        }
        if prev == 0 || Utc::now().timestamp_millis() >= prev {
            warn!(
                error = %redacted,
                cooldown_secs = CIRCUIT_BREAKER_COOLDOWN_MS / 1000,
                "Redis cache temporarily unavailable; falling back to PostgreSQL"
            );
        }
    }

    pub fn report_success(&self) {
        if self.inner.unhealthy_until_ms.load(Ordering::Acquire) == 0
            && let Ok(mut guard) = self.inner.last_error.write()
        {
            *guard = None;
        }
    }

    /// Tests connectivity to configured `REDIS_URL` (`CONNECT + PING` within 3s) and activates
    /// Redis caching on this instance if healthy. Fails cleanly without flipping `enabled` on error.
    pub async fn test_and_enable(&self) -> AppResult<RedisCacheStatusDto> {
        let generation = *self.generation();
        let _guard = self.inner.connect_lock.lock().await;
        let Some(config) = self.active_config() else {
            return Err(AppError::validation(self.missing_config_message()));
        };
        let activated = match Self::connect(&config).await {
            Ok(pool) => self.activate_pool(Arc::new(pool), generation).await,
            Err(err) => Err(err),
        };
        match activated {
            Ok(()) => {
                info!(
                    "Redis cache enabled after connectivity verification and pending invalidation"
                );
                Ok(self.status())
            }
            Err(err) => {
                let redacted = redact_redis_error(&err.to_string());
                if *self.generation() == generation
                    && let Ok(mut err_guard) = self.inner.last_error.write()
                {
                    *err_guard = Some(redacted.clone());
                }
                Err(AppError::business(
                    400,
                    400001,
                    format!("Redis 连接测试失败，已继续使用 PostgreSQL：{redacted}"),
                ))
            }
        }
    }

    /// Immediately disables Redis caching on this instance and drops the active pool.
    pub fn disable(&self) -> RedisCacheStatusDto {
        let mut generation = self.generation();
        *generation = generation.wrapping_add(1);
        self.inner.enabled.store(false, Ordering::Release);
        self.inner.pool.store(Arc::new(None));
        self.inner.unhealthy_until_ms.store(0, Ordering::Release);
        if let Ok(mut err_guard) = self.inner.last_error.write() {
            *err_guard = None;
        }
        drop(generation);
        info!("Redis cache disabled; serving from PostgreSQL + in-process cache");
        self.status()
    }

    /// Reconciles local runtime state with the persisted `redis_cache_enable` flag in PostgreSQL.
    /// Invoked once at startup and periodically (~10s) so multi-instance deployments toggle live
    /// without restarting and recover automatically after transient Redis outages.
    pub async fn sync_from_flag(&self, db_enabled: bool) {
        self.sync_from_flags(db_enabled, self.cluster_mode()).await;
    }

    /// Reconciles enable + standalone/Cluster mode from PostgreSQL. Switching modes drops the
    /// live pool and reconnects after replaying pending invalidations.
    pub async fn sync_from_flags(&self, db_enabled: bool, cluster: bool) {
        self.set_cluster_mode(cluster);
        if !db_enabled {
            if self.is_enabled() || self.inner.pool.load().is_some() {
                let _ = self.disable();
            }
            return;
        }

        let generation = {
            let current = self.generation();
            if self.cluster_mode() != cluster {
                return;
            }
            self.inner.enabled.store(true, Ordering::Release);
            *current
        };
        if self.active_config().is_none() {
            let message = self.missing_config_message();
            if let Ok(mut err_guard) = self.inner.last_error.write() {
                *err_guard = Some(message);
            }
            return;
        }

        let existing = self.inner.pool.load_full().as_ref().clone();
        let circuit_open = self.is_circuit_open();
        let was_unhealthy = self.inner.unhealthy_until_ms.load(Ordering::Acquire) > 0;

        // Healthy & connected: nothing to reconnect.
        if existing.is_some() && !was_unhealthy {
            return;
        }
        // Still inside failure cooldown window: wait before probing again.
        if circuit_open {
            return;
        }

        let _guard = self.inner.connect_lock.lock().await;
        if !self.is_enabled() || *self.generation() != generation || self.cluster_mode() != cluster
        {
            return;
        }
        let Some(config) = self.active_config() else {
            return;
        };

        let result = async {
            let pool = match self.inner.pool.load_full().as_ref().clone() {
                Some(pool) => {
                    tokio::time::timeout(CONNECT_TIMEOUT, pool.ping())
                        .await
                        .map_err(|_| anyhow::anyhow!("Redis PING timed out"))??;
                    pool
                }
                None => Arc::new(Self::connect(&config).await?),
            };
            self.activate_pool(pool, generation).await
        }
        .await;
        match result {
            Ok(()) => info!("Redis cache connected after pending invalidation"),
            Err(err) if *self.generation() == generation => self.report_failure(&err),
            Err(_) => {}
        }
    }

    fn missing_config_message(&self) -> String {
        if self.cluster_mode() {
            "Cluster 模式已开启，但未配置环境变量 REDIS_NODES，请先在部署配置中设置集群节点"
                .to_string()
        } else {
            "未配置环境变量 REDIS_URL，请先在部署配置中设置单节点地址，或开启 Redis Cluster 开关"
                .to_string()
        }
    }

    pub fn status(&self) -> RedisCacheStatusDto {
        let configured = self.is_configured();
        let enabled = self.is_enabled();
        let cluster = self.cluster_mode();
        let cluster_configured = self.cluster_configured();
        let standalone_configured = self.standalone_configured();
        let connected = enabled
            && self.inner.pool.load().is_some()
            && self.inner.unhealthy_until_ms.load(Ordering::Acquire) == 0;
        let last_error = self.inner.last_error.read().ok().and_then(|g| g.clone());
        let mode_label = if cluster {
            "Redis Cluster"
        } else {
            "Redis 单节点"
        };

        if !enabled {
            let message = if configured {
                format!("{mode_label} 缓存未启用（当前使用 PostgreSQL + 进程内缓存）")
            } else {
                self.missing_config_message()
            };
            return RedisCacheStatusDto {
                configured,
                enabled: false,
                connected: false,
                cluster,
                cluster_configured,
                standalone_configured,
                state: "disabled".to_string(),
                message,
                last_error: None,
            };
        }

        if connected {
            RedisCacheStatusDto {
                configured,
                enabled: true,
                connected: true,
                cluster,
                cluster_configured,
                standalone_configured,
                state: "active".to_string(),
                message: format!("{mode_label} 缓存已启用"),
                last_error: None,
            }
        } else {
            RedisCacheStatusDto {
                configured,
                enabled: true,
                connected: false,
                cluster,
                cluster_configured,
                standalone_configured,
                state: "fallback".to_string(),
                message: format!("{mode_label} 暂时不可用，已自动回退到 PostgreSQL"),
                last_error,
            }
        }
    }

    // -------------------------------------------------------------------------
    // Best-effort cache helpers (never return error; trip circuit breaker on fail)
    // -------------------------------------------------------------------------

    pub async fn get_string(&self, key: &str) -> Option<String> {
        let pool = self.active_pool()?;
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.get_string(key)).await {
            Ok(Ok(val)) => {
                self.report_success();
                val
            }
            Ok(Err(err)) => {
                self.report_failure(&err);
                None
            }
            Err(_) => {
                self.report_failure(&"Redis GET timed out");
                None
            }
        }
    }

    /// Returns `Some(values)` on a successful Redis `MGET`, or `None` when Redis is disabled/unavailable.
    pub async fn mget_strings(&self, keys: &[String]) -> Option<Vec<Option<String>>> {
        if keys.is_empty() {
            return Some(Vec::new());
        }
        let pool = self.active_pool()?;
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.mget_strings(keys)).await {
            Ok(Ok(vals)) => {
                self.report_success();
                Some(vals)
            }
            Ok(Err(err)) => {
                self.report_failure(&err);
                None
            }
            Err(_) => {
                self.report_failure(&"Redis MGET timed out");
                None
            }
        }
    }

    pub async fn set_string(&self, key: &str, value: &str, ttl_secs: u64) {
        let Some(pool) = self.active_pool() else {
            return;
        };
        match tokio::time::timeout(
            CACHE_OP_TIMEOUT,
            pool.set_string(key, value, Some(ttl_secs)),
        )
        .await
        {
            Ok(Ok(())) => self.report_success(),
            Ok(Err(err)) => self.report_failure(&err),
            Err(_) => self.report_failure(&"Redis SET timed out"),
        }
    }

    pub async fn set_strings_ex_batch(&self, entries: &[(String, String, u64)]) {
        if entries.is_empty() {
            return;
        }
        let Some(pool) = self.active_pool() else {
            return;
        };
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.set_strings_ex_batch(entries)).await {
            Ok(Ok(())) => self.report_success(),
            Ok(Err(err)) => self.report_failure(&err),
            Err(_) => self.report_failure(&"Redis pipelined SET timed out"),
        }
    }

    pub async fn del(&self, key: &str) {
        let marked = self.mark_invalidation(key);
        if let Some(version) = marked {
            self.persist_marks(&[(key.to_string(), version)]).await;
        }
        let Some(pool) = self.active_pool() else {
            return;
        };
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.del(key)).await {
            Ok(Ok(())) => {
                if let Some(version) = marked {
                    self.clear_invalidation(key, version);
                    self.delete_persisted_marks(&[(key.to_string(), version)])
                        .await;
                }
                self.report_success();
            }
            Ok(Err(err)) => self.report_failure(&err),
            Err(_) => self.report_failure(&"Redis DEL timed out"),
        }
    }

    /// `None` means unavailable. Conditional deletes must never enter the unconditional DEL
    /// journal: replaying one later could remove a new value. Callers keep authoritative state.
    pub async fn del_if_value(&self, key: &str, expected: &str) -> Option<bool> {
        let pool = self.active_pool()?;
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.del_if_value(key, expected)).await {
            Ok(Ok(deleted)) => {
                self.report_success();
                Some(deleted)
            }
            Ok(Err(err)) => {
                self.report_failure(&err);
                None
            }
            Err(_) => {
                self.report_failure(&"Redis conditional DEL timed out");
                None
            }
        }
    }

    pub async fn del_many(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let marked = self.mark_invalidations(keys);
        self.persist_marks(&marked).await;
        let Some(pool) = self.active_pool() else {
            return;
        };
        match tokio::time::timeout(CACHE_OP_TIMEOUT, pool.del_many(keys)).await {
            Ok(Ok(())) => {
                self.clear_invalidations(&marked);
                self.delete_persisted_marks(&marked).await;
                self.report_success();
            }
            Ok(Err(err)) => self.report_failure(&err),
            Err(_) => self.report_failure(&"Redis DEL batch timed out"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_redis_credentials_from_errors() {
        let msg =
            "failed to connect to redis://default:s3cr3tPass@10.0.0.5:6379/0: connection refused";
        let clean = redact_redis_error(msg);
        assert!(!clean.contains("s3cr3tPass"));
        assert!(clean.contains("redis://***@10.0.0.5:6379/0"));
    }

    #[tokio::test]
    async fn runtime_redis_cache_defaults_disabled_and_falls_back_cleanly() {
        let unconfigured = RuntimeRedisCache::disabled();
        let st = unconfigured.status();
        assert!(!st.configured);
        assert!(!st.enabled);
        assert!(!st.connected);
        assert_eq!(st.state, "disabled");
        assert!(unconfigured.active_pool().is_none());
        assert!(unconfigured.test_and_enable().await.is_err());
        assert!(!unconfigured.is_enabled());

        // Configured with unreachable port: test_and_enable must fail cleanly without flipping enabled
        let unreachable = RuntimeRedisCache::new(Some("redis://127.0.0.1:1/0".to_string()));
        assert!(unreachable.status().configured);
        assert_eq!(unreachable.status().state, "disabled");
        assert!(unreachable.test_and_enable().await.is_err());
        assert!(!unreachable.is_enabled());
        assert_eq!(unreachable.status().state, "disabled");

        // Live sync when DB flag is enabled but Redis is unreachable enters automatic fallback
        unreachable.sync_from_flag(true).await;
        let fb = unreachable.status();
        assert!(fb.enabled);
        assert!(!fb.connected);
        assert_eq!(fb.state, "fallback");
        assert!(unreachable.active_pool().is_none());

        // Disabling clears fallback cleanly
        let off = unreachable.disable();
        assert!(!off.enabled);
        assert_eq!(off.state, "disabled");
        assert!(off.last_error.is_none());
    }

    #[test]
    fn cluster_node_urls_validate_db_zero_before_connecting() {
        let accepted = vec![
            "redis://127.0.0.1:6379".to_string(),
            "rediss://default:secret@cluster.example:6379/0".to_string(),
        ];
        assert!(validate_cluster_node_urls(&accepted).is_ok());

        let rejected = vec!["redis://default:secret@cluster.example:6379/1".to_string()];
        let err = validate_cluster_node_urls(&rejected).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Redis Cluster 仅支持 DB 0"));
        assert!(message.contains("DB 1"));
        assert!(!message.contains("secret"));

        let invalid_db = vec!["redis://cluster.example:6379/not-a-db".to_string()];
        assert!(
            validate_cluster_node_urls(&invalid_db)
                .unwrap_err()
                .to_string()
                .contains("数据库编号无效")
        );
    }

    #[tokio::test]
    async fn circuit_open_deletes_stay_pending_until_matching_version_replays() {
        let cache = RuntimeRedisCache::new(Some("redis://127.0.0.1:6379/0".to_string()));
        cache.inner.enabled.store(true, Ordering::Release);
        cache
            .inner
            .unhealthy_until_ms
            .store(i64::MAX, Ordering::Release);
        let key = "admin_settings";

        cache.del(key).await;
        let first = cache
            .inner
            .pending_invalidations
            .lock()
            .unwrap()
            .get(key)
            .copied();
        assert!(first.is_some());
        assert!(cache.active_pool().is_none());

        cache.del(key).await;
        let second = cache
            .inner
            .pending_invalidations
            .lock()
            .unwrap()
            .get(key)
            .copied();
        assert!(second > first);

        // Completion of an older DEL must not erase a newer invalidation recorded during recovery.
        cache.clear_invalidation(key, first.unwrap());
        assert_eq!(
            cache
                .inner
                .pending_invalidations
                .lock()
                .unwrap()
                .get(key)
                .copied(),
            second
        );
        cache.clear_invalidation(key, second.unwrap());
        assert!(
            !cache
                .inner
                .pending_invalidations
                .lock()
                .unwrap()
                .contains_key(key)
        );

        // Versions must never be reused after the entry was removed: a late completion carrying
        // the OLD version has to leave the freshly recorded invalidation untouched.
        cache.del(key).await;
        let third = cache
            .inner
            .pending_invalidations
            .lock()
            .unwrap()
            .get(key)
            .copied();
        assert!(third > second);
        cache.clear_invalidation(key, first.unwrap());
        cache.clear_invalidation(key, second.unwrap());
        assert_eq!(
            cache
                .inner
                .pending_invalidations
                .lock()
                .unwrap()
                .get(key)
                .copied(),
            third
        );
    }

    #[test]
    fn pending_snapshot_merge_keeps_the_newest_version_per_key() {
        let cache = RuntimeRedisCache::new(Some("redis://127.0.0.1:6379/0".to_string()));
        cache.merge_pending_snapshot(&[("a".to_string(), 10), ("b".to_string(), 4)]);
        cache.merge_pending_snapshot(&[("a".to_string(), 7), ("b".to_string(), 9)]);
        let pending = cache.inner.pending_invalidations.lock().unwrap();
        assert_eq!(pending.get("a"), Some(&10));
        assert_eq!(pending.get("b"), Some(&9));
    }

    #[test]
    fn redis_configuration_supports_standalone_and_cluster_modes() {
        let standalone = RuntimeRedisCache::new(Some(" redis://127.0.0.1:6379/0 ".to_string()));
        let config = standalone.active_config().unwrap();
        assert!(!config.cluster);
        assert_eq!(config.nodes, ["redis://127.0.0.1:6379/0"]);
        assert!(!standalone.cluster_mode());
        assert!(standalone.standalone_configured());
        assert!(!standalone.cluster_configured());

        let cluster = RuntimeRedisCache::with_cluster_nodes(vec![
            " redis://redis-1:6379 ".to_string(),
            String::new(),
            "redis://redis-2:6379".to_string(),
        ]);
        let config = cluster.active_config().unwrap();
        assert!(config.cluster);
        assert_eq!(
            config.nodes,
            ["redis://redis-1:6379", "redis://redis-2:6379"]
        );
        assert!(cluster.cluster_mode());

        let empty = RuntimeRedisCache::with_cluster_nodes(vec!["  ".to_string()]);
        assert!(!empty.is_configured());
    }

    #[test]
    fn admin_cluster_switch_selects_config_without_losing_standalone_fallback() {
        let cache = RuntimeRedisCache::with_deployment_modes(
            Some("redis://127.0.0.1:6379/0".to_string()),
            vec!["redis://redis-1:6379".to_string()],
            Some("panel-a".to_string()),
            false,
        );
        assert!(cache.standalone_configured());
        assert!(cache.cluster_configured());
        assert_eq!(cache.active_config().unwrap().nodes.len(), 1);
        assert!(!cache.active_config().unwrap().cluster);

        cache.set_cluster_mode(true);
        assert!(cache.cluster_mode());
        assert!(cache.active_config().unwrap().cluster);
        assert!(cache.status().cluster);

        cache.set_cluster_mode(false);
        assert!(!cache.active_config().unwrap().cluster);

        // Cluster-only deployments must report missing standalone config instead of silently
        // connecting to a Cluster seed node in standalone mode.
        let cluster_only = RuntimeRedisCache::with_deployment_modes(
            None,
            vec!["redis://redis-1:6379".to_string()],
            None,
            true,
        );
        assert!(cluster_only.is_configured());
        cluster_only.set_cluster_mode(false);
        assert!(!cluster_only.is_configured());
        assert!(cluster_only.missing_config_message().contains("REDIS_URL"));
    }

    #[test]
    fn batch_slot_groups_preserve_hash_tags_duplicates_and_input_order() {
        let keys = vec![
            "cache:{user:1}:profile".to_string(),
            "cache:{user:2}:profile".to_string(),
            "cache:{user:1}:settings".to_string(),
            "cache:{user:1}:profile".to_string(),
        ];
        let groups = group_indices_by_slot(&keys, |key| Slot::for_key(key.as_bytes()));

        assert_eq!(groups.len(), 2);
        let user_one_slot = Slot::for_key(b"cache:{user:1}:profile");
        let user_two_slot = Slot::for_key(b"cache:{user:2}:profile");
        assert_eq!(
            groups.get(&user_one_slot).map(Vec::as_slice),
            Some(&[0, 2, 3][..])
        );
        assert_eq!(
            groups.get(&user_two_slot).map(Vec::as_slice),
            Some(&[1][..])
        );
        for (slot, indices) in &groups {
            assert!(
                indices
                    .iter()
                    .all(|&index| Slot::for_key(keys[index].as_bytes()) == *slot)
            );
        }
    }

    #[test]
    fn batch_slot_groups_support_bounded_chunks() {
        let keys: Vec<String> = (0..=REDIS_BATCH_CHUNK_SIZE)
            .map(|index| format!("cache:{{shared}}:{index}"))
            .collect();
        let groups = group_indices_by_slot(&keys, |key| Slot::for_key(key.as_bytes()));
        let indices = groups.values().next().unwrap();

        assert_eq!(groups.len(), 1);
        assert_eq!(indices.len(), REDIS_BATCH_CHUNK_SIZE + 1);
        assert_eq!(
            indices
                .chunks(REDIS_BATCH_CHUNK_SIZE)
                .map(<[usize]>::len)
                .collect::<Vec<_>>(),
            [REDIS_BATCH_CHUNK_SIZE, 1]
        );
    }
}
