//! Live-PostgreSQL tests for the ticket-image retention setting.
//!
//! Skipped (not failed) when neither `TEST_DATABASE_URL` nor
//! `DATABASE_URL` is set — same convention as `p1_regressions.rs`.
//! Uses an isolated schema, so it never touches the application's own
//! tables; only minimal `v2_ticket` / `v2_ticket_message` stand-ins are
//! created inside that schema.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{Duration, Utc};
use serde_json::json;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use xboard_core::error::AppResult;
use xboard_core::services::ticket_image::{
    TICKET_IMAGE_RETENTION_DAYS_KEY, cleanup_old_closed_ticket_images_with_settings,
};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

async fn connect_pg_schema(schema_name: &str) -> Option<PgPool> {
    let url = std::env::var("TEST_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .ok()?;
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect postgres");
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema_name} CASCADE; CREATE SCHEMA {schema_name};"
    )))
    .execute(&admin)
    .await
    .expect("recreate schema");
    admin.close().await;

    let s = schema_name.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .after_connect(move |conn, _meta| {
            let schema = s.clone();
            Box::pin(async move {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "SET search_path TO {schema}, public;"
                )))
                .execute(conn)
                .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect isolated pool");

    // Minimal stand-ins for the two tables the cleanup query joins.
    sqlx::query(
        "CREATE TABLE v2_ticket (\
            id BIGINT PRIMARY KEY, \
            status SMALLINT NOT NULL, \
            updated_at TIMESTAMPTZ NOT NULL\
        )",
    )
    .execute(&pool)
    .await
    .expect("create v2_ticket stand-in");
    sqlx::query(
        "CREATE TABLE v2_ticket_message (\
            id BIGINT PRIMARY KEY, \
            ticket_id BIGINT NOT NULL, \
            images JSONB\
        )",
    )
    .execute(&pool)
    .await
    .expect("create v2_ticket_message stand-in");

    Some(pool)
}

/// Minimal in-memory `SettingStore` (same shape as the unit-test double
/// in `ticket_image.rs`).
#[derive(Default)]
struct MapSettingStore {
    rows: Mutex<HashMap<String, Option<String>>>,
}

impl SettingStore for MapSettingStore {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async move { Ok(None) })
    }

    fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move { Ok(self.rows.lock().unwrap().clone()) })
    }

    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            for (k, v) in owned {
                rows.insert(k, v);
            }
            Ok(())
        })
    }

    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = name.to_ascii_lowercase();
        Box::pin(async move {
            self.rows.lock().unwrap().remove(&key);
            Ok(())
        })
    }
}

fn settings_with(retention: Option<i64>) -> SettingService {
    let store = Arc::new(MapSettingStore::default());
    if let Some(days) = retention {
        store.rows.lock().unwrap().insert(
            TICKET_IMAGE_RETENTION_DAYS_KEY.to_string(),
            Some(days.to_string()),
        );
    }
    SettingService::with_store(store, std::time::Duration::from_secs(60))
}

