#[path = "support/pg.rs"]
mod pg;

use std::time::Duration;
use xboard_core::db::*;

#[tokio::test]
async fn counter_limits_and_atomic_leases() {
    let Some(pool) = pg::test_pool("test_db_counters").await else {
        return;
    };
    let key = "counter";
    pg_kv_set(&pool, key, "999999999999999999", 60)
        .await
        .unwrap();
    assert_eq!(
        pg_kv_incr_with_ttl(&pool, key, 60).await.unwrap(),
        1_000_000_000_000_000_000
    );
    assert_eq!(
        pg_kv_incr_with_ttl(&pool, key, 60).await.unwrap(),
        1_000_000_000_000_000_001
    );
    pg_kv_set(&pool, key, &i64::MAX.to_string(), 60)
        .await
        .unwrap();
    assert_eq!(pg_kv_incr_with_ttl(&pool, key, 60).await.unwrap(), i64::MAX);
    assert_eq!(
        pg_kv_decr_floor_zero(&pool, key).await.unwrap(),
        i64::MAX - 1
    );
    for invalid in [
        "text",
        "9223372036854775808",
        "-9223372036854775809",
        "12345678901234567890",
    ] {
        pg_kv_set(&pool, key, invalid, 60).await.unwrap();
        assert_eq!(pg_kv_incr_with_ttl(&pool, key, 60).await.unwrap(), 1);
    }
    pg_kv_set(&pool, key, "0", 60).await.unwrap();
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..24 {
        let pool = pool.clone();
        tasks.spawn(async move {
            let mut keys = vec!["a".into(), "a".into(), "b".into()];
            if i % 2 == 1 {
                keys.reverse();
            }
            pg_kv_incr_with_ttl(&pool, key, 5).await.unwrap();
            let results = pg_kv_set_nx_batch(&pool, &keys, "ok", 60).await.unwrap();
            assert_eq!(results, vec![results[0]; 3]);
            results[0]
        });
    }
    let mut winners = 0;
    while let Some(res) = tasks.join_next().await {
        winners += i32::from(res.unwrap());
    }
    assert_eq!(winners, 1);
    assert_eq!(pg_kv_take(&pool, key).await.unwrap().as_deref(), Some("24"));
    assert!(pg_kv_take(&pool, key).await.unwrap().is_none());
}

#[tokio::test]
async fn single_instance_guard_releases_lock_on_pool_shutdown() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .unwrap();
    let mut observer = pool.acquire().await.unwrap();
    spawn_single_instance_guard(pool.clone());
    let wait_for = |status| async move {
        tokio::time::timeout(Duration::from_secs(4), async {
            while multi_instance_status() != status {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
    };
    wait_for("single").await;
    let check = "SELECT pg_try_advisory_lock(hashtext('xboard-single-instance'))";
    assert!(
        !sqlx::query_scalar::<_, bool>(check)
            .fetch_one(&mut *observer)
            .await
            .unwrap()
    );
    let mut observer = observer.detach();
    pool.close().await;
    wait_for("unknown").await;
    tokio::time::timeout(Duration::from_secs(4), async {
        while !sqlx::query_scalar::<_, bool>(check)
            .fetch_one(&mut observer)
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}
