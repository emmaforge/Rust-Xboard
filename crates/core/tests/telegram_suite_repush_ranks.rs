//! R-L3 / S-L2: rank board / personal summary dedup keys are written
//! only AFTER a successful send (at-least-once: "宁可重发也别漏发"),
//! and the admin re-push entry replays a missed settled-ranks run.
//!
//! PostgreSQL-backed; skipped without `TEST_DATABASE_URL` (same
//! convention as the other PG-backed regression files). A flaky
//! transport fails `sendMessage` for selected chats; nothing touches
//! the network. Test rows are deleted afterwards.
//!
//! Covered:
//! * board send fails (all chats) -> `push_ranks_as_of` returns Err,
//!   the dedup key is NOT set, nothing is sent; a retry with a healthy
//!   transport sends the board once per chat and sets the key; a third
//!   run is a dedup no-op.
//! * board send fails for ONE of two chats -> Err, key NOT set, the
//!   healthy chat got the board; the retry re-sends to BOTH chats (the
//!   accepted at-least-once duplicate) and then sets the key.
//! * summary send fails -> `push_personal_summaries_as_of` returns Err,
//!   the per-user key is NOT set; the retry sends exactly one summary
//!   and sets the key.
//! * `run_settled_ranks_for_date` replays a missed Monday run (draw +
//!   day/week boards + week summary for the SETTLED period) even though
//!   "today" is a different day, and a second replay sends nothing.
//! * V-L1: a board send failure inside `run_settled_ranks_for_date`
//!   still attempts the personal summaries (the run returns Err, the
//!   board keys stay unset, the summary key is set); healing the chat
//!   and re-running delivers the boards without re-sending the summary.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::NaiveDate;
use serde_json::{Value, json};
use sqlx::PgPool;
use xboard_core::error::{AppError, AppResult};
use xboard_core::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};
use xboard_core::services::telegram_suite::engagement::{
    push_personal_summaries_as_of, push_ranks_as_of, run_settled_ranks_for_date,
};
use xboard_core::services::telegram_suite::service::{TelegramSuiteService, period_key};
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

/// Transport that fails `sendMessage` for chats in `fail_chats` and
/// records every successful send. Flip `fail_chats` to simulate a
/// Telegram outage healing between runs.
#[derive(Clone)]
struct FlakyTransport {
    sent: Arc<Mutex<Vec<(i64, String)>>>,
    fail_chats: Arc<Mutex<HashSet<i64>>>,
}

impl FlakyTransport {
    fn set_failing(&self, chats: &[i64]) {
        *self.fail_chats.lock().unwrap() = chats.iter().copied().collect();
    }
}

impl TelegramTransport for FlakyTransport {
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
            if self.fail_chats.lock().unwrap().contains(&chat_id) {
                return Box::pin(async {
                    Err(AppError::validation("simulated telegram send failure"))
                });
            }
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

fn suite_service(
    pool: PgPool,
    transport: FlakyTransport,
    group_chats: &str,
) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_engagement_enabled", "true"),
        ("telegram_suite_engagement_group_chats", group_chats),
        ("telegram_suite_engagement_summary_enabled", "true"),
    ]);
    TelegramSuiteService::new(pool, Arc::new(settings), Arc::new(transport), None, None)
}

