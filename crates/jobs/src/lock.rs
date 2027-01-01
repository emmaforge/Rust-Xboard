use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;
use xboard_core::error::{AppError, AppResult};
use xboard_core::redis_pool::RedisPool;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Distributed lock abstraction guaranteeing `onOneServer()` + `withoutOverlapping()`
/// semantics across horizontally scaled `xboard-api` replicas.
pub trait DistributedLock: Send + Sync {
    /// Attempts to acquire `key` for `ttl_secs`. Returns `Some(token)` if acquired,
    /// or `None` if another worker currently holds the lock.
    fn acquire(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<Option<String>>>;

    /// Atomically releases `key` only if its stored value still equals `token`.
    fn release(&self, key: &str, token: &str) -> BoxFuture<'_, AppResult<()>>;

    /// M17: extends the lease by `ttl_secs` if still owned. Returns
    /// false when the lease was lost. Default: unsupported (false) —
    /// production PG/Redis locks override.
    fn renew(&self, _key: &str, _token: &str, _ttl_secs: u64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }
}

/// Dropping the set aborts the heartbeat even if the owner is cancelled
/// while awaiting work. A bare JoinHandle would detach the task instead.
fn spawn_renewal(
    lock: &Arc<dyn DistributedLock>,
    key: &str,
    token: &str,
    ttl_secs: u64,
) -> tokio::task::JoinSet<()> {
    let mut heartbeat = tokio::task::JoinSet::new();
    let (lock, key, token) = (lock.clone(), key.to_owned(), token.to_owned());
    heartbeat.spawn(async move {
        let interval = Duration::from_secs(ttl_secs.clamp(1, 180)) / 3;
        loop {
            tokio::time::sleep(interval).await;
            match lock.renew(&key, &token, ttl_secs).await {
                Ok(true) => {}
                Ok(false) => {
                    warn!(lock_key = %key, "distributed lock lease lost during execution");
                    break;
                }
                Err(err) => {
                    warn!(lock_key = %key, error = %err, "distributed lock renewal failed");
                }
            }
        }
    });
    heartbeat
}

/// PostgreSQL-backed distributed lock (`v2_distributed_lock`) guaranteeing `onOneServer()` +
/// `withoutOverlapping()` semantics identically whether optional Redis caching is enabled or disabled.
#[derive(Clone)]
pub struct PgDistributedLock {
    db: PgPool,
}

impl PgDistributedLock {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl DistributedLock for PgDistributedLock {
    fn acquire(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<Option<String>>> {
        let key_owned = key.to_string();
        let token = Uuid::new_v4().to_string();
        let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(60) as f64;
        Box::pin(async move {
            let acquired: Option<String> = sqlx::query_scalar(
                r#"
                INSERT INTO v2_distributed_lock (lock_key, owner_token, expires_at)
                VALUES ($1, $2, NOW() + make_interval(secs => $3))
                ON CONFLICT (lock_key) DO UPDATE
                    SET owner_token = EXCLUDED.owner_token,
                        expires_at = EXCLUDED.expires_at
                    WHERE v2_distributed_lock.expires_at <= NOW()
                RETURNING owner_token
                "#,
            )
            .bind(&key_owned)
            .bind(&token)
            .bind(ttl)
            .fetch_optional(&self.db)
            .await?;
            Ok(acquired)
        })
    }

    fn release(&self, key: &str, token: &str) -> BoxFuture<'_, AppResult<()>> {
        let key_owned = key.to_string();
        let token_owned = token.to_string();
        Box::pin(async move {
            sqlx::query("DELETE FROM v2_distributed_lock WHERE lock_key = $1 AND owner_token = $2")
                .bind(&key_owned)
                .bind(&token_owned)
                .execute(&self.db)
                .await?;
            Ok(())
        })
    }

