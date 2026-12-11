-- Performance, ETag decoupling, and multi-instance WebSocket outbox delivery.

-- 1. Decouple server configuration version from frequent traffic counter (`u`/`d`) writes
--    so `GET /api/v1/user/server/fetch` & `GET /UniProxy/config` ETags stay stable across traffic reports.
ALTER TABLE v2_server
    ADD COLUMN IF NOT EXISTS config_version BIGINT NOT NULL DEFAULT 1;

-- 2. Durable PostgreSQL outbox for cross-instance WebSocket node event delivery (`LISTEN/NOTIFY` + fallback poll).
CREATE TABLE IF NOT EXISTS v2_ws_node_outbox (
    id BIGSERIAL PRIMARY KEY,
    node_id BIGINT NOT NULL,
    event VARCHAR(64) NOT NULL,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    delivered_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_ws_node_outbox_pending
    ON v2_ws_node_outbox (node_id, id)
    WHERE delivered_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_ws_node_outbox_cleanup
    ON v2_ws_node_outbox (created_at);

-- 3. Index `v2_server_machine_load_history(recorded_at)` so periodic retention cleanup uses an index scan
--    instead of probabilistic inline DELETEs on the machine status hot path.
CREATE INDEX IF NOT EXISTS idx_machine_load_history_recorded_at
    ON v2_server_machine_load_history (recorded_at);

-- 4. Queue-aware pending job index to accelerate priority-ordered PG job claims.
CREATE INDEX IF NOT EXISTS idx_async_job_pending_queue
    ON v2_async_job (queue_name, available_at, id)
    WHERE status = 0;
