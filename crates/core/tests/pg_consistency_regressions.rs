use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{Datelike, TimeZone, Utc};
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPoolOptions;
use sqlx::types::Json;
use tokio::sync::mpsc;
use xboard_core::models::{Plan, Server, User};
use xboard_core::ops_cli::{
    LegacyAccessTokenRecord, LegacyAdminAuditLogRecord, LegacyCommissionLogRecord,
    LegacyCouponRecord, LegacyGiftCardCodeRecord, LegacyGiftCardTemplateRecord,
    LegacyGiftCardUsageRecord, LegacyInviteCodeRecord, LegacyKnowledgeRecord,
    LegacyMachineLoadRecord, LegacyMailLogRecord, LegacyMailTemplateRecord, LegacyMigrationBundle,
    LegacyNoticeRecord, LegacyOrderRecord, LegacyPaymentRecord, LegacyPlanRecord,
    LegacyServerGroupRecord, LegacyServerMachineRecord, LegacyServerRecord,
    LegacyServerRouteRecord, LegacySettingMeta, LegacyStatRecord, LegacyStatServerRecord,
    LegacyStatUserRecord, LegacySubscribeTemplateRecord, LegacyTicketMessageRecord,
    LegacyTicketRecord, LegacyTrafficResetLogRecord, LegacyUserRecord, ORPHAN_PLAN_SENTINEL_ID,
    OpsCliStore, PgRedisOpsCliStore, load_v2_bundle_dir,
};
use xboard_core::redis_pool::RuntimeRedisCache;
use xboard_core::services::admin_ops::{AdminOpsStore, PgRedisAdminOpsStore};
use xboard_core::services::device::{DeviceStateService, InMemoryDeviceStore};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::server::{
    PgRedisServerNodeStore, ServerNodeService, ServerNodeStore, UserTrafficDelta,
};
use xboard_core::settings::SettingService;

const M1_INIT: &str = include_str!("../../../migrations/20261201000001_init_schema.sql");
const M2_CONSTRAINTS: &str =
    include_str!("../../../migrations/20261201000002_security_and_constraints.sql");
const M3_PG_RUNTIME: &str =
    include_str!("../../../migrations/20261201000003_postgres_only_runtime.sql");
const M4_HARDENING: &str =
    include_str!("../../../migrations/20261201000004_hardening_and_indexes.sql");
const M5_PERF_MULTINODE: &str =
    include_str!("../../../migrations/20261201000005_perf_and_multinode.sql");
const M7_P1_INTEGRITY: &str =
    include_str!("../../../migrations/20261201000007_p1_financial_and_integrity_fixes.sql");
const M8_MANUAL_PAID: &str =
    include_str!("../../../migrations/20261201000008_manual_paid_flag.sql");
const M9_QUEUE_INDEX_DEDUP: &str =
    include_str!("../../../migrations/20261201000009_queue_claim_indexes_and_dedup.sql");
const M10_PAYMENT_ATTEMPT_CURRENCY: &str =
    include_str!("../../../migrations/20261206000001_payment_attempt_currency.sql");
const M11_PLAN_FORCE_UPDATE: &str =
    include_str!("../../../migrations/20261208000011_plan_force_update.sql");

async fn connect_isolated_schema(schema_name: &str) -> Option<sqlx::PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    let admin_pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect to TEST_DATABASE_URL");

    sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema_name} CASCADE; CREATE SCHEMA {schema_name};"
    )))
    .execute(&admin_pool)
    .await
    .expect("create isolated schema");
    admin_pool.close().await;

    let schema_owned = schema_name.to_string();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _meta| {
            let s = schema_owned.clone();
            Box::pin(async move {
                sqlx::raw_sql(AssertSqlSafe(format!("SET search_path TO {s}, public;")))
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("connect pool with search_path");

    Some(pool)
}

async fn teardown_isolated_schema(pool: sqlx::PgPool, schema_name: &str) {
    let _ = sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP SCHEMA IF EXISTS {schema_name} CASCADE;"
    )))
    .execute(&pool)
    .await;
    pool.close().await;
}

async fn apply_all_migrations(pool: &sqlx::PgPool) {
    for sql in [
        M1_INIT,
        M2_CONSTRAINTS,
        M3_PG_RUNTIME,
        M4_HARDENING,
        M5_PERF_MULTINODE,
        M7_P1_INTEGRITY,
        M8_MANUAL_PAID,
        M9_QUEUE_INDEX_DEDUP,
        M10_PAYMENT_ATTEMPT_CURRENCY,
        M11_PLAN_FORCE_UPDATE,
    ] {
        sqlx::raw_sql(sql)
            .execute(pool)
            .await
            .expect("apply migration");
    }
}

#[tokio::test]
async fn pg_manual_paid_same_channel_does_not_collide_on_unique_callback_index() {
    let Some(pool) = connect_isolated_schema("test_reg_manual_paid").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('default') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 100, 'Pro', '{\"monthly\":1000}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('buyer@example.com', 'hash', '0123456789abcdef0123456789abcdef', '11111111-1111-4111-8111-111111111111') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let payment_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_payment (uuid, payment, name, config) VALUES ('epay-ch-1', 'EPay', 'EPay', '{}'::jsonb) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    for tno in ["ORD-MANUAL-1", "ORD-MANUAL-2", "ORD-GW-1", "ORD-GW-2"] {
        sqlx::query(
            r#"
            INSERT INTO v2_order (user_id, plan_id, payment_id, "type", period, trade_no, total_amount, status)
            VALUES ($1, $2, $3, 1, 'monthly', $4, 1000, 0)
            "#,
        )
        .bind(user_id)
        .bind(plan_id)
        .bind(payment_id)
        .bind(tno)
        .execute(&pool)
        .await
        .unwrap();
    }

    let store = PgRedisAdminOpsStore::new(pool.clone());
    let now = Utc::now();

    // Two manual settlements on the SAME payment channel must both succeed without 23505
    let m1 = store
        .mark_order_processing_tx("ORD-MANUAL-1", None, true, now)
        .await
        .unwrap()
        .expect("order 1 transitioned");
    let m2 = store
        .mark_order_processing_tx("ORD-MANUAL-2", None, true, now)
        .await
        .unwrap()
        .expect("order 2 transitioned");
    assert!(m1.manual_paid && m1.callback_no.is_none());
    assert!(m2.manual_paid && m2.callback_no.is_none());

    // Real gateway callback replay on the same payment channel must still be rejected
    let gw1 = store
        .mark_order_processing_tx("ORD-GW-1", Some("GW-TXN-888"), false, now)
        .await
        .unwrap()
        .expect("gw order 1 transitioned");
    assert!(!gw1.manual_paid && gw1.callback_no.as_deref() == Some("GW-TXN-888"));

    let gw2_err = store
        .mark_order_processing_tx("ORD-GW-2", Some("GW-TXN-888"), false, now)
        .await
        .expect_err("duplicate gateway callback_no on same channel must fail");
    assert!(format!("{gw2_err:?}").contains("Duplicate payment callback_no"));

    teardown_isolated_schema(pool, "test_reg_manual_paid").await;
}

#[tokio::test]
async fn pg_ws_outbox_retains_message_when_send_fails_and_second_session_claims_it() {
    let Some(pool) = connect_isolated_schema("test_reg_ws_outbox").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let producer = NodeRegistry::new().with_pg_outbox(pool.clone());
    assert!(
        producer
            .send_or_enqueue_node_event(77, "sync.config", json!({ "ver": 2 }))
            .await
    );

    // Session #1 has a dead/closed receiver so `send_to_node` fails
    let replica_a = NodeRegistry::new().with_pg_outbox(pool.clone());
    let (tx_dead, rx_dead) = mpsc::channel::<String>(4);
    drop(rx_dead);
    replica_a.register_node(77, 1, tx_dead);
    let delivered_a = replica_a.drain_outbox_for_connected_nodes().await;
    assert_eq!(delivered_a, 0, "failed send must not count as delivered");

    let still_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM v2_ws_node_outbox WHERE node_id = 77 AND delivered_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        still_pending, 1,
        "undelivered outbox row must remain NULL so a peer/reconnected session can claim it"
    );

    // Session #2 connects with a live receiver and claims the exact message
    let replica_b = NodeRegistry::new().with_pg_outbox(pool.clone());
    let (tx_live, mut rx_live) = mpsc::channel::<String>(4);
    replica_b.register_node(77, 2, tx_live);
    let delivered_b = replica_b.drain_outbox_for_connected_nodes().await;
    assert_eq!(delivered_b, 1);

    let frame = tokio::time::timeout(Duration::from_secs(1), rx_live.recv())
        .await
        .unwrap()
        .expect("second session must receive outbox frame");
    // The frame is single-encoded JSON from `format_node_frame`
    // (`{"event":"sync.config","data":{"ver":2},...}`) — parse it and
    // assert the fields instead of matching quote substrings.
    let parsed: serde_json::Value =
        serde_json::from_str(&frame).expect("outbox frame must be JSON");
    assert_eq!(parsed["event"], "sync.config");
    assert_eq!(parsed["data"]["ver"], 2);

    let remaining_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM v2_ws_node_outbox WHERE node_id = 77 AND delivered_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_pending, 0);

    teardown_isolated_schema(pool, "test_reg_ws_outbox").await;
}

#[tokio::test]
async fn pg_migrate_from_v2b_imports_child_servers_before_parents() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_servers").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());
    let bundle = LegacyMigrationBundle {
        servers: vec![
            // Child listed BEFORE its parent!
            LegacyServerRecord {
                id: 202,
                server_type: "vless".into(),
                code: None,
                parent_id: Some(201),
                machine_id: None,
                group_ids: json!([1]),
                route_ids: json!([]),
                name: "Child Node".into(),
                rate: Some("1".into()),
                rate_bps: None,
                rate_time_enable: None,
                rate_time_ranges: json!(null),
                transfer_enable: None,
                u: None,
                d: None,
                host: "child.example.com".into(),
                port: json!(443),
                server_port: 443,
                tags: json!([]),
                excludes: json!(null),
                ips: json!(null),
                protocol_settings: json!({}),
                custom_outbounds: json!(null),
                custom_routes: json!(null),
                cert_config: json!(null),
                show: true,
                enabled: None,
                sort: Some(2),
                created_at: None,
                updated_at: None,
            },
            // Orphan parent_id (parent 9999 does not exist) must not crash import
            LegacyServerRecord {
                id: 203,
                server_type: "vless".into(),
                code: None,
                parent_id: Some(9999),
                machine_id: None,
                group_ids: json!([1]),
                route_ids: json!([]),
                name: "Orphan Node".into(),
                rate: Some("1".into()),
                rate_bps: None,
                rate_time_enable: None,
                rate_time_ranges: json!(null),
                transfer_enable: None,
                u: None,
                d: None,
                host: "orphan.example.com".into(),
                port: json!(443),
                server_port: 443,
                tags: json!([]),
                excludes: json!(null),
                ips: json!(null),
                protocol_settings: json!({}),
                custom_outbounds: json!(null),
                custom_routes: json!(null),
                cert_config: json!(null),
                show: true,
                enabled: None,
                sort: Some(3),
                created_at: None,
                updated_at: None,
            },
            // Parent listed AFTER its child
            LegacyServerRecord {
                id: 201,
                server_type: "vless".into(),
                code: None,
                parent_id: None,
                machine_id: None,
                group_ids: json!([1]),
                route_ids: json!([]),
                name: "Parent Node".into(),
                rate: Some("1".into()),
                rate_bps: None,
                rate_time_enable: None,
                rate_time_ranges: json!(null),
                transfer_enable: None,
                u: None,
                d: None,
                host: "parent.example.com".into(),
                port: json!(443),
                server_port: 443,
                tags: json!([]),
                excludes: json!(null),
                ips: json!(null),
                protocol_settings: json!({}),
                custom_outbounds: json!(null),
                custom_routes: json!(null),
                cert_config: json!(null),
                show: true,
                enabled: None,
                sort: Some(1),
                created_at: None,
                updated_at: None,
            },
        ],
        ..Default::default()
    };

    let summary = store
        .import_legacy_bundle(bundle, vec![], false)
        .await
        .unwrap();
    assert_eq!(summary.servers_imported, 3);

    let child_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM v2_server WHERE id = 202")
            .fetch_one(&pool)
            .await
            .unwrap();
    let orphan_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM v2_server WHERE id = 203")
            .fetch_one(&pool)
            .await
            .unwrap();
    let root_parent: Option<i64> =
        sqlx::query_scalar("SELECT parent_id FROM v2_server WHERE id = 201")
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_eq!(child_parent, Some(201));
    assert_eq!(orphan_parent, None);
    assert_eq!(root_parent, None);

    teardown_isolated_schema(pool, "test_reg_v2b_servers").await;
}

