//! Checkout and reporting with migrated PostgreSQL and a local Bot API double.
#[path = "support/pg.rs"]
mod pg;
#[path = "support/settings.rs"]
mod settings;
#[path = "support/telegram.rs"]
mod telegram;

use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use xboard_core::error::AppResult;
use xboard_core::models::{Order, User};
use xboard_core::payments::PaymentGatewayRegistry;
use xboard_core::services::guest::GuestService;
use xboard_core::services::order::OrderService;
use xboard_core::services::payment::PaymentService;
use xboard_core::services::risk::{burn_arm_after_success, burn_rotate_if_expired, sha256_hex};
use xboard_core::services::telegram_suite::{
    admin::execute_confirmed, self_service::handle_self_callback, service::TelegramSuiteService,
};

struct Capture(Arc<Mutex<Vec<Value>>>);
impl telegram::BotApi for Capture {
    fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        if method == "sendMessage" {
            self.0.lock().unwrap().push(params);
        }
        Ok(json!({"ok":true,"result":{"message_id":1}}))
    }
}

async fn tap(svc: &TelegramSuiteService, user: &User, data: &str) {
    handle_self_callback(svc, 111, 111, true, Some(user), "test", data)
        .await
        .unwrap();
}

async fn admin_reset_fixture(
    pool: &sqlx::PgPool,
) -> anyhow::Result<(TelegramSuiteService, User, User)> {
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings::mem_settings(&[(
            "telegram_bot_token",
            "test-token",
        )])),
        Arc::new(telegram::Mock(Capture(Arc::default()))),
        None,
        None,
    );
    let admin: User = sqlx::query_as(
        "INSERT INTO v2_user (email,password,token,uuid,telegram_id,is_admin)
         VALUES ('admin@example.org','h',repeat('b',32),gen_random_uuid(),111,true) RETURNING *",
    )
    .fetch_one(pool)
    .await?;
    let user: User = sqlx::query_as(
        "INSERT INTO v2_user (email,password,token,uuid)
         VALUES ('subscriber@example.org','h',repeat('a',32),gen_random_uuid()) RETURNING *",
    )
    .fetch_one(pool)
    .await?;
    svc.grant_unlock(111).await?;
    burn_arm_after_success(
        pool,
        user.id,
        &sha256_hex(&user.token),
        60,
        chrono::Utc::now(),
    )
    .await?;
    sqlx::query("INSERT INTO v2_subscribe_abuse (user_id) VALUES ($1)")
        .bind(user.id)
        .execute(pool)
        .await?;
    Ok((svc, admin, user))
}

#[tokio::test]
async fn pg_admin_reset_publishes_token_after_risk_cleanup() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_tg_reset_order").await else {
        return Ok(());
    };
    let (svc, admin, user) = admin_reset_fixture(&pool).await?;

    // Pause cleanup with a row lock and inspect committed state through another connection.
    let mut tx = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("SELECT user_id FROM v2_subscription_risk_burns WHERE user_id=$1 FOR UPDATE")
        .bind(user.id)
        .fetch_one(&mut *tx)
        .await?;
    let args = json!({"user_id": user.id});
    let reset =
        tokio::spawn(async move { execute_confirmed(&svc, 111, &admin, "reset", &args).await });
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(&pool)
            .await?;
            if blocked {
                return sqlx::query_scalar::<_, String>("SELECT token FROM v2_user WHERE id=$1")
                    .bind(user.id)
                    .fetch_one(&pool)
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    tx.rollback().await?;
    let message = tokio::time::timeout(Duration::from_secs(10), reset).await???;
    assert!(
        observed?? == user.token,
        "token changed before old risk state was cleared"
    );

    assert!(message.contains("节点 UUID 不变"));
    let fresh: User = sqlx::query_as("SELECT * FROM v2_user WHERE id=$1")
        .bind(user.id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(fresh.uuid, user.uuid);
    assert!(fresh.token != user.token);
    let old_risk: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM v2_subscription_risk_burns WHERE user_id=$1)
             OR EXISTS (SELECT 1 FROM v2_subscribe_abuse WHERE user_id=$1)",
    )
    .bind(user.id)
    .fetch_one(&pool)
    .await?;
    assert!(!old_risk);

    let now = chrono::Utc::now();
    let fresh_hash = sha256_hex(&fresh.token);
    assert!(burn_rotate_if_expired(&pool, user.id, &sha256_hex(&user.token), now).await?);
    assert!(!burn_rotate_if_expired(&pool, user.id, &fresh_hash, now).await?);
    burn_arm_after_success(&pool, user.id, &fresh_hash, 60, now).await?;
    burn_arm_after_success(
        &pool,
        user.id,
        &fresh_hash,
        60,
        now + chrono::TimeDelta::seconds(1),
    )
    .await?;
    let burn: (String, i64, i64) = sqlx::query_as(
        "SELECT token_hash,first_success_at,expires_at FROM v2_subscription_risk_burns WHERE user_id=$1",
    )
    .bind(user.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(burn, (fresh_hash, now.timestamp(), now.timestamp() + 60));
    Ok(())
}

