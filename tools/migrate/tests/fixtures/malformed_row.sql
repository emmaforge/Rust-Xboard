-- Synthetic fixture: one v2_user row whose value count does not match
-- the column list (a corrupt / truncated dump). The exporter must skip
-- it, never misalign the columns, and count it as malformed so the
-- manifest reconciles.
CREATE TABLE `v2_user` (
  `id` int NOT NULL AUTO_INCREMENT,
  `email` varchar(64) NOT NULL,
  `password` varchar(64) NOT NULL,
  `uuid` varchar(36) NOT NULL,
  `token` char(32) NOT NULL,
  `created_at` int NOT NULL,
  `updated_at` int NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;
INSERT INTO `v2_user` (`id`, `email`, `password`, `uuid`, `token`, `created_at`, `updated_at`) VALUES
(10,'good@example.com','5d41402abc4b2a76b9719d911017c592','11111111-1111-4111-8111-111111111111','a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4',1700000000,1700000000),
(11,'short@example.com','5d41402abc4b2a76b9719d911017c592','22222222-2222-4222-8222-222222222222','b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6',1700000000);
