//! `table_exists` regression test (alerts outage 2026-12-10).
//!
//! `store::table_exists` used `SELECT to_regclass($1)` typed as
//! `Option<String>`, but `to_regclass()` returns SQL type `regclass`,
//! which sqlx cannot decode into `Option<String>` — every call failed
//! deterministically. That broke the whole `telegram-suite:alerts` task
//! (via `failed_jobs_recent` → `table_exists(pool, "v2_job_run_log")`)
//! the first time the alerts switch was ever turned on, and would have
//! broken `risk_denies_recent`, the TG `cmd_failures` report and the
//! order-audit callback too — all four share this one function.
//! The fix is the `::text` cast on the query.
//!
//! PostgreSQL-backed; skipped without `TEST_DATABASE_URL` (same
//! convention as the other PG-backed regression files). Creates a
//! scratch table in `public`, asserts `table_exists` returns true for
//! it and false for a table that does not exist, then drops the scratch
//! table. No real Bot, no real Telegram API call.

use sqlx::PgPool;
use xboard_core::services::telegram_suite::store::table_exists;

fn pg_pool() -> Option<PgPool> {
    let url = std::env::var("TEST_DATABASE_URL").ok()?;
    Some(PgPool::connect_lazy(&url).expect("TEST_DATABASE_URL must be a valid Postgres URL"))
}

#[tokio::test]
async fn table_exists_returns_true_for_existing_and_false_for_missing() {
    let Some(pool) = pg_pool() else {
        return;
    };

    sqlx::query("CREATE TABLE IF NOT EXISTS tg_suite_table_exists_probe (id BIGINT PRIMARY KEY)")
        .execute(&pool)
        .await
        .expect("create probe table");
    assert!(
        table_exists(&pool, "tg_suite_table_exists_probe")
            .await
            .expect("table_exists must not fail on an existing table"),
        "existing table must be reported as existing"
    );
    assert!(
        !table_exists(&pool, "tg_suite_definitely_missing_table_xyz")
            .await
            .expect("table_exists must not fail on a missing table"),
        "missing table must be reported as not existing"
    );
    // The pre-fix query failed on the missing-table case too: the
    // decode error fires before the NULL check, so this second
    // assertion is what pins the 2026-12-10 alerts outage.

    sqlx::query("DROP TABLE IF EXISTS tg_suite_table_exists_probe")
        .execute(&pool)
        .await
        .expect("drop probe table");
}