#[tokio::test]
async fn pg_admin_reset_rolls_back_when_risk_cleanup_fails() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_tg_reset_rollback").await else {
        return Ok(());
    };
    let (svc, admin, user) = admin_reset_fixture(&pool).await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_abuse_delete() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'test: risk cleanup failed'; END; $$;
         CREATE TRIGGER refuse_abuse_delete BEFORE DELETE ON v2_subscribe_abuse
           FOR EACH ROW EXECUTE FUNCTION refuse_abuse_delete();",
    )
    .execute(&pool)
    .await?;
    let result = execute_confirmed(&svc, 111, &admin, "reset", &json!({"user_id": user.id})).await;
    let current: User = sqlx::query_as("SELECT * FROM v2_user WHERE id=$1")
        .bind(user.id)
        .fetch_one(&pool)
        .await?;
    let old_risk: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM v2_subscription_risk_burns WHERE user_id=$1 AND token_hash=$2)
            AND EXISTS (SELECT 1 FROM v2_subscribe_abuse WHERE user_id=$1)",
    )
    .bind(user.id)
    .bind(sha256_hex(&user.token))
    .fetch_one(&pool)
    .await?;
    assert!(
        result.is_err() && current.token == user.token && current.uuid == user.uuid && old_risk,
        "a failed risk cleanup must leave the original credential and both risk records intact"
    );
    Ok(())
}

#[tokio::test]
async fn pg_self_reset_reports_missing_base_and_keeps_node_uuid() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_tg_reset_url").await else {
        return Ok(());
    };
    let sent = Arc::new(Mutex::new(Vec::new()));
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings::mem_settings(&[(
            "telegram_bot_token",
            "test-token",
        )])),
        Arc::new(telegram::Mock(Capture(sent.clone()))),
        None,
        None,
    );
    for (i, base) in ["", "https://first.example.org/,https://second.example.org"]
        .iter()
        .enumerate()
    {
        svc.settings.set("subscribe_url", json!(base)).await?;
        let user: User = sqlx::query_as(
            "INSERT INTO v2_user (email,password,token,uuid,telegram_id)
             VALUES ($1,'h',repeat('a',32),gen_random_uuid(),111) RETURNING *",
        )
        .bind(format!("reset{i}@example.org"))
        .fetch_one(&pool)
        .await?;
        let nonce = svc
            .create_confirm(111, "self_reset", json!({"user_id":user.id}))
            .await?;
        sent.lock().unwrap().clear();
        let button = format!("ts:self:resetsub:confirm:{nonce}");
        tap(&svc, &user, &button).await;
        let updated: User = sqlx::query_as("SELECT * FROM v2_user WHERE id=$1")
            .bind(user.id)
            .fetch_one(&pool)
            .await?;
        assert_ne!(updated.token, user.token);
        assert_eq!(updated.uuid, user.uuid);
        let text = sent.lock().unwrap()[0]["text"].as_str().unwrap().to_owned();
        assert!(text.contains("订阅链接已重置") && text.contains("旧订阅链接已失效"));
        if base.is_empty() {
            assert!(text.contains("暂时无法生成") && !text.contains(&updated.token));
        } else {
            assert!(text.contains(&format!("https://first.example.org/s/{}", updated.token)));
        }
        tap(&svc, &updated, &button).await;
        let token: String =
            sqlx::query_scalar("UPDATE v2_user SET telegram_id=NULL WHERE id=$1 RETURNING token")
                .bind(user.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(token, updated.token);
    }
    Ok(())
}

