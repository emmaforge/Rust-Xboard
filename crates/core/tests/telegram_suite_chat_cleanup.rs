//! Telegram Suite chat cleanup, PostgreSQL-backed.
//!
//! Skipped without `TEST_DATABASE_URL` (same convention as the other
//! PG-backed regression files). Exercises the real SQL in
//! `store::cleanup_*` plus the runner against a mock Telegram
//! transport — no real Bot, no real Telegram API call.
//!
//! The table is created with the migration DDL (idempotent) and the
//! rows this file inserts are deleted at the end of each test.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;
use xboard_core::error::AppResult;
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};
use xboard_core::services::telegram_suite::bot::SuiteBot;
use xboard_core::services::telegram_suite::cleanup::{
    ChatCleanupSummary, run_chat_cleanup, run_cleanup_with,
};
use xboard_core::services::telegram_suite::service::TelegramSuiteService;
use xboard_core::services::telegram_suite::store;
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn pg_pool() -> Option<PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    Some(PgPool::connect_lazy(&url).expect("TEST_DATABASE_URL must be a valid Postgres URL"))
}

async fn ensure_table(pool: &PgPool) {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_chat_cleanup (
            id BIGSERIAL PRIMARY KEY,
            chat_id BIGINT NOT NULL,
            message_id BIGINT NOT NULL,
            sent_at BIGINT NOT NULL,
            delete_at BIGINT NOT NULL,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at BIGINT NOT NULL,
            claimed_at BIGINT,
            CONSTRAINT tg_suite_chat_cleanup_chat_message_unique UNIQUE (chat_id, message_id)
        )",
    )
    .execute(pool)
    .await
    .expect("create chat cleanup table");
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS tg_suite_chat_cleanup_delete_at_idx
         ON v2_plugin_telegram_suite_chat_cleanup (delete_at)",
    )
    .execute(pool)
    .await
    .expect("create chat cleanup index");
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS tg_suite_chat_cleanup_claimed_at_idx
         ON v2_plugin_telegram_suite_chat_cleanup (claimed_at)",
    )
    .execute(pool)
    .await
    .expect("create chat cleanup claim index");
}

struct MemStore {
    rows: Mutex<HashMap<String, Option<String>>>,
}

impl SettingStore for MemStore {
    fn load_from_cache(
        &self,
    ) -> Pin<Box<dyn Future<Output = AppResult<Option<HashMap<String, String>>>> + Send + '_>> {
        Box::pin(async { Ok(None) })
    }
    fn save_to_cache(
        &self,
        _raw: &HashMap<String, String>,
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn invalidate_cache(&self) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }
    fn load_all_from_db(
        &self,
    ) -> Pin<Box<dyn Future<Output = AppResult<HashMap<String, Option<String>>>> + Send + '_>> {
        let m = self.rows.lock().unwrap().clone();
        Box::pin(async move { Ok(m) })
    }
    fn upsert_entries(
        &self,
        entries: &[(String, Option<String>)],
    ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        let mut m = self.rows.lock().unwrap();
        for (k, v) in entries {
            m.insert(k.clone(), v.clone());
        }
        Box::pin(async { Ok(()) })
    }
    fn delete_entry(&self, name: &str) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
        self.rows.lock().unwrap().remove(name);
        Box::pin(async { Ok(()) })
    }
}

fn mem_settings(pairs: &[(&str, &str)]) -> SettingService {
    let rows: HashMap<String, Option<String>> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Some(v.to_string())))
        .collect();
    SettingService::with_store(
        Arc::new(MemStore {
            rows: Mutex::new(rows),
        }),
        Duration::from_secs(60),
    )
}

/// Mock transport: `deleteMessage` succeeds except for the configured
/// failing message ids; every call is recorded. Nothing here touches
/// the network.
struct MockTransport {
    calls: Mutex<Vec<(i64, i64)>>,
    fail_ids: Vec<i64>,
}

impl MockTransport {
    fn new(fail_ids: Vec<i64>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_ids,
        }
    }
}

impl TelegramTransport for MockTransport {
    fn get_me<'a>(&'a self, _bot_token: &str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
        Box::pin(async {
            Ok(TelegramBotInfo {
                id: 1,
                username: "test_bot".into(),
                first_name: None,
            })
        })
    }

    fn set_webhook<'a>(
        &'a self,
        _bot_token: &str,
        _webhook_url: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_my_commands<'a>(
        &'a self,
        _bot_token: &str,
        _commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn send_message<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _text: &'a str,
        _parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn bot_api<'a>(
        &'a self,
        _bot_token: &str,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        let method = method.to_string();
        Box::pin(async move {
            assert_eq!(method, "deleteMessage");
            let chat_id = params.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
            let message_id = params
                .get("message_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            self.calls.lock().unwrap().push((chat_id, message_id));
            if self.fail_ids.contains(&message_id) {
                return Err(xboard_core::error::AppError::validation(
                    "Bad Request: message to delete not found",
                ));
            }
            Ok(json!({"ok": true, "result": true}))
        })
    }

    fn approve_chat_join_request<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn decline_chat_join_request<'a>(
        &'a self,
        _bot_token: &str,
        _chat_id: i64,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn suite_bot(transport: Arc<MockTransport>) -> SuiteBot {
    let settings = mem_settings(&[("telegram_bot_token", "test-token")]);
    SuiteBot::new(transport, settings)
}

fn suite_service(pool: PgPool, transport: Arc<MockTransport>) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_chat_cleanup_enabled", "true"),
        ("telegram_suite_chat_cleanup_delay_seconds", "300"),
    ]);
    TelegramSuiteService::new(pool, Arc::new(settings), transport, None, None)
}

