use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use xboard_core::redis_pool::{RedisPool, RuntimeRedisCache};
#[path = "support/pg.rs"]
mod pg;

#[tokio::test]
async fn conditional_delete_offline_never_journals_an_unconditional_delete() {
    let Some(pool) = pg::test_pool("test_redis_conditional_journal").await else {
        return;
    };
    let cache = RuntimeRedisCache::new(Some("redis://127.0.0.1:1".into()));
    cache.attach_db(pool.clone());
    let key = "SERVER_VLESS_LAST_CHECK_AT_100";
    assert_eq!(cache.del_if_value(key, "1700000000").await, None);
    assert!(cache.test_and_enable().await.is_err());
    assert_eq!(cache.del_if_value(key, "1700000000").await, None);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM v2_cache_pending_invalidation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn live_redis_conditional_delete_preserves_replacements_and_namespaces() {
    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let namespace = format!("conditional_{}", uuid::Uuid::new_v4());
    let cache = RuntimeRedisCache::new_with_namespace(Some(url.clone()), Some(namespace.clone()));
    cache.test_and_enable().await.unwrap();
    let other = xboard_core::redis_pool::RedisPool::connect_with_namespace(
        &url,
        Some(format!("{namespace}_other")),
    )
    .await
    .unwrap();
    let key = "SERVER_VLESS_LAST_CHECK_AT_100";
    other.set_string(key, "old", Some(60)).await.unwrap();
    cache.set_string(key, "old", 60).await;
    assert_eq!(cache.get_string(key).await.as_deref(), Some("old"));
    assert_eq!(cache.del_if_value(key, "new").await, Some(false));
    assert_eq!(cache.get_string(key).await.as_deref(), Some("old"));
    assert_eq!(cache.del_if_value(key, "old").await, Some(true));
    assert_eq!(cache.get_string(key).await, None);
    assert_eq!(cache.del_if_value(key, "old").await, Some(false));
    assert_eq!(other.get_string(key).await.unwrap().as_deref(), Some("old"));
    cache.set_string(key, "new", 60).await;
    assert_eq!(cache.del_if_value(key, "old").await, Some(false));
    assert_eq!(cache.get_string(key).await.as_deref(), Some("new"));
    assert_eq!(cache.del_if_value(key, "new").await, Some(true));
    other.del(key).await.unwrap();
}

#[tokio::test]
async fn live_cli_patrol_reads_pg_without_resurrecting_stale_redis_heartbeats() {
    use xboard_core::ops_cli::{OpsCliStore, PgRedisOpsCliStore};

    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let Some(pool) = pg::test_pool("test_cli_patrol_stale_mirror").await else {
        return;
    };
    let cache = RuntimeRedisCache::new_with_namespace(
        Some(url),
        Some(format!("patrol_{}", uuid::Uuid::new_v4())),
    );
    cache.test_and_enable().await.unwrap();
    let store = PgRedisOpsCliStore::new(pool.clone(), cache.clone());
    let key = "SERVER_VLESS_LAST_CHECK_AT_100";
    let old = 1_700_000_000_i64;
    let new = old + 2400;
    cache.set_string(key, &old.to_string(), 60).await;
    assert_eq!(cache.get_string(key).await, Some(old.to_string()));
    assert_eq!(store.get_cache_i64(key).await.unwrap(), None);
    sqlx::query("INSERT INTO v2_server_runtime_state (server_id,server_type,last_check_at) VALUES (100,'vless',$1)")
        .bind(new).execute(&pool).await.unwrap();
    assert_eq!(store.get_cache_i64(key).await.unwrap(), Some(new));
    store.delete_cache_i64_if_equal(key, old).await.unwrap();
    assert_eq!(cache.get_string(key).await, None);
    assert_eq!(store.get_cache_i64(key).await.unwrap(), Some(new));
    cache.set_string(key, &new.to_string(), 60).await;
    store.delete_cache_i64_if_equal(key, old).await.unwrap();
    assert_eq!(cache.get_string(key).await, Some(new.to_string()));
    store.delete_cache_i64_if_equal(key, new).await.unwrap();
    assert_eq!(store.get_cache_i64(key).await.unwrap(), None);
    cache.set_string(key, &old.to_string(), 60).await;
    assert_eq!(store.get_cache_i64(key).await.unwrap(), None);
    assert_eq!(cache.del_if_value(key, &old.to_string()).await, Some(true));
}

async fn live_patrol_handles(schema: &str) -> Option<(sqlx::PgPool, RuntimeRedisCache, RedisPool)> {
    let url = std::env::var("TEST_REDIS_URL").ok()?;
    let pool = pg::test_pool(schema).await?;
    let namespace = format!("failure_{}", uuid::Uuid::new_v4());
    let cache = RuntimeRedisCache::new_with_namespace(Some(url.clone()), Some(namespace.clone()));
    cache.attach_db(pool.clone());
    cache.test_and_enable().await.unwrap();
    let direct = RedisPool::connect_with_namespace(&url, Some(namespace))
        .await
        .unwrap();
    Some((pool, cache, direct))
}

#[tokio::test]
async fn live_cli_pg_failure_preserves_cached_heartbeat_and_returns_error() {
    use xboard_core::ops_cli::{OpsCliStore, PgRedisOpsCliStore};

    let Some((pool, cache, direct)) = live_patrol_handles("test_cli_pg_failure").await else {
        return;
    };
    let key = "SERVER_VLESS_LAST_CHECK_AT_100";
    let old = 1_700_000_000_i64;
    direct
        .set_string(key, &old.to_string(), Some(60))
        .await
        .unwrap();
    let store = PgRedisOpsCliStore::new(pool.clone(), cache);
    sqlx::query("ALTER TABLE v2_server_runtime_state RENAME TO patrol_hidden_runtime")
        .execute(&pool)
        .await
        .unwrap();
    assert!(store.get_cache_i64(key).await.is_err());
    assert!(store.delete_cache_i64_if_equal(key, old).await.is_err());
    assert_eq!(direct.get_string(key).await.unwrap(), Some(old.to_string()));
    sqlx::query("ALTER TABLE patrol_hidden_runtime RENAME TO v2_server_runtime_state")
        .execute(&pool)
        .await
        .unwrap();
    store.delete_cache_i64_if_equal(key, old).await.unwrap();
    assert_eq!(direct.get_string(key).await.unwrap(), None);
}

#[tokio::test]
async fn live_cli_redis_command_failure_cannot_replay_delete_over_new_heartbeat() {
    use xboard_core::ops_cli::{OpsCliStore, PgRedisOpsCliStore};

    let Some((pool, cache, direct)) = live_patrol_handles("test_cli_redis_failure").await else {
        return;
    };
    let key = "SERVER_VLESS_LAST_CHECK_AT_100";
    let old = 1_700_000_000_i64;
    sqlx::query("INSERT INTO v2_server_runtime_state (server_id,server_type,last_check_at) VALUES (100,'vless',$1)")
        .bind(old).execute(&pool).await.unwrap();
    // A non-string Redis value makes the real Lua GET return WRONGTYPE.
    let _: i64 = redis::cmd("RPUSH")
        .arg(direct.key(key))
        .arg("unexpected")
        .query_async(&mut direct.connection())
        .await
        .unwrap();
    let store = PgRedisOpsCliStore::new(pool.clone(), cache.clone());
    store.delete_cache_i64_if_equal(key, old).await.unwrap();
    assert_eq!(store.get_cache_i64(key).await.unwrap(), None);
    assert_eq!(cache.status().state, "fallback");
    assert!(
        !cache.status().last_error.as_deref().unwrap().is_empty(),
        "{:?}",
        cache.status()
    );
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM v2_cache_pending_invalidation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(pending, 0);
    direct.del(key).await.unwrap();
    let fresh = old + 2400;
    sqlx::query("UPDATE v2_server_runtime_state SET last_check_at=$1 WHERE server_id=100")
        .bind(fresh)
        .execute(&pool)
        .await
        .unwrap();
    direct
        .set_string(key, &fresh.to_string(), Some(60))
        .await
        .unwrap();
    cache.test_and_enable().await.unwrap();
    assert_eq!(cache.status().state, "active");
    assert_eq!(cache.get_string(key).await, Some(fresh.to_string()));
    assert_eq!(store.get_cache_i64(key).await.unwrap(), Some(fresh));
    assert_eq!(
        cache.del_if_value(key, &fresh.to_string()).await,
        Some(true)
    );
}

async fn read_redis_command(conn: &mut BufReader<TcpStream>) -> Vec<String> {
    let mut line = String::new();
    assert!(conn.read_line(&mut line).await.unwrap() > 0);
    let count: usize = line.trim().strip_prefix('*').unwrap().parse().unwrap();
    let mut command = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        conn.read_line(&mut line).await.unwrap();
        let length: usize = line.trim().strip_prefix('$').unwrap().parse().unwrap();
        let mut bytes = vec![0; length + 2];
        conn.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes[length..], b"\r\n");
        bytes.truncate(length);
        command.push(String::from_utf8(bytes).unwrap());
    }
    command
}

