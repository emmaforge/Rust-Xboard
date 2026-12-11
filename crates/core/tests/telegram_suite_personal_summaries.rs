//! Scheduled personal summaries cover the settled period (O-M4 tail #2).
//!
//! PostgreSQL-backed; skipped without `TEST_DATABASE_URL` (same
//! convention as the other PG-backed regression files). Seeds check-ins
//! in the settled week/month plus one check-in in the just-started
//! period, runs `push_personal_summaries_as_of` for a Monday / a 1st,
//! and asserts the sent summary counts only the settled period's days
//! and is titled 上周/上月 — never 本周/本月. Messages are captured by
//! a recording transport; nothing touches the network. Test rows are
//! deleted afterwards.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Datelike, Duration as ChronoDuration, NaiveDate};
use serde_json::{Value, json};
use sqlx::PgPool;
use xboard_core::error::AppResult;
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};
use xboard_core::services::telegram_suite::engagement::push_personal_summaries_as_of;
use xboard_core::services::telegram_suite::service::{TelegramSuiteService, cst_now, period_key};
use xboard_core::services::telegram_suite::store;
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn pg_pool() -> Option<PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    Some(PgPool::connect_lazy(&url).expect("TEST_DATABASE_URL must be a valid Postgres URL"))
}

async fn ensure_tables(pool: &PgPool) {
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
        "CREATE TABLE IF NOT EXISTS v2_plugin_telegram_suite_kv (
            key VARCHAR(128) PRIMARY KEY,
            value TEXT,
            updated_at INTEGER NOT NULL
        )",
    )
    .execute(pool)
    .await
    .expect("create kv table");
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

/// Mock transport that records every `sendMessage` call. Nothing here
/// touches the network.
#[derive(Clone)]
struct CaptureTransport {
    sent: Arc<Mutex<Vec<(i64, String)>>>,
}

impl TelegramTransport for CaptureTransport {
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
        method: &str,
        params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        if method == "sendMessage" {
            let chat_id = params.get("chat_id").and_then(|v| v.as_i64()).unwrap_or(0);
            let text = params
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            self.sent.lock().unwrap().push((chat_id, text));
        }
        Box::pin(async { Ok(json!({"ok": true, "result": {"message_id": 1}})) })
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

fn suite_service(pool: PgPool, transport: CaptureTransport) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_engagement_enabled", "true"),
        ("telegram_suite_engagement_summary_enabled", "true"),
    ]);
    TelegramSuiteService::new(pool, Arc::new(settings), Arc::new(transport), None, None)
}

async fn insert_test_user(pool: &PgPool, email: &str, token: &str, uuid: &str, tg_id: i64) -> i64 {
    sqlx::query("DELETE FROM v2_user WHERE email = $1 OR telegram_id = $2")
        .bind(email)
        .bind(tg_id)
        .execute(pool)
        .await
        .expect("delete leftover test user");
    sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, transfer_enable, telegram_id) \
         VALUES ($1, 'h', $2, $3, 0, $4) RETURNING id",
    )
    .bind(email)
    .bind(token)
    .bind(uuid)
    .bind(tg_id)
    .fetch_one(pool)
    .await
    .expect("insert test user")
}

