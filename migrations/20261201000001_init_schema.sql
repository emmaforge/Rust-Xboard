-- =============================================================================
-- Xboard Consolidated PostgreSQL Initial Schema
-- Consolidates all 44 legacy Laravel migrations (2019 ~ 2026-11) into final state.
--
-- Precision & Type Guarantees (per docs/REWRITE_SPEC.md):
--   1. Monetary amounts: BIGINT in cents (分), zero floating-point columns.
--   2. Traffic counters: BIGINT in bytes (字节), zero floating-point columns.
--   3. Multipliers/rates/percentages: integer basis points (*_bps, 10000 = 1.00x / 100.00%).
--   4. Timestamps: native TIMESTAMPTZ (UTC).
--   5. Structured configs & arrays: native JSONB with GIN indexes on hot array filters.
-- =============================================================================

-- -----------------------------------------------------------------------------
-- 1. Dynamic System Settings (v2_settings)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_settings (
    id          BIGSERIAL PRIMARY KEY,
    "group"     VARCHAR(64),
    "type"      VARCHAR(32),
    name        VARCHAR(128) NOT NULL UNIQUE,
    value       TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- -----------------------------------------------------------------------------
-- 2. Server Groups, Routes & Managed Machines
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_server_group (
    id          BIGSERIAL PRIMARY KEY,
    name        VARCHAR(255) NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_server_route (
    id           BIGSERIAL PRIMARY KEY,
    remarks      VARCHAR(255) NOT NULL,
    match        JSONB NOT NULL DEFAULT '[]'::jsonb,
    action       VARCHAR(32) NOT NULL,
    action_value VARCHAR(255),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_server_machine (
    id           BIGSERIAL PRIMARY KEY,
    name         VARCHAR(255) NOT NULL,
    token        VARCHAR(64) NOT NULL UNIQUE,
    notes        TEXT,
    is_active    BOOLEAN NOT NULL DEFAULT TRUE,
    last_seen_at TIMESTAMPTZ,
    load_status  JSONB,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_server_machine_load_history (
    id            BIGSERIAL PRIMARY KEY,
    machine_id    BIGINT NOT NULL REFERENCES v2_server_machine(id) ON DELETE CASCADE,
    cpu_bps       INTEGER NOT NULL DEFAULT 0, -- 0..=10000 (10000 = 100.00%)
    mem_total     BIGINT NOT NULL DEFAULT 0,
    mem_used      BIGINT NOT NULL DEFAULT 0,
    disk_total    BIGINT NOT NULL DEFAULT 0,
    disk_used     BIGINT NOT NULL DEFAULT 0,
    net_in_speed  BIGINT, -- bytes/sec
    net_out_speed BIGINT, -- bytes/sec
    recorded_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_machine_load_history_machine_recorded
    ON v2_server_machine_load_history (machine_id, recorded_at DESC);

-- -----------------------------------------------------------------------------
-- 3. Unified Multi-Protocol Proxy Nodes (v2_server)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_server (
    id                BIGSERIAL PRIMARY KEY,
    "type"            VARCHAR(32) NOT NULL,
    code              VARCHAR(64),
    parent_id         BIGINT REFERENCES v2_server(id) ON DELETE SET NULL,
    machine_id        BIGINT REFERENCES v2_server_machine(id) ON DELETE SET NULL,
    group_ids         JSONB NOT NULL DEFAULT '[]'::jsonb,
    route_ids         JSONB NOT NULL DEFAULT '[]'::jsonb,
    name              VARCHAR(255) NOT NULL,
    rate_bps          BIGINT NOT NULL DEFAULT 10000, -- 10000 = 1.00x traffic multiplier
    rate_time_enable  BOOLEAN NOT NULL DEFAULT FALSE,
    rate_time_ranges  JSONB,
    transfer_enable   BIGINT, -- bytes; NULL or 0 means unlimited
    u                 BIGINT NOT NULL DEFAULT 0, -- bytes
    d                 BIGINT NOT NULL DEFAULT 0, -- bytes
    tags              JSONB NOT NULL DEFAULT '[]'::jsonb,
    excludes          JSONB,
    ips               JSONB,
    host              VARCHAR(255) NOT NULL,
    port              VARCHAR(32) NOT NULL, -- single port "443" or port range "20000-30000"
    server_port       INTEGER NOT NULL,
    protocol_settings JSONB NOT NULL DEFAULT '{}'::jsonb,
    custom_outbounds  JSONB,
    custom_routes     JSONB,
    cert_config       JSONB,
    show              BOOLEAN NOT NULL DEFAULT FALSE,
    enabled           BOOLEAN DEFAULT TRUE,
    sort              INTEGER,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT uq_v2_server_type_code UNIQUE ("type", code)
);

CREATE INDEX IF NOT EXISTS idx_v2_server_group_ids_gin
    ON v2_server USING GIN (group_ids);
CREATE INDEX IF NOT EXISTS idx_v2_server_show_sort
    ON v2_server (show, sort ASC NULLS LAST);
CREATE INDEX IF NOT EXISTS idx_v2_server_machine_enabled
    ON v2_server (machine_id, enabled);

-- -----------------------------------------------------------------------------
-- 4. Subscription Plans (v2_plan)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_plan (
    id                   BIGSERIAL PRIMARY KEY,
    group_id             BIGINT REFERENCES v2_server_group(id) ON DELETE SET NULL,
    transfer_enable      BIGINT NOT NULL DEFAULT 0, -- bytes
    name                 VARCHAR(255) NOT NULL,
    prices               JSONB NOT NULL DEFAULT '{}'::jsonb, -- period -> BIGINT cents (分)
    sell                 BOOLEAN NOT NULL DEFAULT FALSE,
    speed_limit          INTEGER, -- Mbps; NULL or 0 means unlimited
    device_limit         INTEGER, -- max concurrent IPs; NULL or 0 means unlimited
    show                 BOOLEAN NOT NULL DEFAULT FALSE,
    sort                 INTEGER,
    renew                BOOLEAN NOT NULL DEFAULT TRUE,
    content              TEXT,
    tags                 JSONB NOT NULL DEFAULT '[]'::jsonb,
    reset_traffic_method SMALLINT, -- NULL: system, 0: 1st/month, 1: monthly, 2: never, 3: Jan 1st, 4: yearly
    capacity_limit       INTEGER, -- NULL means unlimited; <= 0 means sold out
    created_at           TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_plan_show_sell_sort
    ON v2_plan (show, sell, sort ASC NULLS LAST);

-- -----------------------------------------------------------------------------
-- 5. Users & Access Sessions (v2_user, personal_access_tokens)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_user (
    id                    BIGSERIAL PRIMARY KEY,
    invite_user_id        BIGINT REFERENCES v2_user(id) ON DELETE SET NULL,
    parent_id             BIGINT REFERENCES v2_user(id) ON DELETE SET NULL,
    telegram_id           BIGINT,
    email                 VARCHAR(64) COLLATE "C" NOT NULL UNIQUE,
    password              VARCHAR(255) NOT NULL, -- supports Argon2id PHC, $2y$/$2b$ Bcrypt & legacy hashes
    password_algo         VARCHAR(16),
    password_salt         VARCHAR(32),
    balance               BIGINT NOT NULL DEFAULT 0, -- cents (分)
    discount              INTEGER, -- user discount percentage (0..=100)
    commission_type       SMALLINT NOT NULL DEFAULT 0, -- 0: system, 1: period, 2: onetime
    commission_rate       INTEGER, -- percentage (0..=100)
    commission_auto_check BOOLEAN NOT NULL DEFAULT TRUE,
    commission_balance    BIGINT NOT NULL DEFAULT 0, -- cents (分)
    t                     TIMESTAMPTZ, -- last active traffic report timestamp
    u                     BIGINT NOT NULL DEFAULT 0, -- upload bytes
    d                     BIGINT NOT NULL DEFAULT 0, -- download bytes
    transfer_enable       BIGINT NOT NULL DEFAULT 0, -- quota bytes
    banned                BOOLEAN NOT NULL DEFAULT FALSE,
    is_admin              BOOLEAN NOT NULL DEFAULT FALSE,
    is_staff              BOOLEAN NOT NULL DEFAULT FALSE,
    last_login_at         TIMESTAMPTZ,
    last_login_ip         VARCHAR(128),
    uuid                  UUID NOT NULL UNIQUE,
    group_id              BIGINT REFERENCES v2_server_group(id) ON DELETE SET NULL,
    plan_id               BIGINT REFERENCES v2_plan(id) ON DELETE SET NULL,
    speed_limit           INTEGER,
    device_limit          INTEGER,
    online_count          INTEGER NOT NULL DEFAULT 0,
    last_online_at        TIMESTAMPTZ,
    remind_expire         BOOLEAN NOT NULL DEFAULT TRUE,
    remind_traffic        BOOLEAN NOT NULL DEFAULT TRUE,
    token                 VARCHAR(64) NOT NULL UNIQUE, -- client subscription token
    expired_at            TIMESTAMPTZ, -- NULL means lifetime / never expires
    next_reset_at         TIMESTAMPTZ,
    last_reset_at         TIMESTAMPTZ,
    reset_count           INTEGER NOT NULL DEFAULT 0,
    remarks               TEXT,
    created_at            TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at            TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Hot-path composite index for UniProxy node user pull & subscription lookup
CREATE INDEX IF NOT EXISTS idx_v2_user_node_available
    ON v2_user (group_id, banned, expired_at)
    WHERE banned = FALSE;
CREATE INDEX IF NOT EXISTS idx_v2_user_next_reset_at
    ON v2_user (next_reset_at)
    WHERE next_reset_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_v2_user_invite_user_id
    ON v2_user (invite_user_id)
    WHERE invite_user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_v2_user_telegram_id
    ON v2_user (telegram_id)
    WHERE telegram_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_v2_user_t
    ON v2_user (t DESC NULLS LAST);
CREATE INDEX IF NOT EXISTS idx_v2_user_online_count
    ON v2_user (online_count DESC);
CREATE INDEX IF NOT EXISTS idx_v2_user_created_at
    ON v2_user (created_at DESC);

-- Sanctum-compatible stateful session tokens (SHA-256 hex digest of bearer token)
CREATE TABLE IF NOT EXISTS personal_access_tokens (
    id             BIGSERIAL PRIMARY KEY,
    tokenable_type VARCHAR(128) NOT NULL DEFAULT 'App\Models\User',
    tokenable_id   BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    name           VARCHAR(255) NOT NULL,
    token          VARCHAR(64) NOT NULL UNIQUE,
    abilities      JSONB NOT NULL DEFAULT '["*"]'::jsonb,
    last_used_at   TIMESTAMPTZ,
    expires_at     TIMESTAMPTZ,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_personal_access_tokens_tokenable
    ON personal_access_tokens (tokenable_type, tokenable_id);

-- -----------------------------------------------------------------------------
-- 6. Payments, Coupons, Orders, Invites & Commissions
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_payment (
    id                       BIGSERIAL PRIMARY KEY,
    uuid                     VARCHAR(36) NOT NULL UNIQUE,
    payment                  VARCHAR(32) NOT NULL,
    name                     VARCHAR(255) NOT NULL,
    icon                     TEXT,
    config                   JSONB NOT NULL DEFAULT '{}'::jsonb,
    notify_domain            VARCHAR(255),
    handling_fee_fixed       BIGINT, -- cents (分)
    handling_fee_percent_bps INTEGER, -- basis points (100 = 1.00%)
    enable                   BOOLEAN NOT NULL DEFAULT FALSE,
    sort                     INTEGER,
    created_at               TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_payment_enable_sort
    ON v2_payment (enable, sort ASC NULLS LAST);

CREATE TABLE IF NOT EXISTS v2_coupon (
    id                  BIGSERIAL PRIMARY KEY,
    code                VARCHAR(64) NOT NULL,
    name                VARCHAR(255) NOT NULL,
    "type"              SMALLINT NOT NULL, -- 1: fixed amount (cents), 2: percentage
    value               BIGINT NOT NULL,
    show                BOOLEAN NOT NULL DEFAULT FALSE,
    limit_use           INTEGER,
    limit_use_with_user INTEGER,
    limit_plan_ids      JSONB,
    limit_period        JSONB,
    started_at          TIMESTAMPTZ NOT NULL,
    ended_at            TIMESTAMPTZ NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_coupon_code
    ON v2_coupon (code);

CREATE TABLE IF NOT EXISTS v2_order (
    id                        BIGSERIAL PRIMARY KEY,
    invite_user_id            BIGINT REFERENCES v2_user(id) ON DELETE SET NULL,
    user_id                   BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    plan_id                   BIGINT NOT NULL,
    coupon_id                 BIGINT REFERENCES v2_coupon(id) ON DELETE SET NULL,
    payment_id                BIGINT REFERENCES v2_payment(id) ON DELETE SET NULL,
    "type"                    SMALLINT NOT NULL, -- 1: new, 2: renew, 3: upgrade, 4: reset_traffic
    period                    VARCHAR(32) NOT NULL,
    trade_no                  VARCHAR(36) NOT NULL UNIQUE,
    callback_no               VARCHAR(255),
    total_amount              BIGINT NOT NULL DEFAULT 0, -- cents (分)
    handling_amount           BIGINT, -- cents (分)
    discount_amount           BIGINT, -- cents (分)
    surplus_amount            BIGINT, -- cents (分)
    surplus_credit            BIGINT, -- cents (分), renamed from refund_amount
    balance_amount            BIGINT, -- cents (分)
    surplus_order_ids         JSONB,
    status                    SMALLINT NOT NULL DEFAULT 0, -- 0: pending, 1: processing, 2: cancelled, 3: completed, 4: discounted
    commission_status         SMALLINT NOT NULL DEFAULT 0, -- 0: pending, 1: issuing, 2: valid, 3: invalid
    commission_balance        BIGINT NOT NULL DEFAULT 0, -- cents (分)
    actual_commission_balance BIGINT, -- cents (分)
    paid_at                   TIMESTAMPTZ,
    created_at                TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at                TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_order_user_status_created
    ON v2_order (user_id, status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_order_status_created
    ON v2_order (status, created_at);
CREATE INDEX IF NOT EXISTS idx_v2_order_commission_sweep
    ON v2_order (status, commission_status, updated_at);
CREATE INDEX IF NOT EXISTS idx_v2_order_invite_user
    ON v2_order (invite_user_id, commission_status)
    WHERE invite_user_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_v2_order_created_at
    ON v2_order (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_order_updated_at
    ON v2_order (updated_at DESC);

CREATE TABLE IF NOT EXISTS v2_invite_code (
    id         BIGSERIAL PRIMARY KEY,
    user_id    BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    code       VARCHAR(32) NOT NULL UNIQUE,
    status     BOOLEAN NOT NULL DEFAULT FALSE,
    pv         INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_invite_code_user_status
    ON v2_invite_code (user_id, status);

CREATE TABLE IF NOT EXISTS v2_commission_log (
    id             BIGSERIAL PRIMARY KEY,
    invite_user_id BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    user_id        BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    trade_no       VARCHAR(36) NOT NULL,
    order_amount   BIGINT NOT NULL DEFAULT 0, -- cents (分)
    get_amount     BIGINT NOT NULL DEFAULT 0, -- cents (分)
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_commission_log_invite_created
    ON v2_commission_log (invite_user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_commission_log_trade_no
    ON v2_commission_log (trade_no);

-- -----------------------------------------------------------------------------
-- 7. Gift Card System (v2_gift_card_template, v2_gift_card_code, v2_gift_card_usage)
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_gift_card_template (
    id               BIGSERIAL PRIMARY KEY,
    name             VARCHAR(255) NOT NULL,
    description      TEXT,
    "type"           SMALLINT NOT NULL,
    status           BOOLEAN NOT NULL DEFAULT TRUE,
    conditions       JSONB,
    rewards          JSONB NOT NULL DEFAULT '{}'::jsonb,
    limits           JSONB,
    special_config   JSONB,
    icon             VARCHAR(255),
    background_image VARCHAR(255),
    theme_color      VARCHAR(16) NOT NULL DEFAULT '#1890ff',
    sort             INTEGER NOT NULL DEFAULT 0,
    admin_id         BIGINT NOT NULL,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_gift_template_type_status
    ON v2_gift_card_template ("type", status);

CREATE TABLE IF NOT EXISTS v2_gift_card_code (
    id             BIGSERIAL PRIMARY KEY,
    template_id    BIGINT NOT NULL REFERENCES v2_gift_card_template(id) ON DELETE CASCADE,
    code           VARCHAR(32) NOT NULL UNIQUE,
    batch_id       VARCHAR(32),
    status         SMALLINT NOT NULL DEFAULT 0, -- 0: unused, 1: used, 2: expired, 3: disabled
    user_id        BIGINT REFERENCES v2_user(id) ON DELETE SET NULL,
    used_at        TIMESTAMPTZ,
    expires_at     TIMESTAMPTZ,
    actual_rewards JSONB,
    usage_count    INTEGER NOT NULL DEFAULT 0,
    max_usage      INTEGER NOT NULL DEFAULT 1,
    metadata       JSONB,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_gift_code_lookup
    ON v2_gift_card_code (code, status, expires_at);
CREATE INDEX IF NOT EXISTS idx_gift_code_template_batch
    ON v2_gift_card_code (template_id, batch_id);
CREATE INDEX IF NOT EXISTS idx_gift_code_user_id
    ON v2_gift_card_code (user_id)
    WHERE user_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS v2_gift_card_usage (
    id                BIGSERIAL PRIMARY KEY,
    code_id           BIGINT NOT NULL REFERENCES v2_gift_card_code(id) ON DELETE CASCADE,
    template_id       BIGINT NOT NULL REFERENCES v2_gift_card_template(id) ON DELETE CASCADE,
    user_id           BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    invite_user_id    BIGINT REFERENCES v2_user(id) ON DELETE SET NULL,
    rewards_given     JSONB NOT NULL DEFAULT '{}'::jsonb,
    invite_rewards    JSONB,
    user_level_at_use INTEGER,
    plan_id_at_use    BIGINT,
    multiplier_bps    INTEGER NOT NULL DEFAULT 10000, -- 10000 = 1.00x
    ip_address        VARCHAR(128),
    user_agent        TEXT,
    notes             TEXT,
    created_at        TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_gift_usage_user_created
    ON v2_gift_card_usage (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_gift_usage_template_created
    ON v2_gift_card_usage (template_id, created_at DESC);

-- -----------------------------------------------------------------------------
-- 8. Content, Tickets, Mail, Subscribe Templates, Plugins & Admin Audit
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_notice (
    id         BIGSERIAL PRIMARY KEY,
    sort       INTEGER,
    title      VARCHAR(255) NOT NULL,
    content    TEXT NOT NULL,
    show       BOOLEAN NOT NULL DEFAULT FALSE,
    img_url    VARCHAR(512),
    tags       JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_notice_show_sort
    ON v2_notice (show, sort ASC NULLS LAST, created_at DESC);

CREATE TABLE IF NOT EXISTS v2_knowledge (
    id         BIGSERIAL PRIMARY KEY,
    language   VARCHAR(16) NOT NULL,
    category   VARCHAR(255) NOT NULL,
    title      VARCHAR(255) NOT NULL,
    body       TEXT NOT NULL,
    sort       INTEGER,
    show       BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_knowledge_lang_show_sort
    ON v2_knowledge (language, show, sort ASC NULLS LAST);

CREATE TABLE IF NOT EXISTS v2_ticket (
    id                 BIGSERIAL PRIMARY KEY,
    user_id            BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    subject            VARCHAR(255) NOT NULL,
    level              SMALLINT NOT NULL DEFAULT 0,
    status             SMALLINT NOT NULL DEFAULT 0, -- 0: open, 1: closed
    reply_status       SMALLINT NOT NULL DEFAULT 0, -- 0: waiting reply, 1: replied
    last_reply_user_id BIGINT,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at         TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_ticket_user_status
    ON v2_ticket (user_id, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_ticket_status_updated
    ON v2_ticket (status, reply_status, updated_at DESC);

CREATE TABLE IF NOT EXISTS v2_ticket_message (
    id         BIGSERIAL PRIMARY KEY,
    user_id    BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    ticket_id  BIGINT NOT NULL REFERENCES v2_ticket(id) ON DELETE CASCADE,
    message    TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_ticket_message_ticket_created
    ON v2_ticket_message (ticket_id, created_at ASC);

CREATE TABLE IF NOT EXISTS v2_mail_templates (
    id         BIGSERIAL PRIMARY KEY,
    name       VARCHAR(64) NOT NULL UNIQUE,
    subject    VARCHAR(255) NOT NULL,
    content    TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_mail_log (
    id            BIGSERIAL PRIMARY KEY,
    email         VARCHAR(64) NOT NULL,
    subject       VARCHAR(255) NOT NULL,
    template_name VARCHAR(64) NOT NULL,
    error         TEXT,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_mail_log_created_at
    ON v2_mail_log (created_at DESC);

CREATE TABLE IF NOT EXISTS v2_subscribe_templates (
    id         BIGSERIAL PRIMARY KEY,
    name       VARCHAR(64) NOT NULL UNIQUE,
    content    TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE IF NOT EXISTS v2_plugins (
    id           BIGSERIAL PRIMARY KEY,
    name         VARCHAR(255) NOT NULL,
    code         VARCHAR(64) NOT NULL UNIQUE,
    "type"       VARCHAR(20) NOT NULL DEFAULT 'feature', -- feature | payment
    version      VARCHAR(50) NOT NULL,
    is_enabled   BOOLEAN NOT NULL DEFAULT FALSE,
    config       JSONB,
    installed_at TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_plugins_type_enabled
    ON v2_plugins ("type", is_enabled);

CREATE TABLE IF NOT EXISTS v2_admin_audit_log (
    id           BIGSERIAL PRIMARY KEY,
    admin_id     BIGINT NOT NULL,
    action       VARCHAR(64) NOT NULL,
    method       VARCHAR(10) NOT NULL,
    uri          VARCHAR(512) NOT NULL,
    request_data JSONB,
    ip           VARCHAR(128),
    created_at   TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_admin_audit_log_admin_created
    ON v2_admin_audit_log (admin_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_v2_admin_audit_log_action_created
    ON v2_admin_audit_log (action, created_at DESC);

-- -----------------------------------------------------------------------------
-- 9. Traffic & Operational Statistics + Reset Logs
-- -----------------------------------------------------------------------------
CREATE TABLE IF NOT EXISTS v2_stat (
    id                  BIGSERIAL PRIMARY KEY,
    record_at           TIMESTAMPTZ NOT NULL,
    record_type         CHAR(1) NOT NULL DEFAULT 'd', -- 'd' day | 'm' month
    order_count         INTEGER NOT NULL DEFAULT 0,
    order_total         BIGINT NOT NULL DEFAULT 0, -- cents (分)
    commission_count    INTEGER NOT NULL DEFAULT 0,
    commission_total    BIGINT NOT NULL DEFAULT 0, -- cents (分)
    paid_count          INTEGER NOT NULL DEFAULT 0,
    paid_total          BIGINT NOT NULL DEFAULT 0, -- cents (分)
    register_count      INTEGER NOT NULL DEFAULT 0,
    invite_count        INTEGER NOT NULL DEFAULT 0,
    transfer_used_total BIGINT NOT NULL DEFAULT 0, -- bytes (字节)
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT uq_v2_stat_record UNIQUE (record_type, record_at)
);

CREATE INDEX IF NOT EXISTS idx_v2_stat_record_at
    ON v2_stat (record_at DESC);

CREATE TABLE IF NOT EXISTS v2_stat_user (
    id              BIGSERIAL PRIMARY KEY,
    user_id         BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    server_rate_bps BIGINT NOT NULL DEFAULT 10000, -- 10000 = 1.00x
    u               BIGINT NOT NULL DEFAULT 0, -- bytes
    d               BIGINT NOT NULL DEFAULT 0, -- bytes
    record_type     VARCHAR(2) NOT NULL DEFAULT 'd',
    record_at       TIMESTAMPTZ NOT NULL,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT uq_v2_stat_user_rate_record UNIQUE (user_id, server_rate_bps, record_type, record_at)
);

-- High-frequency composite date indexes for user traffic queries & leaderboards
CREATE INDEX IF NOT EXISTS idx_v2_stat_user_record_user
    ON v2_stat_user (record_at DESC, user_id);
CREATE INDEX IF NOT EXISTS idx_v2_stat_user_user_record
    ON v2_stat_user (user_id, record_at DESC);

CREATE TABLE IF NOT EXISTS v2_stat_server (
    id          BIGSERIAL PRIMARY KEY,
    server_id   BIGINT NOT NULL REFERENCES v2_server(id) ON DELETE CASCADE,
    server_type VARCHAR(32) NOT NULL,
    u           BIGINT NOT NULL DEFAULT 0, -- bytes
    d           BIGINT NOT NULL DEFAULT 0, -- bytes
    record_type CHAR(1) NOT NULL DEFAULT 'd',
    record_at   TIMESTAMPTZ NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT uq_v2_stat_server_record UNIQUE (server_id, server_type, record_type, record_at)
);

-- High-frequency composite date indexes for node traffic analytics
CREATE INDEX IF NOT EXISTS idx_v2_stat_server_record_server
    ON v2_stat_server (record_at DESC, server_id);
CREATE INDEX IF NOT EXISTS idx_v2_stat_server_server_record
    ON v2_stat_server (server_id, record_at DESC);

CREATE TABLE IF NOT EXISTS v2_traffic_reset_logs (
    id             BIGSERIAL PRIMARY KEY,
    user_id        BIGINT NOT NULL REFERENCES v2_user(id) ON DELETE CASCADE,
    reset_type     VARCHAR(50) NOT NULL,
    reset_time     TIMESTAMPTZ NOT NULL,
    old_upload     BIGINT NOT NULL DEFAULT 0, -- bytes
    old_download   BIGINT NOT NULL DEFAULT 0, -- bytes
    old_total      BIGINT NOT NULL DEFAULT 0, -- bytes
    new_upload     BIGINT NOT NULL DEFAULT 0, -- bytes
    new_download   BIGINT NOT NULL DEFAULT 0, -- bytes
    new_total      BIGINT NOT NULL DEFAULT 0, -- bytes
    trigger_source VARCHAR(50) NOT NULL,
    metadata       JSONB,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_v2_traffic_reset_logs_user_time
    ON v2_traffic_reset_logs (user_id, reset_time DESC);
CREATE INDEX IF NOT EXISTS idx_v2_traffic_reset_logs_reset_time
    ON v2_traffic_reset_logs (reset_time DESC);