#[tokio::test]
async fn pg_self_reset_retries_after_token_write_fails() -> anyhow::Result<()> {
    let Some(pool) = pg::test_pool("test_tg_self_reset_retry").await else {
        return Ok(());
    };
    let sent = Arc::new(Mutex::new(Vec::new()));
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings::mem_settings(&[(
            "telegram_bot_token",
            "test-token",
        )])),
        Arc::new(telegram::Mock(Capture(sent.clone()))),
        None,
        None,
    );
    let user: User = sqlx::query_as(
        "INSERT INTO v2_user (email,password,token,uuid,telegram_id)
         VALUES ('subscriber@example.org','h',repeat('a',32),gen_random_uuid(),111) RETURNING *",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_token_update() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'test: token update failed'; END; $$;
         CREATE TRIGGER refuse_token_update BEFORE UPDATE OF token ON v2_user
           FOR EACH ROW EXECUTE FUNCTION refuse_token_update();",
    )
    .execute(&pool)
    .await?;

    let confirm = || async {
        let nonce = svc
            .create_confirm(111, "self_reset", json!({"user_id":user.id}))
            .await?;
        Ok::<_, xboard_core::error::AppError>(format!("ts:self:resetsub:confirm:{nonce}"))
    };
    let first = confirm().await?;
    let result = handle_self_callback(&svc, 111, 111, true, Some(&user), "test", &first).await;
    assert!(result.is_err());
    assert!(sent.lock().unwrap().is_empty());
    let current: User = sqlx::query_as("SELECT * FROM v2_user WHERE id=$1")
        .bind(user.id)
        .fetch_one(&pool)
        .await?;
    assert!(current.token == user.token && current.uuid == user.uuid);
    let cooldown: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM v2_plugin_telegram_suite_kv WHERE key=$1)",
    )
    .bind(format!("self_reset:{}", user.id))
    .fetch_one(&pool)
    .await?;
    assert!(!cooldown, "a failed update must not consume the cooldown");
    tap(&svc, &user, &first).await;
    assert!(
        sent.lock().unwrap()[0]["text"]
            .as_str()
            .unwrap()
            .contains("确认已过期")
    );
    sent.lock().unwrap().clear();

    sqlx::query("DROP TRIGGER refuse_token_update ON v2_user")
        .execute(&pool)
        .await?;
    let (second, third) = (confirm().await?, confirm().await?);
    tokio::join!(tap(&svc, &user, &second), tap(&svc, &user, &third));
    let updated: User = sqlx::query_as("SELECT * FROM v2_user WHERE id=$1")
        .bind(user.id)
        .fetch_one(&pool)
        .await?;
    assert!(updated.token != user.token && updated.uuid == user.uuid);
    let seconds: i64 = sqlx::query_scalar(
        "SELECT (value::jsonb->>'expires_at')::bigint - updated_at
         FROM v2_plugin_telegram_suite_kv WHERE key=$1",
    )
    .bind(format!("self_reset:{}", user.id))
    .fetch_one(&pool)
    .await?;
    assert_eq!(seconds, 3600);
    let successes: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM v2_plugin_telegram_suite_audit WHERE action='self.reset_token' AND target_user_id=$1",
    )
    .bind(user.id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(successes, 1);
    let replies = sent.lock().unwrap();
    let texts: Vec<_> = replies.iter().filter_map(|v| v["text"].as_str()).collect();
    assert_eq!(texts.len(), 2);
    assert!(texts.iter().any(|text| text.contains("订阅链接已重置")));
    assert!(texts.iter().any(|text| text.contains("操作太频繁")));
    Ok(())
}