/// One scratch directory per test, removed afterwards.
struct ScratchDir {
    path: std::path::PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ticket-retention-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    /// Creates an empty file with a strict stored-image name and returns
    /// its `/uploads/ticket/<name>` URL.
    fn image(&self, stem: &str) -> String {
        let name = format!("{stem}.jpg");
        std::fs::write(self.path.join(&name), b"fake-image").unwrap();
        format!("/uploads/ticket/{name}")
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

async fn seed_ticket(
    pool: &PgPool,
    ticket_id: i64,
    status: i16,
    updated_days_ago: i64,
    images: &[String],
) {
    let updated_at = Utc::now() - Duration::days(updated_days_ago);
    sqlx::query("INSERT INTO v2_ticket (id, status, updated_at) VALUES ($1, $2, $3)")
        .bind(ticket_id)
        .bind(status)
        .bind(updated_at)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO v2_ticket_message (id, ticket_id, images) VALUES ($1, $2, $3)")
        .bind(ticket_id)
        .bind(ticket_id)
        .bind(json!(images))
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn shared_images_survive_until_every_reference_expires() {
    let Some(pool) = connect_pg_schema("test_ticket_image_shared").await else {
        return;
    };
    let dir = ScratchDir::new("shared");
    let shared = dir.image("11111111111111111111111111111111");
    let other = dir.image("22222222222222222222222222222222");
    let path = dir.path.join("11111111111111111111111111111111.jpg");
    let owner = path.with_extension("owner");
    std::fs::write(&owner, "42").unwrap();
    seed_ticket(&pool, 1, 1, 40, &[shared.clone(), other]).await;
    seed_ticket(&pool, 2, 0, 60, std::slice::from_ref(&shared)).await;
    seed_ticket(&pool, 3, 1, 10, &[shared]).await;
    // Force the cleanup to visit a second batch with duplicate references.
    sqlx::query(
        "INSERT INTO v2_ticket_message SELECT n, 1, images FROM v2_ticket_message
                 CROSS JOIN generate_series(4,504) n WHERE id=1",
    )
    .execute(&pool)
    .await
    .unwrap();
    let settings = settings_with(Some(30));
    let cleanup = || cleanup_old_closed_ticket_images_with_settings(&pool, &dir.path, &settings);
    assert_eq!(cleanup().await.unwrap(), 1);
    assert!(path.exists() && owner.exists());
    sqlx::query("UPDATE v2_ticket SET status=1 WHERE id=2")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(cleanup().await.unwrap(), 0);
    assert!(path.exists() && owner.exists());
    sqlx::query("UPDATE v2_ticket SET updated_at=NOW()-interval '40 days' WHERE id=3")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(cleanup().await.unwrap(), 1);
    assert!(!path.exists() && !owner.exists());
    assert_eq!(cleanup().await.unwrap(), 0);
}

#[tokio::test]
async fn retention_setting_drives_cleanup_cutoff() {
    let Some(pool) = connect_pg_schema("test_ticket_image_retention").await else {
        return;
    };
    let dir = ScratchDir::new("cutoff");

    // Closed (status 1) 40 days ago → older than a 30-day retention.
    let old_url = dir.image("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    seed_ticket(&pool, 1, 1, 40, std::slice::from_ref(&old_url)).await;
    // Closed 10 days ago → inside a 30-day retention.
    let fresh_url = dir.image("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    seed_ticket(&pool, 2, 1, 10, std::slice::from_ref(&fresh_url)).await;
    // Open (status 0) 100 days ago → never cleaned, whatever the age.
    let open_url = dir.image("cccccccccccccccccccccccccccccccc");
    seed_ticket(&pool, 3, 0, 100, std::slice::from_ref(&open_url)).await;

    let settings = settings_with(Some(30));
    let deleted = cleanup_old_closed_ticket_images_with_settings(&pool, &dir.path, &settings)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(
        !dir.path
            .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.jpg")
            .exists()
    );
    assert!(
        dir.path
            .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.jpg")
            .exists()
    );
    assert!(
        dir.path
            .join("cccccccccccccccccccccccccccccccc.jpg")
            .exists()
    );
}

#[tokio::test]
async fn retention_zero_disables_cleanup() {
    let Some(pool) = connect_pg_schema("test_ticket_image_retention_zero").await else {
        return;
    };
    let dir = ScratchDir::new("zero");

    let old_url = dir.image("dddddddddddddddddddddddddddddddd");
    seed_ticket(&pool, 1, 1, 400, &[old_url]).await;

    let settings = settings_with(Some(0));
    let deleted = cleanup_old_closed_ticket_images_with_settings(&pool, &dir.path, &settings)
        .await
        .unwrap();
    assert_eq!(deleted, 0);
    assert!(
        dir.path
            .join("dddddddddddddddddddddddddddddddd.jpg")
            .exists()
    );
}

#[tokio::test]
async fn retention_absent_falls_back_to_180_days() {
    let Some(pool) = connect_pg_schema("test_ticket_image_retention_default").await else {
        return;
    };
    let dir = ScratchDir::new("default");

    // Closed 200 days ago → older than the 180-day default.
    let old_url = dir.image("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee");
    seed_ticket(&pool, 1, 1, 200, &[old_url]).await;
    // Closed 100 days ago → inside the 180-day default.
    let fresh_url = dir.image("ffffffffffffffffffffffffffffffff");
    seed_ticket(&pool, 2, 1, 100, &[fresh_url]).await;

    let settings = settings_with(None);
    let deleted = cleanup_old_closed_ticket_images_with_settings(&pool, &dir.path, &settings)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
    assert!(
        !dir.path
            .join("eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.jpg")
            .exists()
    );
    assert!(
        dir.path
            .join("ffffffffffffffffffffffffffffffff.jpg")
            .exists()
    );
}