#[tokio::test]
async fn conditional_delete_timeout_opens_fallback_without_unconditional_journal() {
    let Some(pool) = pg::test_pool("test_cli_redis_timeout").await else {
        return;
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cache = RuntimeRedisCache::new(Some(format!("redis://{}", listener.local_addr().unwrap())));
    cache.attach_db(pool.clone());
    let (request_seen, request_received) = tokio::sync::oneshot::channel();
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut conn = BufReader::new(stream);
        loop {
            let command = read_redis_command(&mut conn).await;
            if command[0].eq_ignore_ascii_case("EVALSHA") {
                request_seen.send(()).unwrap();
                // Exceed both the client's response timeout and the outer 800ms limit.
                tokio::time::sleep(Duration::from_millis(1200)).await;
                return;
            }
            conn.write_all(if command[0].eq_ignore_ascii_case("PING") {
                b"+PONG\r\n"
            } else {
                b"+OK\r\n"
            })
            .await
            .unwrap();
        }
    };
    let operate = async {
        cache.test_and_enable().await.unwrap();
        let started = std::time::Instant::now();
        assert_eq!(
            cache
                .del_if_value("SERVER_VLESS_LAST_CHECK_AT_100", "1700000000")
                .await,
            None
        );
        request_received.await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(450));
        assert_eq!(cache.status().state, "fallback");
        assert!(
            !cache.status().last_error.as_deref().unwrap().is_empty(),
            "{:?}",
            cache.status()
        );
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM v2_cache_pending_invalidation")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(pending, 0);
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, operate)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn duplicate_batch_keys_are_journaled_once_even_when_cache_is_offline() {
    let Some(pool) = pg::test_pool("test_redis_duplicate_journal").await else {
        return;
    };
    let cache = RuntimeRedisCache::new(Some("redis://127.0.0.1:1".into()));
    cache.attach_db(pool.clone());
    cache.del_many(&["b".into(), "a".into(), "b".into()]).await;
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT cache_key FROM v2_cache_pending_invalidation ORDER BY cache_key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, ["a", "b"]);
}

