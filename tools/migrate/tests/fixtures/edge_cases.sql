-- Synthetic fixture: edge cases -- dropped tables, skipped tables,
-- unmapped tables, empty tables. Standalone dump (no other fixtures).

CREATE TABLE `v2_log` (
  `id` int NOT NULL AUTO_INCREMENT,
  `title` text NOT NULL,
  `level` varchar(11) DEFAULT NULL,
  `host` varchar(255) DEFAULT NULL,
  `uri` varchar(255) NOT NULL,
  `method` varchar(11) NOT NULL,
  `data` text,
  `ip` varchar(128) DEFAULT NULL,
  `context` text,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_log` (`id`, `title`, `level`, `host`, `uri`, `method`, `data`, `ip`, `context`, `created_at`, `updated_at`) VALUES
(1,'GET /admin','info','panel','/admin','GET',NULL,'127.0.0.1',NULL,1600000000,1600000000),
(2,'POST /login','info','panel','/login','POST',NULL,'127.0.0.1',NULL,1700000000,1700000000);

CREATE TABLE `v2_plugins` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  `code` varchar(255) NOT NULL,
  `type` varchar(20) NOT NULL DEFAULT 'feature',
  `version` varchar(50) NOT NULL,
  `is_enabled` tinyint(1) NOT NULL DEFAULT '0',
  `config` json DEFAULT NULL,
  `installed_at` timestamp NULL DEFAULT NULL,
  `created_at` timestamp NULL DEFAULT NULL,
  `updated_at` timestamp NULL DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `v2_plugins_code_unique` (`code`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_plugins` (`id`, `name`, `code`, `type`, `version`, `is_enabled`, `config`, `installed_at`, `created_at`, `updated_at`) VALUES
(1,'Some Payment','some-pay','payment','1.0.0',1,'{"key":"sekrit"}',NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20'),
(2,'Some Feature','some-feat','feature','2.0.0',0,NULL,NULL,'2023-11-14 22:13:20','2023-11-14 22:13:20');

CREATE TABLE `v2_custom_thing` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_custom_thing` (`id`, `name`) VALUES (1,'mystery row');

-- Empty tables: CREATE TABLE with no INSERT at all.
CREATE TABLE `v2_notice` (
  `id` int NOT NULL AUTO_INCREMENT,
  `sort` int DEFAULT NULL,
  `title` varchar(255) NOT NULL,
  `content` text NOT NULL,
  `show` tinyint(1) NOT NULL DEFAULT '0',
  `img_url` varchar(255) DEFAULT NULL,
  `tags` varchar(255) DEFAULT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE `v2_knowledge` (
  `id` int NOT NULL AUTO_INCREMENT,
  `language` char(5) NOT NULL,
  `category` varchar(255) NOT NULL,
  `title` varchar(255) NOT NULL,
  `body` text NOT NULL,
  `sort` int DEFAULT NULL,
  `show` tinyint(1) NOT NULL DEFAULT '0',
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

-- Legacy per-type server tables (leftovers from before the 2025
-- unification migration): counted, ignored.
CREATE TABLE `v2_server_trojan` (
  `id` int NOT NULL AUTO_INCREMENT,
  `name` varchar(255) NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_server_trojan` (`id`, `name`) VALUES (1,'old trojan row');
