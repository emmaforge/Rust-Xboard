# Xboard Rust + PostgreSQL + React 19 架构宪法 (`REWRITE_SPEC.md`)

> **文档定位**：本文件是 `rust-xboard/` 重写工程的最高架构准则（Single Source of Truth）。所有后续模块开发、数据库迁移、API 实现与前端联调均必须严格遵守本规范及仓库根目录 [`agent.md`](../../agent.md) 的依赖版本与按需引入纪律。

---

## 1. 总体目录与 Cargo Workspace 拓扑

项目统一放置在 `rust-xboard/` 目录下，采用 **Cargo Workspace + 前后端分离工程** 结构：

```text
rust-xboard/
├── Cargo.toml                  # Workspace 根配置（集中管理 [workspace.dependencies]）
├── migrations/                 # SQLx PostgreSQL 迁移脚本（合并原 44 个迁移文件的最终态）
├── rules/                      # 客户端订阅分流模板（迁移自 resources/rules/*）
├── locales/                    # 多语言词条（迁移自 resources/lang/*.json）
├── docs/
│   ├── REWRITE_SPEC.md         # 架构宪法（本文档）
│   └── PROGRESS.md             # 全量模块迁移进度看板
├── crates/
│   ├── core/                   # [xboard-core] 领域模型、SQLx 查询、动态配置、鉴权、支付与业务服务
│   ├── protocols/              # [xboard-protocols] 纯函数实现 11 种客户端订阅协议生成与规则合并
│   ├── api/                    # [xboard-api] Axum HTTP 路由、中间件、WebSocket 节点同步、utoipa OpenAPI
│   └── jobs/                   # [xboard-jobs] 分布式定时任务（tokio-cron-scheduler）与持久化异步队列（apalis）
├── web-user/                   # React 19 + TypeScript + Vite + Tailwind + Shadcn UI（用户面板）
└── web-admin/                  # React 19 + TypeScript + Vite + Tailwind + Shadcn UI（管理后台）
```

### 各 Crate 依赖边界（单向无环）
- `crates/protocols`：**零数据库 / 零网络 I/O 依赖**。仅接收内存中的用户订阅上下文、节点列表与规则模板，纯函数输出订阅文本与响应头，便于独立做 100% 快照单元测试与 `rayon` 并行加速。
- `crates/core`：承载数据库访问（`sqlx`）、缓存（`redis` / `moka`）、密码学、领域实体、统一错误 `AppError` 及全部核心 Service。**不依赖 `axum` 具体路由层**。
- `crates/jobs`：依赖 `crates/core`，承载周期调度（流量重置、订单超时、佣金结算、统计归档）与异步消费者（邮件、Telegram、节点流量批处理）。
- `crates/api`：依赖 `crates/core`、`crates/protocols`（可选内嵌启动 `crates/jobs` 实现单二进制部署），负责 HTTP/WS 协议适配、请求校验、响应封装与静态前端托管。

---

## 2. 技术栈基线与分阶段引入原则

遵循根目录 [`agent.md`](../../agent.md) 规定：**全部采用最新稳定版，严禁回退旧版本，严禁首版一次性堆砌全量依赖**。