/// Serializes the three tests in this file: they share one table,
/// fixed chat ids (111, -100222), the global `cleanup_count()`, and a
/// claim-all-due runner — running them in parallel corrupts each
/// other's assertions. Test-design defect, not a product bug: the
/// production runner is single-slot (per-minute job lock).
static CLEANUP_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn cleanup_test_rows(pool: &PgPool) {
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_chat_cleanup WHERE chat_id IN (111, -100222)",
    )
    .execute(pool)
    .await;
}

/// Store roundtrip + runner over the real table: due rows deleted,
/// not-yet-due rows kept, a failing row retried then dropped, and the
/// Bot API is never called for over-48h rows.
#[tokio::test]
async fn pg_chat_cleanup_runner_end_to_end() {
    let Some(pool) = pg_pool() else { return };
    let _guard = CLEANUP_TEST_MUTEX.lock().await;
    ensure_table(&pool).await;
    cleanup_test_rows(&pool).await;
    let now = store::now_unix();
    // Due private + due group rows, one not-yet-due row, one over-48h row.
    store::cleanup_register(&pool, 111, 10, now - 400, now - 100)
        .await
        .unwrap();
    store::cleanup_register(&pool, -100222, 20, now - 400, now - 100)
        .await
        .unwrap();
    store::cleanup_register(&pool, 111, 11, now - 400, now + 600)
        .await
        .unwrap();
    store::cleanup_register(&pool, 111, 12, now - 172_800 - 60, now - 172_800 - 60 + 300)
        .await
        .unwrap();
    // Same (chat, message) twice is a no-op (first registration wins).
    store::cleanup_register(&pool, 111, 10, now - 400, now - 50)
        .await
        .unwrap();
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 4);

    let transport = Arc::new(MockTransport::new(vec![]));
    let bot = suite_bot(Arc::clone(&transport));
    let summary: ChatCleanupSummary = run_cleanup_with(&pool, &bot, now).await.unwrap();
    assert_eq!(summary.deleted, 2);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.dropped_stale, 1);
    assert_eq!(summary.pending_retry, 0);
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 1);
    assert_eq!(
        transport.calls.lock().unwrap().clone(),
        vec![(111, 10), (-100222, 20)]
    );
    cleanup_test_rows(&pool).await;
}

/// A failing delete (group without permission) is retried and dropped
/// after 3 attempts; the rest of the batch is unaffected.
#[tokio::test]
async fn pg_chat_cleanup_failing_group_row_retried_then_dropped() {
    let Some(pool) = pg_pool() else { return };
    let _guard = CLEANUP_TEST_MUTEX.lock().await;
    ensure_table(&pool).await;
    cleanup_test_rows(&pool).await;
    let now = store::now_unix();
    store::cleanup_register(&pool, -100222, 30, now - 400, now - 100)
        .await
        .unwrap();
    store::cleanup_register(&pool, 111, 31, now - 400, now - 100)
        .await
        .unwrap();

    let transport = Arc::new(MockTransport::new(vec![30]));
    let bot = suite_bot(Arc::clone(&transport));
    // Run 1: the healthy row is deleted, the failing group row stays
    // (attempts 1).
    let s = run_cleanup_with(&pool, &bot, now).await.unwrap();
    assert_eq!((s.deleted, s.failed, s.pending_retry), (1, 1, 1));
    // Inspect the row with a plain SELECT: `cleanup_claim_due` would
    // itself claim the row (sets `claimed_at`), hiding it from the
    // next run's claim and breaking the retry sequence.
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM v2_plugin_telegram_suite_chat_cleanup WHERE chat_id = -100222 AND message_id = 30",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    // Run 2: still failing, attempts 2.
    let s = run_cleanup_with(&pool, &bot, now).await.unwrap();
    assert_eq!((s.deleted, s.failed, s.pending_retry), (0, 1, 1));
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM v2_plugin_telegram_suite_chat_cleanup WHERE chat_id = -100222 AND message_id = 30",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attempts, 2);
    // Third failure hits the cap: the row is dropped.
    let s = run_cleanup_with(&pool, &bot, now).await.unwrap();
    assert_eq!((s.deleted, s.failed, s.pending_retry), (0, 1, 0));
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 0);
    cleanup_test_rows(&pool).await;
}

/// Service entry point: on + 300s deletes due rows; off leaves them.
#[tokio::test]
async fn pg_chat_cleanup_service_gate() {
    let Some(pool) = pg_pool() else { return };
    let _guard = CLEANUP_TEST_MUTEX.lock().await;
    ensure_table(&pool).await;
    cleanup_test_rows(&pool).await;
    let now = store::now_unix();
    store::cleanup_register(&pool, 111, 40, now - 400, now - 100)
        .await
        .unwrap();

    // Switch off: nothing is deleted.
    let off_settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_chat_cleanup_enabled", "false"),
        ("telegram_suite_chat_cleanup_delay_seconds", "300"),
    ]);
    let off_transport = Arc::new(MockTransport::new(vec![]));
    let off_svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(off_settings),
        off_transport,
        None,
        None,
    );
    let s = run_chat_cleanup(&off_svc).await.unwrap();
    assert_eq!(s, ChatCleanupSummary::default());
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 1);

    // Switch on: the due row is deleted.
    let transport = Arc::new(MockTransport::new(vec![]));
    let svc = suite_service(pool.clone(), Arc::clone(&transport));
    let s = run_chat_cleanup(&svc).await.unwrap();
    assert_eq!(s.deleted, 1);
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 0);
    assert_eq!(transport.calls.lock().unwrap().clone(), vec![(111, 40)]);
    cleanup_test_rows(&pool).await;
}
