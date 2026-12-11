//! Rank board shows the settled period's jackpot winner (O-M4 tail).
//!
//! PostgreSQL-backed; skipped without `TEST_DATABASE_URL` (same
//! convention as the other PG-backed regression files). Seeds one user
//! who checked in yesterday, draws the day jackpot as-of yesterday,
//! and asserts the scheduled board names that winner while the
//! interactive board still says "尚未开奖" for today. No real Bot, no
//! real Telegram API call (MockTransport); test rows are deleted
//! afterwards. If yesterday's day jackpot was already drawn (e.g. by
//! the real 00:05 job on a live database), the test returns early — a
//! settled period cannot be drawn twice.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Duration as ChronoDuration;
use serde_json::{Value, json};
use sqlx::PgPool;
use xboard_core::error::AppResult;
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};
use xboard_core::services::telegram_suite::engagement::{draw_jackpot_as_of, rank_board_text};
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
        _method: &str,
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
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_jackpot_enabled", "true"),
        ("telegram_suite_jackpot_period", "day"),
    ]);
    TelegramSuiteService::new(
        pool,
        Arc::new(settings),
        Arc::new(MockTransport),
        None,
        None,
    )
}

const TEST_EMAIL: &str = "rankboard-om4@example.com";

async fn cleanup_test_rows(pool: &PgPool, user_id: i64) {
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_checkin WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_jackpot WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_audit WHERE target_user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
    sqlx::query("DELETE FROM v2_user WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
}

/// O-M4 tail: draw as-of yesterday, then the scheduled board must name
/// that winner instead of "尚未开奖", while the interactive board for
/// today still says "尚未开奖".
#[tokio::test]
async fn scheduled_board_shows_settled_jackpot_winner() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    // Remove leftovers from a previous crashed run, then seed the user.
    sqlx::query("DELETE FROM v2_user WHERE email = $1")
        .bind(TEST_EMAIL)
        .execute(&pool)
        .await
        .expect("delete leftover test user");
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, transfer_enable) \
         VALUES ($1, 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '11111111-1111-4111-8111-111111111111', 0) \
         RETURNING id",
    )
    .bind(TEST_EMAIL)
    .fetch_one(&pool)
    .await
    .expect("insert test user");

    let yesterday = cst_now().date_naive() - ChronoDuration::days(1);
    let yesterday_str = yesterday.format("%Y-%m-%d").to_string();
    let yesterday_key = period_key("day", yesterday);

    // A settled period cannot be drawn twice: if the real 00:05 job
    // already drew yesterday's jackpot on this database, there is
    // nothing left for this test to prove — skip instead of failing.
    if store::jackpot_get(&pool, "day", &yesterday_key)
        .await
        .expect("read existing jackpot")
        .is_some()
    {
        cleanup_test_rows(&pool, user_id).await;
        return;
    }
    cleanup_test_rows(&pool, user_id).await;

    let seeded = store::checkin_insert(&pool, user_id, &yesterday_str, "traffic", 0)
        .await
        .expect("insert test check-in");
    assert!(seeded, "test user check-in for yesterday must insert");

    let svc = suite_service(pool.clone());
    let winner = draw_jackpot_as_of(&svc, "day", yesterday)
        .await
        .expect("draw jackpot as-of yesterday");
    assert_eq!(winner, Some(user_id), "the only participant must win");

    let scheduled = rank_board_text(&svc, "day", true)
        .await
        .expect("scheduled board text");
    let interactive = rank_board_text(&svc, "day", false)
        .await
        .expect("interactive board text");

    cleanup_test_rows(&pool, user_id).await;

    // Scheduled board covers the settled period: yesterday's label,
    // the winner named, no "尚未开奖".
    assert!(
        scheduled.contains(&yesterday_str),
        "scheduled board labels yesterday: {scheduled}"
    );
    assert!(
        scheduled.contains("本期奖池中奖者"),
        "scheduled board names the winner: {scheduled}"
    );
    assert!(
        scheduled.contains("r***@e***"),
        "scheduled board masks the winner email: {scheduled}"
    );
    assert!(
        scheduled.contains("流量 1024 MB"),
        "scheduled board shows the reward: {scheduled}"
    );
    assert!(
        !scheduled.contains("尚未开奖"),
        "scheduled board must not say 未开奖: {scheduled}"
    );
    // Interactive board covers today: not drawn yet.
    assert!(
        interactive.contains("尚未开奖"),
        "interactive board for today is undrawn: {interactive}"
    );
    assert!(
        !interactive.contains("r***@e***"),
        "interactive board must not name yesterday's winner: {interactive}"
    );
}
