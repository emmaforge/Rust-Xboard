-- Round-15 A15-P2-2 (`round15_coupon_marker_backfill`):
-- migration 00004 backfilled coupon_limit_deducted only for
-- pending/processing (0/1), assuming terminal orders never
-- restore. Clawback (A14-P2-4 + A15-P2-3 discounted) does
-- restore the global coupon pool for completed(3) and
-- discounted(4) orders, gated on this marker -- stock
-- completed/discounted coupon orders therefore never got
-- their pool slot back.
--
-- Backfill completed/discounted orders whose coupon currently
-- has a finite limit and which have NO clawback row yet
-- (already-clawed orders are excluded: their restore either
-- happened and cleared the marker, or is handled by the
-- marker-gated heal when the marker survived; re-marking them
-- could double-restore). Accepted approximation, same as
-- 00004: a coupon unlimited at creation but finite now gains
-- one restore slot on clawback.
UPDATE v2_order o
   SET coupon_limit_deducted = TRUE
  FROM v2_coupon c
 WHERE c.id = o.coupon_id
   AND c.limit_use IS NOT NULL
   AND o.status IN (3, 4)
   AND o.coupon_limit_deducted = FALSE
   AND NOT EXISTS (
       SELECT 1 FROM v2_order_clawback cb WHERE cb.order_id = o.id
   );
