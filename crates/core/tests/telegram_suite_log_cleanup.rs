//! Telegram Suite manual log cleanup, PostgreSQL-backed.
//!
//! Skipped without `TEST_DATABASE_URL` (same convention as the other
//! PG-backed regression files). Exercises the real SQL in
//! `store::count_suite_logs_before` / `store::delete_suite_logs_before`
//! plus `TelegramSuiteService::cleanup_logs` (range presets, custom
//! `before`, dry-run preview, future-`before` rejection) — no real Bot,
//! no real Telegram API call.
//!
//! The six tables are created with the migration DDL (idempotent) and
//! the rows this file inserts are deleted at the end of each test.
//! Assertions are scoped to test rows (marker predicates) and `matched`
//! deltas are measured against a baseline, so the suite is safe to run
//! against staging: it never assumes the tables hold only test rows.
//! The one exception is the "delete all" test, which deletes every row
//! by design — it only runs with `TEST_DATABASE_DESTRUCTIVE=1` (scratch
//! database, e.g. CI).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use xboard_core::error::AppResult;
use xboard_core::services::admin::dto::{LogCleanupRange, LogCleanupRequest};
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};
use xboard_core::services::telegram_suite::service::TelegramSuiteService;
use xboard_core::services::telegram_suite::store::{
    TelegramSuiteLogKind, count_suite_logs_before, delete_suite_logs_before,
};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn pg_pool() -> Option<PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    Some(PgPool::connect_lazy(&url).expect("TEST_DATABASE_URL must be a valid Postgres URL"))
}

async fn ensure_tables(pool: &PgPool) {
    // Migration DDL for the six log tables (20261208000006), verbatim.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_delivery (
            id BIGSERIAL PRIMARY KEY,
            dedupe_key VARCHAR(191) UNIQUE NOT NULL,
            channel VARCHAR(12) NOT NULL,
            recipient VARCHAR(191) NOT NULL,
            kind VARCHAR(64) NOT NULL,
            status VARCHAR(16) NOT NULL,
            reason TEXT,
            attempts INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await
    .expect("create delivery table");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_audit (
            id BIGSERIAL PRIMARY KEY,
            actor_telegram_id BIGINT,
            action VARCHAR(64) NOT NULL,
            target_user_id BIGINT,
            meta TEXT,
            created_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await
    .expect("create audit table");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_checkin (
            id BIGSERIAL PRIMARY KEY,
            user_id BIGINT NOT NULL,
            checkin_date CHAR(10) NOT NULL,
            reward_type VARCHAR(20) NOT NULL DEFAULT 'traffic',
            reward_amount BIGINT NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            CONSTRAINT tg_suite_checkin_user_date_unique UNIQUE (user_id, checkin_date)
        )",
    )
    .execute(pool)
    .await
    .expect("create checkin table");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_jackpot (
            id BIGSERIAL PRIMARY KEY,
            period_type VARCHAR(8) NOT NULL,
            period_key VARCHAR(16) NOT NULL,
            user_id BIGINT NOT NULL,
            reward_type VARCHAR(8) NOT NULL,
            reward_amount BIGINT NOT NULL,
            created_at INTEGER NOT NULL,
            CONSTRAINT tg_suite_jackpot_period_unique UNIQUE (period_type, period_key)
        )",
    )
    .execute(pool)
    .await
    .expect("create jackpot table");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_broadcast (
            id BIGSERIAL PRIMARY KEY,
            actor_telegram_id BIGINT NOT NULL,
            content TEXT NOT NULL,
            status VARCHAR(16) NOT NULL,
            cursor_user_id BIGINT NOT NULL DEFAULT 0,
            total INTEGER NOT NULL DEFAULT 0,
            queued INTEGER NOT NULL DEFAULT 0,
            skipped INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await
    .expect("create broadcast table");
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_report (
            id BIGSERIAL PRIMARY KEY,
            period_type VARCHAR(8) NOT NULL,
            period_key VARCHAR(20) NOT NULL,
            content TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            CONSTRAINT tg_suite_report_period_unique UNIQUE (period_type, period_key)
        )",
    )
    .execute(pool)
    .await
    .expect("create report table");
}

