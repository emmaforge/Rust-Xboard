-- =============================================================================
-- Xboard Rust Queue Claim Indexes & Business-Key Deduplication (20261201000009)
-- =============================================================================

-- 1. Optional business deduplication key on `v2_async_job` so scheduled reminders
--    and idempotent notifications enqueue at-most-once per business event while
--    relying on the durable PostgreSQL worker pool for automatic retries on SMTP
--    or Telegram transient failures.
ALTER TABLE v2_async_job
    ADD COLUMN IF NOT EXISTS dedup_key VARCHAR(160);

CREATE UNIQUE INDEX IF NOT EXISTS uq_v2_async_job_dedup_key
    ON v2_async_job (dedup_key)
    WHERE dedup_key IS NOT NULL;

-- 2. Split priority-aligned partial indexes matching `ORDER BY available_at ASC, id ASC`
--    for high-priority queues vs notification queues (`send_email`, `send_telegram`).
--    Eliminates full pending-table sorts and temp-file spills under both large ready-job
--    backlogs and large delayed-retry queues.
DROP INDEX IF EXISTS idx_async_job_pending_queue;

CREATE INDEX IF NOT EXISTS idx_async_job_claim_high
    ON v2_async_job (available_at, id)
    WHERE status = 0 AND queue_name NOT IN ('send_email', 'send_telegram');

CREATE INDEX IF NOT EXISTS idx_async_job_claim_notif
    ON v2_async_job (available_at, id)
    WHERE status = 0 AND queue_name IN ('send_email', 'send_telegram');
