-- WS4 Plugin Phase 0 (compile-time registration): bring `v2_plugins` to the
-- Phase 0 shape and seed the 8 compile-time builtin plugins.
--
-- The table itself already exists (20261201000001_init_schema.sql); this
-- migration adds the manifest columns the original PHP `v2_plugins` table
-- carries (description / author) plus the Phase 0 bookkeeping columns
-- (`is_protected`, `source`). There is no dynamic plugin loading: `source`
-- is `'builtin'` for every row this migration creates, and future WASM
-- plugins (deferred indefinitely) would use a different source value.
--
-- Seeding: mirrors the original panel's `PluginManager::installDefaultPlugins`
-- (fresh install installs + enables every core plugin). Rows are inserted
-- with `is_enabled = TRUE` and `config = NULL`:
--   * `is_enabled = TRUE` preserves the pre-Phase-0 behaviour exactly — before
--     this change a missing row meant "no gate", i.e. payments worked and
--     Telegram sent. Seeding disabled rows would silently break checkout
--     and notifications on existing deployments.
--   * `config = NULL` means "use the manifest defaults"; the service layer
--     falls back to the builtin default config when no row config is stored.
-- Existing rows are never overwritten (`ON CONFLICT DO NOTHING`); the
-- backfill UPDATE only fills the new columns for the 8 known builtin codes.

ALTER TABLE IF EXISTS v2_plugins
    ADD COLUMN IF NOT EXISTS description TEXT,
    ADD COLUMN IF NOT EXISTS author VARCHAR(255),
    ADD COLUMN IF NOT EXISTS is_protected BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS source VARCHAR(20) NOT NULL DEFAULT 'builtin';

INSERT INTO v2_plugins
    (name, code, "type", version, description, author, is_enabled, is_protected, source, config, installed_at, created_at, updated_at)
VALUES
    ('Telegram Bot 集成', 'telegram', 'feature', '1.0.1', 'Telegram Bot 消息处理和命令系统', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('支付宝当面付', 'alipay_f2f', 'payment', '1.0.0', '支付宝当面付扫码收款驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('易支付 (EPay)', 'epay', 'payment', '1.0.0', '彩虹易支付通用协议驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('Stripe', 'stripe', 'payment', '1.0.0', 'Stripe Checkout / Webhook 支付驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('BTCPay Server', 'btcpay', 'payment', '1.0.0', 'BTCPay Server 加密货币收款驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('Coinbase Commerce', 'coinbase', 'payment', '1.0.0', 'Coinbase Commerce 加密货币支付驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('CoinPayments', 'coinpayments', 'payment', '1.0.0', 'CoinPayments IPN 加密货币支付驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW()),
    ('MGate', 'mgate', 'payment', '1.0.0', 'MGate 聚合支付网关驱动', 'XBoard Team', TRUE, TRUE, 'builtin', NULL, NOW(), NOW(), NOW())
ON CONFLICT (code) DO NOTHING;

-- Backfill the new columns for builtin rows installed before this migration
-- (e.g. via the admin install endpoint); never touch `is_enabled` or `config`.
UPDATE v2_plugins SET
    description = v.description,
    author = 'XBoard Team',
    is_protected = TRUE,
    source = 'builtin'
FROM (VALUES
    ('telegram', 'Telegram Bot 消息处理和命令系统'),
    ('alipay_f2f', '支付宝当面付扫码收款驱动'),
    ('epay', '彩虹易支付通用协议驱动'),
    ('stripe', 'Stripe Checkout / Webhook 支付驱动'),
    ('btcpay', 'BTCPay Server 加密货币收款驱动'),
    ('coinbase', 'Coinbase Commerce 加密货币支付驱动'),
    ('coinpayments', 'CoinPayments IPN 加密货币支付驱动'),
    ('mgate', 'MGate 聚合支付网关驱动')
) AS v(code, description)
WHERE v2_plugins.code = v.code;
