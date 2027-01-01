# Migration & database operations (audit batch 5, 2026-12-28)

Operator notes for M20/M21/M23–M25 and L06–L08/L24–L28. 中文说明在每节
开头，命令保持原样可复制。

## 迁移超时与备份提示 (M20)

启动迁移的 statement timeout 默认 **600 秒**（旧版写死 120 秒，大表建
索引/校验约束超时会让服务拒绝启动）。可调环境变量：

| 变量 | 默认 | 说明 |
|---|---|---|
| `MIGRATION_STATEMENT_TIMEOUT_SECS` | 600 | 30..86400；`0` = 不限（仅人工盯守的一次性运行） |
| `MIGRATION_LOCK_TIMEOUT_SECS` | 30 | 等表锁上限，超时快速失败而不是在活流量后面排队 |
| `MIGRATION_REQUIRE_BACKUP_CONFIRM` | 关 | `1` 时有待应用迁移且未确认备份就拒绝迁移 |
| `MIGRATION_BACKUP_CONFIRMED` | 关 | 与上项配合：备份做完后设 `1` 再启动 |

有待应用迁移时启动日志会以 WARN 列出版本号并提醒先备份（自更新路径
本来就会先 pg_dump，见批4 H13/M50）。人工升级前先备份：

```bash
# 密码不进 argv（ps 可见）：用 PGPASSWORD + 分开的连接参数，
# 或 pg_dump --format=custom --no-password -h <host> -U <user> -d <db>
PGPASSWORD='<password>' pg_dump -Fc --no-password -h 127.0.0.1 \
  -U xboard_migrator -d xboard -f pre-migration-$(date +%F-%H%M).dump
pg_restore --list pre-migration-*.dump >/dev/null && echo backup-ok
```

非法数值（如 `MIGRATION_STATEMENT_TIMEOUT_SECS=abc`）是启动错误，不会
静默回退默认值。

### 大表索引用 CONCURRENTLY（方案）

sqlx 迁移默认在事务里跑，`CREATE INDEX CONCURRENTLY` 不能进事务。
本仓迁移里的普通建索引在用户量级（万级）无碍；当某张表大到建索引
会长时间锁写时，按下面顺序人工处理，不要把 CONCURRENTLY 塞进普通
迁移文件：

1. 停面板或选低峰；先备份（上）。
2. 在迁移**之前**手工并发建好索引（名字与迁移里一致）：
   `CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_... ON ...;`
   迁移里的 `CREATE INDEX IF NOT EXISTS` 会直接跳过已存在的同名索引。
3. 若索引构建失败留下 INVALID 索引：`DROP INDEX CONCURRENTLY idx_...;`
   后重试。
4. 新写迁移时，大表索引单独成文件、文件首行写 `-- no-transaction`
   （sqlx 支持），且只放 CONCURRENTLY 语句；其余 DDL 仍走事务迁移。

可选的 pg_trgm 子串搜索索引（M24，万级以上用户且经常按邮箱片段
搜索时再装；需要 contrib 扩展权限）：

```sql
CREATE EXTENSION IF NOT EXISTS pg_trgm;
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_v2_user_email_trgm
  ON v2_user USING gin (email gin_trgm_ops);
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_v2_user_remarks_trgm
  ON v2_user USING gin (remarks gin_trgm_ops);
```

精确邮箱/完整邮箱搜索已走 `idx_v2_user_lower_email`，不需要 trgm。

## 缺失的迁移号 20261201000006 (M21)

`migrations/` 里没有 `20261201000006`（00005 之后直接 00007），该号
从未随本 fork 发布。核实某个库是否应用过它：

```sql
SELECT version, description, success, installed_on
FROM _sqlx_migrations ORDER BY version;
```

现行口径（fail-closed + 回滚标记）：只有已知缺号 00006 会 WARN 后
继续；**其他** unknown-applied 版本（降级/回滚后旧二进制遇到新迁移）
默认**拒绝启动**，journal 会列出版本号。回滚流程（install.sh /
自更新自动回滚 / 手动 `update rollback`）会在重启前写入单一接受标记
`data/migrate-allow-unknown.env`（内容
`MIGRATION_ALLOW_UNKNOWN_APPLIED=1`，0600）；迁移程序**直接读该文件**
（不依赖 systemd unit 的 EnvironmentFile，旧 unit 也生效），unit 的
EnvironmentFile 只是冗余通道。`update status` 与管理端更新状态都会
显示标记是否存在。处理二选一并记录：(1) 恢复升级前 dump 后删标记；
(2) 保留标记跑旧版，前滚升级成功（install.sh 健康通过 / apply 成功 /
`--restore-db` 回滚成功）自动删除。标记写失败/重启失败后的手动恢复：
修好原因后手动写标记并重启（回滚备份已消费，`update rollback` 不可重试）：

