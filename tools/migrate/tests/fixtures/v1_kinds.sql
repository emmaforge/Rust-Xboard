-- Synthetic mysqldump fixture: v1 kinds (settings, groups, routes, machines,
-- plans, servers, users). All data is fake. Timestamps are fixed unix ints
-- except the columns the original stores as TIMESTAMP/DATETIME, which are
-- 'YYYY-MM-DD HH:MM:SS' strings (panel TZ Asia/Shanghai).
-- v2_server / v2_settings / v2_server_machine use Laravel timestamps().

CREATE TABLE `v2_settings` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `group` varchar(255) DEFAULT NULL,
  `type` varchar(255) DEFAULT NULL,
  `name` varchar(255) NOT NULL,
  `value` varchar(255) DEFAULT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  `updated_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_settings` (`id`, `group`, `type`, `name`, `value`, `created_at`, `updated_at`) VALUES
(1,'general','site','app_name','Test Panel','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(2,'security',NULL,'server_token','tok-abc123','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(3,'mail',NULL,'smtp_password','s3cret','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(4,'notify',NULL,'telegram_bot_token','123:ABC','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(5,'general',NULL,'maintenance_mode','0','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(6,NULL,NULL,'empty_group_setting','x','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(7,NULL,NULL,'null_value',NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(8,'General','site','UPPER_NAME','y','2023-11-14 22:13:20','2023-11-14 22:13:20');

CREATE TABLE `v2_server_group` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_group` (`id`, `name`, `created_at`, `updated_at`) VALUES
(1,'Default',1700000000,1700000000),
(2,'VIP',1700000000,1700000000);

CREATE TABLE `v2_server_route` (
  `id` int NOT NULL AUTO_INCREMENT,
  `remarks` varchar(255) NOT NULL,
  `match` text,
  `action` varchar(11) NOT NULL,
  `action_value` varchar(255) DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_route` (`id`, `remarks`, `match`, `action`, `action_value`, `created_at`, `updated_at`) VALUES
(1,'route one','[{"domain":"example.com"}]','proxy','node1',1700000000,1700000000),
(2,'bad match','not json {','block',NULL,1700000000,1700000000);

CREATE TABLE `v2_server_machine` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `token` varchar(64) NOT NULL,
  `notes` text,
  `is_active` tinyint(1) NOT NULL DEFAULT '1',
  `last_seen_at` int unsigned DEFAULT NULL,
  `load_status` json DEFAULT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  `updated_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `v2_server_machine_token_unique` (`token`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_machine` (`id`, `name`, `token`, `notes`, `is_active`, `last_seen_at`, `load_status`, `created_at`, `updated_at`) VALUES
(1,'node-host-1','machine-token-1','rack A',1,1700000000,'{"cpu":12.5}','2023-11-14 22:13:20','2023-11-14 22:13:20'),
(2,'node-host-2','machine-token-2',NULL,0,NULL,NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20');

CREATE TABLE `v2_plan` (
  `id` int NOT NULL AUTO_INCREMENT,
  `group_id` int NOT NULL,
  `transfer_enable` int NOT NULL,
  `name` varchar(255) NOT NULL,
  `speed_limit` int DEFAULT NULL,
  `device_limit` int DEFAULT NULL,
  `show` tinyint(1) NOT NULL DEFAULT '0',
  `sell` tinyint(1) NOT NULL DEFAULT '0',
  `renew` tinyint(1) NOT NULL DEFAULT '1',
  `content` text,
  `sort` int DEFAULT NULL,
  `tags` json DEFAULT NULL,
  `reset_traffic_method` int DEFAULT NULL,
  `capacity_limit` int DEFAULT NULL,
  `month_price` int DEFAULT NULL,
  `quarter_price` int DEFAULT NULL,
  `half_year_price` int DEFAULT NULL,
  `year_price` int DEFAULT NULL,
  `two_year_price` int DEFAULT NULL,
  `three_year_price` int DEFAULT NULL,
  `onetime_price` int DEFAULT NULL,
  `reset_price` int DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_plan` (`id`, `group_id`, `transfer_enable`, `name`, `speed_limit`, `device_limit`, `show`, `sell`, `renew`, `content`, `sort`, `tags`, `reset_traffic_method`, `capacity_limit`, `month_price`, `quarter_price`, `half_year_price`, `year_price`, `two_year_price`, `three_year_price`, `onetime_price`, `reset_price`, `created_at`, `updated_at`) VALUES
(1,1,100,'Basic',NULL,NULL,1,1,1,'basic plan',1,'["fast"]',1,NULL,1000,2700,5000,9000,17000,25000,100,50,1700000000,1700000000),
(2,1,50,'Hidden Plan',NULL,NULL,0,0,1,'hidden, not deleted',2,'[]',NULL,0,500,NULL,NULL,NULL,NULL,NULL,NULL,NULL,1700000000,1700000000),
(3,1,10,'Bad Tags',NULL,NULL,1,1,1,NULL,NULL,'not-json',NULL,NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,NULL,1700000000,1700000000),
(4,999,10,'Dangling Group',NULL,NULL,1,1,1,NULL,NULL,NULL,NULL,NULL,100,NULL,NULL,NULL,NULL,NULL,NULL,NULL,1700000000,1700000000);

CREATE TABLE `v2_server` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `type` varchar(255) NOT NULL,
  `code` varchar(255) DEFAULT NULL,
  `parent_id` int unsigned DEFAULT NULL,
  `machine_id` bigint unsigned DEFAULT NULL,
  `group_ids` json DEFAULT NULL,
  `route_ids` json DEFAULT NULL,
  `name` varchar(255) NOT NULL,
  `rate` decimal(8,2) NOT NULL,
  `rate_time_enable` tinyint(1) NOT NULL DEFAULT '0',
  `rate_time_ranges` json DEFAULT NULL,
  `transfer_enable` bigint DEFAULT NULL,
  `u` bigint NOT NULL DEFAULT '0',
  `d` bigint NOT NULL DEFAULT '0',
  `tags` json DEFAULT NULL,
  `excludes` json DEFAULT NULL,
  `ips` json DEFAULT NULL,
  `host` varchar(255) NOT NULL,
  `port` varchar(255) NOT NULL,
  `server_port` int NOT NULL,
  `protocol_settings` json DEFAULT NULL,
  `custom_outbounds` json DEFAULT NULL,
  `custom_routes` json DEFAULT NULL,
  `cert_config` json DEFAULT NULL,
  `show` tinyint(1) NOT NULL DEFAULT '0',
  `enabled` tinyint(1) DEFAULT '1',
  `sort` int DEFAULT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  `updated_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `v2_server_type_code_unique` (`type`,`code`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server` (`id`, `type`, `code`, `parent_id`, `machine_id`, `group_ids`, `route_ids`, `name`, `rate`, `rate_time_enable`, `rate_time_ranges`, `transfer_enable`, `u`, `d`, `tags`, `excludes`, `ips`, `host`, `port`, `server_port`, `protocol_settings`, `custom_outbounds`, `custom_routes`, `cert_config`, `show`, `enabled`, `sort`, `created_at`, `updated_at`) VALUES
(1,'VLESS','1',NULL,1,3,'[1]','node-1',1.50,0,NULL,107374182400,1000,2000,'["hk"]',NULL,NULL,'node1.example.com','443',10001,'{"flow":"xtls-rprx-vision"}',NULL,NULL,NULL,1,1,1,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(2,'vmess','2',1,NULL,'[1]','[]','node-1-child',1.00,1,'[{"start":"00:00","end":"08:00","rate":"0.5"}]',NULL,0,0,'[]',NULL,NULL,'node1.example.com','443',10002,'{}',NULL,NULL,NULL,1,0,2,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(3,'trojan','3',NULL,999,'[]','[]','node-dangling-machine',1.00,0,NULL,NULL,0,0,'[]',NULL,NULL,'node3.example.com','443',10003,'{}',NULL,NULL,NULL,1,1,3,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(4,'shadowsocks','4',NULL,NULL,'[]','[]','zero-date-node',1.00,0,NULL,NULL,0,0,'[]',NULL,NULL,'node4.example.com','443',10004,'{}',NULL,NULL,NULL,1,1,4,'0000-00-00 00:00:00','2023-11-14 22:13:20'),
(5,'vless','1',NULL,NULL,'[]','[]','dup-type-code',1.00,0,NULL,NULL,0,0,'[]',NULL,NULL,'node5.example.com','443',10005,'{}',NULL,NULL,NULL,1,1,5,'2023-11-14 22:13:20','2023-11-14 22:13:20');

CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `invite_user_id` int DEFAULT NULL,
  `parent_id` int DEFAULT NULL,
  `telegram_id` bigint DEFAULT NULL,
  `email` varchar(64) NOT NULL,
  `password` varchar(64) NOT NULL,
  `password_algo` char(10) DEFAULT NULL,
  `password_salt` char(10) DEFAULT NULL,
  `balance` int NOT NULL DEFAULT '0',
  `discount` int DEFAULT NULL,
  `commission_type` tinyint NOT NULL DEFAULT '0',
  `commission_rate` int DEFAULT NULL,
  `commission_auto_check` tinyint(1) DEFAULT '1',
  `commission_balance` int NOT NULL DEFAULT '0',
  `t` int NOT NULL DEFAULT '0',
  `u` bigint NOT NULL DEFAULT '0',
  `d` bigint NOT NULL DEFAULT '0',
  `transfer_enable` bigint NOT NULL DEFAULT '0',
  `banned` tinyint(1) NOT NULL DEFAULT '0',
  `is_admin` tinyint(1) NOT NULL DEFAULT '0',
  `is_staff` tinyint(1) NOT NULL DEFAULT '0',
  `last_login_at` int DEFAULT NULL,
  `last_login_ip` int DEFAULT NULL,
  `uuid` varchar(36) NOT NULL,
  `group_id` int DEFAULT NULL,
  `plan_id` int DEFAULT NULL,
  `speed_limit` int DEFAULT NULL,
  `device_limit` int DEFAULT NULL,
  `online_count` int DEFAULT NULL,
  `last_online_at` timestamp NULL DEFAULT NULL,
  `remind_expire` tinyint(1) DEFAULT '1',
  `remind_traffic` tinyint(1) DEFAULT '1',
  `token` char(32) NOT NULL,
  `expired_at` bigint DEFAULT '0',
  `next_reset_at` int DEFAULT NULL,
  `last_reset_at` int DEFAULT NULL,
  `reset_count` int NOT NULL DEFAULT '0',
  `remarks` text,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `email` (`email`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `invite_user_id`, `parent_id`, `telegram_id`, `email`, `password`, `password_algo`, `password_salt`, `balance`, `discount`, `commission_type`, `commission_rate`, `commission_auto_check`, `commission_balance`, `t`, `u`, `d`, `transfer_enable`, `banned`, `is_admin`, `is_staff`, `last_login_at`, `last_login_ip`, `uuid`, `group_id`, `plan_id`, `speed_limit`, `device_limit`, `online_count`, `last_online_at`, `remind_expire`, `remind_traffic`, `token`, `expired_at`, `next_reset_at`, `last_reset_at`, `reset_count`, `remarks`, `created_at`, `updated_at`) VALUES
(10,NULL,NULL,12345,'Alice@Example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,5000,90,1,10,1,200,1700000000,1000,2000,107374182400,0,0,0,1700000000,3232235521,'11111111-1111-4111-8111-111111111111',1,1,100,3,2,'2023-11-14 22:13:20',1,0,'a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',0,1702592000,1700000000,2,'vip user',1700000000,1700000000),
(11,10,10,NULL,'bob@example.com','$2y$10$abcdefghijklmnopqrstuuABCDEFGHIJKLMNOPQRSTUV0123456789ab',NULL,NULL,0,NULL,0,NULL,1,0,0,0,0,0,0,0,0,NULL,NULL,'22222222-2222-4222-8222-222222222222',1,1,NULL,NULL,NULL,NULL,1,1,'b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6',0,NULL,NULL,0,NULL,1700000000,1700000000),
(12,NULL,NULL,67890,'carol@example.com','e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855','sha256','somesalt',100,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'33333333-3333-4333-8333-333333333333',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1',0,NULL,NULL,0,NULL,1700000000,1700000000),
(NULL,NULL,NULL,NULL,'noid@example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'44444444-4444-4444-8444-444444444444',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2',0,NULL,NULL,0,NULL,1700000000,1700000000),
(14,NULL,NULL,NULL,'ALICE@example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'55555555-5555-4555-8555-555555555555',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3',0,NULL,NULL,0,NULL,1700000000,1700000000),
(15,NULL,NULL,NULL,'','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'66666666-6666-4666-8666-666666666666',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',0,NULL,NULL,0,NULL,1700000000,1700000000),
(16,NULL,NULL,NULL,'dave@example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'11111111-1111-4111-8111-111111111111',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5',0,NULL,NULL,0,NULL,1700000000,1700000000),
(17,NULL,NULL,NULL,'erin@example.com','5d41402abc4b2a76b9719d911017c592','md5',NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'77777777-7777-4777-8777-777777777777',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',0,NULL,NULL,0,NULL,1700000000,1700000000),
(18,NULL,NULL,NULL,'frank@example.com','',NULL,NULL,0,NULL,0,NULL,0,0,0,0,0,0,0,0,0,NULL,NULL,'88888888-8888-4888-8888-888888888888',NULL,NULL,NULL,NULL,NULL,NULL,1,1,'b1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5',0,NULL,NULL,0,NULL,1700000000,1700000000);