    fn renew(&self, key: &str, token: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<bool>> {
        let key_owned = key.to_string();
        let token_owned = token.to_string();
        let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(60) as f64;
        Box::pin(async move {
            let updated = sqlx::query(
                "UPDATE v2_distributed_lock SET expires_at = NOW() + make_interval(secs => $3) \
                 WHERE lock_key = $1 AND owner_token = $2 AND expires_at > NOW()",
            )
            .bind(&key_owned)
            .bind(&token_owned)
            .bind(ttl)
            .execute(&self.db)
            .await?;
            Ok(updated.rows_affected() == 1)
        })
    }
}

/// Redis-backed distributed lock using `SET key token NX EX ttl` + atomic Lua release.
#[derive(Clone)]
pub struct RedisDistributedLock {
    redis: RedisPool,
}

impl RedisDistributedLock {
    pub fn new(redis: RedisPool) -> Self {
        Self { redis }
    }
}

const RELEASE_LOCK_LUA: &str = r#"
if redis.call("GET", KEYS[1]) == ARGV[1] then
    return redis.call("DEL", KEYS[1])
else
    return 0
end
"#;

const RENEW_LOCK_LUA: &str = r#"
if redis.call("GET", KEYS[1]) == ARGV[1] then
    return redis.call("EXPIRE", KEYS[1], ARGV[2])
else
    return 0
end
"#;

impl DistributedLock for RedisDistributedLock {
    fn acquire(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<Option<String>>> {
        let key_owned = self.redis.key(key);
        let token = Uuid::new_v4().to_string();
        let ttl = ttl_secs.max(1);
        Box::pin(async move {
            let mut conn = self.redis.connection();
            let result: Option<String> = redis::cmd("SET")
                .arg(&key_owned)
                .arg(&token)
                .arg("NX")
                .arg("EX")
                .arg(ttl)
                .query_async(&mut conn)
                .await?;
            if result.as_deref() == Some("OK") {
                Ok(Some(token))
            } else {
                Ok(None)
            }
        })
    }

    fn release(&self, key: &str, token: &str) -> BoxFuture<'_, AppResult<()>> {
        let key_owned = self.redis.key(key);
        let token_owned = token.to_string();
        Box::pin(async move {
            let mut conn = self.redis.connection();
            let _: i64 = redis::Script::new(RELEASE_LOCK_LUA)
                .key(&key_owned)
                .arg(&token_owned)
                .invoke_async(&mut conn)
                .await?;
            Ok(())
        })
    }

    fn renew(&self, key: &str, token: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<bool>> {
        let key_owned = self.redis.key(key);
        let token_owned = token.to_string();
        let ttl = ttl_secs.max(1);
        Box::pin(async move {
            let mut conn = self.redis.connection();
            let renewed: i64 = redis::Script::new(RENEW_LOCK_LUA)
                .key(&key_owned)
                .arg(&token_owned)
                .arg(ttl)
                .invoke_async(&mut conn)
                .await?;
            Ok(renewed == 1)
        })
    }
}

/// In-memory lock implementation for unit tests and single-node test harnesses.
#[derive(Default, Clone)]
pub struct InMemoryDistributedLock {
    entries: Arc<Mutex<HashMap<String, (String, Instant)>>>,
}

impl InMemoryDistributedLock {
    pub fn new() -> Self {
        Self::default()
    }

    fn expires_at(now: Instant, ttl_secs: u64) -> AppResult<Instant> {
        now.checked_add(Duration::from_secs(ttl_secs.max(1)))
            .ok_or_else(|| AppError::validation("lock TTL exceeds clock range"))
    }
}

impl DistributedLock for InMemoryDistributedLock {
    fn acquire(&self, key: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<Option<String>>> {
        let key_owned = key.to_string();
        Box::pin(async move {
            let mut map = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            map.retain(|_, (_, exp)| *exp > now);
            if map.contains_key(&key_owned) {
                return Ok(None);
            }
            let token = Uuid::new_v4().to_string();
            map.insert(key_owned, (token.clone(), Self::expires_at(now, ttl_secs)?));
            Ok(Some(token))
        })
    }

    fn release(&self, key: &str, token: &str) -> BoxFuture<'_, AppResult<()>> {
        let key_owned = key.to_string();
        let token_owned = token.to_string();
        Box::pin(async move {
            let mut map = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map
                .get(&key_owned)
                .is_some_and(|(stored, _)| stored == &token_owned)
            {
                map.remove(&key_owned);
            }
            Ok(())
        })
    }