```bash
install -d -m 0750 -o xboard -g xboard /opt/xboard-rust/data
printf 'MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n' > /opt/xboard-rust/data/migrate-allow-unknown.env
chown xboard:xboard /opt/xboard-rust/data/migrate-allow-unknown.env
chmod 0600 /opt/xboard-rust/data/migrate-allow-unknown.env
systemctl reset-failed xboard-api xboard-migrate.service
systemctl restart xboard-api
```

过渡期注意（round-8 F8-P1-2 修正顺序）：引入标记直读的那一版
**之前**的旧二进制不直读标记文件，旧 unit 也不加载它——此时光写
标记没用。手动恢复必须**先**把新版 `xboard-migrate.service`
（带 EnvironmentFile 加载标记）装到
`/etc/systemd/system/xboard-migrate.service` 并
`systemctl daemon-reload`（或等效 drop-in），**再**写标记 +
`reset-failed` + restart。闭合条件是「回滚目标版本含标记直读代码」
或「/etc unit 已刷新」二者之一；仅仅把引入直读的那一版装上并不
闭合——要再前滚一版（回滚目标变成含直读的版本）或重跑 install.sh
刷新 unit+polkit。不要直接删 `_sqlx_migrations` 行。

接受源评估范围（round-12 F12-P2-4）：clear/status 评估主 unit、
各优先级 drop-in、EnvironmentFile 链（含 specifier/相对路径按
无法核实处理）与 manager `DefaultEnvironment=`
（system.conf + system.conf.d）。`systemctl set-environment`
只写运行中的 manager、不落盘，**不在评估范围**——用它设过
`MIGRATION_ALLOW_UNKNOWN_APPLIED` 的机器须手动
`systemctl unset-environment MIGRATION_ALLOW_UNKNOWN_APPLIED`
后复查 status。

中间版本前滚（round-8 F8-P1-3）：apply 成功 / install.sh 健康通过
时，只有已应用迁移**全部**被目标版本内嵌才清除标记；中间版本
（内嵌集小于已应用集）保留标记并在 `update status` / 管理端显形，
避免下一次启动被 unknown-applied 拒绝。round-9 起 install.sh 健康
通过后调用新版 `xboard-cli update clear-unknown-marker` 做同一校验
（查不了/仍有 unknown 则保留+警告）；也可人工确认
`update status` 无 unknown 后删除。

## 旧库重导入护栏 (M23/M25)

`xboard-cli migrate-from-v2b` 导入前检查（任一命中即拒绝，除非
`--force`）：与 bundle 重叠的用户/订单、目标库已有订单、余额/佣金
非零用户、面板仍有运行连接（`application_name='xboard-rust'`）。
拒绝信息会打印各计数。正确姿势：

```bash
systemctl stop xboard-api
PGPASSWORD='<password>' pg_dump -Fc --no-password -h 127.0.0.1 -U xboard_migrator -d xboard -f pre-import-$(date +%F-%H%M).dump
xboard-cli migrate-from-v2b --input <bundle-dir>            # 干净目标库
xboard-cli migrate-from-v2b --input <bundle-dir> --force    # 确认覆盖时
systemctl start xboard-api
```

`--force` 成功时输出覆盖的已有用户/订单行数。导入本身是单事务
（中途失败整批回滚），事务内放宽 statement/idle-in-transaction
超时、保留 30 秒 lock timeout，并用 advisory lock 拒绝并发导入
（防 setval 序列竞态）。

## NOT VALID 约束复检 (L24)

