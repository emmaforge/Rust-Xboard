-- Job run log (admin "任务运行记录" tab on the system-logs page).
--
-- One row per background-job execution, success and failure alike:
-- async queue jobs (PG worker) and scheduled cron tasks
-- (`ScheduledTasks::record_outcome`). The in-memory failed-jobs deque
-- (`JobMetricsRegistry`, MAX_FAILED_JOBS=500) is only a bounded
-- recent-failures cache for the existing failed-jobs endpoint; this table
-- is the durable record and the only source the run-log API reads.
-- `error` holds the FULL failure message (the list view may truncate it,
-- the detail view must not). `attempts` is the number of execution
-- attempts the run used (0 = never ran, e.g. enqueue failure).
-- Retention: 30 days, deleted by the daily reset:log task
-- (`cleanup_historical_logs`, same chunked pattern as the audit-log
-- cleanup in the same function).
CREATE TABLE IF NOT EXISTS v2_job_run_log (
    id BIGSERIAL PRIMARY KEY,
    queue VARCHAR(64) NOT NULL,
    job_name VARCHAR(128) NOT NULL,
    success BOOLEAN NOT NULL,
    error TEXT,
    attempts INT NOT NULL DEFAULT 1,
    duration_ms BIGINT NOT NULL DEFAULT 0,
    started_at TIMESTAMPTZ NOT NULL,
    finished_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_job_run_log_started
    ON v2_job_run_log (started_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_job_run_log_name_started
    ON v2_job_run_log (job_name, started_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_job_run_log_success_started
    ON v2_job_run_log (success, started_at DESC);