fn flaky() -> FlakyTransport {
    FlakyTransport {
        sent: Arc::new(Mutex::new(Vec::new())),
        fail_chats: Arc::new(Mutex::new(HashSet::new())),
    }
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

async fn delete_kv(pool: &PgPool, keys: &[String]) {
    for key in keys {
        sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1")
            .bind(key)
            .execute(pool)
            .await
            .ok();
    }
}

async fn cleanup_user(pool: &PgPool, user_id: i64, kv_keys: &[String]) {
    sqlx::query("DELETE FROM v2_plugin_telegram_suite_checkin WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
    delete_kv(pool, kv_keys).await;
    sqlx::query("DELETE FROM v2_user WHERE id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .ok();
}

const MB: i64 = 104_857_600;
const CHAT_A: i64 = -100_111;
const CHAT_B: i64 = -100_222;

/// Wednesday 2026-12-09: due = ["day"] only, settled day 2026-12-08.
fn wednesday() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 9).expect("2026-12-09 is a Wednesday")
}

/// All sends fail: the run must report the failure and leave the dedup
/// key unset, so a retry sends the board instead of silently skipping
/// the period.
#[tokio::test]
async fn rank_board_send_failure_leaves_key_unset_and_retries() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;
    let day_key = "rank:push:day:2026-12-08".to_string();
    delete_kv(&pool, std::slice::from_ref(&day_key)).await;

    let transport = flaky();
    transport.set_failing(&[CHAT_A, CHAT_B]);
    let svc = suite_service(pool.clone(), transport.clone(), "-100111,-100222");

    let err = push_ranks_as_of(&svc, wednesday())
        .await
        .expect_err("failed board send must return Err, not silent Ok");
    assert!(
        err.to_string().contains("simulated telegram send failure"),
        "first send error is surfaced: {err}"
    );
    assert!(
        transport.sent.lock().unwrap().is_empty(),
        "no board was delivered while Telegram failed"
    );
    assert!(
        store::kv_get(&pool, &day_key)
            .await
            .expect("read dedup kv")
            .is_none(),
        "dedup key must NOT be set after a failed send"
    );

    // Telegram heals: the retry sends once per chat and sets the key.
    transport.set_failing(&[]);
    push_ranks_as_of(&svc, wednesday())
        .await
        .expect("retry after healing must succeed");
    let sent = transport.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2, "board sent to both chats: {sent:?}");
    assert!(sent.iter().any(|(chat, _)| *chat == CHAT_A));
    assert!(sent.iter().any(|(chat, _)| *chat == CHAT_B));
    assert!(
        sent.iter().all(|(_, text)| text.contains("2026-12-08")),
        "retried board covers the settled day: {sent:?}"
    );
    assert!(
        store::kv_get(&pool, &day_key)
            .await
            .expect("read dedup kv")
            .is_some(),
        "dedup key is set after a successful send"
    );

    // Third run is a dedup no-op: no duplicate board.
    push_ranks_as_of(&svc, wednesday())
        .await
        .expect("deduped re-run must succeed");
    assert_eq!(
        transport.sent.lock().unwrap().len(),
        2,
        "no board is re-sent once the key is set"
    );
    delete_kv(&pool, &[day_key]).await;
}

/// One chat fails, the other succeeds: the key must still NOT be set
/// (all-chats semantics), so the retry re-sends to both — the healthy
/// chat gets the board twice, which is the accepted at-least-once
/// tradeoff, and the failed chat is not silently lost.
///
/// Uses Thursday 2026-12-10 (settled day 2026-12-09) so its dedup key
/// differs from the Wednesday test above; the two tests run in
/// parallel against the same database.
#[tokio::test]
async fn rank_board_partial_failure_does_not_set_key() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;
    let thursday = NaiveDate::from_ymd_opt(2026, 12, 10).expect("2026-12-10 is a Thursday");
    let day_key = "rank:push:day:2026-12-09".to_string();
    delete_kv(&pool, std::slice::from_ref(&day_key)).await;

    let transport = flaky();
    transport.set_failing(&[CHAT_B]);
    let svc = suite_service(pool.clone(), transport.clone(), "-100111,-100222");

    push_ranks_as_of(&svc, thursday)
        .await
        .expect_err("partial board failure must return Err");
    let sent = transport.sent.lock().unwrap().clone();
    assert_eq!(
        sent.len(),
        1,
        "only the healthy chat got the board: {sent:?}"
    );
    assert_eq!(sent[0].0, CHAT_A);
    assert!(
        store::kv_get(&pool, &day_key)
            .await
            .expect("read dedup kv")
            .is_none(),
        "dedup key must NOT be set when any chat failed"
    );

    transport.set_failing(&[]);
    push_ranks_as_of(&svc, thursday)
        .await
        .expect("retry after healing must succeed");
    let sent = transport.sent.lock().unwrap().clone();
    let to_a = sent.iter().filter(|(chat, _)| *chat == CHAT_A).count();
    let to_b = sent.iter().filter(|(chat, _)| *chat == CHAT_B).count();
    assert_eq!(
        (to_a, to_b),
        (2, 1),
        "retry re-sends to both chats: {sent:?}"
    );
    assert!(
        store::kv_get(&pool, &day_key)
            .await
            .expect("read dedup kv")
            .is_some(),
        "dedup key is set once all chats received the board"
    );
    delete_kv(&pool, &[day_key]).await;
}

