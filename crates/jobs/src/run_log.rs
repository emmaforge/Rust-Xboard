//! Durable per-execution record for background jobs (`v2_job_run_log`).
//!
//! Every async queue job and every scheduled cron task writes one row here
//! on completion — success and failure alike — with the full error message
//! on failure. This is the durable counterpart of the in-memory
//! `JobMetricsRegistry` (bounded 500-item failed-jobs deque, lost on
//! restart) and the only source the admin "任务运行记录" API reads.
//!
//! Recording is best-effort by design: a logging failure must never fail
//! the job itself, so [`insert_job_run`] swallows DB errors after a
//! warning log.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tracing::warn;
use xboard_core::error::AppResult;

/// One finished job execution to persist.
#[derive(Debug, Clone)]
pub struct JobRunRecord {
    /// Queue the job ran on (async jobs: `AsyncJob::queue_name`;
    /// scheduled tasks: `schedule:<task>`).
    pub queue: String,
    /// Job/task name (`AsyncJob::job_name`, e.g. `SendEmailJob`;
    /// scheduled tasks: e.g. `check:order`).
    pub job_name: String,
    pub success: bool,
    /// Full failure message (`None` on success). Never truncated here —
    /// the list view may truncate, the detail view must show it whole.
    pub error: Option<String>,
    /// Execution attempts used (0 = never ran, e.g. enqueue failure).
    pub attempts: i32,
    /// Wall-clock run time in milliseconds.
    pub duration_ms: i64,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

impl JobRunRecord {
    pub fn succeeded(
        queue: impl Into<String>,
        job_name: impl Into<String>,
        attempts: i32,
        duration_ms: i64,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            queue: queue.into(),
            job_name: job_name.into(),
            success: true,
            error: None,
            attempts,
            duration_ms,
            started_at,
            finished_at: Utc::now(),
        }
    }

    pub fn failed(
        queue: impl Into<String>,
        job_name: impl Into<String>,
        error: impl Into<String>,
        attempts: i32,
        duration_ms: i64,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            queue: queue.into(),
            job_name: job_name.into(),
            success: false,
            error: Some(error.into()),
            attempts,
            duration_ms,
            started_at,
            finished_at: Utc::now(),
        }
    }
}

/// Inserts one `v2_job_run_log` row. Best-effort: returns `false` (and
/// logs a warning) when the insert fails, so callers never propagate a
/// logging error into the job outcome.
pub async fn insert_job_run(pool: &PgPool, run: &JobRunRecord) -> bool {
    let res = sqlx::query(
        "INSERT INTO v2_job_run_log (queue, job_name, success, error, attempts, duration_ms, started_at, finished_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&run.queue)
    .bind(&run.job_name)
    .bind(run.success)
    .bind(run.error.as_deref())
    .bind(run.attempts)
    .bind(run.duration_ms)
    .bind(run.started_at)
    .bind(run.finished_at)
    .execute(pool)
    .await;
    match res {
        Ok(_) => true,
        Err(err) => {
            // `sqlx::Error` has no `log_detail()` (that is an `AppError`
            // method); Debug carries the underlying database cause. The
            // stored run record is untouched here — there is no record,
            // the insert itself failed — and the queue/job names logged
            // alongside carry no private data.
            warn!(queue = %run.queue, job = %run.job_name, error = %err, detail = ?err, "Failed to insert v2_job_run_log row; continuing without the run record");
            false
        }
    }
}

/// Deletes `v2_job_run_log` rows older than `before`, in chunks (same
/// pattern as the audit-log cleanup in `cleanup_historical_logs`).
/// Returns the deleted row count.
pub async fn delete_job_run_logs_older_than(
    pool: &PgPool,
    before: DateTime<Utc>,
) -> AppResult<u64> {
    let mut total = 0_u64;
    for _ in 0..200 {
        let deleted = sqlx::query(
            "DELETE FROM v2_job_run_log WHERE ctid IN (SELECT ctid FROM v2_job_run_log WHERE started_at < $1 LIMIT 5000)",
        )
        .bind(before)
        .execute(pool)
        .await?
        .rows_affected();
        total = total.saturating_add(deleted);
        if deleted < 5000 {
            break;
        }
    }
    Ok(total)
}