| 层级 | 组件选型与版本基线 | 关键约束 |
| :--- | :--- | :--- |
| **运行时与 Web** | `tokio 1.54.1` + `axum 0.8.9` + `tower 0.5.3` + `tower-http 0.7.1` | 服务端节点长连接直接启用 `axum` 的 `ws` feature，替代原 PHP Workerman |
| **OpenAPI 文档** | `utoipa 6.0.0` + `utoipa-axum 0.3.0` + `utoipa-swagger-ui 10.0.2` | 所有新增/重写的 User 与 Admin 接口必须附带 `#[utoipa::path]`，供前端自动生成强类型 TS SDK |
| **数据库与缓存** | `sqlx 0.9.1` (PostgreSQL + `tls-rustls`) + `redis 1.8.3` | 时间统一用 `chrono 0.4.45` (`DateTime<Utc>`)，`JSONB` 映射为 `serde_json::Value` 或强类型 `sqlx::types::Json<T>` |
| **序列化** | `serde 1.0.229` + `serde_json 1.0.154` + `serde-saphyr 2.2.0` | **严禁使用已废弃的 `serde_yaml`**，Clash / Mihomo 配置统一由 `serde-saphyr` 处理 |
| **安全与哈希** | `argon2 0.6.0` + `bcrypt 0.19.3` + `md-5 0.11.0` + `sha2 0.11.3` + `hmac 0.13.0` | TLS 统一走 `rustls 0.23.46`，禁止混入 `openssl-sys` |
| **队列与调度** | `apalis 1.3.0` + `apalis-postgres 1.2.0` + `tokio-cron-scheduler 0.15.1` | 迁移过渡期不消费旧 Laravel Horizon 私有格式队列；新任务统一走 PG 持久化队列或 Redis 流 |
| **日志与指标** | `tracing 0.1.44` + `tracing-subscriber 0.3.23` + `thiserror 2.0.21` | 全链路透传 `request_id`；压测阶段按需接入 `metrics 0.25.0` 与 Prometheus 导出 |
| **前端双端** | `React 19` + `TypeScript (strict)` + `Vite` + `Tailwind CSS v4` + `Shadcn UI` | 基于 `openapi.json` 自动生成 API 类型与客户端，禁止手写 `any` |

---

## 3. 数据类型与精度铁律（零妥协）

### 3.1 金额精度铁律（单位：分，`i64` / `BIGINT`）
- **绝对禁止使用 `f32` / `f64` 表示或计算任何货币金额**。
- 数据库与 Rust 结构体中，所有涉及资金的字段一律使用 PostgreSQL `BIGINT` 与 Rust `i64`（单位：**人民币分 / 最小货币整数单位**）：
  - `v2_user`: `balance`, `commission_balance`
  - `v2_plan`: `month_price`, `quarter_price`, `half_year_price`, `year_price`, `two_year_price`, `three_year_price`, `onetime_price`, `reset_price`
  - `v2_order`: `total_amount`, `handling_amount`, `discount_amount`, `surplus_amount`, `surplus_credit`（原 `refund_amount`）, `balance_amount`, `commission_balance`, `actual_commission_balance`
  - `v2_commission_log`: `order_amount`, `get_amount`
  - `v2_payment`: `handling_fee_fixed`
- **百分比与费率计算**（如用户专属折扣 `discount`、佣金比例 `commission_rate`、优惠券百分比折扣、通道手续费 `handling_fee_percent`）：
  - 统一使用**整数基点（Basis Points，万分比 `i64`）或整数百分比配合四舍五入整数算术**（例如 `(amount * rate_bps + 5000) / 10000`），杜绝浮点舍入误差。
- **并发账务红线**：涉及余额扣减、佣金划转、优惠券限量核销、礼品卡兑换、订单状态流转的操作，**必须在同一个 SQLx PostgreSQL 事务内使用 `SELECT ... FOR UPDATE` 行级悲观锁**，并以 `trade_no` 唯一约束保证支付回调 100% 幂等。

### 3.2 流量精度铁律（单位：字节，`i64` / `BIGINT`）
- **绝对禁止使用 `f32` / `f64` 累加或存储用户/节点流量**。
- 所有流量字段在 PostgreSQL 中统一为 `BIGINT`，在 Rust 中统一为 `i64`（单位：**字节 Bytes**）：
  - `v2_user`: `u`（上行字节）, `d`（下行字节）, `transfer_enable`（总可用字节）
  - `v2_server`: `u`, `d`, `transfer_enable`
  - `v2_stat_user` / `v2_stat_server` / `v2_traffic_reset_logs`: `u`, `d`
  - `v2_plan`: 数据库统一存储字节数 `BIGINT`（若管理端 API 兼容原版以 GB 整数传参，仅在 Admin DTO 转换层执行 `gb * 1_073_741_824_i64` 显式换算并加溢出检查）。
