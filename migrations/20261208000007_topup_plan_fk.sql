-- Balance top-up orders are plan-less by design (`Order::TYPE_TOPUP = 5`,
-- `plan_id = 0` sentinel, `period = 'topup'`).
--
-- Audit B1 (migration 20261201000002) added
-- `fk_v2_order_plan_id ... REFERENCES v2_plan(id) ON DELETE RESTRICT`,
-- which assumes every order references a real plan. That assumption no
-- longer holds: a top-up insert with the `0` sentinel violates the FK
-- (verified on staging 2026-12-08: top-up creation failed with
-- `insert or update on table "v2_order" violates foreign key constraint
-- "fk_v2_order_plan_id"`).
--
-- The FK is dropped here. Referential integrity for plan orders is still
-- enforced at the application layer, which is the primary guard:
-- - plan orders lock + verify the plan row in `create_order_tx`
--   (`PgOrderStore`) before inserting;
-- - plan deletion refuses when orders reference the plan
--   (`drop_plan` in `crates/core/src/services/admin/pg_store.rs`:
--   "该订阅下存在订单无法删除"), and `v2_user.plan_id` keeps its own
--   `ON DELETE SET NULL` FK.
-- The alternative (making `plan_id` nullable) would change `Order.plan_id`
-- to `Option<i64>` across core/api/jobs/tests and the `OrderDto` API
-- shape; revisit only if a nullable plan_id is wanted for other reasons.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM pg_constraint
        WHERE conname = 'fk_v2_order_plan_id'
          AND conrelid = 'v2_order'::regclass
    ) THEN
        ALTER TABLE v2_order DROP CONSTRAINT fk_v2_order_plan_id;
    END IF;
END $$;
