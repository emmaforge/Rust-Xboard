-- =============================================================================
-- Durable Redis pending-invalidation journal
-- Migration: 20261204000001
-- =============================================================================
-- Redis cache invalidations issued while Redis is down (circuit breaker open) must survive
-- process restarts and be replayable by ANY panel replica. Each row records the newest
-- invalidation version of one cache key; versions are monotonic so replay only deletes rows
-- it actually compensated (`version <= replayed`), never newer marks written concurrently.
CREATE TABLE IF NOT EXISTS v2_cache_pending_invalidation (
    cache_key  TEXT PRIMARY KEY,
    version    BIGINT NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_cache_pending_invalidation_updated_at
    ON v2_cache_pending_invalidation (updated_at);