#[tokio::test]
async fn pg_admin_reports_use_migrated_columns_and_count_first_purchases_once() -> anyhow::Result<()>
{
    use xboard_core::services::telegram_suite::reports::handle_report_command;

    let Some(pool) = pg::test_pool("test_tg_reports").await else {
        return Ok(());
    };
    sqlx::raw_sql(
        r#"
        INSERT INTO v2_plan (id,name,capacity_limit) VALUES
            (71,'Limited',4),(72,'Unlimited',NULL),(73,'Full',0);
        INSERT INTO v2_user (id,email,password,token,uuid,plan_id,created_at,expired_at) VALUES
            (71,'one@example.org','h','11111111111111111111111111111111',
             '11111111-1111-4111-8111-111111111111',71,NOW()-interval '5 hours',NULL),
            (72,'two@example.org','h','22222222222222222222222222222222',
             '22222222-2222-4222-8222-222222222222',71,NOW()-interval '5 hours',NOW()-interval '1 hour');
        INSERT INTO v2_order (user_id,plan_id,"type",period,trade_no,total_amount,status,paid_at)
        SELECT u.id,71,1,'monthly',o.trade,1000,3,u.created_at+o.delay
        FROM (VALUES (71,'TG_01',interval '1 hour'),(71,'TG-02',interval '1 hour'),
                     (72,'TG-03',interval '3 hours')) AS o(uid,trade,delay)
        JOIN v2_user u ON u.id=o.uid;
        INSERT INTO v2_admin_audit_log (admin_id,action,method,uri,request_data) VALUES
            (71,'matched','POST','/test','{"trade_no":"TG_01"}'),
            (71,'unrelated','POST','/test','{"trade_no":"TGX01"}');
        INSERT INTO v2_user (email,password,token,uuid,plan_id,banned)
        SELECT 'extra'||i||'@example.org','h',repeat(i::text,32),gen_random_uuid(),71,true
        FROM generate_series(3,6) i;
        INSERT INTO v2_job_run_log (queue,job_name,success,error,started_at) VALUES
            ('failed-now','job',false,'Failed: details',NOW()),
            ('succeeded','job',true,NULL,NOW()),
            ('failed-old','job',false,'Old',NOW()-interval '2 days');
        "#,
    )
    .execute(&pool)
    .await?;
    let admin = sqlx::query_as("SELECT * FROM v2_user WHERE id=71")
        .fetch_one(&pool)
        .await?;
    let sent = Arc::new(Mutex::new(Vec::new()));
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings::mem_settings(&[(
            "telegram_bot_token",
            "test-token",
        )])),
        Arc::new(telegram::Mock(Capture(sent.clone()))),
        None,
        None,
    );
    let mut failures = Vec::new();
    for (command, expected, absent) in [
        ("payment TG_01", &["matched"][..], "unrelated"),
        ("failures", &["failed-now", "1 条"], "failed-old"),
        (
            "conversion",
            &["2.0 小时", "two@example.org", "33.3%"],
            "暂无已转化",
        ),
        (
            "plans",
            &[
                "Limited：1 人，用量 25.0%",
                "Unlimited：0 人，用量 不限",
                "Full：0 人，用量 已售罄",
            ],
            "Full：0 人，用量 不限",
        ),
    ] {
        let args: Vec<_> = command.split_whitespace().map(String::from).collect();
        sent.lock().unwrap().clear();
        if let Err(err) = handle_report_command(&svc, 111, &admin, &args).await {
            failures.push(format!("{command} {}", err.log_detail()));
            continue;
        }
        let text = sent.lock().unwrap()[0]["text"].as_str().unwrap().to_owned();
        if expected.iter().any(|part| !text.contains(part))
            || text.contains(absent)
            || (command == "conversion" && text.matches("one@example.org").count() != 1)
        {
            failures.push(format!("{command} {text}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    sqlx::query(
        "INSERT INTO v2_order_clawback (order_id,trade_no,user_id,entitlement_action)
         SELECT id,trade_no,user_id,'snapshot_restored' FROM v2_order",
    )
    .execute(&pool)
    .await?;
    handle_report_command(&svc, 111, &admin, &["conversion".into()]).await?;
    let empty = sent.lock().unwrap().last().unwrap()["text"].to_string();
    assert!(empty.contains("暂无已转化样本") && empty.contains("0.0%"));
    Ok(())
}

#[tokio::test]
async fn free_period_is_visible_but_requires_confirmation_and_must_match_order() {
    let Some(pool) = pg::test_pool("test_tg_free_plan").await else {
        return;
    };
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (name,transfer_enable,prices,show,sell,renew)
         VALUES ('Free',100,$1,true,true,true) RETURNING id",
    )
    .bind(json!({"monthly":0,"month_price":990,"quarter_price":0,
                 "yearly":-1,"year_price":799,"onetime":450}))
    .fetch_one(&pool)
    .await
    .unwrap();
    let user: User = sqlx::query_as(
        "INSERT INTO v2_user (email,password,token,uuid,telegram_id)
         VALUES ('free@example.org','h','0123456789abcdef0123456789abcdef',
                 '11111111-1111-4111-8111-111111111111',111) RETURNING *",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let settings = settings::mem_settings(&[
        ("telegram_bot_token", "test-token"),
        ("telegram_suite_bot_payment_enabled", "true"),
    ]);
    let guest = GuestService::from_pg(pool.clone(), settings.clone());
    let plans = guest.fetch_available_plans().await.unwrap();
    let plan = plans.iter().find(|p| p.id == id).unwrap();
    assert_eq!(
        (
            plan.month_price,
            plan.quarter_price,
            plan.year_price,
            plan.reset_price,
            plan.onetime_price
        ),
        (Some(0), Some(0), None, None, Some(450))
    );
    let payment = PaymentService::from_pg(
        pool.clone(),
        settings.clone(),
        PaymentGatewayRegistry::with_default_client().unwrap(),
    );
    let orders = Arc::new(OrderService::from_pg(
        pool.clone(),
        settings.clone(),
        payment,
    ));
    let sent = Arc::new(Mutex::new(Vec::new()));
    let svc = TelegramSuiteService::new(
        pool.clone(),
        Arc::new(settings),
        Arc::new(telegram::Mock(Capture(sent.clone()))),
        None,
        None,
    )
    .with_orders(orders.clone());
    tap(&svc, &user, &format!("ts:self:renew:plan:{id}")).await;
    let latest = || sent.lock().unwrap().last().unwrap().to_string();
    let buttons = latest();
    for key in ["monthly", "quarterly", "onetime"] {
        assert!(
            buttons.contains(&format!("ts:self:renew:period:{id}:{key}")),
            "{buttons}"
        );
    }
    assert!(!buttons.contains("yearly") && !buttons.contains("reset_traffic"));
    tap(
        &svc,
        &user,
        &format!("ts:self:renew:period:{id}:month_price"),
    )
    .await;
    let pending = orders
        .list_user_orders(user.id, Some(Order::STATUS_PENDING))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    let trade = &pending[0].trade_no;
    assert_eq!(pending[0].total_amount, 0);
    let confirm = format!("ts:self:renew:confirm:{trade}");
    assert!(latest().contains(&confirm), "{}", latest());
    // The original payment button must coexist with explicit confirmation.
    let channel: i64 = sqlx::query_scalar(
        "INSERT INTO v2_payment (uuid,payment,name,enable)
         VALUES ('test-channel','EPay','EPay',true) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    tap(&svc, &user, &format!("ts:self:renew:period:{id}:monthly")).await;
    let pay = format!("ts:self:renew:pay:{trade}:{channel}");
    assert!(latest().contains(&confirm) && latest().contains(&pay));
    let current = || {
        sqlx::query_scalar::<_, Option<i64>>("SELECT plan_id FROM v2_user WHERE id=$1")
            .bind(user.id)
            .fetch_one(&pool)
    };
    assert_eq!(current().await.unwrap(), None);
    tokio::join!(tap(&svc, &user, &confirm), tap(&svc, &user, &pay));
    assert_eq!(current().await.unwrap(), Some(id));
    let first = orders.get_order_detail(user.id, trade).await.unwrap();
    assert_eq!(first.status, Order::STATUS_COMPLETED);
    tap(&svc, &user, &confirm).await;
    assert_eq!(
        orders.list_user_orders(user.id, None).await.unwrap().len(),
        1
    );
    tap(&svc, &user, &format!("ts:self:renew:period:{id}:onetime")).await;
    let pending = orders
        .list_user_orders(user.id, Some(Order::STATUS_PENDING))
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    let paid = &pending[0];
    assert_eq!(paid.total_amount, 450);
    assert!(latest().contains(&format!("ts:self:renew:pay:{}:{channel}", paid.trade_no)));
    assert!(!latest().contains("ts:self:renew:confirm:"));
    tap(
        &svc,
        &user,
        &format!("ts:self:renew:confirm:{}", paid.trade_no),
    )
    .await;
    assert_eq!(
        orders
            .get_order_detail(user.id, &paid.trade_no)
            .await
            .unwrap()
            .status,
        Order::STATUS_PENDING
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM v2_order_payment_attempt")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
}
