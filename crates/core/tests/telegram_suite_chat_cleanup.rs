//! Telegram Suite chat cleanup, PostgreSQL-backed.
//!
//! Skipped without `TEST_DATABASE_URL` (same convention as the other
//! PG-backed regression files). Exercises the real SQL in
//! `store::cleanup_*` plus the runner against a mock Telegram
//! transport — no real Bot, no real Telegram API call.
//!
//! Each test uses its own schema with all migrations applied.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
#[path = "support/pg.rs"]
mod pg;
use sqlx::PgPool;
use xboard_core::error::AppResult;
#[path = "support/telegram.rs"]
mod telegram;
use telegram::Mock;
use xboard_core::services::telegram_suite::bot::SuiteBot;
use xboard_core::services::telegram_suite::cleanup::{
    ChatCleanupSummary, run_chat_cleanup, run_cleanup_with,
};
use xboard_core::services::telegram_suite::delivery;
use xboard_core::services::telegram_suite::service::TelegramSuiteService;
use xboard_core::services::telegram_suite::store;
#[path = "support/settings.rs"]
mod settings;
use settings::mem_settings;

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

impl telegram::BotApi for Arc<MockTransport> {
    fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        assert_eq!(method, "deleteMessage");
        let chat_id = params["chat_id"].as_i64().unwrap_or(0);
        let message_id = params["message_id"].as_i64().unwrap_or(0);
        self.calls.lock().unwrap().push((chat_id, message_id));
        if self.fail_ids.contains(&message_id) {
            return Err(xboard_core::error::AppError::validation(
                "Bad Request: message to delete not found",
            ));
        }
        Ok(json!({"ok":true,"result":true}))
    }
}

fn suite_bot(transport: Arc<MockTransport>) -> SuiteBot {
    let settings = mem_settings(&[("telegram_bot_token", "test-token")]);
    SuiteBot::new(Arc::new(Mock(transport)), settings)
}

#[test]
fn notification_amounts_keep_cents_at_integer_limits() {
    use xboard_core::services::telegram_suite::templates::fmt_money;
    assert_eq!(fmt_money(i64::MIN), "-92233720368547758.08");
    assert_eq!(fmt_money(i64::MAX), "92233720368547758.07");
    assert_eq!(fmt_money(-1), "-0.01");
    assert_eq!(fmt_money(0), "0.00");
}

#[tokio::test]
async fn pg_payment_notifications_keep_principal_fee_and_topup_separate() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_tg_payment_labels").await else {
        return Ok(());
    };
    let user: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email,password,token,uuid,telegram_id,is_admin)
         VALUES ('test@example.org','h','test',gen_random_uuid(),12345,true) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let order: i64 = sqlx::query_scalar(
        r#"INSERT INTO v2_order (user_id,plan_id,"type",period,trade_no,total_amount,handling_amount,status)
           VALUES ($1,0,5,'topup','T-NOTICE',1000,55,3) RETURNING id"#,
    ).bind(user).fetch_one(&pool).await?;
    for (payment, opened, count) in [
        ("false", "false", 0),
        ("true", "false", 1),
        ("true", "true", 2),
    ] {
        let settings = mem_settings(&[
            ("telegram_suite_payment_notify", payment),
            ("telegram_suite_order_notify", opened),
        ]);
        let svc = TelegramSuiteService::new(
            pool.clone(),
            Arc::new(settings),
            Arc::new(Mock(())),
            None,
            None,
        );
        svc.hook_payment_opened("T-NOTICE").await;
        let (rows, total) = store::delivery_list(&pool, None, None, 10, 0).await?;
        assert_eq!(total, count);
        for row in rows {
            let raw = store::kv_get(&pool, &format!("delivery:payload:{}", row.id))
                .await?
                .unwrap();
            let payload: Value = serde_json::from_str(&raw)?;
            let text = payload["text"].as_str().unwrap();
            assert!(
                text.contains("余额充值") && !text.contains("未知套餐"),
                "{text}"
            );
            assert!(text.contains("10.00 元"));
            if row.dedupe_key == format!("payment:success:{order}:12345") {
                assert!(
                    text.contains("成功收款")
                        && text.contains("0.55 元")
                        && text.contains("10.55 元")
                );
            } else {
                assert_eq!(row.dedupe_key, format!("order:opened:{order}:12345"));
                assert!(text.contains("充值已到账") && !text.contains("10.55 元"));
            }
        }
    }
    assert_eq!(store::order_type_label(4), "流量重置");
    assert_eq!(store::order_type_label(999), "未知");
    Ok(())
}

