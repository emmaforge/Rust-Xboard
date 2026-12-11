-- Synthetic fixture: payments + coupons. Depends on v1_kinds.sql users/plans
-- for FK references (concatenate v1_kinds.sql first).

CREATE TABLE `v2_payment` (
  `id` int NOT NULL AUTO_INCREMENT,
  `uuid` char(32) NOT NULL,
  `payment` varchar(16) NOT NULL,
  `name` varchar(255) NOT NULL,
  `icon` varchar(255) DEFAULT NULL,
  `config` text NOT NULL,
  `notify_domain` varchar(128) DEFAULT NULL,
  `handling_fee_fixed` int DEFAULT NULL,
  `handling_fee_percent` decimal(5,2) DEFAULT NULL,
  `enable` tinyint(1) NOT NULL DEFAULT '0',
  `sort` int DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_payment` (`id`, `uuid`, `payment`, `name`, `icon`, `config`, `notify_domain`, `handling_fee_fixed`, `handling_fee_percent`, `enable`, `sort`, `created_at`, `updated_at`) VALUES
(1,'abcd1234abcd1234abcd1234abcd1234','Stripe','Stripe Card',NULL,'{\"api_key\":\"sk_live_xxx\"}',NULL,30,2.50,1,1,1700000000,1700000000),
(2,'','EPay','EPay','https://example.com/epay.png','not json',NULL,NULL,NULL,1,2,1700000000,1700000000),
(3,'abcd1234abcd1234abcd1234abcd1234','Stripe','Stripe Dup UUID',NULL,'{}',NULL,NULL,NULL,0,3,1700000000,1700000000);

CREATE TABLE `v2_coupon` (
  `id` int NOT NULL AUTO_INCREMENT,
  `code` varchar(255) NOT NULL,
  `name` varchar(255) NOT NULL,
  `type` int NOT NULL,
  `value` int NOT NULL,
  `show` tinyint(1) NOT NULL DEFAULT '0',
  `limit_use` int DEFAULT NULL,
  `limit_use_with_user` int DEFAULT NULL,
  `limit_plan_ids` varchar(255) DEFAULT NULL,
  `limit_period` varchar(255) DEFAULT NULL,
  `started_at` int NOT NULL,
  `ended_at` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_coupon` (`id`, `code`, `name`, `type`, `value`, `show`, `limit_use`, `limit_use_with_user`, `limit_plan_ids`, `limit_period`, `started_at`, `ended_at`, `created_at`, `updated_at`) VALUES
(1,'SAVE10','Ten percent off',2,10,1,100,1,'[1,2]','["month_price","yearly"]',1699999999,1800000000,1700000000,1700000000),
(2,'SAVE10','Duplicate code',2,10,1,NULL,NULL,NULL,NULL,1699999999,1800000000,1700000000,1700000000),
(3,'BADJSON','Bad limit json',1,500,0,NULL,NULL,'not json',NULL,1699999999,1800000000,1700000000,1700000000),
(4,'BADTYPE','Bad type',7,100,0,NULL,NULL,NULL,NULL,1699999999,1800000000,1700000000,1700000000),
(5,'MIXEDPERIOD','Mixed periods',2,20,1,NULL,NULL,NULL,'["bogus_period","monthly"]',1699999999,1800000000,1700000000,1700000000),
(6,'ZERO_DATES','Zero dates',1,100,0,NULL,NULL,NULL,NULL,0,0,1700000000,1700000000);
