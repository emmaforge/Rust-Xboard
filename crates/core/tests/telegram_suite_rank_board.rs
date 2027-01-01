//! Rank board shows the settled period's jackpot winner (O-M4 tail).
//!
//! PostgreSQL-backed; skipped without `TEST_DATABASE_URL` (same
//! convention as the other PG-backed regression files). Seeds one user
//! who checked in yesterday, draws the day jackpot as-of yesterday,
//! and asserts the scheduled board names that winner while the
//! interactive board still says "尚未开奖" for today. No real Bot, no
//! real Telegram API call (MockTransport); test rows are deleted
//! afterwards. A fresh schema guarantees yesterday is unsettled.

use std::sync::Arc;

use chrono::Duration as ChronoDuration;
#[path = "support/pg.rs"]
mod pg;
use sqlx::PgPool;
#[path = "support/telegram.rs"]
mod telegram;
use telegram::Mock;
use xboard_core::services::telegram_suite::engagement::{draw_jackpot_as_of, rank_board_text};
use xboard_core::services::telegram_suite::service::{TelegramSuiteService, cst_now, period_key};
use xboard_core::services::telegram_suite::store;
#[path = "support/settings.rs"]
mod settings;
use settings::mem_settings;

fn suite_service(pool: PgPool) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_jackpot_enabled", "true"),
        ("telegram_suite_jackpot_period", "day"),
    ]);
    TelegramSuiteService::new(pool, Arc::new(settings), Arc::new(Mock(())), None, None)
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
    let Some(pool) = pg::test_pool("test_tg_rank_board_1").await else {
        return;
    };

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

    assert!(
        store::jackpot_get(&pool, "day", &yesterday_key)
            .await
            .unwrap()
            .is_none()
    );

    let seeded = store::checkin_insert(&pool, user_id, &yesterday_str, "traffic", 0)
        .await
        .expect("insert test check-in");
    assert!(seeded, "test user check-in for yesterday must insert");

    let svc = suite_service(pool.clone());
    assert!(
        svc.config().await.jackpot_enabled,
        "fixture enables the jackpot"
    );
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
        scheduled.contains("流量 1024.00 MB"),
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