#[tokio::test]
async fn pg_ordinary_order_notifications_preserve_both_templates() -> anyhow::Result<()> {
    use xboard_core::services::telegram_suite::templates::payment_notify;
    let Some(pool) = pg::test_pool("test_tg_plan_labels").await else {
        return Ok(());
    };
    let order: i64 = sqlx::query_scalar(
        r#"WITH buyer AS (INSERT INTO v2_user (email,password,token,uuid,telegram_id,is_admin)
             VALUES ('buyer@example.org','h','buyer',gen_random_uuid(),12345,true) RETURNING id),
           inviter AS (INSERT INTO v2_user (email,password,token,uuid)
             VALUES ('inviter@example.org','h','inviter',gen_random_uuid()) RETURNING id),
           g AS (INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id),
           plan AS (INSERT INTO v2_plan (group_id,transfer_enable,name,prices)
             SELECT id,100,'A & B','{"monthly":1099}'::jsonb FROM g RETURNING id),
           channel AS (INSERT INTO v2_payment (uuid,payment,name,config,enable)
             VALUES ('pay-a-01','EPay','EPay A','{}'::jsonb,true) RETURNING id)
           INSERT INTO v2_order (user_id,invite_user_id,plan_id,payment_id,"type",period,trade_no,total_amount,status)
           SELECT buyer.id,inviter.id,plan.id,channel.id,1,'monthly','T-PLAN',1099,3
           FROM buyer,inviter,plan,channel RETURNING id"#,
    ).fetch_one(&pool).await?;
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(mem_settings(&[
            ("telegram_suite_payment_notify", "true"),
            ("telegram_suite_order_notify", "true"),
        ])),
        Arc::new(Mock(())),
        None,
        None,
    );
    svc.hook_payment_opened("T-PLAN").await;
    svc.hook_payment_opened("T-PLAN").await;
    let (rows, total) = store::delivery_list(&pool, None, None, 10, 0).await?;
    assert_eq!(total, 2);
    for (key, heading, channel, inviter) in [
        (
            "payment:success",
            "成功收款",
            "EPay A",
            Some("inviter@example.org"),
        ),
        ("order:opened", "订单已开通", "—", None),
    ] {
        let row = rows
            .iter()
            .find(|r| r.dedupe_key == format!("{key}:{order}:12345"))
            .unwrap();
        let raw = store::kv_get(&pool, &format!("delivery:payload:{}", row.id))
            .await?
            .unwrap();
        let payload: Value = serde_json::from_str(&raw)?;
        assert_eq!(
            payload["text"],
            payment_notify(
                heading,
                order,
                "T-PLAN",
                "buyer@example.org",
                "新购",
                "A & B",
                1099,
                channel,
                inviter
            )
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_delivery_reclaim_preserves_new_claims_and_skips_old_batch_tail() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_delivery_reclaim").await else {
        return Ok(());
    };
    struct Reclaim(PgPool, Mutex<Vec<i64>>);
    impl telegram::BotApi for Arc<Reclaim> {
        fn call(&self, method: &str, params: Value) -> AppResult<Value> {
            assert_eq!(method, "sendMessage");
            let id = params["chat_id"].as_i64().unwrap();
            self.1.lock().unwrap().push(id);
            if id == 11 {
                // Simulate another worker reclaiming this slow send and its queued tail.
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        sqlx::query("UPDATE v2_plugin_telegram_suite_delivery SET updated_at=0")
                            .execute(&self.0)
                            .await?;
                        let claimed = store::delivery_claim_batch(&self.0, 2).await?;
                        assert_eq!(claimed.len(), 2);
                        assert!(claimed.iter().all(|row| row.attempts == 2));
                        Ok::<_, xboard_core::error::AppError>(())
                    })
                })?;
            }
            Ok(json!({"ok":true,"result":{"message_id":id}}))
        }
    }
    let transport = Arc::new(Reclaim(pool.clone(), Mutex::new(Vec::new())));
    let settings = mem_settings(&[("telegram_bot_token", "test-token")]);
    let bot = SuiteBot::new(Arc::new(Mock(transport.clone())), settings.clone());
    let mut keys = Vec::new();
    for chat in [11, 12] {
        let key = format!("payment:{chat}");
        let id = delivery::queue_telegram_text(&pool, chat, "paid", &key, None)
            .await?
            .unwrap();
        assert!(
            delivery::queue_telegram_text(&pool, chat, "paid", &key, None)
                .await?
                .is_none()
        );
        keys.push(format!("delivery:payload:{id}"));
    }
    delivery::drain_batch(&pool, &bot, None, "test", 2).await?;
    for key in &keys {
        assert!(store::kv_get(&pool, key).await?.is_some(), "lost {key}");
    }
    assert_eq!(*transport.1.lock().unwrap(), [11]);
    sqlx::query("UPDATE v2_plugin_telegram_suite_delivery SET updated_at=0")
        .execute(&pool)
        .await?;
    let bot = SuiteBot::new(Arc::new(Mock(())), settings);
    assert_eq!(
        delivery::drain_batch(&pool, &bot, None, "test", 2).await?,
        (2, 0, 0)
    );
    for key in &keys {
        assert!(store::kv_get(&pool, key).await?.is_none());
    }
    assert_eq!(
        store::delivery_list(&pool, Some("sent"), None, 10, 0)
            .await?
            .1,
        2
    );
    assert_eq!(store::cleanup_count(&pool).await?, 0);
    Ok(())
}

