//! Telegram Suite manual log cleanup, PostgreSQL-backed.
//!
//! Skipped without `TEST_DATABASE_URL` (same convention as the other
//! PG-backed regression files). Exercises the real SQL in
//! `store::count_suite_logs_before` / `store::delete_suite_logs_before`
//! plus `TelegramSuiteService::cleanup_logs` (range presets, custom
//! `before`, dry-run preview, future-`before` rejection) — no real Bot,
//! no real Telegram API call.
//!
//! Each test runs in a separate migrated scratch schema. The delete-all
//! test additionally requires TEST_DATABASE_DESTRUCTIVE=1.

use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;
#[path = "support/pg.rs"]
mod pg;
use sqlx::PgPool;
use xboard_core::services::admin::dto::{LogCleanupRange, LogCleanupRequest};
#[path = "support/telegram.rs"]
mod telegram;
use telegram::Mock;
use xboard_core::services::telegram_suite::service::TelegramSuiteService;
use xboard_core::services::telegram_suite::store::{
    self, TelegramSuiteLogKind, count_suite_logs_before, delete_suite_logs_before,
};
#[path = "support/settings.rs"]
mod settings;
use settings::mem_settings;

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

fn suite_service(pool: PgPool) -> TelegramSuiteService {
    let settings = mem_settings(&[("telegram_bot_token", "test-token")]);
    TelegramSuiteService::new(pool, Arc::new(settings), Arc::new(Mock(())), None, None)
}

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
    let Some(pool) = pg::test_pool("test_tg_log_cleanup_1").await else {
        return;
    };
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
            deleted == 1,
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
}

/// "Delete all" (`before = None`) empties its own table and leaves the
/// other five untouched. DESTRUCTIVE BY DESIGN: it deletes every row,
/// including real ones — so it only runs when `TEST_DATABASE_DESTRUCTIVE`
/// is set (scratch database, e.g. CI). Never point it at staging: an
/// earlier ungated run deleted the 6 real delivery rows there.
#[tokio::test]
async fn pg_log_cleanup_delete_all_only_touches_its_kind() {
    if std::env::var("TEST_DATABASE_DESTRUCTIVE").as_deref() != Ok("1") {
        return;
    }
    let Some(pool) = pg::test_pool("test_tg_log_cleanup_2").await else {
        return;
    };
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
    let Some(pool) = pg::test_pool("test_tg_log_cleanup_3").await else {
        return;
    };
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
}

#[tokio::test]
async fn pg_unicode_labels_and_long_keys_roundtrip() {
    let Some(pool) = pg::test_pool("test_tg_unicode").await else {
        return;
    };
    let prefix = "x".repeat(63);
    let label = format!("{prefix}中文");
    let key = "推送".repeat(40);
    store::audit_insert(&pool, None, &label, None, &json!({}))
        .await
        .unwrap();
    let stored: String = sqlx::query_scalar("SELECT action FROM v2_plugin_telegram_suite_audit")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, prefix);
    let id = store::delivery_enqueue(&pool, "tg", "1", &label, &key, &json!({}))
        .await
        .unwrap()
        .unwrap();
    let row = store::delivery_by_key(&pool, &key).await.unwrap().unwrap();
    assert_eq!((row.id, row.kind), (id, prefix.clone()));
    assert!(
        store::delivery_enqueue(&pool, "tg", "1", &label, &key, &json!({}))
            .await
            .unwrap()
            .is_none()
    );
    let key = format!("{key}-skipped");
    store::delivery_record_skipped(&pool, "tg", "2", &label, &key, "skip")
        .await
        .unwrap();
    assert_eq!(
        store::delivery_by_key(&pool, &key)
            .await
            .unwrap()
            .unwrap()
            .kind,
        prefix
    );
}

#[tokio::test]
async fn pg_kv_expiry_and_payload_cleanup_errors() {
    let Some(pool) = pg::test_pool("test_tg_expiry").await else {
        return;
    };
    for raw in ["invalid", "{}", "null", r#"{"expires_at":0}"#] {
        store::kv_set(&pool, "example", raw).await.unwrap();
        assert!(
            store::kv_get_expiring(&pool, "example")
                .await
                .unwrap()
                .is_none()
        );
        assert!(store::kv_get(&pool, "example").await.unwrap().is_none());
    }
    store::kv_set_expiring(&pool, "example", json!({}), i64::MAX)
        .await
        .unwrap();
    assert_eq!(
        store::kv_get_expiring(&pool, "example")
            .await
            .unwrap()
            .unwrap()["expires_at"],
        i64::MAX
    );
    sqlx::query("ALTER TABLE v2_plugin_telegram_suite_kv RENAME TO unavailable_kv")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        delete_suite_logs_before(&pool, TelegramSuiteLogKind::Delivery, Some(1))
            .await
            .is_err()
    );
}
