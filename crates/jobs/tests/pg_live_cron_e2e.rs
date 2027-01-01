//! Opt-in live PostgreSQL 18 integration test covering the 3 daily cron jobs
//! (`xboard:statistics`, `send:remindMail`, `reset:log`) against a real database
//! and live local ESMTP endpoint.
//!
//! Use only a disposable database. The cron jobs change locks and delete stale data.
//! Set XBOARD_CRON_TEST_SMTP_PORT to seed a fresh database with synthetic
//! fixtures for a local, non-forwarding SMTP sink before bootstrapping.
//! Run explicitly with:
//! `cargo test -p xboard-jobs --test pg_live_cron_e2e -- --ignored --nocapture`

use chrono::{Duration, TimeZone, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use xboard_core::CoreContext;
use xboard_core::config::EnvConfig;
use xboard_core::services::statistical::start_of_day_cst;
use xboard_jobs::JobRunner;

#[tokio::test]
#[ignore = "Requires live PostgreSQL 18 (DATABASE_URL) and local ESMTP server"]
async fn live_pg18_daily_statistics_remind_mail_and_reset_log_crons() {
    let env_cfg = EnvConfig::from_env().expect("EnvConfig::from_env must succeed");
    if let Ok(port) = std::env::var("XBOARD_CRON_TEST_SMTP_PORT") {
        let port: u16 = port.parse().expect("local SMTP sink port");
        assert_ne!(port, 0);
        let seed = PgPool::connect(&env_cfg.database_url).await.unwrap();
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT to_regclass('v2_user') IS NULL")
                .fetch_one(&seed)
                .await
                .unwrap(),
            "fixture mode requires a fresh database"
        );
        xboard_core::db::run_migrations(&seed).await.unwrap();
        sqlx::raw_sql(
            r#"
            INSERT INTO v2_server_group (id, name) VALUES (5, 'cron');
            INSERT INTO v2_plan (group_id, transfer_enable, name, prices)
                VALUES (5, 100, 'cron', '{"monthly":1000}');
            INSERT INTO v2_server_machine (name, token) VALUES ('cron', gen_random_uuid()::text);
            INSERT INTO v2_server ("type", name, host, port, server_port)
                VALUES ('vless','cron','node.example.org','443',443);
            INSERT INTO v2_user (id, email, password, token, uuid, is_admin) VALUES
                (1,'admin@e2e.local','dummy',gen_random_uuid()::text,gen_random_uuid(),TRUE),
                (20,'inviter@e2e.local','dummy',gen_random_uuid()::text,gen_random_uuid(),FALSE);
            SELECT setval('v2_user_id_seq',20);
            INSERT INTO v2_settings (name, value) VALUES
                ('email_host','127.0.0.1'),('email_encryption','none'),
                ('email_from_address','cron@e2e.local'),('app_url','https://example.org');
            "#,
        )
        .execute(&seed)
        .await
        .unwrap();
        sqlx::query("INSERT INTO v2_settings (name, value) VALUES ('email_port', $1)")
            .bind(port.to_string())
            .execute(&seed)
            .await
            .unwrap();
        seed.close().await;
    }
    let ctx = CoreContext::bootstrap(env_cfg)
        .await
        .expect("CoreContext::bootstrap must succeed");
    let db: PgPool = ctx.db.clone();
    let runner = JobRunner::new(ctx);
    let tasks = runner.tasks();

    let now = Utc::now();
    // Daily boundaries are CST days: UTC 2026-12-09 18:00 is CST 2026-12-10
    // 02:00, so "today" starts at UTC 2026-12-09 16:00 (CST 12-10 00:00).
    let boundary = Utc
        .with_ymd_and_hms(2026, 12, 9, 18, 0, 0)
        .single()
        .unwrap();
    assert_eq!(
        start_of_day_cst(boundary),
        Utc.with_ymd_and_hms(2026, 12, 9, 16, 0, 0)
            .single()
            .unwrap(),
        "CST day boundary must be 00:00 Beijing, not 00:00 UTC"
    );
    let today_start = start_of_day_cst(now);
    let yesterday_start = today_start - Duration::days(1);
    let yesterday_mid = yesterday_start + Duration::hours(12);

    // Clear stale slot/job locks for clean deterministic execution
    sqlx::query("DELETE FROM v2_distributed_lock WHERE lock_key LIKE 'lock:job:%'")
        .execute(&db)
        .await
        .unwrap();

    // Pick existing active plan & server & machine ids from PG 18
    let plan_id: i64 = sqlx::query_scalar("SELECT id FROM v2_plan ORDER BY id ASC LIMIT 1")
        .fetch_one(&db)
        .await
        .expect("at least one plan must exist");
    let server_id: i64 = sqlx::query_scalar("SELECT id FROM v2_server ORDER BY id ASC LIMIT 1")
        .fetch_one(&db)
        .await
        .expect("at least one server must exist");

    // -------------------------------------------------------------------------
    // 1. Seed synthetic boundary users, orders, commission logs, traffic, old logs & expired gift card
    // -------------------------------------------------------------------------
    let suffix = Uuid::new_v4().simple().to_string();
    let exp_email = format!("cron-exp-{suffix}@e2e.local");
    let traf_email = format!("cron-traf-{suffix}@e2e.local");
    let trade_no_paid = format!("CRON_PAID_{}", &suffix[..12]);
    let trade_no_unpaid = format!("CRON_PEND_{}", &suffix[..12]);

    // Expiring user (created yesterday with invite_user_id=20, expires in +12h, remind_expire=true)
    let exp_uid: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_user (
            email, password, token, uuid, plan_id, group_id,
            invite_user_id, transfer_enable, u, d,
            expired_at, remind_expire, remind_traffic, banned,
            created_at, updated_at
        )
        VALUES (
            $1, 'dummy-hash', $2, $3, $4, 5,
            20, 10000000, 100, 200,
            $5, TRUE, FALSE, FALSE,
            $6, $6
        )
        RETURNING id
        "#,
    )
    .bind(&exp_email)
    .bind(&suffix)
    .bind(Uuid::new_v4())
    .bind(plan_id)
    .bind(now + Duration::hours(12))
    .bind(yesterday_mid)
    .fetch_one(&db)
    .await
    .unwrap();

    // 85%-traffic user (created yesterday, u=8500 / transfer_enable=10000, remind_traffic=true)
    let traf_suffix = Uuid::new_v4().simple().to_string();
    let traf_uid: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_user (
            email, password, token, uuid, plan_id, group_id,
            transfer_enable, u, d,
            expired_at, remind_expire, remind_traffic, banned,
            created_at, updated_at
        )
        VALUES (
            $1, 'dummy-hash', $2, $3, $4, 5,
            10000, 8500, 0,
            $5, FALSE, TRUE, FALSE,
            $6, $6
        )
        RETURNING id
        "#,
    )
    .bind(&traf_email)
    .bind(&traf_suffix)
    .bind(Uuid::new_v4())
    .bind(plan_id)
    .bind(now + Duration::days(30))
    .bind(yesterday_mid)
    .fetch_one(&db)
    .await
    .unwrap();

    // Seed yesterday orders (1 paid=2500, 1 pending=1500) + commission_log (500) + v2_stat_server (u=3000, d=7000)
    sqlx::query(
        r#"
        INSERT INTO v2_order (user_id, plan_id, period, trade_no, total_amount, type, status, commission_status, paid_at, created_at, updated_at)
        VALUES
            ($1, $3, 'month_price', $4, 2500, 1, 3, 2, $6, $6, $6),
            ($2, $3, 'month_price', $5, 1500, 1, 0, 0, NULL, $6, $6)
        "#,
    )
    .bind(exp_uid)
    .bind(traf_uid)
    .bind(plan_id)
    .bind(&trade_no_paid)
    .bind(&trade_no_unpaid)
    .bind(yesterday_mid)
    .execute(&db)
    .await
    .unwrap();

    let comm_log_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_commission_log (invite_user_id, user_id, trade_no, order_amount, get_amount, created_at, updated_at)
        VALUES (20, $1, $2, 2500, 500, $3, $3)
        RETURNING id
        "#,
    )
    .bind(exp_uid)
    .bind(&trade_no_paid)
    .bind(yesterday_mid)
    .fetch_one(&db)
    .await
    .unwrap();

    sqlx::query(
        r#"
        INSERT INTO v2_stat_server (server_id, server_type, u, d, record_type, record_at, created_at, updated_at)
        VALUES ($1, 'vless', 3000, 7000, 'd', $2, $2, $2)
        ON CONFLICT (server_id, server_type, record_type, record_at)
        DO UPDATE SET u = v2_stat_server.u + 3000, d = v2_stat_server.d + 7000
        "#,
    )
    .bind(server_id)
    .bind(yesterday_start)
    .execute(&db)
    .await
    .unwrap();

    // -------------------------------------------------------------------------
    // 2. Execute `xboard:statistics` (`run_daily_statistics`) twice (insert + idempotent upsert)
    // -------------------------------------------------------------------------
    let stat_res1 = tasks
        .run_daily_statistics(now)
        .await
        .expect("run_daily_statistics #1 must succeed");
    assert_eq!(stat_res1, Some(true));

    let stat_res2 = tasks
        .run_daily_statistics(now)
        .await
        .expect("run_daily_statistics #2 (idempotent upsert) must succeed");
    assert_eq!(stat_res2, Some(true));

    let (
        order_cnt,
        order_tot,
        paid_cnt,
        paid_tot,
        comm_cnt,
        comm_tot,
        reg_cnt,
        inv_cnt,
        transfer_tot,
    ): (i32, i64, i32, i64, i32, i64, i32, i32, i64) = sqlx::query_as(
        r#"
        SELECT order_count, order_total, paid_count, paid_total,
               commission_count, commission_total, register_count, invite_count, transfer_used_total
        FROM v2_stat
        WHERE record_type = 'd' AND record_at = $1
        "#,
    )
    .bind(yesterday_start)
    .fetch_one(&db)
    .await
    .expect("v2_stat yesterday row must exist");

    assert!(order_cnt >= 2, "expected order_count >= 2, got {order_cnt}");
    assert!(
        order_tot >= 4000,
        "expected order_total >= 4000, got {order_tot}"
    );
    assert!(paid_cnt >= 1, "expected paid_count >= 1, got {paid_cnt}");
    assert!(
        paid_tot >= 2500,
        "expected paid_total >= 2500, got {paid_tot}"
    );
    assert!(
        comm_cnt >= 1,
        "expected commission_count >= 1, got {comm_cnt}"
    );
    assert!(
        comm_tot >= 500,
        "expected commission_total >= 500, got {comm_tot}"
    );
    assert!(reg_cnt >= 2, "expected register_count >= 2, got {reg_cnt}");
    assert!(inv_cnt >= 1, "expected invite_count >= 1, got {inv_cnt}");
    assert!(
        transfer_tot >= 10000,
        "expected transfer_used_total >= 10000, got {transfer_tot}"
    );
    println!(
        "[PASS] xboard:statistics PG 18 upsert verified: orders={order_cnt}/{order_tot}, paid={paid_cnt}/{paid_tot}, comm={comm_cnt}/{comm_tot}, reg={reg_cnt}/inv={inv_cnt}, traffic={transfer_tot}"
    );

    // -------------------------------------------------------------------------
    // 3. Execute `send:remindMail` (`run_send_remind`) twice -> real ESMTP delivery + 24h dedup
    // -------------------------------------------------------------------------
    let remind1 = tasks
        .run_send_remind(now)
        .await
        .expect("run_send_remind #1 must succeed")
        .expect("must acquire lock");
    assert!(
        remind1.expire_emails_sent >= 1,
        "expected expire_emails_sent >= 1, got {}",
        remind1.expire_emails_sent
    );
    assert!(
        remind1.traffic_emails_sent >= 1,
        "expected traffic_emails_sent >= 1, got {}",
        remind1.traffic_emails_sent
    );

    let mail_log_hits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM v2_mail_log WHERE email IN ($1, $2) AND error IS NULL",
    )
    .bind(&exp_email)
    .bind(&traf_email)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        mail_log_hits, 2,
        "both reminder emails must succeed via live ESMTP and record clean v2_mail_log rows"
    );

    // Running immediately a second time MUST send 0 emails thanks to v2_ephemeral_kv 24h dedup
    let remind2 = tasks
        .run_send_remind(now)
        .await
        .expect("run_send_remind #2 must succeed")
        .expect("must acquire lock");
    assert_eq!(
        remind2.expire_emails_sent, 0,
        "expire reminder must dedup within 24h"
    );
    assert_eq!(
        remind2.traffic_emails_sent, 0,
        "traffic reminder must dedup within 24h"
    );
    println!(
        "[PASS] send:remindMail PG 18 + live ESMTP verified: run1(exp={}, traf={}), run2(exp=0, traf=0), mail_logs={mail_log_hits}",
        remind1.expire_emails_sent, remind1.traffic_emails_sent
    );

    // -------------------------------------------------------------------------
    // 4. Seed stale & fresh rows across all 6 `reset:log` targets and verify exact cleanup
    // -------------------------------------------------------------------------
    let old_70d = now - Duration::days(70);
    let old_100d = now - Duration::days(100);
    let old_load = now - Duration::hours(25);
    let fresh_load = now - Duration::hours(23);
    let fresh_5d = now - Duration::days(5);

    // 4a. v2_stat_user (>60d stale vs 5d fresh)
    sqlx::query(
        "INSERT INTO v2_stat_user (user_id, server_rate_bps, u, d, record_type, record_at) VALUES ($1, 10000, 100, 200, 'd', $2), ($1, 10000, 300, 400, 'd', $3)",
    )
    .bind(exp_uid)
    .bind(old_70d)
    .bind(fresh_5d)
    .execute(&db)
    .await
    .unwrap();

    // 4b. v2_stat_server (>60d stale)
    sqlx::query(
        "INSERT INTO v2_stat_server (server_id, server_type, u, d, record_type, record_at) VALUES ($1, 'vless', 111, 222, 'd', $2)",
    )
    .bind(server_id)
    .bind(old_70d)
    .execute(&db)
    .await
    .unwrap();

    // 4c. v2_admin_audit_log (>90d stale vs fresh)
    let audit_tag = format!("cron_reset_audit_{}", &suffix[..8]);
    sqlx::query(
        "INSERT INTO v2_admin_audit_log (admin_id, action, method, uri, created_at) VALUES (1, $1, 'POST', '/test/old', $2), (1, $1, 'POST', '/test/fresh', $3)",
    )
    .bind(&audit_tag)
    .bind(old_100d)
    .bind(fresh_5d)
    .execute(&db)
    .await
    .unwrap();

    // 4d. v2_mail_log (>90d stale)
    let old_mail_addr = format!("old-mail-{suffix}@e2e.local");
    sqlx::query(
        "INSERT INTO v2_mail_log (email, subject, template_name, created_at) VALUES ($1, 'Old', 'notify', $2)",
    )
    .bind(&old_mail_addr)
    .bind(old_100d)
    .execute(&db)
    .await
    .unwrap();

    // 4e. v2_server_machine_load_history (24h retention)
    let machine_id_opt: Option<i64> =
        sqlx::query_scalar("SELECT id FROM v2_server_machine ORDER BY id ASC LIMIT 1")
            .fetch_optional(&db)
            .await
            .unwrap();
    if let Some(mid) = machine_id_opt {
        sqlx::query(
            "INSERT INTO v2_server_machine_load_history (machine_id, cpu_bps, mem_total, mem_used, disk_total, disk_used, recorded_at) VALUES ($1, 1500, 1000, 500, 2000, 1000, $2), ($1, 1600, 1000, 500, 2000, 1000, $3)",
        )
        .bind(mid)
        .bind(old_load)
        .bind(fresh_load)
        .execute(&db)
        .await
        .unwrap();
    }

    // 4f. Expired unused v2_gift_card_code (status=0, expires_at < NOW())
    let tpl_id: i64 = sqlx::query_scalar(
        r#"
        INSERT INTO v2_gift_card_template (name, "type", status, rewards, admin_id)
        VALUES ($1, 1, TRUE, '{"balance": 100}'::jsonb, 1)
        RETURNING id
        "#,
    )
    .bind(format!("CronExpireTpl-{}", &suffix[..8]))
    .fetch_one(&db)
    .await
    .unwrap();
    let expired_gc_code = format!("EXP{}", suffix[..12].to_ascii_uppercase());
    let fresh_gc_code = format!("OK{}", suffix[..12].to_ascii_uppercase());
    sqlx::query(
        "INSERT INTO v2_gift_card_code (template_id, code, status, expires_at) VALUES ($1, $2, 0, $3), ($1, $4, 0, $5)",
    )
    .bind(tpl_id)
    .bind(&expired_gc_code)
    .bind(now - Duration::hours(2))
    .bind(&fresh_gc_code)
    .bind(now + Duration::days(7))
    .execute(&db)
    .await
    .unwrap();

    let cleanup = tasks
        .run_reset_log(now)
        .await
        .expect("run_reset_log must succeed")
        .expect("must acquire lock");

    assert!(
        cleanup.stat_user_deleted >= 1,
        "stale v2_stat_user must be deleted"
    );
    assert!(
        cleanup.stat_server_deleted >= 1,
        "stale v2_stat_server must be deleted"
    );
    assert!(
        cleanup.audit_log_deleted >= 1,
        "stale v2_admin_audit_log must be deleted"
    );
    // Mail logs are NEVER auto-deleted (original behavior): the stale
    // 100-day-old mail log must survive `reset:log` and be cleaned up
    // manually from the mail-log page instead.
    let stale_mail_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_mail_log WHERE email = $1")
            .bind(&old_mail_addr)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        stale_mail_left, 1,
        "stale v2_mail_log must survive reset:log (never auto-deleted)"
    );
    if let Some(mid) = machine_id_opt {
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_server_machine_load_history WHERE machine_id = $1 AND recorded_at = $2")
            .bind(mid).bind(fresh_load).fetch_one(&db).await.unwrap();
        assert_eq!(kept, 1, "23-hour-old load must survive");
        let removed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_server_machine_load_history WHERE machine_id = $1 AND recorded_at = $2")
            .bind(mid).bind(old_load).fetch_one(&db).await.unwrap();
        assert_eq!(removed, 0, "25-hour-old load must be removed");
        assert!(
            cleanup.machine_load_deleted >= 1,
            "stale v2_server_machine_load_history must be deleted"
        );
    }
    assert!(
        cleanup.expired_gift_cards_marked >= 1,
        "expired gift card code must be marked status=2"
    );

    // Verify fresh rows survived and expired gift card code became status=2 while fresh stayed status=0
    let fresh_stat_user_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_stat_user WHERE user_id = $1")
            .bind(exp_uid)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        fresh_stat_user_left, 1,
        "only fresh v2_stat_user row should remain"
    );

    let fresh_audit_left: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_admin_audit_log WHERE action = $1")
            .bind(&audit_tag)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        fresh_audit_left, 1,
        "only fresh audit log row should remain"
    );

    let exp_gc_status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_gift_card_code WHERE code = $1")
            .bind(&expired_gc_code)
            .fetch_one(&db)
            .await
            .unwrap();
    let fresh_gc_status: i16 =
        sqlx::query_scalar("SELECT status FROM v2_gift_card_code WHERE code = $1")
            .bind(&fresh_gc_code)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(exp_gc_status, 2, "expired gift card code must be status=2");
    assert_eq!(
        fresh_gc_status, 0,
        "unexpired gift card code must remain status=0"
    );

    println!(
        "[PASS] reset:log PG 18 cleanup verified: stat_user={}, stat_server={}, audit={}, machine_load={}, expired_gc={}",
        cleanup.stat_user_deleted,
        cleanup.stat_server_deleted,
        cleanup.audit_log_deleted,
        cleanup.machine_load_deleted,
        cleanup.expired_gift_cards_marked
    );

    // -------------------------------------------------------------------------
    // 5. Clean up all synthetic test rows so PG 18 stays tidy
    // -------------------------------------------------------------------------
    if let Some(mid) = machine_id_opt {
        sqlx::query(
            "DELETE FROM v2_server_machine_load_history WHERE machine_id = $1 AND recorded_at = $2",
        )
        .bind(mid)
        .bind(fresh_load)
        .execute(&db)
        .await
        .unwrap();
    }
    sqlx::query("DELETE FROM v2_stat_user WHERE user_id = $1")
        .bind(exp_uid)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_gift_card_code WHERE template_id = $1")
        .bind(tpl_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_gift_card_template WHERE id = $1")
        .bind(tpl_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_admin_audit_log WHERE action = $1")
        .bind(&audit_tag)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_mail_log WHERE email IN ($1, $2, $3)")
        .bind(&exp_email)
        .bind(&traf_email)
        .bind(&old_mail_addr)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_commission_log WHERE id = $1")
        .bind(comm_log_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_order WHERE trade_no IN ($1, $2)")
        .bind(&trade_no_paid)
        .bind(&trade_no_unpaid)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_stat_server WHERE server_id = $1 AND record_at = $2")
        .bind(server_id)
        .bind(yesterday_start)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_stat WHERE record_type = 'd' AND record_at = $1")
        .bind(yesterday_start)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("DELETE FROM v2_user WHERE id IN ($1, $2)")
        .bind(exp_uid)
        .bind(traf_uid)
        .execute(&db)
        .await
        .unwrap();
}
