use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::Mutex;
use tracing::warn;

use crate::error::AppResult;
use crate::redis_pool::RuntimeRedisCache;

pub const SETTINGS_REDIS_KEY: &str = "admin_settings";
pub const REDIS_CACHE_ENABLE_KEY: &str = "redis_cache_enable";
pub const REDIS_CLUSTER_ENABLE_KEY: &str = "redis_cluster_enable";
const DEFAULT_LOCAL_TTL: Duration = Duration::from_secs(10);

fn parse_setting_bool(raw: Option<String>) -> Option<bool> {
    raw.map(|s| {
        let t = s.trim().to_ascii_lowercase();
        matches!(t.as_str(), "1" | "true" | "yes" | "on")
    })
}

/// Persisted Redis runtime switches (`redis_cache_enable` + `redis_cluster_enable`).
#[derive(Debug, Clone, Copy)]
pub struct RedisRuntimeFlags {
    pub enabled: bool,
    pub cluster: bool,
}

/// Reads both Redis switches directly from PostgreSQL, bypassing L1/L2 caches so every replica
/// observes toggles immediately. `default_cluster` keeps existing Cluster-only deployments
/// working when `redis_cluster_enable` has never been saved from the admin panel.
pub async fn load_redis_flags_from_db(
    db: &PgPool,
    default_cluster: bool,
) -> AppResult<RedisRuntimeFlags> {
    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT name, value FROM v2_settings WHERE LOWER(name) IN ($1, $2)")
            .bind(REDIS_CACHE_ENABLE_KEY)
            .bind(REDIS_CLUSTER_ENABLE_KEY)
            .fetch_all(db)
            .await?;
    let mut enabled = false;
    let mut cluster = None;
    for (name, value) in rows {
        match name.to_ascii_lowercase().as_str() {
            REDIS_CACHE_ENABLE_KEY => enabled = parse_setting_bool(value).unwrap_or(false),
            REDIS_CLUSTER_ENABLE_KEY => cluster = parse_setting_bool(value),
            _ => {}
        }
    }
    Ok(RedisRuntimeFlags {
        enabled,
        cluster: cluster.unwrap_or(default_cluster),
    })
}

/// Reads the persisted `redis_cache_enable` flag directly from PostgreSQL (`v2_settings`),
/// bypassing L1/L2 caches so multi-instance reconcilers observe live switches immediately.
pub async fn load_redis_cache_enable_from_db(db: &PgPool) -> AppResult<bool> {
    let raw: Option<Option<String>> =
        sqlx::query_scalar("SELECT value FROM v2_settings WHERE LOWER(name) = $1 LIMIT 1")
            .bind(REDIS_CACHE_ENABLE_KEY)
            .fetch_optional(db)
            .await?;
    let enabled = raw
        .flatten()
        .map(|s| {
            let t = s.trim().to_ascii_lowercase();
            matches!(t.as_str(), "1" | "true" | "yes" | "on")
        })
        .unwrap_or(false);
    Ok(enabled)
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Round-27 A27-P2-2 / cross-face (`round27_settings_merge_in_tx`):
/// validator over the CURRENT raw settings rows (lower-cased
/// name -> raw value), run inside the write transaction under
/// the settings advisory lock + row locks, so merged
/// cross-key checks (commission sum, path triple, guard
/// carry-equal) cannot race a concurrent partial save.
pub type SettingBatchValidatorRound27 =
    Arc<dyn Fn(&HashMap<String, Option<String>>) -> AppResult<()> + Send + Sync>;

/// Storage abstraction backing `SettingService` (L2 Redis + L3 PostgreSQL in production,
/// or deterministic in-memory backend in unit tests).
pub trait SettingStore: Send + Sync {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>>;
    fn save_to_cache(&self, raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>>;
    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>>;

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>>;
    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>>;
    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>>;

    /// Round-27 (`round27_settings_merge_in_tx`): validate the
    /// merged final state against current rows and write in
    /// ONE transaction. The default (in-memory test stores)
    /// loads, validates, then upserts; the PG store overrides
    /// with advisory + row locks so the check and the write
    /// are atomic against every other settings write.
    fn upsert_entries_checked_round27(
        &self,
        entries: &[(String, Option<String>)],
        check_keys: &[String],
        validator: SettingBatchValidatorRound27,
    ) -> BoxFuture<'_, AppResult<()>> {
        let entries = entries.to_vec();
        let check_keys = check_keys.to_vec();
        Box::pin(async move {
            let mut current = self.load_all_from_db().await?;
            current.retain(|k, _| check_keys.iter().any(|c| c.eq_ignore_ascii_case(k)));
            // Normalise keys to lower-case for the validator.
            let current: HashMap<String, Option<String>> = current
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect();
            validator(&current)?;
            self.upsert_entries(&entries).await
        })
    }
}

/// Production L2 (optional Redis) + L3 (PostgreSQL `v2_settings`) backing store.
pub struct PgRedisSettingStore {
    db: PgPool,
    redis: RuntimeRedisCache,
}

impl PgRedisSettingStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self { db, redis }
    }
}