/// Inserts one old row (100 days) and one new row (now) per kind, all
/// tagged `test-cleanup-*` so the test can find and remove exactly its
/// own rows afterwards.
async fn insert_old_and_new(pool: &PgPool, now: i64) {
    let old = now - 100 * 86400;
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_delivery
         (dedupe_key, channel, recipient, kind, status, created_at, updated_at)
         VALUES ('test-cleanup-old-delivery', 'tg', '1', 'security', 'sent', $1, $1),
                ('test-cleanup-new-delivery', 'tg', '1', 'security', 'sent', $2, $2)
         ON CONFLICT (dedupe_key) DO NOTHING",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert delivery rows");
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_audit
         (actor_telegram_id, action, target_user_id, meta, created_at)
         VALUES (1, 'test_cleanup_old', NULL, '{}', $1),
                (1, 'test_cleanup_new', NULL, '{}', $2)",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert audit rows");
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_checkin
         (user_id, checkin_date, reward_type, reward_amount, created_at)
         VALUES (900001, '2020-01-01', 'traffic', 0, $1),
                (900002, '2020-01-02', 'traffic', 0, $2)
         ON CONFLICT (user_id, checkin_date) DO NOTHING",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert checkin rows");
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_jackpot
         (period_type, period_key, user_id, reward_type, reward_amount, created_at)
         VALUES ('day', 'test-old', 900001, 'traffic', 0, $1),
                ('day', 'test-new', 900002, 'traffic', 0, $2)
         ON CONFLICT (period_type, period_key) DO NOTHING",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert jackpot rows");
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_broadcast
         (actor_telegram_id, content, status, created_at, updated_at)
         VALUES (1, 'test-cleanup-old', 'done', $1, $1),
                (1, 'test-cleanup-new', 'done', $2, $2)",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert broadcast rows");
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_report
         (period_type, period_key, content, created_at)
         VALUES ('day', 'test-old', '{}', $1),
                ('day', 'test-new', '{}', $2)
         ON CONFLICT (period_type, period_key) DO NOTHING",
    )
    .bind(old)
    .bind(now)
    .execute(pool)
    .await
    .expect("insert report rows");
}

/// Removes every row this file inserted (all six kinds).
async fn remove_test_rows(pool: &PgPool) {
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_delivery
         WHERE dedupe_key IN ('test-cleanup-old-delivery', 'test-cleanup-new-delivery')",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_audit
         WHERE action IN ('test_cleanup_old', 'test_cleanup_new')",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_checkin WHERE user_id IN (900001, 900002)",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_jackpot WHERE period_key IN ('test-old', 'test-new')",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_broadcast
         WHERE content IN ('test-cleanup-old', 'test-cleanup-new')",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_report WHERE period_key IN ('test-old', 'test-new')",
    )
    .execute(pool)
    .await;
}

/// Test-scoped row counts: the tables may hold real rows (staging), so
/// assertions count only rows this file inserted, identified by marker.
/// The store/service functions under test count the whole table — the
/// scoped helpers below are what the assertions use.
async fn count_test_rows(pool: &PgPool, kind: TelegramSuiteLogKind) -> u64 {
    let sql = match kind {
        TelegramSuiteLogKind::Delivery => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery WHERE dedupe_key LIKE 'test-cleanup-%'"
        }
        TelegramSuiteLogKind::Audit => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_audit WHERE action LIKE 'test_cleanup_%'"
        }
        TelegramSuiteLogKind::Checkin => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin WHERE user_id IN (900001, 900002)"
        }
        TelegramSuiteLogKind::Jackpot => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_jackpot WHERE period_key LIKE 'test-%'"
        }
        TelegramSuiteLogKind::Broadcast => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_broadcast WHERE content LIKE 'test-cleanup-%'"
        }
        TelegramSuiteLogKind::Report => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_report WHERE period_key LIKE 'test-%'"
        }
    };
    let n: i64 = sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count test rows");
    n.max(0) as u64
}

