-- Synthetic fixture: orders. Depends on v1_kinds.sql + payments_coupons.sql
-- (concatenate those first). Covers: legacy period, orphan plan, duplicate
-- callback_no, duplicate trade_no, dangling user, unknown period/type.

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
  `surplus_credit` int DEFAULT NULL,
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
INSERT INTO `v2_order` (`id`, `invite_user_id`, `user_id`, `plan_id`, `coupon_id`, `payment_id`, `type`, `period`, `trade_no`, `callback_no`, `total_amount`, `handling_amount`, `discount_amount`, `surplus_amount`, `surplus_credit`, `balance_amount`, `surplus_order_ids`, `status`, `commission_status`, `commission_balance`, `actual_commission_balance`, `paid_at`, `created_at`, `updated_at`) VALUES
(100,10,10,1,1,1,1,'month_price','T100','CB1',1000,30,100,NULL,0,0,'[101,102]',3,2,100,100,1700000100,1700000000,1700000000),
(101,NULL,11,999,NULL,NULL,2,'monthly','T101',NULL,500,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(102,NULL,10,1,NULL,1,1,'monthly','T102','CB1',1000,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(103,NULL,999,1,NULL,NULL,1,'monthly','T103',NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(104,NULL,10,1,NULL,NULL,1,'weird_period','T104',NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(105,NULL,10,1,NULL,NULL,9,'monthly','T105',NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(106,NULL,10,1,999,999,1,'monthly','T100',NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,0,0,0,NULL,NULL,1700000000,1700000000),
(107,999,12,2,NULL,999,3,'quarterly','T107','CB9',2000,NULL,NULL,150,0,100,NULL,1,1,0,NULL,1700000200,1700000000,1700000000);
