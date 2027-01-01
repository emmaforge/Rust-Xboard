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

use std::sync::Arc;

use chrono::{Datelike, Duration as ChronoDuration, NaiveDate};
#[path = "support/pg.rs"]
mod pg;
use sqlx::PgPool;
#[path = "support/telegram.rs"]
mod telegram;
use telegram::Mock;
use xboard_core::services::telegram_suite::engagement::push_personal_summaries_as_of;
use xboard_core::services::telegram_suite::service::{TelegramSuiteService, cst_now, period_key};
use xboard_core::services::telegram_suite::store;
#[path = "support/settings.rs"]
mod settings;
use settings::mem_settings;

#[path = "support/engagement.rs"]
mod engagement;
use engagement::{RecordingTransport, insert_test_user};

fn suite_service(pool: PgPool, transport: RecordingTransport) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_engagement_enabled", "true"),
        ("telegram_suite_engagement_summary_enabled", "true"),
    ]);
    TelegramSuiteService::new(
        pool,
        Arc::new(settings),
        Arc::new(Mock(transport)),
        None,
        None,
    )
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
    let Some(pool) = pg::test_pool("test_tg_personal_summaries_1").await else {
        return;
    };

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

    let transport = RecordingTransport::default();
    let svc = suite_service(pool.clone(), transport.clone());
    push_personal_summaries_as_of(&svc, monday)
        .await
        .expect("push personal summaries as-of Monday");

    let sent = transport.sent.lock().unwrap().clone();
    let mine: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == tg_id).collect();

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
    assert!(store::kv_get(&pool, &kv_keys[1]).await.unwrap().is_none());
    cleanup_test_rows(&pool, user_id, &kv_keys).await;
}

/// 1st 00:05: the month summary must cover LAST month (2 seeded days),
/// not the just-started month (1 seeded day on the 1st itself).
#[tokio::test]
async fn scheduled_month_summary_covers_last_month() {
    let Some(pool) = pg::test_pool("test_tg_personal_summaries_2").await else {
        return;
    };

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

    let transport = RecordingTransport::default();
    let svc = suite_service(pool.clone(), transport.clone());
    push_personal_summaries_as_of(&svc, first)
        .await
        .expect("push personal summaries as-of the 1st");

    let sent = transport.sent.lock().unwrap().clone();
    let mine: Vec<&(i64, String)> = sent.iter().filter(|(chat, _)| *chat == tg_id).collect();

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
    assert!(store::kv_get(&pool, &kv_keys[1]).await.unwrap().is_none());
    cleanup_test_rows(&pool, user_id, &kv_keys).await;
}
