-- =============================================================================
-- Xboard Rust Manual Settlement Flag Migration (20261201000008)
-- Separates admin manual mark-paid flag from third-party gateway `callback_no`
-- so multiple manual settlements on the same payment channel never collide on
-- `uq_v2_order_payment_callback`.
-- =============================================================================

ALTER TABLE v2_order
    ADD COLUMN IF NOT EXISTS manual_paid BOOLEAN NOT NULL DEFAULT FALSE;

UPDATE v2_order
SET manual_paid = TRUE,
    callback_no = NULL
WHERE callback_no = 'manual_operation'
   OR callback_no ~ '^manual_operation-dup-[0-9]+(-[0-9]+)?$';
