-- Synthetic fixture: tickets + commission logs + invite codes.
-- Depends on v1_kinds.sql.

CREATE TABLE `v2_ticket` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `subject` varchar(255) NOT NULL,
  `level` int NOT NULL DEFAULT '0',
  `status` int NOT NULL DEFAULT '0',
  `reply_status` int NOT NULL DEFAULT '1',
  `last_reply_user_id` int DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_ticket` (`id`, `user_id`, `subject`, `level`, `status`, `reply_status`, `last_reply_user_id`, `created_at`, `updated_at`) VALUES
(1,10,'Help me',1,0,0,11,1700000000,1700000000),
(2,11,'Billing question',0,1,1,999,1700000000,1700000000),
(3,999,'Ghost user ticket',0,0,0,NULL,1700000000,1700000000),
(4,10,'Bad status',0,5,0,NULL,1700000000,1700000000);

CREATE TABLE `v2_ticket_message` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `ticket_id` int NOT NULL,
  `message` text NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_ticket_message` (`id`, `user_id`, `ticket_id`, `message`, `created_at`, `updated_at`) VALUES
(1,10,1,'hello, I need help',1700000000,1700000000),
(2,11,1,'staff reply here',1700000100,1700000100),
(3,10,999,'message to ghost ticket',1700000000,1700000000),
(4,999,1,'message from ghost user',1700000000,1700000000);

CREATE TABLE `v2_commission_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `invite_user_id` int NOT NULL,
  `user_id` int NOT NULL,
  `trade_no` char(36) NOT NULL,
  `order_amount` int NOT NULL,
  `get_amount` int NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_commission_log` (`id`, `invite_user_id`, `user_id`, `trade_no`, `order_amount`, `get_amount`, `created_at`, `updated_at`) VALUES
(1,10,11,'T100',1000,100,1700000000,1700000000),
(2,10,12,'T100',500,50,1700000100,1700000100),
(3,999,11,'T100',100,10,1700000000,1700000000);

CREATE TABLE `v2_invite_code` (
  `id` int NOT NULL AUTO_INCREMENT,
  `user_id` int NOT NULL,
  `code` char(32) NOT NULL,
  `status` tinyint(1) NOT NULL DEFAULT '0',
  `pv` int NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_invite_code` (`id`, `user_id`, `code`, `status`, `pv`, `created_at`, `updated_at`) VALUES
(1,10,'INV-AAA',1,3,1700000000,1700000000),
(2,11,'INV-AAA',0,0,1700000000,1700000000),
(3,999,'INV-BBB',0,0,1700000000,1700000000);