#[tokio::test]
async fn pg_delivery_failed_mark_keeps_payload_and_retry_budget() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_delivery_retry").await else {
        return Ok(());
    };
    let bot = suite_bot(Arc::new(MockTransport::new(vec![])));
    let id = delivery::queue_email(&pool, "user@example.org", "test", "body", "mail:1")
        .await?
        .unwrap();
    let key = format!("delivery:payload:{id}");
    for _ in 0..2 {
        assert_eq!(
            delivery::drain_batch(&pool, &bot, None, "test", 1).await?,
            (0, 0, 1)
        );
        assert!(store::kv_get(&pool, &key).await?.is_some());
    }
    sqlx::raw_sql(
        "CREATE FUNCTION reject_mark() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'simulated storage failure'; END $$;
        CREATE TRIGGER test_failure BEFORE UPDATE ON v2_plugin_telegram_suite_delivery
        FOR EACH ROW WHEN (NEW.status='failed') EXECUTE FUNCTION reject_mark()",
    )
    .execute(&pool)
    .await?;
    delivery::drain_batch(&pool, &bot, None, "test", 1).await?;
    assert!(store::kv_get(&pool, &key).await?.is_some());
    sqlx::raw_sql(
        "DROP TRIGGER test_failure ON v2_plugin_telegram_suite_delivery;
        UPDATE v2_plugin_telegram_suite_delivery SET updated_at=0",
    )
    .execute(&pool)
    .await?;
    assert!(store::delivery_claim_batch(&pool, 1).await?.is_empty());
    let (rows, count) = store::delivery_list(&pool, Some("failed"), None, 1, 0).await?;
    assert_eq!(count, 1);
    assert_eq!(rows[0].attempts, 3);
    assert!(store::kv_get(&pool, &key).await?.is_none());
    Ok(())
}

fn suite_service(pool: PgPool, transport: Arc<MockTransport>) -> TelegramSuiteService {
    let settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_chat_cleanup_enabled", "true"),
        ("telegram_suite_chat_cleanup_delay_seconds", "300"),
    ]);
    TelegramSuiteService::new(
        pool,
        Arc::new(settings),
        Arc::new(Mock(transport)),
        None,
        None,
    )
}

/// Store roundtrip + runner over the real table: due rows deleted,
/// not-yet-due rows kept, a failing row retried then dropped, and the
/// Bot API is never called for over-48h rows.
#[tokio::test]
async fn pg_chat_cleanup_runner_end_to_end() {
    let Some(pool) = pg::test_pool("test_tg_chat_cleanup_1").await else {
        return;
    };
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
}

/// A failing delete (group without permission) is retried and dropped
/// after 3 attempts; the rest of the batch is unaffected.
#[tokio::test]
async fn pg_chat_cleanup_failing_group_row_retried_then_dropped() {
    let Some(pool) = pg::test_pool("test_tg_chat_cleanup_2").await else {
        return;
    };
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
}