/// Monday 2026-12-07: the week summary send fails -> Err, per-user key
/// unset; the retry sends exactly one 上周 summary and sets the key.
#[tokio::test]
async fn personal_summary_send_failure_leaves_key_unset_and_retries() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    let monday = NaiveDate::from_ymd_opt(2026, 12, 7).expect("2026-12-07 is a Monday");
    let anchor = NaiveDate::from_ymd_opt(2026, 12, 6).expect("settled Sunday");
    let settled_key = period_key("week", anchor);

    let tg_id: i64 = 900_000_011;
    let user_id = insert_test_user(
        &pool,
        "summary-retry@example.com",
        "dddddddddddddddddddddddddddddddd",
        "44444444-4444-4444-8444-444444444444",
        tg_id,
    )
    .await;
    let kv_keys = vec![format!("summary:week:{settled_key}:{user_id}")];
    delete_kv(&pool, &kv_keys).await;

    // 3 days in the settled week (Mon 11-30, Thu 12-03, Sun 12-06).
    for day in [30, 3, 6] {
        let d = if day == 30 {
            NaiveDate::from_ymd_opt(2026, 11, 30).unwrap()
        } else {
            NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
        };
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

    let transport = flaky();
    transport.set_failing(&[tg_id]);
    let svc = suite_service(pool.clone(), transport.clone(), "-100111");

    push_personal_summaries_as_of(&svc, monday)
        .await
        .expect_err("failed summary send must return Err");
    assert!(
        transport.sent.lock().unwrap().is_empty(),
        "no summary was delivered while Telegram failed"
    );
    assert!(
        store::kv_get(&pool, &kv_keys[0])
            .await
            .expect("read dedup kv")
            .is_none(),
        "per-user dedup key must NOT be set after a failed send"
    );

    transport.set_failing(&[]);
    push_personal_summaries_as_of(&svc, monday)
        .await
        .expect("retry after healing must succeed");
    let sent = transport.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "exactly one summary is sent: {sent:?}");
    assert_eq!(sent[0].0, tg_id);
    assert!(sent[0].1.contains("上周"), "summary titles last week");
    assert!(
        sent[0].1.contains("签到 3 天"),
        "summary counts the settled week's 3 days"
    );
    assert!(
        store::kv_get(&pool, &kv_keys[0])
            .await
            .expect("read dedup kv")
            .is_some(),
        "per-user dedup key is set after a successful send"
    );
    cleanup_user(&pool, user_id, &kv_keys).await;
}

/// Backfill: replay the missed Monday 2026-12-14 run. The settled
/// week is 12-07..12-13 and the settled day is 12-13; the replay sends
/// both boards plus the week summary, and a second replay sends
/// nothing (draw idempotent, keys already set).
#[tokio::test]
async fn repush_replays_a_missed_monday_run() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    let monday = NaiveDate::from_ymd_opt(2026, 12, 14).expect("2026-12-14 is a Monday");
    let anchor = NaiveDate::from_ymd_opt(2026, 12, 13).expect("settled Sunday");
    let week_key = period_key("week", anchor);

    let tg_id: i64 = 900_000_012;
    let user_id = insert_test_user(
        &pool,
        "summary-repush@example.com",
        "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "55555555-5555-4555-8555-555555555555",
        tg_id,
    )
    .await;
    let kv_keys = vec![
        "rank:push:day:2026-12-13".to_string(),
        format!("rank:push:week:{week_key}"),
        format!("summary:week:{week_key}:{user_id}"),
    ];
    delete_kv(&pool, &kv_keys).await;

    // 3 days in the settled week (Mon 12-07, Thu 12-10, Sun 12-13).
    for (month, day) in [(12, 7), (12, 10), (12, 13)] {
        let d = NaiveDate::from_ymd_opt(2026, month, day).unwrap();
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

    let transport = flaky();
    let svc = suite_service(pool.clone(), transport.clone(), "-100333");

    let outcome = run_settled_ranks_for_date(&svc, monday)
        .await
        .expect("repush of a missed Monday run must succeed");
    assert_eq!(outcome.periods, vec!["day".to_string(), "week".to_string()]);
    assert_eq!(
        outcome.jackpot_winner, None,
        "jackpot is disabled in this test"
    );

    let sent = transport.sent.lock().unwrap().clone();
    let boards: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == -100_333).collect();
    let mine: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == tg_id).collect();
    assert_eq!(boards.len(), 2, "day + week boards are pushed: {sent:?}");
    assert!(
        boards.iter().any(|(_, text)| text.contains("2026-12-13")),
        "day board covers the settled day: {sent:?}"
    );
    assert!(
        boards.iter().any(|(_, text)| text.contains(&week_key)),
        "week board covers the settled week: {sent:?}"
    );
    assert_eq!(mine.len(), 1, "exactly one week summary is sent: {sent:?}");
    assert!(mine[0].1.contains("上周"));
    assert!(mine[0].1.contains("签到 3 天"));
    for key in &kv_keys {
        assert!(
            store::kv_get(&pool, key)
                .await
                .expect("read dedup kv")
                .is_some(),
            "dedup key {key} is set after the replay"
        );
    }

    // Second replay: same date, keys already set -> nothing re-sent.
    run_settled_ranks_for_date(&svc, monday)
        .await
        .expect("second replay must succeed");
    assert_eq!(
        transport.sent.lock().unwrap().len(),
        3,
        "replaying an already-pushed date sends nothing new"
    );
    cleanup_user(&pool, user_id, &kv_keys).await;
}