迁移 `20261228000002` 会尝试验证历史 NOT VALID 约束（数据干净就
VALIDATE，有脏行就 WARNING 并保持 NOT VALID——新写行仍受约束）。
可用以下只读查询定位未验证约束和历史脏行。已发布迁移
`20261228000005_round3_not_valid_visibility.sql` 的注释示例写成了 `s.id`。
订单快照的主键是 `order_id`，排查 `fk_snapshot_plan` 时使用下面的 `s.order_id` 查询。

```sql
SELECT conrelid::regclass AS tbl, conname FROM pg_constraint
WHERE NOT convalidated;
-- 脏行示例（按约束改条件）：
SELECT o.id, o.plan_id FROM v2_order o
LEFT JOIN v2_plan p ON p.id = o.plan_id WHERE p.id IS NULL;
SELECT s.order_id, s.plan_id FROM v2_order_open_snapshot s
LEFT JOIN v2_plan p ON p.id = s.plan_id
WHERE s.plan_id IS NOT NULL AND p.id IS NULL;
SELECT id, balance, commission_balance FROM v2_user
WHERE balance < 0 OR commission_balance < 0 OR u < 0 OR d < 0
   OR transfer_enable < 0;
```

清理脏行后 `ALTER TABLE <tbl> VALIDATE CONSTRAINT <conname>;`
（SHARE UPDATE EXCLUSIVE 锁，写不阻塞，但要扫表，大表低峰跑）。

## settings 大小写 (L25)

`v2_settings.name` 读取按小写折叠。批5迁移删除仅大小写不同的重复
行（保留全小写行，否则保留最近更新的），并建
`uq_v2_settings_lower_name` 唯一索引；所有写路径改
`ON CONFLICT (LOWER(name))`。

## 2FA pending 过期与密文绑定 (L06/L07)

- pending 设置 10 分钟过期（`pending_created_at`，批5新迁移加列，
  未改已应用的 `20261208000010`）；confirm 还要再输登录密码。
  升级瞬间旧 pending 按其 `updated_at` 起算，过期就重新生成即可。
- 新绑定的 TOTP 密文用 AES-GCM AAD 绑 `user_id`；旧密文（空 AAD）
  仍可读、照常登录，重新绑定后自动换成绑定形式。把密文行复制到
  另一个管理员名下将无法解密（旧密文除外）。

## 真实 IP 部署检查 (L08)

配置细节见 `docs/host-deployment.md` §4/§7（TRUSTED_PROXIES、
CF-Connecting-IP 剥离）。部署后自检（从**不可信**来源伪造头，
面板记录的 IP 不应变成伪造值）：

```bash
curl -s https://<panel-host>/api/v1/health \
  -H 'X-Forwarded-For: 203.0.113.99' -H 'CF-Connecting-IP: 203.0.113.99'
# 然后在后台登录日志/订阅日志里确认记录的是你的真实出口 IP，
# 而不是 203.0.113.99。再经正常代理链访问一次，确认记录的是
# 真实客户端 IP 而不是代理 IP。
```

要点：代理必须 overwrite 或正确 append XFF；同机反代要剥离客户端
自带的 `CF-Connecting-IP`；`CLOUDFLARE_TRUSTED_PROXIES` 只在 API
直面 Cloudflare 时填，标准拓扑（CF→同机反代→API）保持为空、把 CF
网段放进 `TRUSTED_PROXIES`。共享出口（NAT/机场）下多用户同 IP
属正常现象，限流/ban 按 /64 聚合 IPv6 已处理，勿据此误封。

## 记录项 (L26/L28)

- L26 流量去重行：`v2_traffic_report_dedup` 在批次全未授权时也
  落行——这是有意设计（防重放优先于少记一行），同 batch_id 重放
  被吞是预期行为；节点侧应保证 batch_id 全局唯一。保留期由
  `traffic_dedup_retention_hours` 清理。
- L28 邮箱长度：`v2_user.email VARCHAR(64)` 是产品取舍（与旧库
  兼容），超过 64 字符的合法邮箱无法注册。放宽需新迁移改列宽 +
  全链路（邮件日志等）核对，暂不做，记录备查。

## 支付退款事件订阅口径（round-8 A8-P2-3）

Stripe webhook 必须**同时**订阅 `charge.refunded` 与
`refund.created` / `refund.updated`：前者是累计退款行，后者按单笔
refund 分行对账；只订其一会漏记部分退款或重复累计。其他网关同理：
累计事件与单笔事件都要订，面板按 callback_no 去重。