- **节点倍率（`rate`）计算**：
  - 节点倍率（如 `1.50` 倍、时段动态倍率 `rate_time_ranges`）在数据库中存为精确十进制或万分比整数 `rate_bps: i64`（`1.0` = `10000`）；节点上报原始字节 `(raw_u, raw_d)` 后，使用 `i128` 中间值计算 `((raw_bytes as i128 * rate_bps as i128) / 10000) as i64`，既防溢出又零浮点误差。

### 3.3 时间与 JSONB 规范
- **数据库存储**：所有时间列在 PostgreSQL 中统一使用 `TIMESTAMPTZ`（Rust 侧对应 `chrono::DateTime<chrono::Utc>`）。
- **API 兼容序列化**：原版 V1/V2 接口大量向前端与客户端返回 Unix 秒级时间戳（如 `expired_at`, `created_at`, `updated_at`, `paid_at`）。在 DTO 层通过 `#[serde(with = "chrono::serde::ts_seconds")]` / `ts_seconds_option` 自动序列化为 `i64` 秒级时间戳，做到**库内强类型 `TIMESTAMPTZ`、接口层无缝兼容**。
- **JSONB 规范**：原表中以 TEXT/JSON 存储的结构化列（如 `v2_server.protocol_settings`、`group_ids`、`route_ids`、`tags`、`rate_time_ranges`、`custom_outbounds`、`custom_routes`、`cert_config`；`v2_payment.config`；`v2_coupon.limit_plan_ids` 等）在 PostgreSQL 中全部采用原生 `JSONB` 并为 `group_ids` 建立 GIN 索引。

