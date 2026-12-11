-- PostgreSQL-first runtime state tables enabling zero-Redis default deployments
-- and seamless live toggling of optional Redis read caching without split-brain.

-- 1. Ephemeral key-value store with atomic consume (`DELETE ... RETURNING`) & NX leases:
--    Stores email verification codes, 60s send cooldowns, IP rate counters, login failure
--    counters, one-time magic/quick-login tokens, ticket mail throttles, Telegram webhook
--    update dedup keys, reminder dedup keys, and scheduler heartbeats.
CREATE TABLE IF NOT EXISTS v2_ephemeral_kv (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_ephemeral_kv_expires_at ON v2_ephemeral_kv (expires_at);

-- 2. PostgreSQL-backed distributed locks (`onOneServer` + `withoutOverlapping`)
--    Shared identically across all replicas whether Redis caching is enabled or disabled.
CREATE TABLE IF NOT EXISTS v2_distributed_lock (
    lock_key TEXT PRIMARY KEY,
    owner_token TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_distributed_lock_expires_at ON v2_distributed_lock (expires_at);

-- 3. Pending quota-exceeded check queue populated in batch by node traffic pushes
--    and atomically popped by `check:traffic-exceeded` via `FOR UPDATE SKIP LOCKED`.
CREATE TABLE IF NOT EXISTS v2_traffic_pending_check (
    user_id BIGINT PRIMARY KEY,
    enqueued_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_traffic_pending_check_enqueued ON v2_traffic_pending_check (enqueued_at);

-- 4. Active cross-node user device tracking (`{node_id, user_id, ip, last_seen_at}`).
--    Updated in batches (2 SQL statements per node report) and optionally cached in Redis on reads.
CREATE TABLE IF NOT EXISTS v2_user_node_device (
    user_id BIGINT NOT NULL,
    node_id BIGINT NOT NULL,
    ip VARCHAR(64) NOT NULL,
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (node_id, user_id, ip)
);
CREATE INDEX IF NOT EXISTS idx_user_node_device_user ON v2_user_node_device (user_id, last_seen_at DESC);
CREATE INDEX IF NOT EXISTS idx_user_node_device_seen ON v2_user_node_device (last_seen_at);

-- 5. Node runtime heartbeat, push timestamp, online count, load status & metrics.
--    Updated in batches from UniProxy HTTP & WebSocket handlers; read-cached in Redis when enabled.
CREATE TABLE IF NOT EXISTS v2_server_runtime_state (
    server_id BIGINT PRIMARY KEY,
    server_type VARCHAR(32) NOT NULL DEFAULT '',
    last_check_at BIGINT,
    last_push_at BIGINT,
    online_user_count INTEGER,
    load_status JSONB,
    last_load_at BIGINT,
    metrics JSONB,
    ws_alive_until TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- 6. Durable PostgreSQL async job queue (`FOR UPDATE SKIP LOCKED`) so background tasks
--    survive restarts and scale across multiple replicas without requiring Redis.
CREATE TABLE IF NOT EXISTS v2_async_job (
    id BIGSERIAL PRIMARY KEY,
    queue_name VARCHAR(64) NOT NULL,
    job_name VARCHAR(64) NOT NULL,
    payload JSONB NOT NULL,
    status SMALLINT NOT NULL DEFAULT 0, -- 0=pending, 1=processing, 2=completed, 3=failed
    attempts INTEGER NOT NULL DEFAULT 0,
    available_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    locked_at TIMESTAMPTZ,
    last_error TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS idx_async_job_claim
    ON v2_async_job (status, available_at, id)
    WHERE status IN (0, 1);
CREATE INDEX IF NOT EXISTS idx_async_job_cleanup
    ON v2_async_job (updated_at)
    WHERE status IN (2, 3);