impl SettingStore for PgRedisSettingStore {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async move {
            let Some(json_str) = self.redis.get_string(SETTINGS_REDIS_KEY).await else {
                return Ok(None);
            };
            match serde_json::from_str::<HashMap<String, String>>(&json_str) {
                Ok(map) => Ok(Some(map)),
                Err(err) => {
                    warn!(error = %err, "Corrupted admin_settings JSON in Redis, falling back to DB");
                    Ok(None)
                }
            }
        })
    }

    fn save_to_cache(&self, raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        let serialized = serde_json::to_string(raw).unwrap_or_else(|_| "{}".to_string());
        Box::pin(async move {
            self.redis
                .set_string(SETTINGS_REDIS_KEY, &serialized, 60) // M19: bound cross-replica stale resurrection
                .await;
            Ok(())
        })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            self.redis.del(SETTINGS_REDIS_KEY).await;
            Ok(())
        })
    }

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move {
            let rows: Vec<(String, Option<String>)> =
                sqlx::query_as("SELECT name, value FROM v2_settings")
                    .fetch_all(&self.db)
                    .await?;

            let mut map = HashMap::with_capacity(rows.len());
            for (name, value) in rows {
                map.insert(name.to_ascii_lowercase(), value);
            }
            Ok(map)
        })
    }

    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let mut deduped: std::collections::BTreeMap<String, Option<String>> =
            std::collections::BTreeMap::new();
        for (name, value) in entries {
            deduped.insert(name.to_ascii_lowercase(), value.clone());
        }
        let db = self.db.clone();
        Box::pin(async move {
            if deduped.is_empty() {
                return Ok(());
            }
            let mut names = Vec::with_capacity(deduped.len());
            let mut values = Vec::with_capacity(deduped.len());
            for (k, v) in deduped {
                names.push(k);
                values.push(v);
            }
            // Round-27 (`round27_settings_merge_in_tx`): every
            // settings write takes the same advisory lock, so a
            // checked merged validation (commission sum / path
            // triple / carry-equal) cannot interleave with an
            // unchecked partial save either.
            let mut tx = db.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext('xboard_settings_batch_round27'))")
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                r#"
                INSERT INTO v2_settings (name, value, created_at, updated_at)
                SELECT u.name, u.value, NOW(), NOW()
                FROM UNNEST($1::text[], $2::text[]) AS u(name, value)
                ON CONFLICT (LOWER(name))
                DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()
                "#,
            )
            .bind(&names)
            .bind(&values)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(())
        })
    }

    fn upsert_entries_checked_round27(
        &self,
        entries: &[(String, Option<String>)],
        check_keys: &[String],
        validator: SettingBatchValidatorRound27,
    ) -> BoxFuture<'_, AppResult<()>> {
        let mut deduped: std::collections::BTreeMap<String, Option<String>> =
            std::collections::BTreeMap::new();
        for (name, value) in entries {
            deduped.insert(name.to_ascii_lowercase(), value.clone());
        }
        let mut keys: Vec<String> = check_keys.iter().map(|k| k.to_ascii_lowercase()).collect();
        keys.sort_unstable();
        keys.dedup();
        let db = self.db.clone();
        Box::pin(async move {
            let mut tx = db.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext('xboard_settings_batch_round27'))")
                .execute(&mut *tx)
                .await?;
            // Row-lock the checked keys that exist (sorted by
            // name via the query order); missing keys are
            // covered by the advisory lock against every other
            // settings write path.
            let rows: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT name, value FROM v2_settings WHERE LOWER(name) = ANY($1) ORDER BY LOWER(name) FOR UPDATE",
            )
            .bind(&keys)
            .fetch_all(&mut *tx)
            .await?;
            let current: HashMap<String, Option<String>> = rows
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect();
            if let Err(err) = validator(&current) {
                tx.rollback().await?;
                return Err(err);
            }
            if !deduped.is_empty() {
                let mut names = Vec::with_capacity(deduped.len());
                let mut values = Vec::with_capacity(deduped.len());
                for (k, v) in deduped {
                    names.push(k);
                    values.push(v);
                }
                sqlx::query(
                    r#"
                    INSERT INTO v2_settings (name, value, created_at, updated_at)
                    SELECT u.name, u.value, NOW(), NOW()
                    FROM UNNEST($1::text[], $2::text[]) AS u(name, value)
                    ON CONFLICT (LOWER(name))
                    DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()
                    "#,
                )
                .bind(&names)
                .bind(&values)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = name.to_ascii_lowercase();
        let db = self.db.clone();
        Box::pin(async move {
            let mut tx = db.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext('xboard_settings_batch_round27'))")
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM v2_settings WHERE LOWER(name) = $1")
                .bind(&key)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(())
        })
    }
}