// Delay a successful local handshake until after a runtime change.
async fn change_while_connecting(change: Option<bool>, background: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cache = RuntimeRedisCache::new(Some(format!("redis://{}", listener.local_addr().unwrap())));
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        match change {
            Some(true) => cache.set_cluster_mode(true),
            Some(false) => {
                cache.disable();
            }
            None => {}
        }
        let mut conn = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            conn.read_line(&mut line).await.unwrap();
            let count: usize = line.trim().strip_prefix('*').unwrap().parse().unwrap();
            let mut ping = false;
            for arg in 0..count {
                line.clear();
                conn.read_line(&mut line).await.unwrap();
                assert!(line.starts_with('$'));
                line.clear();
                conn.read_line(&mut line).await.unwrap();
                ping |= arg == 0 && line.trim().eq_ignore_ascii_case("ping");
            }
            if ping {
                conn.write_all(b"+PONG\r\n").await.unwrap();
                return;
            }
            conn.write_all(b"+OK\r\n").await.unwrap();
        }
    };
    let connect = async {
        if background {
            cache.sync_from_flags(true, false).await;
        } else {
            let result = cache.test_and_enable().await;
            assert_eq!(result.is_ok(), change.is_none(), "{result:?}");
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, connect)
    })
    .await
    .unwrap();
    assert_eq!(
        cache.is_enabled(),
        change.is_none() || (background && change == Some(true))
    );
    assert_eq!(cache.cluster_mode(), change == Some(true));
    assert_eq!(cache.pubsub_pool().is_some(), change.is_none());
    assert_eq!(cache.active_pool().is_some(), change.is_none());
    assert!(cache.status().last_error.is_none());
}

#[tokio::test]
async fn disabling_during_connect_discards_the_pending_pool() {
    change_while_connecting(Some(false), false).await;
    change_while_connecting(Some(false), true).await;
}

#[tokio::test]
async fn switching_mode_during_connect_discards_the_pending_pool() {
    change_while_connecting(Some(true), false).await;
    change_while_connecting(Some(true), true).await;
}

#[tokio::test]
async fn unchanged_connection_is_still_activated() {
    change_while_connecting(None, false).await;
    change_while_connecting(None, true).await;
}