async fn cleanup_test_rows(pool: &PgPool, user_id: i64, kv_keys: &[String]) {
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_checkin WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
    for key in kv_keys {
        sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1")
            .bind(key)
            .execute(pool)
            .await
            .ok();
    }
    sqlx::query("DELETE FROM v2_user WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
}

const MB: i64 = 104_857_600;

/// Monday 00:05: the week summary must cover LAST week (3 seeded days),
/// not the just-started week (1 seeded day on Monday itself).
#[tokio::test]
async fn scheduled_week_summary_covers_last_week() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    let today = cst_now().date_naive();
    let mut monday =
        today - ChronoDuration::days(i64::from(today.weekday().num_days_from_monday()));
    if monday.day() == 1 {
        // Keep the month branch out of this test.
        monday -= ChronoDuration::days(7);
    }
    let anchor = monday - ChronoDuration::days(1);
    let settled_key = period_key("week", anchor);
    let this_week_key = period_key("week", monday);

    let tg_id: i64 = 900_000_001;
    let user_id = insert_test_user(
        &pool,
        "summary-week@example.com",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "22222222-2222-4222-8222-222222222222",
        tg_id,
    )
    .await;
    let kv_keys = vec![
        format!("summary:week:{settled_key}:{user_id}"),
        format!("summary:week:{this_week_key}:{user_id}"),
    ];
    for key in &kv_keys {
        sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1")
            .bind(key)
            .execute(&pool)
            .await
            .ok();
    }

    // 3 days in the settled week, 1 day in the just-started week.
    for delta in [7, 4, 1] {
        let d = monday - ChronoDuration::days(delta);
        let seeded = store::checkin_insert(
            &pool,
            user_id,
            &d.format("%Y-%m-%d").to_string(),
            "traffic",
            MB,
        )
        .await
        .expect("insert test check-in");
        assert!(seeded, "check-in for {d} must insert");
    }
    let seeded = store::checkin_insert(
        &pool,
        user_id,
        &monday.format("%Y-%m-%d").to_string(),
        "traffic",
        MB,
    )
    .await
    .expect("insert this-week check-in");
    assert!(seeded, "check-in for Monday itself must insert");

    let transport = CaptureTransport {
        sent: Arc::new(Mutex::new(Vec::new())),
    };
    let svc = suite_service(pool.clone(), transport.clone());
    push_personal_summaries_as_of(&svc, monday)
        .await
        .expect("push personal summaries as-of Monday");

    let sent = transport.sent.lock().unwrap().clone();
    let mine: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == tg_id).collect();
    cleanup_test_rows(&pool, user_id, &kv_keys).await;

    assert_eq!(mine.len(), 1, "exactly one summary is sent: {mine:?}");
    let text = &mine[0].1;
    assert!(text.contains("上周"), "summary titles last week: {text}");
    assert!(
        text.contains("签到 3 天"),
        "summary counts only the settled week's 3 days: {text}"
    );
    assert!(
        text.contains("300.00 MB"),
        "summary totals the settled week's traffic: {text}"
    );
    assert!(!text.contains("本周"), "summary must not say 本周: {text}");
    assert!(
        store::kv_get(&pool, &kv_keys[0])
            .await
            .expect("read dedup kv")
            .is_some(),
        "dedup key uses the settled week key"
    );
}

/// 1st 00:05: the month summary must cover LAST month (2 seeded days),
/// not the just-started month (1 seeded day on the 1st itself).
#[tokio::test]
async fn scheduled_month_summary_covers_last_month() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    let today = cst_now().date_naive();
    let first = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("1st of month");
    let anchor = first - ChronoDuration::days(1);
    let settled_key = period_key("month", anchor);
    let this_month_key = period_key("month", first);

    let tg_id: i64 = 900_000_002;
    let user_id = insert_test_user(
        &pool,
        "summary-month@example.com",
        "cccccccccccccccccccccccccccccccc",
        "33333333-3333-4333-8333-333333333333",
        tg_id,
    )
    .await;
    let kv_keys = vec![
        format!("summary:month:{settled_key}:{user_id}"),
        format!("summary:month:{this_month_key}:{user_id}"),
    ];
    for key in &kv_keys {
        sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1")
            .bind(key)
            .execute(&pool)
            .await
            .ok();
    }

    // 2 days in the settled month (outside the settled week too, so the
    // week branch — if `first` happens to be a Monday — stays silent),
    // 1 day in the just-started month.
    for delta in [20, 12] {
        let d = first - ChronoDuration::days(delta);
        let seeded = store::checkin_insert(
            &pool,
            user_id,
            &d.format("%Y-%m-%d").to_string(),
            "traffic",
            MB,
        )
        .await
        .expect("insert test check-in");
        assert!(seeded, "check-in for {d} must insert");
    }
    let seeded = store::checkin_insert(
        &pool,
        user_id,
        &first.format("%Y-%m-%d").to_string(),
        "traffic",
        MB,
    )
    .await
    .expect("insert 1st-of-month check-in");
    assert!(seeded, "check-in for the 1st itself must insert");

    let transport = CaptureTransport {
        sent: Arc::new(Mutex::new(Vec::new())),
    };
    let svc = suite_service(pool.clone(), transport.clone());
    push_personal_summaries_as_of(&svc, first)
        .await
        .expect("push personal summaries as-of the 1st");

    let sent = transport.sent.lock().unwrap().clone();
    let mine: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == tg_id).collect();
    cleanup_test_rows(&pool, user_id, &kv_keys).await;

    assert_eq!(mine.len(), 1, "exactly one summary is sent: {mine:?}");
    let text = &mine[0].1;
    assert!(text.contains("上月"), "summary titles last month: {text}");
    assert!(
        text.contains("签到 2 天"),
        "summary counts only the settled month's 2 days: {text}"
    );
    assert!(
        text.contains("200.00 MB"),
        "summary totals the settled month's traffic: {text}"
    );
    assert!(!text.contains("本月"), "summary must not say 本月: {text}");
    assert!(
        store::kv_get(&pool, &kv_keys[0])
            .await
            .expect("read dedup kv")
            .is_some(),
        "dedup key uses the settled month key"
    );
}