#[derive(Debug)]
struct CachedSettings {
    loaded_at: Option<Instant>,
    values: HashMap<String, Value>,
}

impl CachedSettings {
    fn empty() -> Self {
        Self {
            loaded_at: None,
            values: HashMap::new(),
        }
    }

    fn is_fresh(&self, ttl: Duration) -> bool {
        self.loaded_at.is_some_and(|t| t.elapsed() < ttl)
    }
}

/// Multi-tier dynamic system setting service (L1 `ArcSwap` memory + L2 Redis + L3 PostgreSQL).
/// Equivalent to `admin_setting()` / `App\Support\Setting` in legacy Xboard.
#[derive(Clone)]
pub struct SettingService {
    store: Arc<dyn SettingStore>,
    l1: Arc<ArcSwap<CachedSettings>>,
    refresh_lock: Arc<Mutex<()>>,
    local_ttl: Duration,
    /// M19: bumped by flush(); a loader that started before a flush
    /// must not write its pre-flush snapshot back into L1/L2.
    generation: Arc<std::sync::atomic::AtomicU64>,
}

impl SettingService {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self::with_store(
            Arc::new(PgRedisSettingStore::new(db, redis)),
            DEFAULT_LOCAL_TTL,
        )
    }

    pub fn with_store(store: Arc<dyn SettingStore>, local_ttl: Duration) -> Self {
        Self {
            store,
            l1: Arc::new(ArcSwap::from_pointee(CachedSettings::empty())),
            refresh_lock: Arc::new(Mutex::new(())),
            local_ttl,
            generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Parses a raw string value following `App\Models\Setting::getContentValue()`:
    /// - Pure numeric strings (`"60"`, `"1.5"`, `"0012"`) stay `Value::String` so string consumers
    ///   and numeric consumers can both inspect them predictably without losing leading zeros.
    /// - Valid JSON objects, arrays, booleans, or quoted strings decode into structured `Value`.
    /// - Plain strings stay `Value::String`.
    pub fn parse_raw_setting(raw: Option<&str>) -> Value {
        let Some(s) = raw else {
            return Value::Null;
        };
        let trimmed = s.trim();
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Value::String(s.to_string());
        }
        if ((trimmed.starts_with('{') && trimmed.ends_with('}'))
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            || trimmed == "true"
            || trimmed == "false"
            || trimmed == "null")
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return parsed;
        }
        Value::String(s.to_string())
    }

    pub fn encode_setting_value(value: &Value) -> Option<String> {
        match value {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(if *b { "1".to_string() } else { "0".to_string() }),
            Value::Number(n) => Some(n.to_string()),
            Value::Array(_) | Value::Object(_) => serde_json::to_string(value).ok(),
        }
    }

    async fn ensure_loaded(&self) -> AppResult<Arc<CachedSettings>> {
        use std::sync::atomic::Ordering;
        let current = self.l1.load_full();
        if current.is_fresh(self.local_ttl) {
            return Ok(current);
        }

        let _guard = self.refresh_lock.lock().await;
        // M19: if flush() ran while we were loading, our snapshot may
        // predate the write that triggered the flush — discard and
        // reload instead of resurrecting stale switches.
        for _attempt in 0..3 {
            let recheck = self.l1.load_full();
            if recheck.is_fresh(self.local_ttl) {
                return Ok(recheck);
            }
            let gen_at_start = self.generation.load(Ordering::Acquire);

            // L2: Try Redis cache first
            if let Some(cached_raw) = self.store.load_from_cache().await? {
                if self.generation.load(Ordering::Acquire) != gen_at_start {
                    continue;
                }
                let values = cached_raw
                    .into_iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), Self::parse_raw_setting(Some(&v))))
                    .collect();
                let snapshot = Arc::new(CachedSettings {
                    loaded_at: Some(Instant::now()),
                    values,
                });
                self.l1.store(Arc::clone(&snapshot));
                return Ok(snapshot);
            }

            // L3: Load from PostgreSQL `v2_settings` and backfill L2 + L1
            let db_rows = self.store.load_all_from_db().await?;
            if self.generation.load(Ordering::Acquire) != gen_at_start {
                continue;
            }
            let mut redis_map = HashMap::with_capacity(db_rows.len());
            let mut parsed_map = HashMap::with_capacity(db_rows.len());
            for (k, opt_val) in db_rows {
                let lower = k.to_ascii_lowercase();
                if let Some(ref v) = opt_val {
                    redis_map.insert(lower.clone(), v.clone());
                }
                parsed_map.insert(lower, Self::parse_raw_setting(opt_val.as_deref()));
            }
            self.store.save_to_cache(&redis_map).await?;
            if self.generation.load(Ordering::Acquire) != gen_at_start {
                // Flush raced our L2 backfill: drop the possibly stale
                // L2 entry again and reload.
                let _ = self.store.invalidate_cache().await;
                continue;
            }
            let snapshot = Arc::new(CachedSettings {
                loaded_at: Some(Instant::now()),
                values: parsed_map,
            });
            self.l1.store(Arc::clone(&snapshot));
            return Ok(snapshot);
        }
        // Repeated flush races: serve whatever L1 holds (possibly
        // empty) rather than looping forever; next call retries.
        Ok(self.l1.load_full())
    }

    /// Retrieves a setting as `serde_json::Value` (case-insensitive key).
    pub async fn get(&self, key: &str) -> AppResult<Option<Value>> {
        let snap = self.ensure_loaded().await?;
        let lower = key.to_ascii_lowercase();
        Ok(snap.values.get(&lower).cloned().filter(|v| !v.is_null()))
    }

    /// Retrieves a setting as `String`, falling back to `default` when absent or empty.
    pub async fn get_string(&self, key: &str, default: &str) -> AppResult<String> {
        Ok(self
            .get_opt_string(key)
            .await?
            .unwrap_or_else(|| default.to_string()))
    }

    pub async fn get_opt_string(&self, key: &str) -> AppResult<Option<String>> {
        let Some(val) = self.get(key).await? else {
            return Ok(None);
        };
        let rendered = match val {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => {
                if b {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            }
            other => other.to_string(),
        };
        Ok(Some(rendered))
    }

    /// Retrieves an integer setting (`i64`), parsing numeric strings transparently.
    pub async fn get_i64(&self, key: &str, default: i64) -> AppResult<i64> {
        let Some(val) = self.get(key).await? else {
            return Ok(default);
        };
        let parsed = match val {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            Value::Bool(b) => Some(i64::from(b)),
            _ => None,
        };
        Ok(parsed.unwrap_or(default))
    }

    /// Retrieves a boolean setting (`"1"`, `"true"`, `1`, `true` -> `true`).
    pub async fn get_bool(&self, key: &str, default: bool) -> AppResult<bool> {
        let Some(val) = self.get(key).await? else {
            return Ok(default);
        };
        let parsed = match val {
            Value::Bool(b) => Some(b),
            Value::Number(n) => n.as_i64().map(|i| i != 0),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" | "" => Some(false),
                _ => None,
            },
            _ => None,
        };
        Ok(parsed.unwrap_or(default))
    }

    /// Effective admin-login captcha switch.
    ///
    /// The admin switch is separate from the user switch, but it defaults
    /// to following the user switch: when `admin_captcha_enable` was never
    /// explicitly saved, an operator who turned user captcha on gets admin
    /// captcha on too, instead of a silently captcha-free admin login
    /// (audit: default-insecure footgun). Once the switch is explicitly
    /// saved (either way), the stored value wins.
    pub async fn admin_captcha_enabled(&self) -> AppResult<bool> {
        if self.get("admin_captcha_enable").await?.is_some() {
            self.get_bool("admin_captcha_enable", false).await
        } else {
            self.get_bool("captcha_enable", false).await
        }
    }

    /// Whether `admin_captcha_enable` was explicitly saved.
    ///
    /// `false` means the admin switch currently follows the user switch
    /// (`admin_captcha_enabled()` returns the user value). The admin UI
    /// shows this so the operator can tell an inherited value from an
    /// explicit one — and it only sends the key on save when the operator
    /// touches the toggle, so an untouched displayed (effective) value is
    /// never persisted as an explicit row (audit M1, re-audit of 05046f9).
    pub async fn admin_captcha_explicit(&self) -> AppResult<bool> {
        Ok(self.get("admin_captcha_enable").await?.is_some())
    }

    /// Batch lookup equivalent to `admin_settings_batch()`.
    pub async fn get_batch(&self, keys: &[&str]) -> AppResult<HashMap<String, Option<Value>>> {
        let snap = self.ensure_loaded().await?;
        let mut out = HashMap::with_capacity(keys.len());
        for &key in keys {
            let lower = key.to_ascii_lowercase();
            out.insert(
                key.to_string(),
                snap.values.get(&lower).cloned().filter(|v| !v.is_null()),
            );
        }
        Ok(out)
    }

    /// Returns a full snapshot map of all settings (`admin_setting(null)`).
    pub async fn all(&self) -> AppResult<HashMap<String, Value>> {
        let snap = self.ensure_loaded().await?;
        Ok(snap.values.clone())
    }

    /// Updates a single setting in PostgreSQL and flushes L2 Redis + L1 memory caches.
    pub async fn set(&self, key: &str, value: Value) -> AppResult<()> {
        let normalized = key.to_ascii_lowercase();
        let encoded = Self::encode_setting_value(&value);
        self.store.upsert_entries(&[(normalized, encoded)]).await?;
        self.flush().await
    }

    /// Atomically updates multiple settings in a single transaction and flushes caches.
    pub async fn save_batch(&self, settings: &HashMap<String, Value>) -> AppResult<()> {
        let entries: Vec<(String, Option<String>)> = settings
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), Self::encode_setting_value(v)))
            .collect();
        self.store.upsert_entries(&entries).await?;
        self.flush().await
    }

    /// Round-27 (`round27_settings_merge_in_tx`): batch save
    /// whose merged cross-key validation runs inside the
    /// write transaction against the current rows.
    pub async fn save_batch_checked_round27(
        &self,
        settings: &HashMap<String, Value>,
        check_keys: &[&str],
        validator: SettingBatchValidatorRound27,
    ) -> AppResult<()> {
        let entries: Vec<(String, Option<String>)> = settings
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), Self::encode_setting_value(v)))
            .collect();
        let keys: Vec<String> = check_keys.iter().map(|k| k.to_string()).collect();
        self.store
            .upsert_entries_checked_round27(&entries, &keys, validator)
            .await?;
        self.flush().await
    }

    /// Removes a setting from PostgreSQL and flushes L2 + L1 caches.
    pub async fn remove(&self, key: &str) -> AppResult<()> {
        self.store.delete_entry(key).await?;
        self.flush().await
    }

    /// Invalidates both L2 Redis cache and L1 in-memory snapshot.
    pub async fn flush(&self) -> AppResult<()> {
        // M19: bump generation FIRST so any in-flight loader discards
        // its pre-flush snapshot instead of writing it back.
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.store.invalidate_cache().await?;
        self.l1.store(Arc::new(CachedSettings::empty()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct MockSettingStore {
        redis_cache: Mutex<Option<HashMap<String, String>>>,
        db_rows: Mutex<HashMap<String, Option<String>>>,
        db_loads: AtomicUsize,
        redis_loads: AtomicUsize,
    }

    impl SettingStore for MockSettingStore {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            Box::pin(async move {
                self.redis_loads.fetch_add(1, Ordering::SeqCst);
                Ok(self.redis_cache.lock().await.clone())
            })
        }

        fn save_to_cache(&self, raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            let cloned = raw.clone();
            Box::pin(async move {
                *self.redis_cache.lock().await = Some(cloned);
                Ok(())
            })
        }

        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async move {
                *self.redis_cache.lock().await = None;
                Ok(())
            })
        }

        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            Box::pin(async move {
                self.db_loads.fetch_add(1, Ordering::SeqCst);
                Ok(self.db_rows.lock().await.clone())
            })
        }

        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            let owned = entries.to_vec();
            Box::pin(async move {
                let mut db = self.db_rows.lock().await;
                for (k, v) in owned {
                    db.insert(k, v);
                }
                Ok(())
            })
        }

        fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
            let key = name.to_ascii_lowercase();
            Box::pin(async move {
                self.db_rows.lock().await.remove(&key);
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn l1_and_l2_cache_hierarchy_and_invalidation_work() {
        let store = Arc::new(MockSettingStore::default());
        store
            .upsert_entries(&[
                ("app_name".to_string(), Some("Xboard Rust".to_string())),
                ("server_push_interval".to_string(), Some("60".to_string())),
                ("safe_mode_enable".to_string(), Some("1".to_string())),
                (
                    "email_whitelist_suffix".to_string(),
                    Some(r#"["gmail.com","outlook.com"]"#.to_string()),
                ),
            ])
            .await
            .unwrap();

        let service = SettingService::with_store(store.clone(), Duration::from_secs(60));

        // Cold read hits L2 (miss) -> L3 DB (1 load) -> populates L2 & L1
        assert_eq!(
            service.get_string("APP_NAME", "Default").await.unwrap(),
            "Xboard Rust"
        );
        assert_eq!(store.db_loads.load(Ordering::SeqCst), 1);

        // Subsequent reads hit L1 ArcSwap directly with zero DB or Redis calls
        assert_eq!(
            service.get_i64("server_push_interval", 30).await.unwrap(),
            60
        );
        assert!(service.get_bool("safe_mode_enable", false).await.unwrap());
        assert_eq!(
            service.get("email_whitelist_suffix").await.unwrap(),
            Some(json!(["gmail.com", "outlook.com"]))
        );
        assert_eq!(store.db_loads.load(Ordering::SeqCst), 1);
        assert_eq!(store.redis_loads.load(Ordering::SeqCst), 1);

        // Simulate a second instance with expired L1: should hit L2 Redis without hitting L3 DB
        let second_instance = SettingService::with_store(store.clone(), Duration::from_secs(60));
        assert_eq!(
            second_instance.get_string("app_name", "").await.unwrap(),
            "Xboard Rust"
        );
        assert_eq!(store.db_loads.load(Ordering::SeqCst), 1);
        assert_eq!(store.redis_loads.load(Ordering::SeqCst), 2);

        // Updating a key flushes both L2 Redis and L1 memory
        service.set("app_name", json!("Xboard v2")).await.unwrap();
        assert_eq!(
            service.get_string("app_name", "").await.unwrap(),
            "Xboard v2"
        );
        assert_eq!(store.db_loads.load(Ordering::SeqCst), 2);
    }
}