    fn renew(&self, key: &str, token: &str, ttl_secs: u64) -> BoxFuture<'_, AppResult<bool>> {
        let key_owned = key.to_string();
        let token_owned = token.to_string();
        Box::pin(async move {
            let mut map = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            match map.get_mut(&key_owned) {
                Some((stored, exp)) if *stored == token_owned && *exp > now => {
                    *exp = Self::expires_at(now, ttl_secs)?;
                    Ok(true)
                }
                _ => Ok(false),
            }
        })
    }
}

/// Runs `work` exclusively while holding `key` for up to `ttl_secs`.
/// Returns `Ok(None)` when another node holds the lock, or `Ok(Some(result))` when executed.
pub async fn run_with_lock<F, Fut, T>(
    lock: &Arc<dyn DistributedLock>,
    key: &str,
    ttl_secs: u64,
    work: F,
) -> AppResult<Option<T>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    let Some(token) = lock.acquire(key, ttl_secs).await? else {
        return Ok(None);
    };
    let renewal = spawn_renewal(lock, key, &token, ttl_secs);
    let outcome = work().await;
    drop(renewal);
    if let Err(err) = lock.release(key, &token).await {
        warn!(lock_key = %key, error = %err, detail = %err.log_detail(), "Failed to release distributed lock");
    }
    outcome.map(Some)
}

/// Runs `work` at most once per scheduled time slot (`onOneServer()` semantics across replicas
/// with slight wall-clock / timer jitter).
///
/// Unlike [`run_with_lock`], the slot lease is **retained** after `work` succeeds so another
/// replica firing milliseconds later within the same cron slot skips cleanly (`Ok(None)`).
/// If `work` returns `Err`, the lease is released immediately so a sibling replica can retry.
pub async fn run_once_per_slot<F, Fut, T>(
    lock: &Arc<dyn DistributedLock>,
    slot_key: &str,
    ttl_secs: u64,
    work: F,
) -> AppResult<Option<T>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    let Some(token) = lock.acquire(slot_key, ttl_secs).await? else {
        return Ok(None);
    };
    let renewal = spawn_renewal(lock, slot_key, &token, ttl_secs);
    let outcome = work().await;
    drop(renewal);
    match outcome {
        Ok(val) => Ok(Some(val)),
        Err(err) => {
            if let Err(rel_err) = lock.release(slot_key, &token).await {
                warn!(lock_key = %slot_key, error = %rel_err, "Failed to release failed slot lock");
            }
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_work_stops_both_lease_heartbeats() {
        let lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
        for key in ["regular", "slot"] {
            let owner = lock.clone();
            let (started, running) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let work = || async move {
                    started.send(()).unwrap();
                    std::future::pending::<AppResult<()>>().await
                };
                if key == "regular" {
                    run_with_lock(&owner, key, 90, work).await
                } else {
                    run_once_per_slot(&owner, key, 90, work).await
                }
            });
            running.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        tokio::task::yield_now().await;
        assert_eq!(
            Arc::strong_count(&lock),
            1,
            "heartbeat detached after cancellation"
        );
    }

    #[tokio::test]
    async fn shortest_lease_renews_during_work_then_releases() {
        let lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::new());
        let result = run_with_lock(&lock, "job", 1, || async {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            assert!(lock.acquire("job", 1).await?.is_none());
            Ok(42)
        })
        .await;
        assert_eq!(result.unwrap(), Some(42));
        assert!(lock.acquire("job", 1).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn pg_cancelled_slot_becomes_available_after_last_renewal() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipped PG lease test without TEST_DATABASE_URL");
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TEMP TABLE v2_distributed_lock (
                lock_key TEXT PRIMARY KEY, owner_token TEXT NOT NULL, expires_at TIMESTAMPTZ NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let lock: Arc<dyn DistributedLock> = Arc::new(PgDistributedLock::new(pool.clone()));
        let key = Uuid::new_v4().to_string();
        let (started, running) = tokio::sync::oneshot::channel();
        let mut owner = Box::pin(run_once_per_slot(&lock, &key, 1, || async move {
            started.send(()).unwrap();
            std::future::pending::<AppResult<()>>().await
        }));
        tokio::select! {
            result = &mut owner => panic!("unexpected early completion: {result:?}"),
            ready = running => ready.unwrap(),
        }
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(lock.acquire(&key, 1).await.unwrap().is_none());
        drop(owner);
        tokio::time::timeout(Duration::from_secs(3), async {
            while lock.acquire(&key, 1).await.unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("cancelled slot was still renewed");
        pool.close().await;
    }

    #[tokio::test]
    async fn unrepresentable_memory_lease_does_not_damage_existing_lock() {
        let lock = InMemoryDistributedLock::new();
        let token = lock.acquire("held", 30).await.unwrap().unwrap();
        assert!(lock.acquire("other", u64::MAX).await.is_err());
        assert!(lock.renew("held", &token, u64::MAX).await.is_err());
        assert!(lock.renew("held", &token, 30).await.unwrap());
        assert!(lock.acquire("other", 30).await.unwrap().is_some());
    }
}