### 3.4 历史密码平滑迁移规范
兼容原 [`app/Utils/Helper.php::multiPasswordVerify`](../../app/Utils/Helper.php#L95-L104)：
- 登录验证时按 `password_algo` 分支识别：`md5`、`sha256`、`md5salt`、`sha256salt` 及默认 PHP `$2y$` Bcrypt / 新版 Argon2id。
- 当命中历史弱哈希（`md5*` / `sha256*`）且校验通过时，在同一请求内立即用 `argon2`（或 `bcrypt`）重哈希明文密码，清空 `password_algo` 与 `password_salt` 写回数据库，实现无感安全升级。

---

## 4. 统一错误处理（`AppError`）与 JSON 响应契约

### 4.1 `AppError` 设计（位于 `crates/core/src/error.rs`）

严禁在业务代码中随意 `.unwrap()` 或把数据库内部错误原文直接暴露给客户端。统一定义 `AppError` 并在 `crates/api` 实现 `axum::response::IntoResponse`：

```rust
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    /// 参数校验失败 (HTTP 422 / 400)
    #[error("{message}")]
    Validation {
        message: String,
        errors: Option<serde_json::Value>,
    },
    /// 未登录或 Token 失效 (HTTP 401)
    #[error("{0}")]
    Unauthorized(String),
    /// 权限不足 / 账号封禁 / 机器禁用 (HTTP 403)
    #[error("{0}")]
    Forbidden(String),
    /// 资源不存在 (HTTP 404)
    #[error("{0}")]
    NotFound(String),
    /// 触发频率限制 (HTTP 429)
    #[error("{0}")]
    TooManyRequests(String),
    /// 通用业务规则拦截（对齐原 ApiException，默认 HTTP 400 或自定义状态码）
    #[error("{message}")]
    Business {
        http_status: u16,
        code: u32,
        message: String,
    },
    /// 数据库异常 (记录完整 tracing::error! 日志，对外仅返回脱敏 500)
    #[error("数据库服务异常")]
    Database(#[from] sqlx::Error),
    /// Redis 缓存异常 (记录日志，对外返回脱敏 500)
    #[error("缓存服务异常")]
    Redis(#[from] redis::RedisError),
    /// 未预期内部错误 (HTTP 500)
    #[error("服务器内部错误")]
    Internal(#[from] anyhow::Error),
}
```

### 4.2 标准业务 JSON 响应信封（对齐原 `ApiResponse` Trait）

除第 5 节明确列出的「节点裸响应与订阅文本接口」外，所有 `/api/v1/*` 与 `/api/v2/*` 业务接口严格遵循原 [`app/Helpers/ApiResponse.php`](../../app/Helpers/ApiResponse.php) 格式：

1. **常规成功 / 失败响应**：
   ```json
   {
     "status": "success",
     "message": "操作成功",
     "data": {},
     "error": null
   }
   ```
   失败时 `status` 为 `"fail"`，`message` 为具体可读提示，`data` 为 `null`，表单校验明细放在 `error` 对象中。
2. **后台分页响应**（对齐 `ApiResponse::paginate`）：
   ```json
   {
     "total": 128,
     "current_page": 1,
     "per_page": 15,
     "last_page": 9,
     "data": []
   }
   ```

---

## 5. 节点通信（`UniProxy` & `ServerV2`）100% 兼容铁律

> **最高优先级警告**：市面上现成的节点后端（**V2bX / XrayR / Xboard-Node / Soga**）均按硬编码路径与裸 JSON 字段解析面板响应。以下接口**严禁套用常规 `{status, message, data}` 信封改写已有顶层结构**！

### 5.1 路由路径与双重鉴权兼容
必须同时挂载并兼容 V1 与 V2 两套节点路由：
- **V1 路径**（中间件 `ServerAuthV1`）：`/api/v1/server/UniProxy/{config,user,push,alive,alivelist,status}`
  - 校验 Query/Body 参数：`token`（恒定时间比较 `constant_time_eq` 对比系统 `server_token`）、`node_id`（先按 `v2_server.code` 匹配，再按 `v2_server.id` 匹配）、可选 `node_type`（兼容 `v2node` 归一化）。
- **V2 路径**（中间件 `ServerAuthV2`）：`/api/v2/server/{handshake,report,config,user,push,alive,alivelist,status}` 及 `/api/v2/server/machine/{nodes,status}`
  - 支持两种鉴权分支：
    1. **单节点模式**：校验全局 `server_token` + `node_id`（`handshake` 时 `node_id` 可空）。
    2. **整机托管模式（`machine_id` 存在时）**：校验 `v2_server_machine` 的 `(id, token)` 且 `is_active = true`，校验 `node_id` 归属该 `machine_id` 且 `enabled = true`，并异步更新 `last_seen_at`。

### 5.2 各端点精确 JSON 契约与 ETag 规范

| 端点 | 方法 | 请求体格式 | 精确响应格式（禁止破坏字段名与层级） | 缓存 / 状态码要求 |
| :--- | :--- | :--- | :--- | :--- |
| **`config`** | `GET` | — | **裸对象**（不包 `data`）：顶层直接展开节点协议配置（`protocol`, `listen_ip: "0.0.0.0"`, `server_port`, `network`, `networkSettings`, 各协议专属字段, 可选 `routes`, `custom_outbounds`, `custom_routes`, `cert_config`）+ `"base_config": {"push_interval": 60, "pull_interval": 60}`。完整覆盖全部 11 种节点类型：`shadowsocks`（含 2022 `server_key` 派生）、`vmess`、`trojan`、`vless`（含 `tls=2` Reality 与 `decryption`）、`hysteria`（v1/v2）、`tuic`、`anytls`、`socks`、`naive`、`http`、`mieru`。 | 计算响应体 SHA-1 作为带双引号 `"\"<sha1>\""` 的 `ETag` 头；若请求头 `If-None-Match` 包含该哈希，直接返回 **`304 Not Modified` 空响应体**。 |
| **`user`** | `GET` | — | **裸对象**：`{"users": [{"id": 1, "uuid": "...", "speed_limit": null, "device_limit": 3}, ...]}`（仅返回归属节点 `group_ids`、未封禁、`u + d < transfer_enable` 且未过期的用户）。 | 更新节点心跳缓存；支持同款 SHA-1 `ETag` 与 **`304 Not Modified`**。 |
| **`push`** | `POST` | `{"<user_id>": [u_bytes, d_bytes], ...}` | 标准成功包：`{"status": "success", "message": "操作成功", "data": true, "error": null}`；格式非法返回 HTTP `422`。 | 批量事务更新用户 `u`/`d`（乘节点当前倍率）、节点 `u`/`d` 及当日 `v2_stat_user` / `v2_stat_server` 聚合记录。 |
| **`alivelist`** | `GET` | — | **裸对象**：`{"alive": {"<user_id>": 2, ...}}`。**注意**：当无在线用户时，`alive` 必须序列化为空对象 `{}`（Rust 使用 `BTreeMap<String, u32>`），**严禁序列化为空数组 `[]`**！ | HTTP `200` |
| **`alive`** | `POST` | `{"<user_id>": ["ip1", "ip2"], ...}` | **裸对象**：`{"data": true}`（解析失败返回 HTTP `400` `{"error": "Invalid online data"}`）。 | 更新设备在线状态表/缓存并广播至同组 WebSocket 节点。 |
| **`status`** | `POST` | `{"cpu": 12.5, "mem": {"total": ..., "used": ...}, "swap": {...}, "disk": {...}}` | **裸对象**：`{"data": true, "code": 0, "message": "success"}`。 | 写入节点负载状态缓存。 |

### 5.3 节点 WebSocket 协议兼容
对齐原 [`app/WebSocket/NodeWorker.php`](../../app/WebSocket/NodeWorker.php) 与 `NodeEventHandlers.php`：
- 握手鉴权超时 10 秒，服务端每 55 秒主动下发 ping，处理 `pong`、`node.status`、`report.devices`、`request.devices` 四类事件，实现跨节点实时在线设备数限制。

---

## 6. 插件体系重构策略（静态安全替代动态反射）

原 PHP 版通过 `PluginManager` / `HookManager` 动态扫描目录并反射执行代码。在 Rust 中统一重构为**编译期强类型 Trait + 数据库配置驱动**：
1. **`PaymentDriver` Trait**（位于 `crates/core/src/payments/`）：
   - 统一抽象 `config_form()`（向管理后台返回动态配置表单 Schema）、`create_payment(order, config)`（生成扫码链接/收银台 URL/Stripe Intent）、`verify_notify(headers, query, body, config)`（验签并解析回调单号与金额）。
   - 内置实现全部核心渠道：`Epay`、`AlipayF2f`、`Stripe`、`Btcpay`、`Coinbase`、`CoinPayments`、`Mgate`。
2. **Telegram Bot 模块**：内聚为 `crates/core/src/telegram/` 标准服务与 `/api/v1/guest/telegram/webhook` 处理器，支持绑定账号、查询流量、最新订阅链接与工单/订单管理员推送。

---

## 7. 质量门禁与完成定义（Definition of Done）

每一个迁移步骤交付前，必须同时满足以下条件：
1. **零占位符**：严禁在已勾选完成的模块中留下 `todo!()`、`unimplemented!()` 或硬编码假数据。
2. **静态检查与测试全绿**：`cargo check --workspace`、`cargo clippy --workspace -- -D warnings`、`cargo test --workspace` 全部零警告、零失败通过；前端阶段 `tsc --noEmit` 与 `vite build` 零错误通过。
3. **进度同步**：每完成一个子模块，立即将对应条目更新为 `[x]`。