/// Service entry point: on + 300s deletes due rows; off forgets them without contacting Telegram.
#[tokio::test]
async fn pg_chat_cleanup_service_gate() {
    let Some(pool) = pg::test_pool("test_tg_chat_cleanup_3").await else {
        return;
    };
    let now = store::now_unix();
    store::cleanup_register(&pool, 111, 40, now - 400, now - 100)
        .await
        .unwrap();

    // Disabling clears pending work without sending message deletions.
    let off_settings = mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_chat_cleanup_enabled", "false"),
        ("telegram_suite_chat_cleanup_delay_seconds", "300"),
    ]);
    let off_transport = Arc::new(MockTransport::new(vec![]));
    let off_svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(off_settings),
        Arc::new(Mock(off_transport.clone())),
        None,
        None,
    );
    let s = run_chat_cleanup(&off_svc).await.unwrap();
    assert_eq!(
        s,
        ChatCleanupSummary {
            dropped_stale: 1,
            ..Default::default()
        }
    );
    assert!(off_transport.calls.lock().unwrap().is_empty());
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 0);

    // Only a new due row may trigger a deletion after re-enabling.
    store::cleanup_register(&pool, 111, 41, now - 400, now - 100)
        .await
        .unwrap();
    let transport = Arc::new(MockTransport::new(vec![]));
    let svc = suite_service(pool.clone(), Arc::clone(&transport));
    let s = run_chat_cleanup(&svc).await.unwrap();
    assert_eq!(s.deleted, 1);
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 0);
    assert_eq!(transport.calls.lock().unwrap().clone(), vec![(111, 41)]);
    pool.close().await;
    assert!(
        run_chat_cleanup(&off_svc).await.is_err(),
        "database errors must surface"
    );
}

#[tokio::test]
async fn pg_chat_cleanup_claim_order_and_recovery() {
    let Some(pool) = pg::test_pool("test_tg_claim").await else {
        return;
    };
    let now = store::now_unix();
    for (mid, delta) in [(3, 0), (1, 20), (2, 20)] {
        store::cleanup_register(&pool, 111, mid, now - 400, now - delta)
            .await
            .unwrap();
    }
    let rows = store::cleanup_claim_due(&pool, now, 3).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.message_id).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(
        store::cleanup_claim_due(&pool, now + 600, 3)
            .await
            .unwrap()
            .is_empty()
    );
    let (left, right) = tokio::join!(
        store::cleanup_claim_due(&pool, now + 601, 2),
        store::cleanup_claim_due(&pool, now + 601, 2)
    );
    let mut ids: Vec<_> = left
        .unwrap()
        .into_iter()
        .chain(right.unwrap())
        .map(|r| r.message_id)
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2, 3]);
}

#[tokio::test]
async fn pg_chat_cleanup_reports_storage_failure_and_finishes_batch() {
    let Some(pool) = pg::test_pool("test_tg_retry").await else {
        return;
    };
    let now = store::now_unix();
    for mid in [1, 2] {
        store::cleanup_register(&pool, 111, mid, now - 400, now - 100)
            .await
            .unwrap();
    }
    sqlx::raw_sql("UPDATE v2_plugin_telegram_suite_chat_cleanup SET attempts=2 WHERE message_id=1;
        CREATE FUNCTION reject_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'test delete failure'; END $$;
        CREATE TRIGGER test_failure BEFORE DELETE ON v2_plugin_telegram_suite_chat_cleanup FOR EACH ROW WHEN (OLD.message_id=1) EXECUTE FUNCTION reject_delete()")
        .execute(&pool).await.unwrap();
    let transport = Arc::new(MockTransport::new(vec![1]));
    let bot = suite_bot(transport.clone());
    assert!(run_cleanup_with(&pool, &bot, now).await.is_err());
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 1);
    assert!(
        store::cleanup_claim_due(&pool, now, 1)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("DROP TRIGGER test_failure ON v2_plugin_telegram_suite_chat_cleanup")
        .execute(&pool)
        .await
        .unwrap();
    run_cleanup_with(&pool, &bot, now + 601).await.unwrap();
    assert_eq!(store::cleanup_count(&pool).await.unwrap(), 0);
    assert_eq!(*transport.calls.lock().unwrap(), [(111, 1), (111, 2)]);
}
