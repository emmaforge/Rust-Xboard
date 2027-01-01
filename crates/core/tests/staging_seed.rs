//! Real staging SQL against an isolated schema, including refresh and cleanup.
#[path = "support/pg.rs"]
mod pg;

use std::{fs, path::Path, process::Command};

#[tokio::test]
async fn staging_seed_preserves_unmarked_data_and_all_demo_sections() {
    let Some(pool) = pg::test_pool("test_staging_seed").await else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("xboard-seed-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/seed-staging");
    let output = Command::new("python3")
        .arg(src.join("generate_seed.py"))
        .current_dir(&dir)
        .env_remove("SEED_PASSWORD")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seed = fs::read_to_string(dir.join("seed.sql")).unwrap();
    let cleanup = fs::read_to_string(dir.join("cleanup.sql")).unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(
        cleanup,
        fs::read_to_string(src.join("cleanup.sql"))
            .unwrap()
            .replace("\r\n", "\n")
    );
    sqlx::raw_sql(r#"
        INSERT INTO v2_user(email, password, token, uuid, is_admin)
        VALUES ('owner@example.org', 'dummy', gen_random_uuid()::text, gen_random_uuid(), true),
               ('test-other@example.com', 'dummy', gen_random_uuid()::text, gen_random_uuid(), false);
        INSERT INTO v2_user_login_log(email,ip) VALUES ('test-other@example.com','203.0.113.31');
        INSERT INTO v2_stat(record_at,record_type,paid_total)
        VALUES (date_trunc('day', now(), 'UTC'), 'd', 1234567);
        INSERT INTO v2_server("type",name,host,port,server_port)
        VALUES ('vless','test-node-other','203.0.113.44','443',443);
    "#).execute(&pool).await.unwrap();
    let counts = "SELECT ARRAY[(SELECT count(*) FROM v2_plan), (SELECT count(*) FROM v2_server),
        (SELECT count(*) FROM v2_user), (SELECT count(*) FROM v2_order),
        (SELECT count(*) FROM v2_stat_user), (SELECT count(*) FROM v2_stat_server),
        (SELECT count(*) FROM v2_admin_audit_log), (SELECT count(*) FROM v2_user_login_log),
        (SELECT count(*) FROM v2_subscribe_log), (SELECT count(*) FROM v2_subscribe_abuse),
        (SELECT count(*) FROM v2_stat WHERE paid_total=1234567)]";
    for (script, expected) in [
        (&seed, vec![3, 4, 22, 30, 600, 90, 8, 11, 17, 1, 1]),
        (&cleanup, vec![0, 1, 2, 0, 0, 0, 0, 1, 0, 0, 1]),
    ] {
        for _ in 0..2 {
            sqlx::raw_sql(sqlx::AssertSqlSafe(script.as_str()))
                .execute(&pool)
                .await
                .unwrap();
            let actual: Vec<i64> = sqlx::query_scalar(counts).fetch_one(&pool).await.unwrap();
            assert_eq!(actual, expected);
        }
    }
}