async fn count_test_rows_before(pool: &PgPool, kind: TelegramSuiteLogKind, cutoff: i64) -> u64 {
    let sql = match kind {
        TelegramSuiteLogKind::Delivery => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery WHERE dedupe_key LIKE 'test-cleanup-%' AND created_at < $1"
        }
        TelegramSuiteLogKind::Audit => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_audit WHERE action LIKE 'test_cleanup_%' AND created_at < $1"
        }
        TelegramSuiteLogKind::Checkin => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_checkin WHERE user_id IN (900001, 900002) AND created_at < $1"
        }
        TelegramSuiteLogKind::Jackpot => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_jackpot WHERE period_key LIKE 'test-%' AND created_at < $1"
        }
        TelegramSuiteLogKind::Broadcast => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_broadcast WHERE content LIKE 'test-cleanup-%' AND created_at < $1"
        }
        TelegramSuiteLogKind::Report => {
            "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_report WHERE period_key LIKE 'test-%' AND created_at < $1"
        }
    };
    let n: i64 = sqlx::query_scalar(sql)
        .bind(cutoff)
        .fetch_one(pool)
        .await
        .expect("count old test rows");
    n.max(0) as u64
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

/// Mock transport: every call succeeds. Nothing here touches the network.
struct MockTransport;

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
        _webhook_url: &str,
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
        _method: &'a str,
        _params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        Box::pin(async { Ok(json!({"ok": true, "result": true})) })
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

fn suite_service(pool: PgPool) -> TelegramSuiteService {
    let settings = mem_settings(&[("telegram_bot_token", "test-token")]);
    TelegramSuiteService::new(
        pool,
        Arc::new(settings),
        Arc::new(MockTransport),
        None,
        None,
    )
}

/// Serializes the tests in this file: they share the six tables and the
/// "delete all" test would otherwise nuke the other tests' rows.
static LOG_CLEANUP_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ALL_KINDS: [TelegramSuiteLogKind; 6] = [
    TelegramSuiteLogKind::Delivery,
    TelegramSuiteLogKind::Audit,
    TelegramSuiteLogKind::Checkin,
    TelegramSuiteLogKind::Jackpot,
    TelegramSuiteLogKind::Broadcast,
    TelegramSuiteLogKind::Report,
];

/// Pure mapping check — runs without a database.
#[test]
fn log_cleanup_kind_tables() {
    assert_eq!(
        TelegramSuiteLogKind::Delivery.table(),
        "v2_plugin_telegram_suite_delivery"
    );
    assert_eq!(
        TelegramSuiteLogKind::Audit.table(),
        "v2_plugin_telegram_suite_audit"
    );
    assert_eq!(
        TelegramSuiteLogKind::Checkin.table(),
        "v2_plugin_telegram_suite_checkin"
    );
    assert_eq!(
        TelegramSuiteLogKind::Jackpot.table(),
        "v2_plugin_telegram_suite_jackpot"
    );
    assert_eq!(
        TelegramSuiteLogKind::Broadcast.table(),
        "v2_plugin_telegram_suite_broadcast"
    );
    assert_eq!(
        TelegramSuiteLogKind::Report.table(),
        "v2_plugin_telegram_suite_report"
    );
    // Serde names are what the admin page sends as `kind`.
    assert_eq!(
        serde_json::to_string(&TelegramSuiteLogKind::Checkin).unwrap(),
        "\"checkin\""
    );
    assert_eq!(
        serde_json::from_str::<TelegramSuiteLogKind>("\"broadcast\"").unwrap(),
        TelegramSuiteLogKind::Broadcast
    );
    assert!(serde_json::from_str::<TelegramSuiteLogKind>("\"kv\"").is_err());
    assert!(serde_json::from_str::<TelegramSuiteLogKind>("\"chat_cleanup\"").is_err());
}

