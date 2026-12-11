use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};
use tracing::info;

use crate::config::EnvConfig;
use crate::error::AppResult;

/// Initializes the shared PostgreSQL connection pool with production timeouts,
/// connection health verification (`test_before_acquire`), and statement/idle-in-tx guards.
pub async fn create_pg_pool(config: &EnvConfig) -> AppResult<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .min_connections(config.database_min_connections)
        .acquire_timeout(Duration::from_secs(10))
        .idle_timeout(Duration::from_secs(600))
        .max_lifetime(Duration::from_secs(1800))
        .test_before_acquire(true)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "SET application_name = 'xboard-rust'; \
                     SET statement_timeout = '25s'; \
                     SET idle_in_transaction_session_timeout = '30s';",
                )
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect(&config.database_url)
        .await?;

    info!(
        max_connections = config.database_max_connections,
        min_connections = config.database_min_connections,
        "PostgreSQL connection pool initialized"
    );

    Ok(pool)
}

/// Initializes a short-lived minimal PostgreSQL connection pool dedicated to startup migrations.
pub async fn create_migration_pg_pool(migration_url: &str) -> AppResult<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(10))
        .test_before_acquire(true)
        .after_connect(|conn, _meta| {
            Box::pin(async move {
                sqlx::raw_sql(
                    "SET application_name = 'xboard-rust-migrator'; \
                     SET statement_timeout = '120s';",
                )
                .execute(&mut *conn)
                .await?;
                Ok(())
            })
        })
        .connect(migration_url)
        .await?;
    Ok(pool)
}

/// Applies embedded SQLx migrations from `rust-xboard/migrations`.
pub async fn run_migrations(pool: &PgPool) -> AppResult<()> {
    sqlx::migrate!("../../migrations")
        .run(pool)
        .await
        .map_err(|err| anyhow::anyhow!("Failed to run PostgreSQL migrations: {err}"))?;

    info!("PostgreSQL migrations verified and up to date");
    Ok(())
}

// =============================================================================
// PostgreSQL Ephemeral KV Helpers (`v2_ephemeral_kv`)
// Shared source of truth for verification codes, one-time tokens, login fail
// counters, webhook/reminder dedup, and throttles — immune to Redis toggling.
// =============================================================================

/// Reads a non-expired value from `v2_ephemeral_kv`.
pub async fn pg_kv_get(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let val: Option<String> = sqlx::query_scalar(
        "SELECT value FROM v2_ephemeral_kv WHERE key = $1 AND expires_at > NOW()",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(val)
}

/// Inserts or updates a key in `v2_ephemeral_kv` with `ttl_secs` expiration.
pub async fn pg_kv_set(pool: &PgPool, key: &str, value: &str, ttl_secs: u64) -> AppResult<()> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    sqlx::query(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, $2, NOW() + make_interval(secs => $3))
        ON CONFLICT (key)
        DO UPDATE SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(ttl)
    .execute(pool)
    .await?;
    Ok(())
}

/// Deletes a key from `v2_ephemeral_kv`.
pub async fn pg_kv_del(pool: &PgPool, key: &str) -> AppResult<()> {
    sqlx::query("DELETE FROM v2_ephemeral_kv WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}

/// Atomically consumes and returns a non-expired value (`DELETE ... RETURNING`)
/// preventing concurrent replay of one-time tokens and verification codes.
pub async fn pg_kv_take(pool: &PgPool, key: &str) -> AppResult<Option<String>> {
    let val: Option<String> = sqlx::query_scalar(
        "DELETE FROM v2_ephemeral_kv WHERE key = $1 AND expires_at > NOW() RETURNING value",
    )
    .bind(key)
    .fetch_optional(pool)
    .await?;
    Ok(val)
}

/// Atomically acquires a lease key only if absent or already expired (`SET key val NX EX ttl`).
/// Returns `true` if this caller newly acquired the key, `false` if still active.
pub async fn pg_kv_set_nx(pool: &PgPool, key: &str, value: &str, ttl_secs: u64) -> AppResult<bool> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let acquired: Option<String> = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, $2, NOW() + make_interval(secs => $3))
        ON CONFLICT (key) DO UPDATE
            SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
            WHERE v2_ephemeral_kv.expires_at <= NOW()
        RETURNING key
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(ttl)
    .fetch_optional(pool)
    .await?;
    Ok(acquired.is_some())
}

/// Atomically increments an integer counter in `v2_ephemeral_kv` inside a fixed TTL window.
/// If the key does not exist or has already expired, initializes the counter to `1` with `ttl_secs`;
/// otherwise increments the existing value in place while preserving the original expiration window.
pub async fn pg_kv_incr_with_ttl(pool: &PgPool, key: &str, ttl_secs: u64) -> AppResult<i64> {
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let count: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        VALUES ($1, '1', NOW() + make_interval(secs => $2))
        ON CONFLICT (key) DO UPDATE
            SET value = (
                    CASE
                        WHEN v2_ephemeral_kv.expires_at <= NOW() THEN 1
                        WHEN v2_ephemeral_kv.value ~ '^-?[0-9]+$' THEN v2_ephemeral_kv.value::bigint + 1
                        ELSE 1
                    END
                )::text,
                expires_at = CASE
                    WHEN v2_ephemeral_kv.expires_at <= NOW() THEN EXCLUDED.expires_at
                    ELSE v2_ephemeral_kv.expires_at
                END
        RETURNING value::bigint
        "#,
    )
    .bind(key)
    .bind(ttl)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// Batch version of `pg_kv_set_nx`: returns a `Vec<bool>` aligned with `keys`.
pub async fn pg_kv_set_nx_batch(
    pool: &PgPool,
    keys: &[String],
    value: &str,
    ttl_secs: u64,
) -> AppResult<Vec<bool>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let ttl = i64::try_from(ttl_secs.max(1)).unwrap_or(i64::MAX) as f64;
    let acquired_keys: Vec<String> = sqlx::query_scalar(
        r#"
        INSERT INTO v2_ephemeral_kv (key, value, expires_at)
        SELECT k, $2, NOW() + make_interval(secs => $3)
        FROM UNNEST($1::text[]) AS k
        ON CONFLICT (key) DO UPDATE
            SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at
            WHERE v2_ephemeral_kv.expires_at <= NOW()
        RETURNING key
        "#,
    )
    .bind(keys)
    .bind(value)
    .bind(ttl)
    .fetch_all(pool)
    .await?;
    let acquired_set: std::collections::HashSet<&str> =
        acquired_keys.iter().map(String::as_str).collect();
    Ok(keys
        .iter()
        .map(|k| acquired_set.contains(k.as_str()))
        .collect())
}

/// Deletes expired rows from `v2_ephemeral_kv` in bounded chunks.
pub async fn pg_kv_cleanup_expired(pool: &PgPool) -> AppResult<u64> {
    let res = sqlx::query(
        "DELETE FROM v2_ephemeral_kv \
         WHERE ctid IN (SELECT ctid FROM v2_ephemeral_kv WHERE expires_at <= NOW() LIMIT 5000)",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
