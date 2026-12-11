-- Synthetic fixture: gift cards. Depends on v1_kinds.sql.

CREATE TABLE `v2_gift_card_template` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `description` text,
  `type` tinyint NOT NULL,
  `status` tinyint NOT NULL DEFAULT '1',
  `conditions` json DEFAULT NULL,
  `rewards` json NOT NULL,
  `limits` json DEFAULT NULL,
  `special_config` json DEFAULT NULL,
  `icon` varchar(255) DEFAULT NULL,
  `background_image` varchar(255) DEFAULT NULL,
  `theme_color` varchar(7) NOT NULL DEFAULT '#1890ff',
  `sort` int NOT NULL DEFAULT '0',
  `admin_id` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_gift_card_template` (`id`, `name`, `description`, `type`, `status`, `conditions`, `rewards`, `limits`, `special_config`, `icon`, `background_image`, `theme_color`, `sort`, `admin_id`, `created_at`, `updated_at`) VALUES
(1,'Starter Pack','first pack',5,1,'{"min_amount":100}','{"balance":1000}',NULL,NULL,NULL,NULL,'#1890ff',0,10,1700000000,1700000000),
(2,'Bad Type','bad',99,1,NULL,'{}',NULL,NULL,NULL,NULL,'#1890ff',0,10,1700000000,1700000000),
(3,'Ghost Admin','admin gone',1,1,NULL,'{"balance":500}',NULL,NULL,NULL,NULL,'#ff0000',1,999,1700000000,1700000000);

CREATE TABLE `v2_gift_card_code` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `template_id` int NOT NULL,
  `code` varchar(32) NOT NULL,
  `batch_id` varchar(32) DEFAULT NULL,
  `status` tinyint NOT NULL DEFAULT '0',
  `user_id` int DEFAULT NULL,
  `used_at` int DEFAULT NULL,
  `expires_at` int DEFAULT NULL,
  `actual_rewards` json DEFAULT NULL,
  `usage_count` int NOT NULL DEFAULT '0',
  `max_usage` int NOT NULL DEFAULT '1',
  `metadata` json DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `code` (`code`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_gift_card_code` (`id`, `template_id`, `code`, `batch_id`, `status`, `user_id`, `used_at`, `expires_at`, `actual_rewards`, `usage_count`, `max_usage`, `metadata`, `created_at`, `updated_at`) VALUES
(1,1,'GIFT-AAA','B1',0,NULL,NULL,1800000000,NULL,0,1,NULL,1700000000,1700000000),
(2,1,'GIFT-BBB','B1',1,11,1700000200,NULL,'{"balance":1000}',1,1,NULL,1700000000,1700000000),
(3,999,'GIFT-CCC','B1',0,NULL,NULL,NULL,NULL,0,1,NULL,1700000000,1700000000),
(4,1,'GIFT-AAA','B2',0,NULL,NULL,NULL,NULL,0,1,NULL,1700000000,1700000000),
(5,1,'GIFT-DDD','B2',0,999,NULL,NULL,NULL,0,1,NULL,1700000000,1700000000),
(6,1,'GIFT-EEE','B2',7,NULL,NULL,NULL,NULL,0,1,NULL,1700000000,1700000000);

CREATE TABLE `v2_gift_card_usage` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `code_id` int NOT NULL,
  `template_id` int NOT NULL,
  `user_id` int NOT NULL,
  `invite_user_id` int DEFAULT NULL,
  `rewards_given` json NOT NULL,
  `invite_rewards` json DEFAULT NULL,
  `user_level_at_use` int DEFAULT NULL,
  `plan_id_at_use` int DEFAULT NULL,
  `multiplier_applied` decimal(3,2) NOT NULL DEFAULT '1.00',
  `ip_address` varchar(45) DEFAULT NULL,
  `user_agent` text,
  `notes` text,
  `created_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_gift_card_usage` (`id`, `code_id`, `template_id`, `user_id`, `invite_user_id`, `rewards_given`, `invite_rewards`, `user_level_at_use`, `plan_id_at_use`, `multiplier_applied`, `ip_address`, `user_agent`, `notes`, `created_at`) VALUES
(1,1,1,11,10,'{"balance":1000}','{"balance":100}',1,999,1.50,'203.0.113.5','test-agent','first use',1700000000),
(2,999,1,11,NULL,'{}',NULL,NULL,NULL,1.00,NULL,NULL,NULL,1700000000),
(3,1,1,11,999,'{}',NULL,NULL,NULL,2.00,NULL,NULL,NULL,1700000000);