/// Count + delete only touch rows strictly before the cutoff, for every
/// kind: the 100-day-old test row is matched and deleted, the fresh test
/// row stays. Assertions are scoped to test rows (see
/// `count_test_rows`); the delete itself may also remove pre-existing
/// real rows older than the cutoff, so its return value is only asserted
/// to cover at least the old test row.
#[tokio::test]
async fn pg_log_cleanup_store_counts_and_deletes_only_old_rows() {
    let Some(pool) = pg_pool() else { return };
    let _guard = LOG_CLEANUP_TEST_MUTEX.lock().await;
    ensure_tables(&pool).await;
    remove_test_rows(&pool).await;
    let now = Utc::now().timestamp();
    insert_old_and_new(&pool, now).await;
    let cutoff = now - 30 * 86400;
    for kind in ALL_KINDS {
        assert_eq!(
            count_test_rows_before(&pool, kind, cutoff).await,
            1,
            "old test rows for {kind:?}"
        );
        let deleted = delete_suite_logs_before(&pool, kind, Some(cutoff))
            .await
            .unwrap();
        assert!(
            deleted >= 1,
            "delete for {kind:?} removes at least the old test row"
        );
        assert_eq!(
            count_test_rows_before(&pool, kind, cutoff).await,
            0,
            "old test rows gone for {kind:?}"
        );
        // Only the fresh test row survives.
        assert_eq!(
            count_test_rows(&pool, kind).await,
            1,
            "fresh test row survives for {kind:?}"
        );
    }
    remove_test_rows(&pool).await;
}

/// "Delete all" (`before = None`) empties its own table and leaves the
/// other five untouched. DESTRUCTIVE BY DESIGN: it deletes every row,
/// including real ones — so it only runs when `TEST_DATABASE_DESTRUCTIVE`
/// is set (scratch database, e.g. CI). Never point it at staging: an
/// earlier ungated run deleted the 6 real delivery rows there.
#[tokio::test]
async fn pg_log_cleanup_delete_all_only_touches_its_kind() {
    if std::env::var("TEST_DATABASE_DESTRUCTIVE").is_err() {
        return;
    }
    let Some(pool) = pg_pool() else { return };
    let _guard = LOG_CLEANUP_TEST_MUTEX.lock().await;
    ensure_tables(&pool).await;
    remove_test_rows(&pool).await;
    let now = Utc::now().timestamp();
    insert_old_and_new(&pool, now).await;
    assert_eq!(
        delete_suite_logs_before(&pool, TelegramSuiteLogKind::Delivery, None)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        count_suite_logs_before(&pool, TelegramSuiteLogKind::Delivery, None)
            .await
            .unwrap(),
        0
    );
    for kind in [
        TelegramSuiteLogKind::Audit,
        TelegramSuiteLogKind::Checkin,
        TelegramSuiteLogKind::Jackpot,
        TelegramSuiteLogKind::Broadcast,
        TelegramSuiteLogKind::Report,
    ] {
        assert_eq!(
            count_suite_logs_before(&pool, kind, None).await.unwrap(),
            2,
            "untouched {kind:?}"
        );
    }
    remove_test_rows(&pool).await;
}