#[tokio::test]
async fn pg_coupon_and_order_dedup_migration_survives_preexisting_dup_codes() {
    let Some(pool) = connect_isolated_schema("test_reg_coupon_dedup").await else {
        return;
    };
    sqlx::raw_sql(M1_INIT).execute(&pool).await.unwrap();

    // Seed duplicate coupons where generated `PROMO-dup-1` ALREADY exists in the legacy table,
    // plus 64-character duplicate codes at the VARCHAR(64) boundary.
    let long_code = "X".repeat(64);
    sqlx::query(
        r#"
        INSERT INTO v2_coupon (id, code, name, "type", value, started_at, ended_at)
        VALUES
            (1, 'PROMO', 'Old Promo', 1, 100, NOW(), NOW() + INTERVAL '1 day'),
            (2, 'PROMO', 'New Promo', 1, 100, NOW(), NOW() + INTERVAL '1 day'),
            (3, 'PROMO-dup-1', 'Existing Collision', 1, 100, NOW(), NOW() + INTERVAL '1 day'),
            (10, $1, 'Long Old', 1, 100, NOW(), NOW() + INTERVAL '1 day'),
            (11, $1, 'Long New', 1, 100, NOW(), NOW() + INTERVAL '1 day')
        "#,
    )
    .bind(&long_code)
    .execute(&pool)
    .await
    .unwrap();

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g1') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let plan_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_plan (group_id, transfer_enable, name, prices) VALUES ($1, 10, 'P', '{\"monthly\":100}'::jsonb) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('u@example.com', 'h', 'abcdef0123456789abcdef0123456789', '22222222-2222-4222-8222-222222222222') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let payment_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_payment (uuid, payment, name, config) VALUES ('p1', 'EPay', 'EPay', '{}'::jsonb) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // Seed duplicate callback_no where `CB1-dup-2` ALREADY exists + two legacy `manual_operation` rows
    sqlx::query(
        r#"
        INSERT INTO v2_order (id, user_id, plan_id, payment_id, "type", period, trade_no, callback_no, total_amount, status)
        VALUES
            (1, $1, $2, $3, 1, 'monthly', 'T1', 'CB1', 100, 3),
            (2, $1, $2, $3, 1, 'monthly', 'T2', 'CB1', 100, 3),
            (3, $1, $2, $3, 1, 'monthly', 'T3', 'CB1-dup-2', 100, 3),
            (4, $1, $2, $3, 1, 'monthly', 'T4', 'manual_operation', 100, 3),
            (5, $1, $2, $3, 1, 'monthly', 'T5', 'manual_operation', 100, 3)
        "#,
    )
    .bind(user_id)
    .bind(plan_id)
    .bind(payment_id)
    .execute(&pool)
    .await
    .unwrap();

    // Both M2 (dedup + unique indexes) and M8 (manual_paid backfill) must succeed cleanly!
    sqlx::raw_sql(M2_CONSTRAINTS).execute(&pool).await.unwrap();
    sqlx::raw_sql(M8_MANUAL_PAID).execute(&pool).await.unwrap();

    let distinct_coupons: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT code) FROM v2_coupon")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(distinct_coupons, 5);

    let manual_migrated: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM v2_order WHERE id IN (4, 5) AND manual_paid = TRUE AND callback_no IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(manual_migrated, 2);

    teardown_isolated_schema(pool, "test_reg_coupon_dedup").await;
}

#[tokio::test]
async fn pg_duplicate_uid_traffic_batch_aggregates_without_21000_rollback() {
    let Some(pool) = connect_isolated_schema("test_reg_traffic_21000").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let group_id: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g1') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let user_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('t@example.com', 'h', 'fedcba9876543210fedcba9876543210', '33333333-3333-4333-8333-333333333333', $1) RETURNING id",
    )
    .bind(group_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let node: Server = sqlx::query_as(
        r#"
        INSERT INTO v2_server (type, group_ids, route_ids, name, rate_bps, tags, host, port, server_port, protocol_settings)
        VALUES ('vless', $1, '[]'::jsonb, 'N1', 15000, '[]'::jsonb, 'n1.example.com', '443', 443, '{}'::jsonb)
        RETURNING *
        "#,
    )
    .bind(Json(vec![group_id]))
    .fetch_one(&pool)
    .await
    .unwrap();

    let store = PgRedisServerNodeStore::new(pool.clone(), RuntimeRedisCache::disabled());
    let now = Utc::now();
    let day_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap();

    // Deliberately pass duplicate `user_id` entries directly into `commit_traffic_batch`
    // (previously failed PostgreSQL with SQLSTATE 21000 and rolled back the whole batch).
    let deltas = vec![
        UserTrafficDelta {
            user_id,
            raw_u: 1000,
            raw_d: 2000,
            charged_u: 1500,
            charged_d: 3000,
        },
        UserTrafficDelta {
            user_id,
            raw_u: 400,
            raw_d: 600,
            charged_u: 600,
            charged_d: 900,
        },
    ];

    let applied = store
        .commit_traffic_batch(
            &node,
            15_000,
            1400,
            2600,
            &deltas,
            day_start,
            Some("dup-batch-1"),
        )
        .await
        .expect("duplicate UID batch must aggregate instead of triggering PG 21000");
    assert!(applied);

    let (user_u, user_d): (i64, i64) = sqlx::query_as("SELECT u, d FROM v2_user WHERE id = $1")
        .bind(user_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((user_u, user_d), (2100, 3900));

    let (stat_u, stat_d): (i64, i64) = sqlx::query_as(
        "SELECT u, d FROM v2_stat_user WHERE user_id = $1 AND server_rate_bps = 15000 AND record_type = 'd' AND record_at = $2",
    )
    .bind(user_id)
    .bind(day_start)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((stat_u, stat_d), (2100, 3900));

    let (srv_u, srv_d): (i64, i64) = sqlx::query_as("SELECT u, d FROM v2_server WHERE id = $1")
        .bind(node.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((srv_u, srv_d), (1400, 2600));

    teardown_isolated_schema(pool, "test_reg_traffic_21000").await;
}

/// R-L15 (PostgreSQL-backed; skipped without TEST_DATABASE_URL):
/// `reported_count` must count user IDs AFTER group filtering. A node in
/// group g1 reporting traffic for a g1 user, a g2 user and a nonexistent user
/// must record an online-user count of 1 — the g2 user's traffic is dropped
/// by the group-scoped commit, and neither the g2 user nor the phantom ID
/// may inflate the `SERVER_{TYPE}_ONLINE_USER_{id}` cache.
#[tokio::test]
async fn pg_traffic_report_reported_count_counts_only_in_group_users() {
    let Some(pool) = connect_isolated_schema("test_reg_traffic_r15").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let group_in: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g-in') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let group_out: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g-out') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let user_in: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('in@example.com', 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '44444444-4444-4444-8444-444444444444', $1) RETURNING id",
    )
    .bind(group_in)
    .fetch_one(&pool)
    .await
    .unwrap();
    let user_out: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('out@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '55555555-5555-4555-8555-555555555555', $1) RETURNING id",
    )
    .bind(group_out)
    .fetch_one(&pool)
    .await
    .unwrap();
    let node: Server = sqlx::query_as(
        r#"
        INSERT INTO v2_server (type, group_ids, route_ids, name, rate_bps, tags, host, port, server_port, protocol_settings)
        VALUES ('vless', $1, '[]'::jsonb, 'N-R15', 15000, '[]'::jsonb, 'n1.example.com', '443', 443, '{}'::jsonb)
        RETURNING *
        "#,
    )
    .bind(Json(vec![group_in]))
    .fetch_one(&pool)
    .await
    .unwrap();

    let settings = SettingService::new(pool.clone(), RuntimeRedisCache::disabled());
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let registry = NodeRegistry::new();
    let store = Arc::new(PgRedisServerNodeStore::new(
        pool.clone(),
        RuntimeRedisCache::disabled(),
    ));
    let svc = ServerNodeService::new(settings, devices, registry, store);

    let mut raw_traffic: HashMap<String, Value> = HashMap::new();
    raw_traffic.insert(user_in.to_string(), json!([1000, 2000]));
    raw_traffic.insert(user_out.to_string(), json!([3000, 4000]));
    raw_traffic.insert("999999".to_string(), json!([500, 500]));

    let applied = svc
        .process_traffic_with_batch_id(&node, &raw_traffic, Some("r15-batch-1"))
        .await
        .expect("traffic report must process");
    assert!(applied);

    // Only the in-group user counts as online.
    let online: Option<i32> = sqlx::query_scalar(
        "SELECT online_user_count FROM v2_server_runtime_state WHERE server_id = $1",
    )
    .bind(node.id)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(online, Some(1));

    // Only the in-group user's traffic was committed (rate 1.5x).
    let (u_in, d_in): (i64, i64) = sqlx::query_as("SELECT u, d FROM v2_user WHERE id = $1")
        .bind(user_in)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((u_in, d_in), (1500, 3000));
    let (u_out, d_out): (i64, i64) = sqlx::query_as("SELECT u, d FROM v2_user WHERE id = $1")
        .bind(user_out)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((u_out, d_out), (0, 0));

    teardown_isolated_schema(pool, "test_reg_traffic_r15").await;
}

