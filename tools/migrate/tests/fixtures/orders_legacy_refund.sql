-- Synthetic fixture: pre-2026-05-30 order table (refund_amount instead of
-- surplus_credit). Concatenate with v1_kinds.sql only (NOT orders.sql).

CREATE TABLE `v2_order` (
  `id` int NOT NULL AUTO_INCREMENT,
  `invite_user_id` int DEFAULT NULL,
  `user_id` int NOT NULL,
  `plan_id` int NOT NULL,
  `coupon_id` int DEFAULT NULL,
  `payment_id` int DEFAULT NULL,
  `type` int NOT NULL,
  `period` varchar(255) NOT NULL,
  `trade_no` varchar(36) NOT NULL,
  `callback_no` varchar(255) DEFAULT NULL,
  `total_amount` int NOT NULL,
  `handling_amount` int DEFAULT NULL,
  `discount_amount` int DEFAULT NULL,
  `surplus_amount` int DEFAULT NULL,
  `refund_amount` int DEFAULT NULL,
  `balance_amount` int DEFAULT NULL,
  `surplus_order_ids` text,
  `status` int NOT NULL DEFAULT '0',
  `commission_status` int NOT NULL DEFAULT '0',
  `commission_balance` int NOT NULL DEFAULT '0',
  `actual_commission_balance` int DEFAULT NULL,
  `paid_at` int DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `trade_no` (`trade_no`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_order` (`id`, `invite_user_id`, `user_id`, `plan_id`, `coupon_id`, `payment_id`, `type`, `period`, `trade_no`, `callback_no`, `total_amount`, `handling_amount`, `discount_amount`, `surplus_amount`, `refund_amount`, `balance_amount`, `surplus_order_ids`, `status`, `commission_status`, `commission_balance`, `actual_commission_balance`, `paid_at`, `created_at`, `updated_at`) VALUES
(200,NULL,10,1,NULL,NULL,1,'monthly','T200',NULL,1000,NULL,NULL,NULL,250,NULL,NULL,3,2,0,NULL,1700000100,1700000000,1700000000);