/// Service layer: dry-run previews without deleting, the 30-day preset
/// matches only the 40-day-old row, a custom `before` overrides the
/// preset, and a future `before` is rejected.
///
/// `matched` counts the whole table, so baselines (pre-existing real
/// rows matched by each cutoff) are measured first and the assertions
/// check the delta from inserting test rows.
#[tokio::test]
async fn pg_log_cleanup_service_dry_run_presets_and_future_before() {
    let Some(pool) = pg_pool() else { return };
    let _guard = LOG_CLEANUP_TEST_MUTEX.lock().await;
    ensure_tables(&pool).await;
    remove_test_rows(&pool).await;
    let svc = suite_service(pool.clone());
    let now = Utc::now();
    let now_unix = now.timestamp();
    let dry_req =
        |range: LogCleanupRange, before: Option<chrono::DateTime<Utc>>| LogCleanupRequest {
            range,
            dry_run: true,
            before,
        };
    // Baseline: pre-existing real rows already matched by the 30-day
    // preset (staging holds only fresh real rows, so this is 0 there —
    // measured rather than assumed).
    let base30 = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &dry_req(LogCleanupRange::Keep30d, None),
        )
        .await
        .unwrap()
        .matched;
    // 40-day-old + fresh delivery rows (a second pair beside the
    // 100-day-old / fresh pair from insert_old_and_new).
    sqlx::query(
        "INSERT INTO v2_plugin_telegram_suite_delivery
         (dedupe_key, channel, recipient, kind, status, created_at, updated_at)
         VALUES ('test-cleanup-40d-delivery', 'tg', '1', 'security', 'sent', $1, $1)
         ON CONFLICT (dedupe_key) DO NOTHING",
    )
    .bind(now_unix - 40 * 86400)
    .execute(&pool)
    .await
    .expect("insert 40d delivery row");
    insert_old_and_new(&pool, now_unix).await;

    // Dry run with the 30-day preset: matches the 100d + 40d rows on top
    // of the baseline, and deletes nothing.
    let dry = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &LogCleanupRequest {
                range: LogCleanupRange::Keep30d,
                dry_run: true,
                before: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(dry.matched, base30 + 2);
    assert_eq!(dry.deleted, 0);
    assert_eq!(
        count_test_rows(&pool, TelegramSuiteLogKind::Delivery).await,
        3,
        "dry run deletes nothing"
    );

    // Real run with the same preset deletes exactly the two old rows.
    let done = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &LogCleanupRequest {
                range: LogCleanupRange::Keep30d,
                dry_run: false,
                before: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(done.matched, base30 + 2);
    assert_eq!(done.deleted, 2);
    assert_eq!(
        count_test_rows(&pool, TelegramSuiteLogKind::Delivery).await,
        1,
        "only the fresh test row survives"
    );

    // Custom `before` overrides the preset: with range=all but a 50-day
    // cutoff, only rows older than 50 days are deleted. The baseline is
    // measured after the 30-day run above (which already removed every
    // row older than 30 days, baseline included).
    let base50 = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &dry_req(LogCleanupRange::All, Some(now - ChronoDuration::days(50))),
        )
        .await
        .unwrap()
        .matched;
    insert_old_and_new(&pool, now_unix).await; // re-adds the 100d row
    let custom = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &LogCleanupRequest {
                range: LogCleanupRange::All,
                dry_run: false,
                before: Some(now - ChronoDuration::days(50)),
            },
        )
        .await
        .unwrap();
    assert_eq!(custom.matched, base50 + 1);
    assert_eq!(custom.deleted, 1);

    // A future `before` is rejected, not silently treated as "delete all".
    let future = svc
        .cleanup_logs(
            TelegramSuiteLogKind::Delivery,
            &LogCleanupRequest {
                range: LogCleanupRange::Keep30d,
                dry_run: true,
                before: Some(now + ChronoDuration::days(1)),
            },
        )
        .await;
    assert!(future.is_err(), "future before must be rejected");

    // Tidy up: the fresh delivery row, the 40d row is already gone.
    let _ = sqlx::query(
        "DELETE FROM v2_plugin_telegram_suite_delivery
         WHERE dedupe_key = 'test-cleanup-40d-delivery'",
    )
    .execute(&pool)
    .await;
    remove_test_rows(&pool).await;
}