#[tokio::test]
async fn pg_async_job_split_indexes_avoid_sort_under_100k_mixed_ready_and_delayed_jobs() {
    let Some(pool) = connect_isolated_schema("test_reg_queue_claim_plan").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    // Seed 50,000 ready high-priority jobs + 50,000 delayed retry jobs + 10,000 ready notification jobs
    sqlx::query(
        r#"
        INSERT INTO v2_async_job (queue_name, job_name, payload, status, available_at)
        SELECT 'order_handle', 'OrderHandle', '{"OrderHandle":{"trade_no":"T"}}'::jsonb, 0,
               NOW() - make_interval(secs => (50000 - g) * 0.001)
        FROM generate_series(1, 50000) AS g
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        r#"
        INSERT INTO v2_async_job (queue_name, job_name, payload, status, available_at)
        SELECT 'order_handle', 'OrderHandle', '{"OrderHandle":{"trade_no":"D"}}'::jsonb, 0,
               NOW() + make_interval(secs => 60 + g * 0.01)
        FROM generate_series(1, 50000) AS g
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        r#"
        INSERT INTO v2_async_job (queue_name, job_name, payload, status, available_at)
        SELECT 'send_email', 'SendEmail', '{"SendEmail":{"email":"a@b.c","subject":"s","template_name":"t","template_vars":{}}}'::jsonb, 0,
               NOW() - make_interval(secs => (10000 - g) * 0.001)
        FROM generate_series(1, 10000) AS g
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("ANALYZE v2_async_job")
        .execute(&pool)
        .await
        .unwrap();

    const CLAIM_SQL: &str = r#"
        UPDATE v2_async_job
        SET status = 1,
            locked_at = NOW(),
            lease_token = $1,
            attempts = attempts + 1,
            updated_at = NOW()
        WHERE id = COALESCE(
            (
                SELECT id
                FROM v2_async_job
                WHERE status = 0
                  AND queue_name NOT IN ('send_email', 'send_telegram')
                  AND available_at <= NOW()
                ORDER BY available_at ASC, id ASC
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            ),
            CASE WHEN $2::boolean THEN (
                SELECT id
                FROM v2_async_job
                WHERE status = 0
                  AND queue_name IN ('send_email', 'send_telegram')
                  AND available_at <= NOW()
                ORDER BY available_at ASC, id ASC
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            ) END
        )
        RETURNING id, queue_name
    "#;

    // 1. Inspect EXPLAIN (ANALYZE, BUFFERS) on the 110k-row mixed ready/delayed table
    let explain_rows: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS)
        SELECT id
        FROM v2_async_job
        WHERE status = 0
          AND queue_name NOT IN ('send_email', 'send_telegram')
          AND available_at <= NOW()
        ORDER BY available_at ASC, id ASC
        LIMIT 1
        FOR UPDATE SKIP LOCKED
        "#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan_high = explain_rows.join("\n");
    eprintln!(
        "--- PG18 EXPLAIN ANALYZE (110k mixed ready + delayed high-priority) ---\n{plan_high}"
    );
    assert!(
        plan_high.contains("idx_async_job_claim_high"),
        "high-priority claim must use idx_async_job_claim_high:\n{plan_high}"
    );
    assert!(
        !plan_high.contains("Sort  (") && !plan_high.contains("external merge"),
        "high-priority claim must not sort or spill temp files:\n{plan_high}"
    );

    // 2. Verify 8 concurrent workers claim 8 distinct high-priority jobs cleanly via SKIP LOCKED
    let mut futs = Vec::with_capacity(8);
    for _ in 0..8 {
        let p = pool.clone();
        futs.push(async move {
            let row: Option<(i64, String)> = sqlx::query_as(CLAIM_SQL)
                .bind(uuid::Uuid::new_v4())
                .bind(true)
                .fetch_optional(&p)
                .await
                .unwrap();
            row
        });
    }
    let claimed = futures_util::future::join_all(futs).await;
    let mut ids: Vec<i64> = claimed
        .into_iter()
        .map(|opt| {
            let (id, q) = opt.expect("worker must claim a ready job");
            assert_eq!(
                q, "order_handle",
                "high-priority queue must preempt notifications"
            );
            id
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(
        ids.len(),
        8,
        "8 concurrent workers must claim 8 distinct jobs"
    );

    // 3. Shift all remaining high-priority jobs into future delayed retries (`available_at > NOW()`),
    //    and verify notification claim uses `idx_async_job_claim_notif` without scanning 100k delayed rows.
    sqlx::query(
        "UPDATE v2_async_job SET available_at = NOW() + INTERVAL '10 minutes' WHERE status = 0 AND queue_name = 'order_handle'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE v2_async_job")
        .execute(&pool)
        .await
        .unwrap();

    let explain_delayed: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS)
        SELECT id
        FROM v2_async_job
        WHERE status = 0
          AND queue_name IN ('send_email', 'send_telegram')
          AND available_at <= NOW()
        ORDER BY available_at ASC, id ASC
        LIMIT 1
        FOR UPDATE SKIP LOCKED
        "#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let plan_notif = explain_delayed.join("\n");
    eprintln!("--- PG18 EXPLAIN ANALYZE (100k delayed high + 10k ready notif) ---\n{plan_notif}");
    assert!(
        plan_notif.contains("idx_async_job_claim_notif"),
        "notification claim must use idx_async_job_claim_notif:\n{plan_notif}"
    );
    assert!(
        !plan_notif.contains("Sort  (") && !plan_notif.contains("external merge"),
        "notification claim must not sort or spill temp files:\n{plan_notif}"
    );

    let fallback_claimed: Option<(i64, String)> = sqlx::query_as(CLAIM_SQL)
        .bind(uuid::Uuid::new_v4())
        .bind(true)
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(
        fallback_claimed.map(|(_, q)| q),
        Some("send_email".to_string()),
        "when all high-priority jobs are delayed, worker with notif permit must claim send_email"
    );

    // 4. Verify business-key deduplication (`dedup_key`) enforces at-most-once enqueue
    let ins1 = sqlx::query(
        r#"
        INSERT INTO v2_async_job (queue_name, job_name, payload, status, dedup_key)
        VALUES ('send_email', 'SendEmail', '{}'::jsonb, 0, 'remind:expire:mail:42:2026-12-03')
        ON CONFLICT (dedup_key) WHERE dedup_key IS NOT NULL DO NOTHING
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(ins1.rows_affected(), 1);

    let ins2 = sqlx::query(
        r#"
        INSERT INTO v2_async_job (queue_name, job_name, payload, status, dedup_key)
        VALUES ('send_email', 'SendEmail', '{}'::jsonb, 0, 'remind:expire:mail:42:2026-12-03')
        ON CONFLICT (dedup_key) WHERE dedup_key IS NOT NULL DO NOTHING
        "#,
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(ins2.rows_affected(), 0);

    teardown_isolated_schema(pool, "test_reg_queue_claim_plan").await;
}

/// WS2 step 1: the importer must preserve legacy user ids and restore every
/// dropped user/plan/server field (plus settings group/type metadata).
/// Requires `TEST_DATABASE_URL`; without it the test returns early and is
/// reported UNVERIFIED (no Postgres in the sandbox).
#[tokio::test]
async fn pg_migrate_from_v2b_preserves_user_ids_and_restores_fields() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_ids_fields").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());

    // A machine row the server can reference (machines are not imported yet).
    sqlx::query(
        "INSERT INTO v2_server_machine (id, name, token) VALUES (4, 'tokyo-1', 'machine-token-4')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("SELECT setval(pg_get_serial_sequence('v2_server_machine', 'id'), 4, true)")
        .execute(&pool)
        .await
        .unwrap();

    fn user(id: Option<i64>, email: &str, uuid: &str, token: &str) -> LegacyUserRecord {
        LegacyUserRecord {
            id,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "$2y$10$abcdefghijklmnopqrstuv".into(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: None,
            commission_rate: None,
            commission_auto_check: None,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Some(uuid.into()),
            token: Some(token.into()),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: None,
            last_online_at: None,
            remind_expire: None,
            remind_traffic: None,
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: None,
            remarks: None,
            created_at: None,
            updated_at: None,
        }
    }

    let mut invitee = user(
        Some(11),
        "invitee@example.com",
        "550e8400-e29b-41d4-a716-446655440000",
        "0123456789abcdef0123456789abcdef",
    );
    invitee.invite_user_id = Some(10);
    invitee.telegram_id = Some(123_456_789);
    invitee.balance = 3500;
    invitee.discount = Some(90);
    invitee.commission_type = Some(1);
    invitee.commission_rate = Some(15);
    invitee.commission_auto_check = Some(false);
    invitee.commission_balance = 200;
    invitee.t = Some(1_700_000_000);
    invitee.u = 1000;
    invitee.d = 2000;
    invitee.transfer_enable = 53_687_091_200;
    invitee.is_staff = true;
    invitee.last_login_at = Some(1_700_000_000);
    invitee.last_login_ip = Some(json!(3_232_235_521_i64));
    invitee.group_id = Some(1);
    invitee.plan_id = Some(7);
    invitee.speed_limit = Some(100);
    invitee.device_limit = Some(3);
    invitee.online_count = Some(2);
    invitee.last_online_at = Some(1_700_000_000);
    invitee.remind_expire = Some(false);
    invitee.remind_traffic = Some(true);
    invitee.expired_at = Some(1_735_689_600);
    invitee.next_reset_at = Some(1_704_067_200);
    invitee.last_reset_at = Some(1_701_388_800);
    invitee.reset_count = Some(5);
    invitee.remarks = Some("vip".into());
    invitee.created_at = Some(1_700_000_000);
    invitee.updated_at = Some(1_700_000_400);

    let mut inviter = user(
        Some(10),
        "inviter@example.com",
        "550e8400-e29b-41d4-a716-446655440001",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    );
    inviter.created_at = Some(1_700_000_000);

    // No legacy id: fresh sequence id; invite link resolved by email in pass 2.
    let mut noid = user(
        None,
        "noid@example.com",
        "550e8400-e29b-41d4-a716-446655440002",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    );
    noid.invite_user_id = Some(10);
    noid.balance = 100;
    noid.last_login_ip = Some(json!("203.0.113.7"));

    let mut settings_meta = std::collections::HashMap::new();
    settings_meta.insert(
        "app_name".to_string(),
        LegacySettingMeta {
            group: Some("general".to_string()),
            r#type: Some("string".to_string()),
        },
    );

    let bundle = LegacyMigrationBundle {
        settings: [("app_name".to_string(), json!("TestPanel"))]
            .into_iter()
            .collect(),
        settings_meta,
        server_groups: vec![LegacyServerGroupRecord {
            id: 1,
            name: "VIP".into(),
            created_at: Some(1_700_000_000),
            updated_at: Some(1_700_000_100),
        }],
        plans: vec![LegacyPlanRecord {
            id: 7,
            group_id: 1,
            transfer_enable: 100,
            name: "Pro".into(),
            speed_limit: Some(100),
            device_limit: Some(3),
            show: true,
            sell: true,
            renew: true,
            content: Some("pro plan".into()),
            sort: Some(3),
            tags: json!(["hot"]),
            reset_traffic_method: Some(1),
            capacity_limit: Some(50),
            month_price: Some(990),
            quarter_price: None,
            half_year_price: None,
            year_price: None,
            two_year_price: None,
            three_year_price: None,
            onetime_price: None,
            reset_price: None,
            prices: Default::default(),
            created_at: Some(1_700_000_000),
            updated_at: Some(1_700_000_200),
        }],
        servers: vec![
            LegacyServerRecord {
                id: 9,
                server_type: "vless".into(),
                code: Some("node-9".into()),
                parent_id: None,
                machine_id: Some(4),
                group_ids: json!([1]),
                route_ids: json!([2, 3]),
                name: "TYO".into(),
                rate: Some("1.5".into()),
                rate_bps: None,
                rate_time_enable: Some(true),
                rate_time_ranges: json!([{ "start": "00:00", "end": "08:00", "rate": "0.5" }]),
                transfer_enable: Some(107_374_182_400),
                u: Some(123),
                d: Some(456),
                host: "tyo.example.com".into(),
                port: json!(443),
                server_port: 443,
                tags: json!(["JP"]),
                excludes: json!(["10.0.0.0/8"]),
                ips: json!(["1.2.3.4"]),
                protocol_settings: json!({ "network": "tcp" }),
                custom_outbounds: json!([{ "tag": "direct" }]),
                custom_routes: json!([]),
                cert_config: json!({ "cert": "x" }),
                show: true,
                enabled: Some(false),
                sort: Some(1),
                created_at: Some(1_700_000_000),
                updated_at: Some(1_700_000_300),
            },
            // Dangling machine reference: imports with machine_id NULL.
            LegacyServerRecord {
                id: 10,
                server_type: "vless".into(),
                code: Some("node-10".into()),
                parent_id: None,
                machine_id: Some(9999),
                group_ids: json!([1]),
                route_ids: json!([]),
                name: "Dangling".into(),
                rate: Some("1".into()),
                rate_bps: None,
                rate_time_enable: None,
                rate_time_ranges: json!(null),
                transfer_enable: None,
                u: None,
                d: None,
                host: "dang.example.com".into(),
                port: json!(443),
                server_port: 443,
                tags: json!([]),
                excludes: json!(null),
                ips: json!(null),
                protocol_settings: json!({}),
                custom_outbounds: json!(null),
                custom_routes: json!(null),
                cert_config: json!(null),
                show: true,
                enabled: None,
                sort: Some(2),
                created_at: None,
                updated_at: None,
            },
        ],
        // Invitee listed BEFORE the inviter: the two-pass link must still work.
        users: vec![invitee, inviter, noid],
        ..Default::default()
    };

    let summary = store
        .import_legacy_bundle(
            bundle,
            vec![("app_name".to_string(), Some("TestPanel".to_string()), true)],
            false,
        )
        .await
        .unwrap();
    assert_eq!(summary.settings_imported, 1);
    assert_eq!(summary.settings_meta_applied, 1);
    assert_eq!(summary.groups_imported, 1);
    assert_eq!(summary.plans_imported, 1);
    assert_eq!(summary.servers_imported, 2);
    assert_eq!(summary.servers_machine_ref_skipped, 1);
    assert_eq!(summary.users_imported, 3);
    assert_eq!(summary.users_id_preserved, 2);
    assert_eq!(summary.users_without_id, 1);

    // Settings metadata.
    let (grp, typ): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT \"group\", \"type\" FROM v2_settings WHERE name = 'app_name'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(grp.as_deref(), Some("general"));
    assert_eq!(typ.as_deref(), Some("string"));

    // Plan: restored fields + GB->bytes quota + preserved timestamps.
    let plan: Plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = 7")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(plan.transfer_enable, 107_374_182_400); // 100 GB
    assert_eq!(plan.sort, Some(3));
    assert_eq!(plan.tags.0, vec!["hot".to_string()]);
    assert_eq!(plan.reset_traffic_method, Some(1));
    assert_eq!(plan.capacity_limit, Some(50));
    assert_eq!(plan.prices.0.get("monthly"), Some(&990));
    assert_eq!(plan.created_at.timestamp(), 1_700_000_000);
    assert_eq!(plan.updated_at.timestamp(), 1_700_000_200);

    // Server: restored fields, disabled node stays disabled, code kept.
    let srv: Server = sqlx::query_as("SELECT * FROM v2_server WHERE id = 9")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(srv.code.as_deref(), Some("node-9"));
    assert_eq!(srv.machine_id, Some(4));
    assert_eq!(srv.route_ids.0, vec![2, 3]);
    assert_eq!(srv.rate_bps, 15_000);
    assert!(srv.rate_time_enable);
    assert_eq!(
        srv.rate_time_ranges.as_ref().map(|j| j.0.clone()),
        Some(json!([{ "start": "00:00", "end": "08:00", "rate": "0.5" }]))
    );
    assert_eq!(srv.transfer_enable, Some(107_374_182_400));
    assert_eq!(srv.u, 123);
    assert_eq!(srv.d, 456);
    assert_eq!(
        srv.excludes.as_ref().map(|j| j.0.clone()),
        Some(json!(["10.0.0.0/8"]))
    );
    assert_eq!(
        srv.ips.as_ref().map(|j| j.0.clone()),
        Some(json!(["1.2.3.4"]))
    );
    assert_eq!(
        srv.custom_outbounds.as_ref().map(|j| j.0.clone()),
        Some(json!([{ "tag": "direct" }]))
    );
    assert_eq!(
        srv.custom_routes.as_ref().map(|j| j.0.clone()),
        Some(json!([]))
    );
    assert_eq!(
        srv.cert_config.as_ref().map(|j| j.0.clone()),
        Some(json!({ "cert": "x" }))
    );
    assert_eq!(srv.enabled, Some(false));
    assert_eq!(srv.created_at.timestamp(), 1_700_000_000);
    assert_eq!(srv.updated_at.timestamp(), 1_700_000_300);

    let dang: Server = sqlx::query_as("SELECT * FROM v2_server WHERE id = 10")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dang.machine_id, None);
    assert_eq!(dang.enabled, Some(true)); // absent in bundle -> default TRUE

    // Invitee: legacy id preserved, every restored field round-trips.
    let invitee_row: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = 11")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(invitee_row.email, "invitee@example.com");
    assert_eq!(invitee_row.invite_user_id, Some(10));
    assert_eq!(invitee_row.telegram_id, Some(123_456_789));
    assert_eq!(invitee_row.discount, Some(90));
    assert_eq!(invitee_row.commission_type, 1);
    assert_eq!(invitee_row.commission_rate, Some(15));
    assert!(!invitee_row.commission_auto_check);
    assert_eq!(invitee_row.commission_balance, 200);
    assert_eq!(invitee_row.t.map(|d| d.timestamp()), Some(1_700_000_000));
    assert_eq!(invitee_row.u, 1000);
    assert_eq!(invitee_row.d, 2000);
    assert_eq!(invitee_row.transfer_enable, 53_687_091_200);
    assert!(invitee_row.is_staff);
    assert_eq!(
        invitee_row.last_login_at.map(|d| d.timestamp()),
        Some(1_700_000_000)
    );
    assert_eq!(invitee_row.last_login_ip.as_deref(), Some("192.168.0.1"));
    assert_eq!(
        invitee_row.uuid.to_string(),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(invitee_row.token, "0123456789abcdef0123456789abcdef");
    assert_eq!(invitee_row.speed_limit, Some(100));
    assert_eq!(invitee_row.device_limit, Some(3));
    assert_eq!(invitee_row.online_count, 2);
    assert_eq!(
        invitee_row.last_online_at.map(|d| d.timestamp()),
        Some(1_700_000_000)
    );
    assert!(!invitee_row.remind_expire);
    assert!(invitee_row.remind_traffic);
    assert_eq!(
        invitee_row.expired_at.map(|d| d.timestamp()),
        Some(1_735_689_600)
    );
    assert_eq!(
        invitee_row.next_reset_at.map(|d| d.timestamp()),
        Some(1_704_067_200)
    );
    assert_eq!(
        invitee_row.last_reset_at.map(|d| d.timestamp()),
        Some(1_701_388_800)
    );
    assert_eq!(invitee_row.reset_count, 5);
    assert_eq!(invitee_row.remarks.as_deref(), Some("vip"));
    assert_eq!(invitee_row.created_at.timestamp(), 1_700_000_000);
    assert_eq!(invitee_row.updated_at.timestamp(), 1_700_000_400);

    // No-id user: fresh sequence id, invite link resolved by email.
    let noid_row: User = sqlx::query_as("SELECT * FROM v2_user WHERE email = 'noid@example.com'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        noid_row.id > 11,
        "fresh sequence id must sort after preserved ids"
    );
    assert_eq!(noid_row.invite_user_id, Some(10));
    assert_eq!(noid_row.last_login_ip.as_deref(), Some("203.0.113.7"));

    // Sequence continues past the max preserved id.
    let fresh_id: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid) VALUES ('fresh@example.com', 'x', 'cccccccccccccccccccccccccccccccc', '550e8400-e29b-41d4-a716-446655440003') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(fresh_id > 11);

    // Re-import (partial bundle): bundle wins for imported columns, but
    // credentials and subscription identity are write-once; omitted nullable
    // fields reset to NULL (re-imports must use complete bundles).
    let bundle2: LegacyMigrationBundle = serde_json::from_value(json!({
        "plans": [{ "id": 7, "group_id": 1, "transfer_enable": 100, "name": "Pro",
                    "capacity_limit": 51, "month_price": 990 }],
        "users": [{ "id": 11, "email": "invitee@example.com",
                    "password": "CHANGED-PASSWORD-SHOULD-NOT-WIN",
                    "balance": 9999, "transfer_enable": 1,
                    "uuid": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                    "token": "dddddddddddddddddddddddddddddddd",
                    "group_id": 1, "plan_id": 7 }]
    }))
    .unwrap();
    let summary2 = store
        .import_legacy_bundle(bundle2, vec![], true)
        .await
        .unwrap();
    assert_eq!(summary2.users_imported, 1);
    assert_eq!(summary2.users_id_preserved, 1);
    let invitee2: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = 11")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(invitee2.balance, 9999);
    assert_eq!(invitee2.password, "$2y$10$abcdefghijklmnopqrstuv");
    assert_eq!(
        invitee2.uuid.to_string(),
        "550e8400-e29b-41d4-a716-446655440000"
    );
    assert_eq!(invitee2.token, "0123456789abcdef0123456789abcdef");
    assert_eq!(invitee2.invite_user_id, Some(10)); // pass-2 link survives re-import
    assert_eq!(invitee2.plan_id, Some(7));
    let plan2: Plan = sqlx::query_as("SELECT * FROM v2_plan WHERE id = 7")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(plan2.capacity_limit, Some(51));

    teardown_isolated_schema(pool, "test_reg_v2b_ids_fields").await;
}

/// R3-L6: the user-sequence floor must cover the largest legacy id in
/// the bundle even when that row is SKIPPED (empty email). Before the
/// fix the floor was only the in-DB `MAX(id)`, so with preserved id 10
/// in the DB and a skipped legacy id 11, the first id-less user took
/// id 11 — the skipped legacy user's id — and any history row
/// referencing legacy user 11 would silently attach to the wrong user.
#[tokio::test]
async fn pg_migrate_from_v2b_skipped_max_legacy_id_not_reused() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_skip_max_id").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());

    fn user(id: Option<i64>, email: &str, uuid: &str, token: &str) -> LegacyUserRecord {
        LegacyUserRecord {
            id,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "$2y$10$abcdefghijklmnopqrstuv".into(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: None,
            commission_rate: None,
            commission_auto_check: None,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Some(uuid.into()),
            token: Some(token.into()),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: None,
            last_online_at: None,
            remind_expire: None,
            remind_traffic: None,
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: None,
            remarks: None,
            created_at: None,
            updated_at: None,
        }
    }

    let bundle = LegacyMigrationBundle {
        users: vec![
            user(
                Some(10),
                "kept@example.com",
                "550e8400-e29b-41d4-a716-446655440010",
                "0123456789abcdef0123456789abcde0",
            ),
            // Largest legacy id, but an empty email: skipped, never inserted.
            user(
                Some(11),
                "",
                "550e8400-e29b-41d4-a716-446655440011",
                "0123456789abcdef0123456789abcde1",
            ),
            user(
                None,
                "fresh@example.com",
                "550e8400-e29b-41d4-a716-446655440012",
                "0123456789abcdef0123456789abcde2",
            ),
        ],
        ..Default::default()
    };

    let summary = store
        .import_legacy_bundle(bundle, vec![], false)
        .await
        .unwrap();
    assert_eq!(summary.users_imported, 2);
    assert_eq!(summary.users_id_preserved, 1);
    assert_eq!(summary.users_without_id, 1);

    let fresh_id: i64 =
        sqlx::query_scalar("SELECT id FROM v2_user WHERE email = 'fresh@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        fresh_id, 12,
        "first id-less user must sort after the skipped legacy id 11, not reuse it"
    );
    let skipped_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_user WHERE id = 11")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        skipped_exists, 0,
        "no row may ever hold the skipped legacy id"
    );

    teardown_isolated_schema(pool, "test_reg_v2b_skip_max_id").await;
}

/// WS2 step 1: a user whose email already exists under a DIFFERENT id must
/// fail loudly with both ids named — never silently re-key the row.
#[tokio::test]
async fn pg_migrate_from_v2b_user_id_email_conflict_fails_loudly() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_id_conflict").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());

    fn user(id: i64, email: &str) -> LegacyUserRecord {
        LegacyUserRecord {
            id: Some(id),
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "x".into(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: None,
            commission_rate: None,
            commission_auto_check: None,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Some("550e8400-e29b-41d4-a716-446655440000".into()),
            token: Some("0123456789abcdef0123456789abcdef".into()),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: None,
            last_online_at: None,
            remind_expire: None,
            remind_traffic: None,
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: None,
            remarks: None,
            created_at: None,
            updated_at: None,
        }
    }

    let first = LegacyMigrationBundle {
        users: vec![user(50, "dup@example.com")],
        ..Default::default()
    };
    store
        .import_legacy_bundle(first, vec![], false)
        .await
        .unwrap();

    let second = LegacyMigrationBundle {
        users: vec![user(51, "dup@example.com")],
        ..Default::default()
    };
    let err = store
        .import_legacy_bundle(second, vec![], true)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("dup@example.com") && msg.contains("51"),
        "conflict error must name the email and legacy id: {msg}"
    );

    // The first import is intact; the failed import rolled back cleanly.
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_user")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    teardown_isolated_schema(pool, "test_reg_v2b_id_conflict").await;
}

// WS2 step 3: per-entity history importers. UNVERIFIED execution: no
// TEST_DATABASE_URL in this sandbox, so this test early-returns there; it
// is compile-verified only and MUST be run against real Postgres in staging
// before it can be called passing.
#[tokio::test]
async fn pg_migrate_from_v2b_step3_history_kinds() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_step3").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());
    let now = Utc::now().timestamp();
    let recent = now - 3600;
    let old_stat = now - 90 * 86400; // older than the 2-month retention
    let thirty_days_ago = now - 30 * 86400;
    let sixty_days_ago = now - 60 * 86400;
    let old_audit = now - 120 * 86400; // older than the 3-month retention
    let old_load = now - 25 * 3600; // older than the 24h retention

    fn user(id: i64, email: &str, plan_id: Option<i64>) -> LegacyUserRecord {
        LegacyUserRecord {
            id: Some(id),
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "$2y$10$abcdefghijklmnopqrstuv".into(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: None,
            commission_rate: None,
            commission_auto_check: None,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Some(format!("550e8400-e29b-41d4-a716-44665544{id:04}")),
            token: Some(format!("{id:032x}")),
            group_id: Some(1),
            plan_id,
            speed_limit: None,
            device_limit: None,
            online_count: None,
            last_online_at: None,
            remind_expire: None,
            remind_traffic: None,
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: None,
            remarks: None,
            created_at: Some(1_700_000_000),
            updated_at: None,
        }
    }

    let bundle = LegacyMigrationBundle {
        server_groups: vec![LegacyServerGroupRecord {
            id: 1,
            name: "VIP".into(),
            created_at: Some(1_700_000_000),
            updated_at: Some(1_700_000_100),
        }],
        server_routes: vec![LegacyServerRouteRecord {
            id: 5,
            remarks: "route-5".into(),
            match_rules: json!([{ "type": "field", "field": "domain" }]),
            action: "proxy".into(),
            action_value: Some("node-9".into()),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        server_machines: vec![LegacyServerMachineRecord {
            id: 4,
            name: "tokyo-1".into(),
            token: "machine-token-4".into(),
            notes: Some("n".into()),
            is_active: Some(true),
            last_seen_at: Some(recent),
            load_status: json!({ "cpu": 12.5 }),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        plans: vec![
            LegacyPlanRecord {
                id: 7,
                group_id: 1,
                transfer_enable: 100,
                name: "Pro".into(),
                speed_limit: None,
                device_limit: None,
                show: true,
                sell: true,
                renew: true,
                content: None,
                sort: None,
                tags: json!([]),
                reset_traffic_method: None,
                capacity_limit: None,
                month_price: Some(990),
                quarter_price: None,
                half_year_price: None,
                year_price: None,
                two_year_price: None,
                three_year_price: None,
                onetime_price: None,
                reset_price: None,
                prices: Default::default(),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Hidden plan: unused, never deleted — only hidden.
            LegacyPlanRecord {
                id: 8,
                group_id: 1,
                transfer_enable: 50,
                name: "Old".into(),
                speed_limit: None,
                device_limit: None,
                show: false,
                sell: false,
                renew: true,
                content: None,
                sort: None,
                tags: json!([]),
                reset_traffic_method: None,
                capacity_limit: None,
                month_price: Some(490),
                quarter_price: None,
                half_year_price: None,
                year_price: None,
                two_year_price: None,
                three_year_price: None,
                onetime_price: None,
                reset_price: None,
                prices: Default::default(),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        servers: vec![LegacyServerRecord {
            id: 9,
            server_type: "vless".into(),
            code: Some("node-9".into()),
            parent_id: None,
            machine_id: Some(4),
            group_ids: json!([1]),
            route_ids: json!([5]),
            name: "TYO".into(),
            rate: Some("1.0".into()),
            rate_bps: None,
            rate_time_enable: None,
            rate_time_ranges: json!(null),
            transfer_enable: None,
            u: None,
            d: None,
            host: "tyo.example.com".into(),
            port: json!(443),
            server_port: 443,
            tags: json!([]),
            excludes: json!(null),
            ips: json!(null),
            protocol_settings: json!({}),
            custom_outbounds: json!(null),
            custom_routes: json!(null),
            cert_config: json!(null),
            show: true,
            enabled: Some(true),
            sort: None,
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        users: vec![
            user(10, "inviter@example.com", Some(7)),
            user(50, "buyer@example.com", Some(7)),
        ],
        payments: vec![LegacyPaymentRecord {
            id: 3,
            uuid: Some("550e8400-e29b-41d4-a716-446655440003".into()),
            payment: "Stripe".into(),
            name: "Stripe".into(),
            icon: None,
            config: json!({ "currency": "CNY" }),
            notify_domain: None,
            handling_fee_fixed: Some(0),
            handling_fee_percent: Some(2.5),
            handling_fee_percent_bps: None,
            enable: Some(true),
            sort: Some(1),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        // Duplicate code: the NEWEST row (id 9) keeps SAVE10, id 8 is rewritten.
        coupons: vec![
            LegacyCouponRecord {
                id: 8,
                code: "SAVE10".into(),
                name: "old".into(),
                coupon_type: 2,
                value: 10,
                show: Some(true),
                limit_use: None,
                limit_use_with_user: None,
                limit_plan_ids: json!([7]),
                limit_period: json!(["month_price", "yearly"]),
                started_at: Some(1_700_000_000),
                ended_at: Some(1_735_689_600),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            LegacyCouponRecord {
                id: 9,
                code: "SAVE10".into(),
                name: "new".into(),
                coupon_type: 2,
                value: 10,
                show: Some(true),
                limit_use: None,
                limit_use_with_user: None,
                limit_plan_ids: json!(null),
                limit_period: json!(null),
                started_at: Some(1_700_000_000),
                ended_at: Some(1_735_689_600),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        invite_codes: vec![LegacyInviteCodeRecord {
            id: 6,
            user_id: 50,
            code: "INV-1".into(),
            status: true,
            pv: Some(3),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        orders: vec![
            // Orphan plan (999) + manual settlement.
            LegacyOrderRecord {
                id: 100,
                invite_user_id: Some(10),
                user_id: 50,
                plan_id: 999,
                coupon_id: None,
                payment_id: None,
                order_type: 1,
                period: "month_price".into(),
                trade_no: "T100".into(),
                callback_no: Some("manual_operation".into()),
                total_amount: Some(990),
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                refund_amount: None,
                balance_amount: None,
                surplus_order_ids: json!(null),
                status: Some(3),
                commission_status: Some(2),
                commission_balance: Some(0),
                actual_commission_balance: None,
                paid_at: Some(1_700_000_100),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Pending, bound to Stripe, legacy refund_amount alias.
            LegacyOrderRecord {
                id: 101,
                invite_user_id: Some(10),
                user_id: 50,
                plan_id: 7,
                coupon_id: Some(9),
                payment_id: Some(3),
                order_type: 1,
                period: "monthly".into(),
                trade_no: "T101".into(),
                callback_no: Some("gw-1".into()),
                total_amount: Some(990),
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                refund_amount: Some(100),
                balance_amount: None,
                surplus_order_ids: json!(null),
                status: Some(0),
                commission_status: Some(0),
                commission_balance: Some(0),
                actual_commission_balance: None,
                paid_at: None,
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Duplicate (payment_id, callback_no): earliest (101) keeps gw-1.
            LegacyOrderRecord {
                id: 102,
                invite_user_id: None,
                user_id: 50,
                plan_id: 7,
                coupon_id: None,
                payment_id: Some(3),
                order_type: 2,
                period: "monthly".into(),
                trade_no: "T102".into(),
                callback_no: Some("gw-1".into()),
                total_amount: Some(990),
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                refund_amount: None,
                balance_amount: None,
                surplus_order_ids: json!(null),
                status: Some(1),
                commission_status: Some(0),
                commission_balance: Some(0),
                actual_commission_balance: None,
                paid_at: None,
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Dangling coupon (9999) → NULL, counted.
            LegacyOrderRecord {
                id: 103,
                invite_user_id: None,
                user_id: 50,
                plan_id: 7,
                coupon_id: Some(9999),
                payment_id: Some(3),
                order_type: 1,
                period: "monthly".into(),
                trade_no: "T103".into(),
                callback_no: None,
                total_amount: Some(990),
                handling_amount: None,
                discount_amount: None,
                surplus_amount: None,
                surplus_credit: None,
                refund_amount: None,
                balance_amount: None,
                surplus_order_ids: json!(null),
                status: Some(0),
                commission_status: Some(0),
                commission_balance: Some(0),
                actual_commission_balance: None,
                paid_at: None,
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        // Duplicate payout: lowest id (20) wins, 21 is flagged.
        commission_logs: vec![
            LegacyCommissionLogRecord {
                id: 20,
                invite_user_id: 10,
                user_id: 50,
                trade_no: "T100".into(),
                order_amount: Some(990),
                get_amount: Some(99),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            LegacyCommissionLogRecord {
                id: 21,
                invite_user_id: 10,
                user_id: 50,
                trade_no: "T100".into(),
                order_amount: Some(990),
                get_amount: Some(99),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        gift_card_templates: vec![LegacyGiftCardTemplateRecord {
            id: 1,
            name: "Gift".into(),
            description: None,
            template_type: 1,
            status: true,
            conditions: json!(null),
            rewards: json!({ "balance": 100 }),
            limits: json!(null),
            special_config: json!(null),
            icon: None,
            background_image: None,
            theme_color: None,
            sort: Some(0),
            admin_id: 10,
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        gift_card_codes: vec![LegacyGiftCardCodeRecord {
            id: 2,
            template_id: 1,
            code: "GC-1".into(),
            batch_id: None,
            status: Some(0),
            user_id: None,
            used_at: None,
            expires_at: None,
            actual_rewards: json!(null),
            usage_count: Some(0),
            max_usage: Some(1),
            metadata: json!(null),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        gift_card_usages: vec![LegacyGiftCardUsageRecord {
            id: 3,
            code_id: 2,
            template_id: 1,
            user_id: 50,
            invite_user_id: Some(10),
            rewards_given: json!({ "balance": 100 }),
            invite_rewards: json!(null),
            user_level_at_use: None,
            plan_id_at_use: Some(7),
            multiplier_applied: Some(1.5),
            multiplier_bps: None,
            ip_address: None,
            user_agent: None,
            notes: None,
            created_at: Some(1_700_000_000),
        }],
        tickets: vec![LegacyTicketRecord {
            id: 30,
            user_id: 50,
            subject: "help".into(),
            level: Some(1),
            status: Some(0),
            reply_status: Some(1),
            last_reply_user_id: Some(10),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        ticket_messages: vec![
            LegacyTicketMessageRecord {
                id: 31,
                user_id: 10,
                ticket_id: 30,
                message: "admin reply".into(),
                created_at: Some(1_700_000_100),
                updated_at: None,
            },
            LegacyTicketMessageRecord {
                id: 32,
                user_id: 50,
                ticket_id: 30,
                message: "user follow-up".into(),
                created_at: Some(1_700_000_200),
                updated_at: None,
            },
        ],
        notices: vec![LegacyNoticeRecord {
            id: 40,
            sort: Some(1),
            title: "n".into(),
            content: "c".into(),
            show: Some(true),
            img_url: None,
            tags: json!(["a", "b"]),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        knowledge: vec![LegacyKnowledgeRecord {
            id: 41,
            language: "zh-CN".into(),
            category: "faq".into(),
            title: "t".into(),
            body: "b".into(),
            sort: None,
            show: Some(true),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        mail_templates: vec![LegacyMailTemplateRecord {
            id: 42,
            name: "verify".into(),
            subject: "s".into(),
            content: "c".into(),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        subscribe_templates: vec![LegacySubscribeTemplateRecord {
            id: 43,
            name: "clash".into(),
            content: Some("tpl".into()),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        // Mail logs have NO retention upstream: even the old row imports.
        mail_logs: vec![
            LegacyMailLogRecord {
                id: 44,
                email: "a@example.com".into(),
                subject: "s".into(),
                template_name: "verify".into(),
                error: None,
                created_at: Some(recent),
                updated_at: None,
            },
            LegacyMailLogRecord {
                id: 45,
                email: "b@example.com".into(),
                subject: "s".into(),
                template_name: "verify".into(),
                error: Some("smtp fail".into()),
                created_at: Some(old_audit),
                updated_at: None,
            },
        ],
        stats: vec![LegacyStatRecord {
            id: 46,
            record_at: Some(recent),
            record_type: Some("d".into()),
            order_count: Some(2),
            order_total: Some(1980),
            commission_count: Some(1),
            commission_total: Some(99),
            paid_count: Some(1),
            paid_total: Some(990),
            register_count: Some(2),
            invite_count: Some(0),
            transfer_used_total: json!("123456"),
            created_at: Some(1_700_000_000),
            updated_at: None,
        }],
        stat_users: vec![
            LegacyStatUserRecord {
                id: 47,
                user_id: 50,
                server_rate: Some(1.5),
                server_rate_bps: None,
                u: Some(1),
                d: Some(2),
                record_type: Some("d".into()),
                record_at: Some(recent),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Older than 2 months → skipped by retention.
            LegacyStatUserRecord {
                id: 48,
                user_id: 50,
                server_rate: Some(1.0),
                server_rate_bps: None,
                u: Some(1),
                d: Some(2),
                record_type: Some("d".into()),
                record_at: Some(old_stat),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Inside the server-stat window but outside the separate
            // 7-day stat_users window → skipped by retention.
            LegacyStatUserRecord {
                id: 58,
                user_id: 50,
                server_rate: Some(1.0),
                server_rate_bps: None,
                u: Some(1),
                d: Some(2),
                record_type: Some("d".into()),
                record_at: Some(thirty_days_ago),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Owner gone → skipped.
            LegacyStatUserRecord {
                id: 49,
                user_id: 9999,
                server_rate: Some(1.0),
                server_rate_bps: None,
                u: Some(1),
                d: Some(2),
                record_type: Some("d".into()),
                record_at: Some(recent),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        stat_servers: vec![
            LegacyStatServerRecord {
                id: 50,
                server_id: 9,
                server_type: "vless".into(),
                u: Some(3),
                d: Some(4),
                record_type: Some("d".into()),
                record_at: Some(recent),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            LegacyStatServerRecord {
                id: 51,
                server_id: 9,
                server_type: "vless".into(),
                u: Some(3),
                d: Some(4),
                record_type: Some("d".into()),
                record_at: Some(old_stat),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            // Regression: server stats keep ~2 months even though user
            // stats keep only 7 days; both rows must import.
            LegacyStatServerRecord {
                id: 59,
                server_id: 9,
                server_type: "vless".into(),
                u: Some(3),
                d: Some(4),
                record_type: Some("d".into()),
                record_at: Some(thirty_days_ago),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
            LegacyStatServerRecord {
                id: 60,
                server_id: 9,
                server_type: "vless".into(),
                u: Some(3),
                d: Some(4),
                record_type: Some("d".into()),
                record_at: Some(sixty_days_ago),
                created_at: Some(1_700_000_000),
                updated_at: None,
            },
        ],
        traffic_reset_logs: vec![
            LegacyTrafficResetLogRecord {
                id: 52,
                user_id: 50,
                reset_type: "monthly".into(),
                reset_time: Some(recent),
                old_upload: Some(10),
                old_download: Some(20),
                old_total: Some(30),
                new_upload: Some(0),
                new_download: Some(0),
                new_total: Some(0),
                trigger_source: "cron".into(),
                metadata: json!(null),
                created_at: Some(recent),
                updated_at: None,
            },
            LegacyTrafficResetLogRecord {
                id: 53,
                user_id: 9999,
                reset_type: "monthly".into(),
                reset_time: Some(recent),
                old_upload: Some(10),
                old_download: Some(20),
                old_total: Some(30),
                new_upload: Some(0),
                new_download: Some(0),
                new_total: Some(0),
                trigger_source: "cron".into(),
                metadata: json!(null),
                created_at: Some(recent),
                updated_at: None,
            },
        ],
        admin_audit_logs: vec![
            LegacyAdminAuditLogRecord {
                id: 54,
                admin_id: 10,
                action: "user.update".into(),
                method: "PUT".into(),
                uri: "/api/user/50".into(),
                request_data: json!({ "banned": true }),
                ip: Some("203.0.113.7".into()),
                created_at: Some(recent),
                updated_at: None,
            },
            // Older than 3 months → skipped by retention.
            LegacyAdminAuditLogRecord {
                id: 55,
                admin_id: 10,
                action: "user.update".into(),
                method: "PUT".into(),
                uri: "/api/user/50".into(),
                request_data: json!(null),
                ip: None,
                created_at: Some(old_audit),
                updated_at: None,
            },
        ],
        access_tokens: vec![
            LegacyAccessTokenRecord {
                id: 56,
                tokenable_type: None,
                tokenable_id: 50,
                name: "web".into(),
                token: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
                abilities: json!(["*"]),
                last_used_at: Some(recent),
                expires_at: None,
                created_at: Some(recent),
                updated_at: None,
            },
            LegacyAccessTokenRecord {
                id: 57,
                tokenable_type: None,
                tokenable_id: 9999,
                name: "web".into(),
                token: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                abilities: json!(["*"]),
                last_used_at: None,
                expires_at: None,
                created_at: Some(recent),
                updated_at: None,
            },
        ],
        machine_load_history: vec![
            LegacyMachineLoadRecord {
                id: 90,
                machine_id: 4,
                cpu: Some(45.0),
                cpu_bps: None,
                mem_total: Some(1000),
                mem_used: Some(500),
                disk_total: Some(2000),
                disk_used: Some(1000),
                net_in_speed: Some(1234.6),
                net_out_speed: Some(5678.4),
                recorded_at: Some(recent),
                created_at: Some(recent),
                updated_at: None,
            },
            LegacyMachineLoadRecord {
                id: 91,
                machine_id: 4,
                cpu: Some(10.0),
                cpu_bps: None,
                mem_total: Some(1000),
                mem_used: Some(500),
                disk_total: Some(2000),
                disk_used: Some(1000),
                net_in_speed: None,
                net_out_speed: None,
                recorded_at: Some(old_load),
                created_at: Some(old_load),
                updated_at: None,
            },
            LegacyMachineLoadRecord {
                id: 92,
                machine_id: 9999,
                cpu: Some(10.0),
                cpu_bps: None,
                mem_total: Some(1000),
                mem_used: Some(500),
                disk_total: Some(2000),
                disk_used: Some(1000),
                net_in_speed: None,
                net_out_speed: None,
                recorded_at: Some(recent),
                created_at: Some(recent),
                updated_at: None,
            },
        ],
        plugins: vec![
            json!({ "id": 1, "code": "foo" }),
            json!({ "id": 2, "code": "bar" }),
        ],
        retention_cutoffs: std::collections::BTreeMap::from([
            ("stat_users".to_string(), Some(now - 7 * 86400)),
            ("stat_servers".to_string(), Some(now - 61 * 86400)),
        ]),
        ..Default::default()
    };

    let summary = store
        .import_legacy_bundle(bundle, vec![], false)
        .await
        .unwrap();

    // --- Summary counters ---------------------------------------------------
    assert_eq!(summary.routes_imported, 1);
    assert_eq!(summary.machines_imported, 1);
    assert_eq!(summary.plans_imported, 2);
    assert_eq!(summary.servers_imported, 1);
    assert_eq!(summary.users_imported, 2);
    assert_eq!(summary.payments_imported, 1);
    assert_eq!(summary.coupons_imported, 2);
    assert_eq!(summary.coupon_codes_rewritten.len(), 1);
    assert_eq!(summary.invite_codes_imported, 1);
    assert_eq!(summary.orders_imported, 4);
    assert!(summary.sentinel_plan_created);
    assert_eq!(summary.orders_orphan_plan_remapped.len(), 1);
    assert_eq!(summary.orders_orphan_plan_remapped[0].order_id, 100);
    assert_eq!(summary.orders_orphan_plan_remapped[0].missing_plan_id, 999);
    assert_eq!(summary.orders_callback_rewritten.len(), 1);
    assert_eq!(summary.orders_coupon_ref_skipped, 1);
    assert_eq!(summary.orders_payment_attempts_created, 3);
    assert_eq!(summary.commission_logs_imported, 2);
    assert_eq!(summary.commission_logs_flagged_legacy_duplicate, 1);
    assert_eq!(summary.gift_templates_imported, 1);
    assert_eq!(summary.gift_codes_imported, 1);
    assert_eq!(summary.gift_usages_imported, 1);
    assert_eq!(summary.tickets_imported, 1);
    assert_eq!(summary.ticket_messages_imported, 2);
    assert_eq!(summary.notices_imported, 1);
    assert_eq!(summary.knowledge_imported, 1);
    assert_eq!(summary.mail_templates_imported, 1);
    assert_eq!(summary.subscribe_templates_imported, 1);
    assert_eq!(summary.mail_logs_imported, 2); // no retention on mail logs
    assert_eq!(summary.stats_imported, 1);
    assert_eq!(summary.stat_users_imported, 1);
    assert_eq!(summary.stat_users_skipped_retention, 2);
    assert_eq!(summary.stat_users_skipped_missing_user, 1);
    assert_eq!(summary.stat_servers_imported, 3);
    assert_eq!(summary.stat_servers_skipped_retention, 1);
    assert_eq!(summary.traffic_reset_logs_imported, 1);
    assert_eq!(summary.traffic_reset_logs_skipped_missing_user, 1);
    assert_eq!(summary.audit_logs_imported, 1);
    assert_eq!(summary.audit_logs_skipped_retention, 1);
    assert_eq!(summary.sessions_imported, 1);
    assert_eq!(summary.sessions_skipped_missing_user, 1);
    assert_eq!(summary.machine_load_imported, 1);
    assert_eq!(summary.machine_load_skipped_retention, 1);
    assert_eq!(summary.machine_load_skipped_missing_machine, 1);
    assert_eq!(summary.plugins_skipped, 2);

    // --- Sentinel plan: hidden, unsellable, never visible -------------------
    let (s_name, s_show, s_sell, s_renew): (String, bool, bool, bool) =
        sqlx::query_as("SELECT name, show, sell, renew FROM v2_plan WHERE id = $1")
            .bind(ORPHAN_PLAN_SENTINEL_ID)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(s_name, "已删除套餐");
    assert!(!s_show && !s_sell && !s_renew);

    // --- Hidden plan preserved (not deleted, still hidden) ------------------
    let hidden_show: bool = sqlx::query_scalar("SELECT show FROM v2_plan WHERE id = 8")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!hidden_show);

    // --- Orders --------------------------------------------------------------
    let (o100_plan, o100_manual, o100_cb): (i64, bool, Option<String>) =
        sqlx::query_as("SELECT plan_id, manual_paid, callback_no FROM v2_order WHERE id = 100")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(o100_plan, ORPHAN_PLAN_SENTINEL_ID);
    assert!(o100_manual);
    assert_eq!(o100_cb, None);
    let (o101_period, o101_cb, o101_credit, o101_coupon): (
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT period, callback_no, surplus_credit, coupon_id FROM v2_order WHERE id = 101",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(o101_period, "monthly"); // legacy month_price normalized
    assert_eq!(o101_cb.as_deref(), Some("gw-1"));
    assert_eq!(o101_credit, Some(100)); // refund_amount alias
    assert_eq!(o101_coupon, Some(9));
    let o102_cb: Option<String> =
        sqlx::query_scalar("SELECT callback_no FROM v2_order WHERE id = 102")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(o102_cb.as_deref(), Some("gw-1-dup-102"));
    let o103_coupon: Option<i64> =
        sqlx::query_scalar("SELECT coupon_id FROM v2_order WHERE id = 103")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(o103_coupon, None);

    // --- Payment attempts backfilled for pending/processing orders ----------
    let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_order_payment_attempt")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 3);
    let (a_method, a_currency, a_payable): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT payment_method, currency, payable_amount FROM v2_order_payment_attempt WHERE order_id = 101",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(a_method, "Stripe");
    assert_eq!(a_currency.as_deref(), Some("CNY"));
    assert_eq!(a_payable, 990);

    // --- Coupons: newest keeps the code --------------------------------------
    let c8: String = sqlx::query_scalar("SELECT code FROM v2_coupon WHERE id = 8")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(c8, "SAVE10-dup-8");
    let c9: String = sqlx::query_scalar("SELECT code FROM v2_coupon WHERE id = 9")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(c9, "SAVE10");
    let c8_period: serde_json::Value =
        sqlx::query_scalar("SELECT limit_period FROM v2_coupon WHERE id = 8")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(c8_period, json!(["monthly", "yearly"]));
    let fee_bps: Option<i32> =
        sqlx::query_scalar("SELECT handling_fee_percent_bps FROM v2_payment WHERE id = 3")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(fee_bps, Some(250)); // 2.5% → 250 bps

    // --- Commission: lowest id wins ------------------------------------------
    let dup21: bool =
        sqlx::query_scalar("SELECT is_legacy_duplicate FROM v2_commission_log WHERE id = 21")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(dup21);
    let dup20: bool =
        sqlx::query_scalar("SELECT is_legacy_duplicate FROM v2_commission_log WHERE id = 20")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!dup20);

    // --- Gift chain ------------------------------------------------------------
    let mult_bps: i32 =
        sqlx::query_scalar("SELECT multiplier_bps FROM v2_gift_card_usage WHERE id = 3")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(mult_bps, 15_000); // 1.50 → 15000 bps

    // --- Tickets: is_admin derived from ownership -----------------------------
    let admin31: bool = sqlx::query_scalar("SELECT is_admin FROM v2_ticket_message WHERE id = 31")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(admin31); // author 10 != owner 50
    let admin32: bool = sqlx::query_scalar("SELECT is_admin FROM v2_ticket_message WHERE id = 32")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!admin32); // author 50 == owner 50

    // --- Stats: string transfer total parsed ----------------------------------
    let total: i64 = sqlx::query_scalar("SELECT transfer_used_total FROM v2_stat WHERE id = 46")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, 123_456);
    let rate_bps: i64 =
        sqlx::query_scalar("SELECT server_rate_bps FROM v2_stat_user WHERE id = 47")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rate_bps, 15_000);

    // --- Load history: CPU percent → bps ---------------------------------------
    let cpu_bps: i32 =
        sqlx::query_scalar("SELECT cpu_bps FROM v2_server_machine_load_history WHERE id = 90")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(cpu_bps, 4500); // 45.0% → 4500 bps
    let net_in: Option<i64> =
        sqlx::query_scalar("SELECT net_in_speed FROM v2_server_machine_load_history WHERE id = 90")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(net_in, Some(1235)); // 1234.6 rounded

    // --- Retention skips left no rows behind -----------------------------------
    for (table, id) in [
        ("v2_stat_user", 48),
        ("v2_stat_user", 49),
        ("v2_stat_server", 51),
        ("v2_traffic_reset_logs", 53),
        ("v2_admin_audit_log", 55),
        ("personal_access_tokens", 57),
        ("v2_server_machine_load_history", 91),
        ("v2_server_machine_load_history", 92),
    ] {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE id = {id}"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 0, "{table} id={id} should have been skipped");
    }
    // No plugin rows were imported.
    let plugin_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_plugins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(plugin_rows, 0);

    // --- Re-import: idempotent, bundle-authoritative for money, write-once ---
    // --- for the machine token. ----------------------------------------------
    // Same bundle, but the machine token "rotated" and order 101 repriced.
    let mut bundle2 = LegacyMigrationBundle {
        ..Default::default()
    };
    bundle2.server_machines = vec![LegacyServerMachineRecord {
        id: 4,
        name: "tokyo-1".into(),
        token: "rotated-token".into(),
        notes: None,
        is_active: Some(true),
        last_seen_at: None,
        load_status: json!(null),
        created_at: None,
        updated_at: None,
    }];
    bundle2.coupons = vec![
        LegacyCouponRecord {
            id: 8,
            code: "SAVE10".into(),
            name: "old".into(),
            coupon_type: 2,
            value: 10,
            show: Some(true),
            limit_use: None,
            limit_use_with_user: None,
            limit_plan_ids: json!(null),
            limit_period: json!(null),
            started_at: Some(1_700_000_000),
            ended_at: Some(1_735_689_600),
            created_at: None,
            updated_at: None,
        },
        LegacyCouponRecord {
            id: 9,
            code: "SAVE10".into(),
            name: "new".into(),
            coupon_type: 2,
            value: 10,
            show: Some(true),
            limit_use: None,
            limit_use_with_user: None,
            limit_plan_ids: json!(null),
            limit_period: json!(null),
            started_at: Some(1_700_000_000),
            ended_at: Some(1_735_689_600),
            created_at: None,
            updated_at: None,
        },
    ];
    bundle2.orders = vec![LegacyOrderRecord {
        id: 101,
        invite_user_id: Some(10),
        user_id: 50,
        plan_id: 7,
        coupon_id: Some(9),
        payment_id: Some(3),
        order_type: 1,
        period: "monthly".into(),
        trade_no: "T101".into(),
        callback_no: Some("gw-1".into()),
        total_amount: Some(1990),
        handling_amount: None,
        discount_amount: None,
        surplus_amount: None,
        surplus_credit: None,
        refund_amount: None,
        balance_amount: None,
        surplus_order_ids: json!(null),
        status: Some(0),
        commission_status: Some(0),
        commission_balance: Some(0),
        actual_commission_balance: None,
        paid_at: None,
        created_at: None,
        updated_at: None,
    }];
    // BJ-L1: explicit null cutoffs are keep-all. The four rows the
    // first import skipped by retention (stat_user 48, stat_server 51,
    // audit log 55, load history 91) must import on re-import when the
    // manifest says keep-all for their kinds, instead of the importer
    // deriving the canonical cutoff and skipping them again.
    bundle2.stat_users = vec![LegacyStatUserRecord {
        id: 48,
        user_id: 50,
        server_rate: Some(1.0),
        server_rate_bps: None,
        u: Some(1),
        d: Some(2),
        record_type: Some("d".into()),
        record_at: Some(old_stat),
        created_at: Some(1_700_000_000),
        updated_at: None,
    }];
    bundle2.stat_servers = vec![LegacyStatServerRecord {
        id: 51,
        server_id: 9,
        server_type: "vless".into(),
        u: Some(3),
        d: Some(4),
        record_type: Some("d".into()),
        record_at: Some(old_stat),
        created_at: Some(1_700_000_000),
        updated_at: None,
    }];
    bundle2.admin_audit_logs = vec![LegacyAdminAuditLogRecord {
        id: 55,
        admin_id: 10,
        action: "user.update".into(),
        method: "PUT".into(),
        uri: "/api/user/50".into(),
        request_data: json!(null),
        ip: None,
        created_at: Some(old_audit),
        updated_at: None,
    }];
    bundle2.machine_load_history = vec![LegacyMachineLoadRecord {
        id: 91,
        machine_id: 4,
        cpu: Some(10.0),
        cpu_bps: None,
        mem_total: Some(1000),
        mem_used: Some(500),
        disk_total: Some(2000),
        disk_used: Some(1000),
        net_in_speed: None,
        net_out_speed: None,
        recorded_at: Some(old_load),
        created_at: Some(old_load),
        updated_at: None,
    }];
    bundle2.retention_cutoffs = std::collections::BTreeMap::from([
        ("stat_users".to_string(), None),
        ("stat_servers".to_string(), None),
        ("admin_audit_logs".to_string(), None),
        ("machine_load_history".to_string(), None),
    ]);
    let summary2 = store
        .import_legacy_bundle(bundle2, vec![], true)
        .await
        .unwrap();
    assert_eq!(summary2.stat_users_imported, 1);
    assert_eq!(summary2.stat_users_skipped_retention, 0);
    assert_eq!(summary2.stat_servers_imported, 1);
    assert_eq!(summary2.stat_servers_skipped_retention, 0);
    assert_eq!(summary2.audit_logs_imported, 1);
    assert_eq!(summary2.audit_logs_skipped_retention, 0);
    assert_eq!(summary2.machine_load_imported, 1);
    assert_eq!(summary2.machine_load_skipped_retention, 0);
    for (table, id) in [
        ("v2_stat_user", 48),
        ("v2_stat_server", 51),
        ("v2_admin_audit_log", 55),
        ("v2_server_machine_load_history", 91),
    ] {
        let n: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COUNT(*) FROM {table} WHERE id = {id}"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "{table} id={id} must import under keep-all");
    }
    // No second rewrite of the already-rewritten coupon code.
    assert_eq!(summary2.coupon_codes_rewritten.len(), 0);
    let c8_again: String = sqlx::query_scalar("SELECT code FROM v2_coupon WHERE id = 8")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(c8_again, "SAVE10-dup-8");
    // Machine token is write-once: the rotated bundle value did NOT win.
    let token: String = sqlx::query_scalar("SELECT token FROM v2_server_machine WHERE id = 4")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(token, "machine-token-4");
    // Order money follows the bundle on re-import.
    let total_again: i64 = sqlx::query_scalar("SELECT total_amount FROM v2_order WHERE id = 101")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total_again, 1990);

    teardown_isolated_schema(pool, "test_reg_v2b_step3").await;
}

// WS2 step 3: an order with an unknown period fails loudly instead of being
// coerced into a money state. UNVERIFIED execution (see above).
#[tokio::test]
async fn pg_migrate_from_v2b_step3_unknown_period_fails_loudly() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_step3_period").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());

    fn user(id: i64, email: &str) -> LegacyUserRecord {
        LegacyUserRecord {
            id: Some(id),
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: email.into(),
            password: "x".into(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: None,
            commission_rate: None,
            commission_auto_check: None,
            commission_balance: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Some("550e8400-e29b-41d4-a716-446655440000".into()),
            token: Some("0123456789abcdef0123456789abcdef".into()),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: None,
            last_online_at: None,
            remind_expire: None,
            remind_traffic: None,
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: None,
            remarks: None,
            created_at: None,
            updated_at: None,
        }
    }

    let bundle = LegacyMigrationBundle {
        users: vec![user(50, "buyer@example.com")],
        orders: vec![LegacyOrderRecord {
            id: 100,
            invite_user_id: None,
            user_id: 50,
            plan_id: 7,
            coupon_id: None,
            payment_id: None,
            order_type: 1,
            period: "bogus_period".into(),
            trade_no: "T100".into(),
            callback_no: None,
            total_amount: Some(990),
            handling_amount: None,
            discount_amount: None,
            surplus_amount: None,
            surplus_credit: None,
            refund_amount: None,
            balance_amount: None,
            surplus_order_ids: json!(null),
            status: Some(0),
            commission_status: Some(0),
            commission_balance: Some(0),
            actual_commission_balance: None,
            paid_at: None,
            created_at: None,
            updated_at: None,
        }],
        ..Default::default()
    };
    let err = store
        .import_legacy_bundle(bundle, vec![], false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("bogus_period"),
        "error must name the bad period: {err}"
    );
    // Nothing was committed (single transaction).
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_order")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);

    teardown_isolated_schema(pool, "test_reg_v2b_step3_period").await;
}

// WS2 step 2b: a v2 chunked bundle directory (exporter shape, users/orders
// split across 2 chunks each, 2 quarantine rows) loads through
// `load_v2_bundle_dir` and imports through the existing single-transaction
// importer: ids preserved, the orphan order lands on the sentinel plan,
// quarantined rows never reach the database, and re-importing the same
// merged bundle converges (no duplicated users/orders). UNVERIFIED
// execution (see the header note): no TEST_DATABASE_URL in this sandbox,
// so this test early-returns there; it is compile-verified only and MUST
// be run against real Postgres in staging before it can be called passing.
#[tokio::test]
async fn pg_migrate_from_v2b_chunked_dir_imports_and_reimport_converges() {
    let Some(pool) = connect_isolated_schema("test_reg_v2b_step2b").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let store = PgRedisOpsCliStore::new(pool.clone(), RuntimeRedisCache::disabled());

    // Build the bundle directory with raw JSON (the exact shape the
    // exporter emits), in a temp dir that is removed afterwards.
    let dir = std::env::temp_dir().join(format!("xboard-v2b-pg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    fn user_json(id: i64, email: &str, plan_id: i64) -> serde_json::Value {
        json!({
            "id": id, "invite_user_id": null, "parent_id": null,
            "telegram_id": null, "email": email,
            "password": "$2y$10$syntheticbcryptHashForTestOnly000000000000",
            "password_algo": null, "password_salt": null,
            "balance": 0, "discount": null, "commission_type": 0,
            "commission_rate": null, "commission_auto_check": true,
            "commission_balance": 0, "t": null, "u": 0, "d": 0,
            "transfer_enable": 107374182400_i64, "banned": false,
            "is_admin": false, "is_staff": false,
            "last_login_at": null, "last_login_ip": "1.2.3.4",
            "uuid": format!("550e8400-e29b-41d4-a716-44665544{id:04}"),
            "token": format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaa{id:04}"),
            "group_id": 1, "plan_id": plan_id,
            "speed_limit": null, "device_limit": null, "online_count": 0,
            "remind_expire": true, "remind_traffic": true,
            "expired_at": null, "next_reset_at": null, "last_reset_at": null,
            "reset_count": 0, "remarks": null,
            "created_at": 1700000000, "updated_at": 1700000000
        })
    }

    fn order_json(id: i64, user_id: i64, plan_id: i64, trade_no: &str) -> serde_json::Value {
        json!({
            "id": id, "invite_user_id": null, "user_id": user_id,
            "plan_id": plan_id, "coupon_id": null, "payment_id": null,
            "type": 1, "period": "monthly", "trade_no": trade_no,
            "callback_no": null, "total_amount": 1000,
            "handling_amount": 0, "discount_amount": 0, "surplus_amount": 0,
            "surplus_credit": 0, "balance_amount": 0,
            "surplus_order_ids": null, "status": 3, "commission_status": 0,
            "commission_balance": 0, "actual_commission_balance": null,
            "paid_at": 1700000100, "created_at": 1700000000,
            "updated_at": 1700000000
        })
    }

    fn write_chunk(
        dir: &std::path::Path,
        kind: &str,
        name: &str,
        lines: &[serde_json::Value],
    ) -> serde_json::Value {
        let content: String = lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap() + "\n")
            .collect();
        std::fs::write(dir.join(name), &content).unwrap();
        let mut min_id: Option<i64> = None;
        let mut max_id: Option<i64> = None;
        for v in lines {
            if let Some(id) = v
                .get("id")
                .or_else(|| v.get("source_id"))
                .and_then(serde_json::Value::as_i64)
            {
                min_id = Some(min_id.map_or(id, |m: i64| m.min(id)));
                max_id = Some(max_id.map_or(id, |m: i64| m.max(id)));
            }
        }
        let hash = {
            use sha2::{Digest, Sha256};
            hex::encode(Sha256::digest(content.as_bytes()))
        };
        json!({
            "kind": kind, "path": name, "rows": lines.len(),
            "sha256": hash, "min_id": min_id, "max_id": max_id
        })
    }

    // R-M6: the importer fails the load when no bundle.json hash is
    // claimed, so hash the exact bytes written and record them in the
    // manifest (the exporter shape: `manifest.bundle_json_sha256`).
    let bundle_content = serde_json::to_string_pretty(&json!({
        "settings": {"app_name": "TestPanel"},
        "server_groups": [{"id": 1, "name": "Default",
            "created_at": 1700000000, "updated_at": 1700000100}],
        "plans": [{"id": 7, "group_id": 1, "transfer_enable": 100,
            "name": "Pro", "month_price": 990,
            "created_at": 1700000000, "updated_at": 1700000200}],
        "servers": []
    }))
    .unwrap();
    let bundle_json_sha256 = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bundle_content.as_bytes()))
    };
    std::fs::write(dir.join("bundle.json"), &bundle_content).unwrap();
    let f_users1 = write_chunk(
        &dir,
        "users",
        "users.000001.jsonl",
        &[
            user_json(50, "alice@example.com", 7),
            user_json(51, "bob@example.com", 7),
        ],
    );
    let f_users2 = write_chunk(
        &dir,
        "users",
        "users.000002.jsonl",
        &[user_json(52, "carol@example.com", 7)],
    );
    let f_orders1 = write_chunk(
        &dir,
        "orders",
        "orders.000001.jsonl",
        &[
            order_json(101, 50, 7, "T101"),
            order_json(102, 51, 7, "T102"),
        ],
    );
    let f_orders2 = write_chunk(
        &dir,
        "orders",
        "orders.000002.jsonl",
        &[order_json(103, 50, 999, "T103")],
    );
    let f_q = write_chunk(
        &dir,
        "quarantine",
        "quarantine.000001.jsonl",
        &[
            json!({"kind": "users", "source_id": 77,
                "reason": "duplicate_email",
                "row": {"id": 77, "email": "quarantined@example.com"}}),
            json!({"kind": "orders", "source_id": 201,
                "reason": "dangling_user_id",
                "row": {"id": 201, "user_id": 9999}}),
        ],
    );
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&json!({
            "bundle_format_version": 2,
            "bundle_json_sha256": bundle_json_sha256,
            "tool": "export_mysql.py", "tool_version": "1.0.0",
            "exported_at": "2026-12-07T00:00:00+00:00",
            "kinds": {
                "settings": {"source": 1, "exported": 1, "quarantined": 0,
                    "dropped_retention": 0, "dropped_other": 0,
                    "malformed": 0, "resumed": 0,
                    "file": "bundle.json", "rows_in_bundle_json": 1},
                "server_groups": {"source": 1, "exported": 1,
                    "quarantined": 0, "dropped_retention": 0,
                    "dropped_other": 0, "malformed": 0, "resumed": 0,
                    "file": "bundle.json", "rows_in_bundle_json": 1},
                "plans": {"source": 1, "exported": 1, "quarantined": 0,
                    "dropped_retention": 0, "dropped_other": 0,
                    "malformed": 0, "resumed": 0,
                    "file": "bundle.json", "rows_in_bundle_json": 1},
                "servers": {"source": 0, "exported": 0, "quarantined": 0,
                    "dropped_retention": 0, "dropped_other": 0,
                    "malformed": 0, "resumed": 0,
                    "file": "bundle.json", "rows_in_bundle_json": 0},
                "users": {"source": 3, "exported": 3, "quarantined": 1,
                    "dropped_retention": 0, "dropped_other": 0,
                    "malformed": 0, "resumed": 0,
                    "files": ["users.000001.jsonl", "users.000002.jsonl"],
                    "min_id": 50, "max_id": 52},
                "orders": {"source": 3, "exported": 3, "quarantined": 1,
                    "dropped_retention": 0, "dropped_other": 0,
                    "malformed": 0, "resumed": 0,
                    "files": ["orders.000001.jsonl", "orders.000002.jsonl"],
                    "min_id": 101, "max_id": 103}
            },
            "files": [f_users1, f_users2, f_orders1, f_orders2, f_q],
            "quarantine": {"count": 2,
                "files": ["quarantine.000001.jsonl"],
                "reasons": {"duplicate_email": 1, "dangling_user_id": 1}},
            "orphans": {"orders_missing_plan":
                [{"order_id": 103, "missing_plan_id": 999}],
                "orders_missing_user_quarantined": [201]},
            "resumed_from": null
        }))
        .unwrap(),
    )
    .unwrap();

    let loaded = load_v2_bundle_dir(&dir).expect("test bundle loads");
    assert_eq!(loaded.bundle.users.len(), 3);
    assert_eq!(loaded.bundle.orders.len(), 3);
    assert_eq!(loaded.quarantine_rows.len(), 2);
    assert_eq!(loaded.chunks_loaded, 4);
    // 5 manifest-listed files plus bundle.json itself (R-M6:
    // `bundle_json_sha256`) — the same count the `load_v2_bundle_dir`
    // unit test asserts for the identical fixture shape.
    assert_eq!(loaded.files_verified, 6);

    let summary = store
        .import_legacy_bundle(loaded.bundle.clone(), vec![], false)
        .await
        .unwrap();
    assert_eq!(summary.users_imported, 3);
    assert_eq!(summary.users_id_preserved, 3);
    assert_eq!(summary.orders_imported, 3);
    assert_eq!(summary.orders_orphan_plan_remapped.len(), 1);
    assert!(summary.sentinel_plan_created);

    let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_user")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count, 3);
    let order_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_order")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(order_count, 3);
    // The orphan order points at the sentinel, not at the deleted plan.
    let orphan_plan: i64 = sqlx::query_scalar("SELECT plan_id FROM v2_order WHERE id = 103")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(orphan_plan, ORPHAN_PLAN_SENTINEL_ID);
    let sentinel_name: String = sqlx::query_scalar("SELECT name FROM v2_plan WHERE id = 0")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sentinel_name, "已删除套餐");
    // Quarantined rows never reached the database.
    let quarantined_users: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM v2_user WHERE email = 'quarantined@example.com'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(quarantined_users, 0);
    let quarantined_orders: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM v2_order WHERE id = 201")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(quarantined_orders, 0);

    // M23: re-importing over existing rows without --force refuses.
    let refused = store
        .import_legacy_bundle(loaded.bundle.clone(), vec![], false)
        .await;
    assert!(refused.is_err(), "re-import without --force must refuse");
    // Re-import the same merged bundle under --force: bundle-authoritative
    // upserts must converge, not duplicate — same row counts, one sentinel.
    let _summary2 = store
        .import_legacy_bundle(loaded.bundle, vec![], true)
        .await
        .unwrap();
    let user_count2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_user")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(user_count2, 3);
    let order_count2: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_order")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(order_count2, 3);
    let sentinel_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_plan WHERE id = 0")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(sentinel_count, 1);

    let _ = std::fs::remove_dir_all(&dir);
    teardown_isolated_schema(pool, "test_reg_v2b_step2b").await;
}

/// Audit #24: the other traffic-report routes (`v1_tidalab_submit`,
/// `v2_report`, UniProxy push) call `process_traffic_typed` directly with
/// a caller-computed count — the count must be group-filtered INSIDE
/// `process_traffic_typed`, not trusted from the caller. A node in group
/// g1 reporting an in-group user, an in-group idle (0,0) user, an out-group
/// user and phantom IDs, with a deliberately inflated caller count of 99,
/// must record an online-user count of 2.
#[tokio::test]
async fn pg_traffic_typed_reported_count_filtered_in_service() {
    let Some(pool) = connect_isolated_schema("test_reg_traffic_typed_24").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    let group_in: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g-in') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let group_out: i64 =
        sqlx::query_scalar("INSERT INTO v2_server_group (name) VALUES ('g-out') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    let user_in: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('in24@example.com', 'h', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', '44444444-4444-4444-8444-444444444444', $1) RETURNING id",
    )
    .bind(group_in)
    .fetch_one(&pool)
    .await
    .unwrap();
    let user_idle_in: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('idle24@example.com', 'h', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', '55555555-5555-4555-8555-555555555555', $1) RETURNING id",
    )
    .bind(group_in)
    .fetch_one(&pool)
    .await
    .unwrap();
    let user_out: i64 = sqlx::query_scalar(
        "INSERT INTO v2_user (email, password, token, uuid, group_id) VALUES ('out24@example.com', 'h', 'cccccccccccccccccccccccccccccccc', '66666666-6666-4666-8666-666666666666', $1) RETURNING id",
    )
    .bind(group_out)
    .fetch_one(&pool)
    .await
    .unwrap();
    let node: Server = sqlx::query_as(
        r#"
        INSERT INTO v2_server (type, group_ids, route_ids, name, rate_bps, tags, host, port, server_port, protocol_settings)
        VALUES ('vless', $1, '[]'::jsonb, 'N-T24', 10000, '[]'::jsonb, 'n1.example.com', '443', 443, '{}'::jsonb)
        RETURNING *
        "#,
    )
    .bind(Json(vec![group_in]))
    .fetch_one(&pool)
    .await
    .unwrap();

    let settings = SettingService::new(pool.clone(), RuntimeRedisCache::disabled());
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let registry = NodeRegistry::new();
    let store = Arc::new(PgRedisServerNodeStore::new(
        pool.clone(),
        RuntimeRedisCache::disabled(),
    ));
    let svc = ServerNodeService::new(settings, devices, registry, store);

    let applied = svc
        .process_traffic_typed(
            &node,
            vec![
                (user_in, 1000, 2000),
                (user_idle_in, 0, 0),
                (user_out, 3000, 4000),
                (999999, 500, 500),
                (888888, 0, 0),
            ],
            99,
            None,
        )
        .await
        .expect("traffic report must process");
    assert!(applied);

    let online: Option<i32> = sqlx::query_scalar(
        "SELECT online_user_count FROM v2_server_runtime_state WHERE server_id = $1",
    )
    .bind(node.id)
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(online, Some(2), "only in-group users count, idle included");

    teardown_isolated_schema(pool, "test_reg_traffic_typed_24").await;
}

/// Audit #25: an outbox event older than 5 minutes for a CONNECTED node
/// must be logged (count + node id + event), not silently skipped. The
/// fresh event in the same drain is still delivered; the expired row stays
/// pending (the hourly janitor deletes it later) and the warn log line
/// names it.
#[tokio::test]
async fn pg_ws_outbox_expired_event_is_logged_not_silently_dropped() {
    let Some(pool) = connect_isolated_schema("test_reg_ws_outbox_25").await else {
        return;
    };
    apply_all_migrations(&pool).await;

    #[derive(Clone)]
    struct CaptureWriter(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let producer = NodeRegistry::new().with_pg_outbox(pool.clone());
    assert!(
        producer
            .send_or_enqueue_node_event(78, "sync.config", json!({ "ver": 3 }))
            .await
    );
    assert!(
        producer
            .send_or_enqueue_node_event(78, "sync.config.stale", json!({ "ver": 2 }))
            .await
    );
    sqlx::query(
        "UPDATE v2_ws_node_outbox SET created_at = NOW() - INTERVAL '10 minutes' WHERE node_id = 78 AND event = 'sync.config.stale'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let replica = NodeRegistry::new().with_pg_outbox(pool.clone());
    let (tx_live, mut rx_live) = mpsc::channel::<String>(4);
    replica.register_node(78, 1, tx_live);

    let captured = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let writer_buf = captured.clone();
    let subscriber = tracing_subscriber::fmt::Subscriber::builder()
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || CaptureWriter(writer_buf.clone()))
        .finish();
    // R3 (test bug): `with_default` only sets the dispatcher while the
    // closure runs — the closure merely CREATES the future, so the
    // guard was dropped before the future was ever polled and the warn
    // log never reached the capture writer. Hold a `set_default` guard
    // across the await instead (production code was correct: the drain
    // ran, the frame parsed, the expired row stayed pending).
    let _log_guard = tracing::dispatcher::set_default(&tracing::Dispatch::new(subscriber));
    let delivered = replica.drain_outbox_for_connected_nodes().await;
    drop(_log_guard);
    assert_eq!(delivered, 1, "only the fresh event is delivered");

    let frame = tokio::time::timeout(Duration::from_secs(1), rx_live.recv())
        .await
        .unwrap()
        .expect("fresh event must be received");
    // The frame is single-encoded JSON from `format_node_frame`
    // (`{"event":"sync.config","data":{"ver":3},...}`) — parse it and
    // assert the fields, like the sibling outbox test does. (The old
    // assertion matched `\"sync.config\"` substrings, i.e. a
    // double-encoded frame, which the drain path never produces.)
    let parsed: serde_json::Value =
        serde_json::from_str(&frame).expect("outbox frame must be JSON");
    assert_eq!(parsed["event"], "sync.config");
    assert_eq!(parsed["data"]["ver"], 3);

    let expired_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM v2_ws_node_outbox WHERE node_id = 78 AND delivered_at IS NULL AND event = 'sync.config.stale'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(expired_pending, 1, "expired row stays pending, not deleted");

    let logs = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("expired undelivered")
            && logs.contains("sync.config.stale")
            && logs.contains("node 78"),
        "drain must log the expired event with node id and event name; captured logs:\n{logs}"
    );

    teardown_isolated_schema(pool, "test_reg_ws_outbox_25").await;
}