/// V-L1: a board send failure must NOT skip the personal summaries in
/// the same `run_settled_ranks_for_date` run. Monday 2026-12-21 (due
/// day + week; settled week 12-14..12-20, settled day 12-20) with the
/// group chat failing: the run returns Err and leaves the board keys
/// unset, but the week summary is still delivered and its key set.
/// Healing the chat and re-running then delivers both boards without
/// re-sending the summary.
#[tokio::test]
async fn settled_run_board_failure_still_sends_summaries() {
    let Some(pool) = pg_pool() else {
        return;
    };
    ensure_tables(&pool).await;

    let monday = NaiveDate::from_ymd_opt(2026, 12, 21).expect("2026-12-21 is a Monday");
    let anchor = NaiveDate::from_ymd_opt(2026, 12, 20).expect("settled Sunday");
    let week_key = period_key("week", anchor);

    let tg_id: i64 = 900_000_013;
    let user_id = insert_test_user(
        &pool,
        "board-failure-summary@example.com",
        "ffffffffffffffffffffffffffffffff",
        "66666666-6666-4666-8666-666666666666",
        tg_id,
    )
    .await;
    let board_keys = vec![
        "rank:push:day:2026-12-20".to_string(),
        format!("rank:push:week:{week_key}"),
    ];
    let summary_key = format!("summary:week:{week_key}:{user_id}");
    let mut kv_keys = board_keys.clone();
    kv_keys.push(summary_key.clone());
    delete_kv(&pool, &kv_keys).await;

    // 3 days in the settled week (Mon 12-14, Thu 12-17, Sun 12-20).
    for (month, day) in [(12, 14), (12, 17), (12, 20)] {
        let d = NaiveDate::from_ymd_opt(2026, month, day).unwrap();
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

    let transport = flaky();
    transport.set_failing(&[-100_444]);
    let svc = suite_service(pool.clone(), transport.clone(), "-100444");

    let err = run_settled_ranks_for_date(&svc, monday)
        .await
        .expect_err("a failing board send must still return Err");
    assert!(
        err.to_string().contains("simulated telegram send failure"),
        "first send error is surfaced: {err}"
    );

    // The summaries were still attempted despite the board failure.
    let sent = transport.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "exactly one summary is sent: {sent:?}");
    assert_eq!(sent[0].0, tg_id);
    assert!(sent[0].1.contains("上周"), "summary titles last week");
    assert!(
        sent[0].1.contains("签到 3 天"),
        "summary counts the settled week's 3 days"
    );
    for key in &board_keys {
        assert!(
            store::kv_get(&pool, key)
                .await
                .expect("read dedup kv")
                .is_none(),
            "board dedup key {key} must NOT be set after a failed send"
        );
    }
    assert!(
        store::kv_get(&pool, &summary_key)
            .await
            .expect("read dedup kv")
            .is_some(),
        "summary dedup key is set once the summary was delivered"
    );

    // Telegram heals: the re-run delivers both boards and does NOT
    // re-send the summary (its key is already set).
    transport.set_failing(&[]);
    run_settled_ranks_for_date(&svc, monday)
        .await
        .expect("re-run after healing must succeed");
    let sent = transport.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 3, "boards + summary, no duplicates: {sent:?}");
    let boards: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == -100_444).collect();
    assert_eq!(boards.len(), 2, "day + week boards are pushed: {sent:?}");
    for key in &board_keys {
        assert!(
            store::kv_get(&pool, key)
                .await
                .expect("read dedup kv")
                .is_some(),
            "board dedup key {key} is set after the re-run"
        );
    }
    cleanup_user(&pool, user_id, &kv_keys).await;
}
