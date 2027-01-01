<div align="center">

# ⚡ Rust-Xboard

**下一代高性能代理面板与节点编排后端 — 使用 Rust + PostgreSQL + React 19 完整重写**

[![CI](https://github.com/emmaforge/Rust-Xboard/actions/workflows/ci.yml/badge.svg)](https://github.com/emmaforge/Rust-Xboard/actions/workflows/ci.yml)
[![Release](https://github.com/emmaforge/Rust-Xboard/actions/workflows/release.yml/badge.svg)](https://github.com/emmaforge/Rust-Xboard/actions/workflows/release.yml)
[![Rust](https://img.shields.io/badge/Rust-Edition%202024-DEA584?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![PostgreSQL](https://img.shields.io/badge/PostgreSQL-16%20%2F%2017%20%2F%2018-4169E1?logo=postgresql&logoColor=white)](https://www.postgresql.org/)
[![React](https://img.shields.io/badge/React-19%20%2B%20Tailwind%20v4-61DAFB?logo=react&logoColor=black)](https://react.dev/)
[![License](https://img.shields.io/badge/License-Apache--2.0-10B981.svg)](./LICENSE)

<p>
  <a href="#-rust-重写提升了多少同机-php-原版实测对照">性能提升实测</a> •
  <a href="#-核心亮点">核心亮点</a> •
  <a href="#-系统架构">系统架构</a> •
  <a href="#-协议与客户端兼容矩阵">协议矩阵</a> •
  <a href="#-xray-core-v26119-全特性对齐">Xray v26.11.9</a> •
  <a href="#-fork-新增能力">Fork 新增</a> •
  <a href="#-快速部署宿主机源码">快速部署</a> •
  <a href="#-从原版-xboard-迁移数据库mysql--postgresql">数据库迁移</a> •
  <a href="#-高并发与安全工程设计">性能与安全</a> •
  <a href="#-环境变量参考">环境变量</a> •
  <a href="#-运维-cli-工具xboard-cli">运维 CLI</a> •
  <a href="#-本地开发与测试">本地开发</a>
</p>

</div>

---

> [!TIP]
> **默认零 Redis 依赖，单库即启**：开箱仅需 **PostgreSQL** 即可运行完整面板、实时节点 WebSocket、分布式定时任务与持久化异步队列；当业务规模增长时，可随时挂载 Redis 并在后台**一键热启用 Redis 读缓存**（无需重启、断开自动熔断回退 PostgreSQL、恢复自动重连）。

**Rust-Xboard** 是面向生产环境打造的现代代理运营与节点管理平台。后端采用纯 Rust 单二进制架构（`Axum 0.8` + `Tokio` + `SQLx 0.9` + `utoipa`），前端内置基于 **React 19** 的用户端与管理端双 SPA 静态托管，完整兼容 **V2bX / XrayR / Xboard-Node**（UniProxy HTTP V1/V2 + 原生 WebSocket）及 **11 种主流代理协议与 11 种客户端订阅格式**，并原生对齐 **Xray-core v26.11.9** 最新协议特性。

> [!IMPORTANT]
> **本仓库是 [huangming774/rust-xboard](https://github.com/huangming774/rust-xboard) 的独立维护 fork。** 上游完成了 Rust + PostgreSQL + React 19 的完整重写与性能工程（下方性能对照与核心架构源自上游，感谢上游作者）；本 fork 在其基础上增加了主题系统、内置插件、Telegram Suite、订阅防共享、余额充值、签名自更新、宿主机源码部署与原版 Xboard 数据库迁移工具链等大量能力，并持续独立维护与发版。问题与贡献请提交到本仓库，勿向上游反馈 fork 专属行为。


---

## 📊 Rust 重写提升了多少？（同机 PHP 原版实测对照）

在**同一台机器（AMD Ryzen 7 4800H 16 核 / 15.4 GB RAM）、同一份数据集（10,001 活跃用户 / 50 节点 / 10,000 订单 / 4,500 节点日统计）、同一个 Go Keep-Alive 压测器**下，我们将 **Rust-Xboard（默认无 Redis、单二进制 + PostgreSQL 18 `synchronous_commit=on`）** 与**满血性能档的原版 PHP Xboard**（官方镜像 `cedar2025/xboard:latest`：PHP 8.2 + **Swoole/Octane 16 workers** + **Horizon 16 workers** + Redis 7 + MySQL 8.4，`config:cache`/`event:cache` 全开、跳过 Caddy 直连 Octane）进行了 1:1 端到端实测：

### 同机同数据实测对照（全场景 `0` 错误 / `0.000%` 失败率）

| 压测场景 | 并发 | 原版 PHP Xboard *(Octane 16w + Redis + MySQL 8.4)* | Rust-Xboard *(单二进制 + PG 18，无 Redis)* | Rust 实测提升 |
| :--- | ---: | :--- | :--- | :--- |
| **轻量接口基线** *(PHP `guest/comm/config` vs Rust `/health`)* | 64 | `1,581.1 RPS` · p99 `68.8 ms` | **`7,831.3 RPS`** · p99 **`10.0 ms`** | **5.0× 吞吐** · p99 降 **6.9×** |
| **节点配置 `UniProxy/config 200`**（50 节点轮询） | 64 | `1,195.6 RPS` · p99 `89.8 ms` | **`9,118.0 RPS`** · p99 **`11.4 ms`** | **7.6× 吞吐** · p99 降 **7.9×** |
| **节点配置 `UniProxy/config 304`**（ETag 命中） | 64 | `1,151.4 RPS` · p99 `96.3 ms` | **`9,470.3 RPS`** · p99 **`9.1 ms`** | **8.2× 吞吐** · p99 降 **10.6×** |
| **1 万用户拉取 `UniProxy/user 200`**（~920 KB JSON） | 32 | `216.6 RPS` (`191.9 MB/s`) · p50 `142.3 ms` | **`1,965.4 RPS`** (**`1,816.2 MB/s` ≈ 1.77 GB/s**) · p50 **`15.0 ms`** | **9.1× 吞吐** · **9.5× 带宽** |
| **1 万用户轮询 `UniProxy/user 304`**（ETag 命中） | 64 | `319.5 RPS` · p50 `195.2 ms` · p99 `253.9 ms` | **`9,571.4 RPS`** · p50 **`6.6 ms`** · p99 **`10.1 ms`** | **30.0× 吞吐** · p50 降 **29.8×** |
| **Clash Meta 订阅渲染**（50 节点 / 1,000 轮询用户） | 32 | `54.5 RPS` (`1.32 MB/s`) · p50 `581.5 ms` | **`2,807.4 RPS`** (`61.28 MB/s`) · p50 **`11.3 ms`** | **51.5× 吞吐** · p50 降 **51.3×** |
| **管理端仪表盘 `/stat/getStats`**（冷查 / 64 并发） | 64 | 冷查 `79.5 ms` · 并发 `185.3 RPS` · p99 `430.3 ms` | 冷查 **`19.2 ms`** · 并发 **`7,732.0 RPS`** · p99 **`10.8 ms`** | **41.7× 吞吐** · p99 降 **40.0×** |
| **节点流量合并上报 `POST /v2/server/report`**（100 用户+状态） | 16 | HTTP 仅异步推 Redis `455.3 RPS`<br>Horizon 真实落库 **~367 行/秒**（8s 积压 13,782 Job ≈ 需排空 20 分钟） | HTTP **同步全量落盘** **`706.6 RPS`**<br>净新真实落库 **`56,630 行/秒`**（0 积压，字节级零偏差） | HTTP **1.55×**<br>**真实落库 ~154×** |
| **整套部署栈内存与组件** | — | 5+ 组件常驻 · 空闲 **`1.64 GiB`** / 读压测 **`1.96 GiB`** / 上报积压 **`2.68 GiB`** | **单二进制（几十 MB）+ PG**（无 Redis / 无 Horizon） | 运维与内存大幅收缩 |
| **PG18 异步队列并发领取**（12 万混合队列，8 worker） | 8 | 强依赖 Redis + Horizon（数据库无索引扫表优化前 `43.8 ms`） | **`7,262.4 TPS`**（avg **`1.102 ms`**），单次计划 **`0.039 ms`** | 领取耗时降 **>1,100×** |

> 完整对比方法、源码级差距归因、`EXPLAIN (ANALYZE, BUFFERS)` 计划、字节级入账核验与运营容量换算见 👉 **[docs/BENCHMARK.md](docs/BENCHMARK.md)**。

---

## ✨ 核心亮点

| 维度 | 能力说明 |
| :--- | :--- |
| **🚀 单二进制全栈一体** | 单一 `xboard-api` 二进制内嵌 HTTP API、原生 Axum WebSocket 节点中心、10 项定时任务调度器、持久化异步任务池与双端 SPA 预压缩静态托管（`.zst`/`.br`/`.gz` 直出 + 64 MiB 内存缓存）。 |
| **🐘 PostgreSQL 优先 + Redis 热切换** | 验证码、一次性登录、分布式锁、设备心跳、异步任务队列与多实例 WS Outbox 均由 PostgreSQL 承接；可选开启 Redis L2 读缓存并支持 10s 跨副本状态同步与 15s 自动熔断回退。 |
| **💰 零浮点精确账务与流量** | 全链路禁用 `f32`/`f64` 计费：余额、订单、佣金统一使用 `i64`（分），流量统一使用 `i64`（字节），倍率与费率采用 `i128` 整数基点（`bps`），数据库聚合使用 `::numeric` 防 `BIGINT` 溢出。 |
| **🌐 完整节点协议 & Xray v26.11.9** | 全面兼容 UniProxy V1/V2 HTTP（含预序列化 SHA-1 ETag `304`）、Tidalab 兼容接口及原生多路复用 WebSocket；支持 VLESS Encryption（ML-KEM-768）、REALITY ML-DSA-65（`pqv`/`mldsa65Seed`）、XHTTP（`mode`/`extra`/`xmux`/`downloadSettings`）与 `finalmask`。 |
| **📦 11 种纯函数订阅渲染引擎** | `crates/protocols` 零 IO 引擎覆盖 Clash、Mihomo、Sing-Box、Surge、QuantumultX、Shadowrocket、Loon、Stash、Surfboard、SIP008 与 General Base64；支持预解析模板 AST 缓存、`HEAD` 零正文快速响应头与大订阅 `spawn_blocking` 隔离渲染。 |
| **💳 7 种支付网关 & Telegram Bot** | 内置 EPay、AlipayF2F（强制 RSA2，禁 SHA-1）、Stripe、BTCPay、Coinbase Commerce、CoinPayments、MGate；支持 Telegram Webhook 账户绑定、流量查询、工单回复及节点离线/业务告警。 |
| **🎨 现代化 React 19 双端前端** | 基于 `openapi.json` 生成 100% 类型安全 SDK（`openapi-typescript` + `openapi-fetch`）；用户端内置 **8 种语言**（简/繁中、英、日、俄、法、西、阿拉伯语含自动 RTL 布局）与亮暗主题；后台支持动态 `secure_path` 挂载与无损节点表单编辑。 |
| **🛡️ 生产级安全与多实例扩展** | `unsafe_code = "forbid"`、PostgreSQL 迁移/运行双角色最小权限隔离（`xboard_migrator` / `xboard_app`）、强熵 `JWT_SECRET` + 可吊销会话、双层 `governor` IP 限流、出站 SSRF 防护、限量套餐下单预留 + 开通复核、流量上报事务幂等去重与 `LISTEN/NOTIFY` 跨实例 WS 推送。 |

---

## 🧩 Fork 新增能力

以下为本 fork 在上游基础上新增（或显著扩展）的能力，均带后台开关、可按需启停：

| 能力 | 说明 |
| :--- | :--- |
| **🎨 主题系统** | 上传经校验的主题 zip（名称白名单、ZipSlip/符号链接/zip-bomb 防护、SHA-256 清单校验、原子安装）；主题只提供 CSS 变量与配置，**不执行主题 JavaScript**。 |
| **🔌 内置插件（8 个）** | 编译期注册的内置插件体系；第三方插件上传暂未开放（上传/删除接口为明确的 400 占位），新功能以原生内置方式加入。 |
| **✈️ Telegram Suite** | 节点离线/到期/流量提醒、每日流量排行、个人周/月汇总、群内签到奖励等运营消息，模板可预览，提醒类功能可与旧版 Bot 通知二选一避免重复发送。 |
| **🛡️ 订阅防共享** | 按 IP 数量与时间窗检测订阅共享，默认 **alert-only（只告警不封禁）**，可调阈值与排除管理员。 |
| **💰 余额充值** | 独立充值订单（不激活套餐），回调签名 + 金额核对 + 幂等入账与订单状态同事务更新，支持后台手动结算兜底。 |
| **🔏 签名自更新** | 仅手动确认更新（永不自动）：检查 GitHub Releases，下载后校验 SHA-256 与 **Ed25519 签名**，更新前自动 `pg_dump` 备份，健康检查失败自动回滚。见 [docs/self-update.md](docs/self-update.md)。 |
| **🖥️ 宿主机源码部署** | systemd 部署：源码构建、专用系统用户、PostgreSQL/Redis 在宿主机、反向代理自选。见 [docs/host-deployment.md](docs/host-deployment.md)。 |
| **🔐 安全加固** | 登录失败锁定与注册 IP 限流、后台配置保存 allowlist（未知键 422 拒绝）、管理员双因素认证（TOTP + 恢复码）、主题上传路径穿越全套防护、登录页验证码（Turnstile 等）。 |
| **🗄️ 原版数据库迁移** | 原版 Xboard（MySQL）离线转换 + 单事务导入 PostgreSQL，逐表行数对账。见下方「数据库迁移」一节。 |

---

## 🏗️ 系统架构

```mermaid
flowchart TB
    subgraph Clients["客户端与浏览器"]
        Browser["用户端 SPA / 管理后台 SPA<br/>(React 19 · 8 语言 · 预压缩静态托管)"]
        SubClient["订阅客户端<br/>(Mihomo / Sing-Box / Surge / Loon / Shadowrocket / v2rayN ...)"]
        Nodes["代理节点 / 托管宿主机<br/>(Xray-core v26.11.9 / V2bX / XrayR / Xboard-Node)"]
    end

    subgraph API["xboard-api 单二进制进程 (Rust / Axum 0.8 / Tokio)"]
        Middleware["请求入口层<br/>GlobalConcurrencyLimitLayer · 节点/重查询独立配额 · Governor IP 限流 · CORS/CSP"]
        HTTP["REST API & SPA 托管<br/>Auth / Commerce / Admin(dynamic secure_path) / UniProxy V1&V2 / Precompressed SPA"]
        SubEngine["订阅渲染管线<br/>Moka try_get_with 单飞缓存 · HEAD 零正文快路径 · 模板 AST 缓存 · spawn_blocking 隔离"]
        WS["原生 WebSocket 注册中心<br/>写任务先行 · 4 MiB 字节背压 · 120ms 设备广播合并 · PG Outbox 监听器"]
        Jobs["内置调度器与工作池 (xboard-jobs)<br/>10 项 Cron (PG 分布式锁) · 自适应退避轮询 · 外部通知半数隔离 · available_at 异步重试"]
    end

    subgraph Data["数据与外部服务"]
        PG[("PostgreSQL 16+ / 17 / 18 (必选核心)<br/>xboard_migrator 启后即关 · xboard_app 最小权限 DML<br/>v2_async_job · v2_ws_node_outbox · LISTEN/NOTIFY")]
        Redis[("Redis 7 (可选热切换)<br/>L2 读缓存 · Auth Pub/Sub 失效 · 15s 自动熔断回退")]
        Ext["外部集成<br/>7 种支付网关 · Telegram Bot API · Lettre 连接池 SMTP"]
    end

    Browser --> Middleware
    SubClient --> Middleware
    Nodes -->|"UniProxy HTTP / ETag 304"| Middleware
    Nodes <-->|"WebSocket 实时双向同步"| WS

    Middleware --> HTTP
    Middleware --> SubEngine
    HTTP --> PG
    SubEngine --> PG
    WS <-->|"v2_ws_node_outbox + LISTEN/NOTIFY"| PG
    Jobs <--> PG
    HTTP -.->|"可选 L2 缓存"| Redis
    WS -.->|"可选 L2 缓存"| Redis
    Jobs --> Ext
    HTTP --> Ext
```

---

## 🌐 协议与客户端兼容矩阵

### 1. 支持的 11 种节点协议

| 协议 (`type`) | 传输 / 安全能力 | 亮点支持 |
| :--- | :--- | :--- |
| **VLESS** | TCP / WS / gRPC / HTTPUpgrade / **XHTTP** · TLS / **REALITY** | Xray v26.11.9 **VLESS Encryption（ML-KEM-768）**、**REALITY ML-DSA-65**、`finalmask`、入站 `-udp443` 自动规范化、ECH、uTLS、Multiplex |
| **Trojan** | TCP / WS / gRPC / **XHTTP** · TLS / **REALITY** | 完整 `reality_settings`（含 `mldsa65Seed`）、`finalmask`、Shadowrocket/Mihomo/Loon 订阅映射 |
| **Shadowsocks** | Plain / **SS2022** (`2022-blake3-*`) · obfs / v2ray-plugin | 精确复刻 `derive_server_key` 与 `{serverKey}:{userKey}` 密钥派生 |
| **VMess** | TCP / WS / gRPC / H2 / HTTPUpgrade · TLS | 兼容 Legacy / AEAD、`tls_settings` 与 `multiplex` |
| **Hysteria / Hysteria2** | UDP · TLS / Salamander Obfs | 端口跳跃（`20000-30000`）、上下行带宽声明、v1/v2 双版本兼容 |
| **TUIC** | QUIC (v5) · TLS | 拥塞控制（`bbr`/`cubic`）、`zero_rtt_handshake`、ALPN |
| **AnyTLS** | TLS · 动态填充方案 | 内置默认 `padding_scheme`、支持 ECH 与客户端版本过滤 |
| **Socks / HTTP / Naive / Mieru** | TCP / UDP / TLS | 完整 UniProxy 配置下发与按客户端能力自动筛选 |

### 2. 支持的 11 种客户端订阅格式

| 客户端 / `flag` | Content-Type | 核心特性与 Xray v26.11.9 适配 |
| :--- | :--- | :--- |
| **Clash Meta (Mihomo)** (`meta` / `mihomo`) | `text/yaml` | 递归映射 `xhttp-opts`（`reuse-settings` / `download-settings`）、独立 `support-x25519mlkem768` 开关、`-udp443` 规范化、缓存 AST + `HashSet` 顺序去重 |
| **Stash** (`stash`) | `text/yaml` | 完整映射 `xhttp-opts` / `xmux` / `download-settings`（`sni`）与客户端版本过滤 |
| **Clash Classic** (`clash`) | `text/yaml` | 自动输出 `profile-web-page-url`、`content-disposition`、自定义模板覆写 |
| **Sing-Box** (`sing-box` / `sfa` / `sfi`) | `application/json` | 自动识别内核版本（1.11 / 1.12 / 1.13+ 语法适配）、预解析 JSON 模板缓存、静态正则匹配 |
| **General / Xray** (`v2rayn` / `v2rayng` / `v2box`) | `text/plain` (Base64) | 保留客户端 `flow=xtls-rprx-vision-udp443`、完整输出 `pqv`、`spx`、`encryption`、XHTTP `mode`/`extra` 及 `fm`（`finalmask`） |
| **Loon** (`loon`) | `text/plain` | 官方 `xhttp-mode=` + `xhttp-xmux-*` + `xhttp-download-*` 映射；拆解 VLESS Encryption 为 `encryption-mode` / `encryption-rtt` / `encryption-public-keys` |
| **Shadowrocket** (`shadowrocket`) | `text/plain` (Base64) | 放行 VLESS/Trojan XHTTP、状态信息行与流量到期虚拟节点 |
| **Surge / Surfboard** (`surge` / `surfboard`) | `application/octet-stream` / `text/plain` | 托管订阅头（`#!MANAGED-CONFIG`）、`$subs_link`/`$subs_domain` 注入与安全域过滤 |
| **Quantumult X** (`quantumult%20x`) | `text/plain` (Base64) | 自动规范化流控并过滤不支持的传输层 |
| **Shadowsocks SIP008** (`shadowsocks`) | `application/json` | 标准 SIP008 JSON 在线配置格式 |

> [!NOTE]
> 所有 11 种订阅协议在收到 **`HEAD`** 请求时均走 `prepare_subscription_head` + `render_subscription_headers` 快路径：直接返回与 `GET` 完全一致的 `Content-Type`、`subscription-userinfo`、`profile-title`、`content-disposition` 等响应头，**零节点查询、零模板解析、零正文渲染**。

### 3. 内置支付网关与通知渠道

- **支付网关（7 种）**：`EPay`、`AlipayF2F`（强制 `RSA2`）、`Stripe`、`BTCPay`、`Coinbase Commerce`、`CoinPayments`、`MGate` — 全链路回调通道绑定校验（`payment_id`）+ 跨订单 `(payment_id, callback_no)` 防重放唯一索引 + 金额严格核对。
- **消息通知**：内置 **Telegram Bot**（Webhook 跨副本去重、`/bind` 唯一绑定保护、查流量、工单回复、管理员订单/离线告警）与 **Lettre 连接池 SMTP**（按配置热替换复用连接，支持数据库自定义 HTML 模板）。

---

## 🔬 Xray-core v26.11.9 全特性对齐

本面板保持**零内置代理内核**架构，可直接对接任意外部 **Xray-core v26.11.9** 节点程序：

1. **服务端严格合规**：后台校验 `finalmask` 与 XHTTP `extra` 必须为合法 JSON 对象（拒绝数组与冲突的 `extra.headers.Host`），`custom_outbounds`/`custom_routes` 必须为 JSON 数组；下发 UniProxy 配置时自动将 VLESS 客户端流控 `xtls-rprx-vision-udp443` 规范化为服务端接受的 `xtls-rprx-vision`，且在 `tls = 0` 时屏蔽已保留的非活动 TLS/REALITY 字段。
2. **后台无损编辑**：管理端 [NodeFormDrawer.tsx](web-admin/src/components/nodes/NodeFormDrawer.tsx) 在切换 TLS/REALITY 模式时完整保留非活动配置与未知扩展字段；清空伪装域名（Host）时同步清理旧 `headers.Host` 且保留其他自定义 Header。
3. **现成节点端补丁**：由于上游现成 `Xboard-Node v1.13` 尚未透传顶层 `finalmask` 与 REALITY `mldsa65Seed`，仓库随附可直接应用的补丁文件 [docs/patches/xboard-node-v1.13-xray-v26.patch](docs/patches/xboard-node-v1.13-xray-v26.patch)：

```bash
# 在 Xboard-Node v1.13 源码目录中应用补丁并升级 Xray-core v26.11.9 依赖
git apply /path/to/Rust-Xboard/docs/patches/xboard-node-v1.13-xray-v26.patch
```

---

## 🚀 快速部署（宿主机源码）

> [!IMPORTANT]
> 本 fork 的生产部署方式是宿主机源码 + systemd（见下），**不提供
> Docker 部署**（旧 `install.sh` / `docker-compose.yml` / Dockerfile
> 已移除，请勿再按 Docker 路径部署）。使用预编译包前，按对应发布页的说明，
> 用部署时独立确认的公钥验证 `SHA256SUMS.txt.sig`，再核对下载的架构包。
> 公钥配置见[自更新运维手册](docs/self-update.md)第 4 节。

在普通 Linux 宿主机上从源码构建、由 systemd 托管（`Restart=always`），PostgreSQL 与 Redis 直接跑在宿主机上，反向代理（Caddy / Nginx）自选。完整步骤、目录布局、环境变量与升级/恢复流程见 **[docs/host-deployment.md](docs/host-deployment.md)**：

```bash
git clone https://github.com/emmaforge/Rust-Xboard.git
cd Rust-Xboard
# 按 docs/host-deployment.md 准备 PostgreSQL / Redis 后：
sudo bash deploy/host/install.sh
```

安装脚本会创建专用 `xboard` 系统用户与 `/opt/xboard-rust` 布局、构建后端与双端前端、生成 `.env`、安装 systemd unit；数据库与角色的创建、反向代理配置与首个管理员初始化按指南完成。

### 初始化管理员与站点密钥

按[宿主机部署指南](docs/host-deployment.md#53-first-run--xboard-cli-install)准备数据库角色和环境文件。先启动 API，它会等迁移服务成功后再启动。

```bash
sudo systemctl start xboard-api &&
  curl -fsS --max-time 10 http://127.0.0.1:7001/api/v1/health
```

如已调整 `APP_PORT`，将 `7001` 换成实际端口。服务仍在启动时，稍候复查。确认 HTTP 200 且响应含 `"database":"ok"` 后，在交互式终端从安装目录执行下列命令。如果健康检查持续失败，先查看 `xboard-migrate.service` 和 `xboard-api.service` 的日志，暂不执行初始化。

```bash
cd /opt/xboard-rust
sudo -u xboard ./bin/xboard-cli install --email admin@example.com
```

该命令将校验迁移状态、创建管理员账号并自动生成随机 `server_token` 与后台隐藏路径 `secure_path`。省略 `--password` 时会自动生成密码；生成密钥只在交互式终端输出，请当场保存。

- 健康检查：`GET http://<host>:7001/api/v1/health`
- 用户端入口：`http://<host>:7001/`
- 管理端入口：`http://<host>:7001/<install 输出的 secure_path>`

### 可选 Redis 读缓存

默认纯 PostgreSQL 模式即可运行。规模增长后，如需启用 Redis：

1. 在宿主机安装并启动 Redis（见 [docs/host-deployment.md](docs/host-deployment.md) §3.2）。
2. 在 `/opt/xboard-rust/.env` 中设置 `REDIS_URL=redis://127.0.0.1:6379/0`。
3. 登录管理后台 → **系统设置** → 打开 **「启用 Redis 缓存」** 开关，无需重启即可跨实例热生效。

使用原生 Redis Cluster 时，保持 `REDIS_URL` 为空，并通过 `REDIS_NODES` 配置逗号分隔的初始节点；所有节点使用相同的 ACL 凭据：

```env
REDIS_URL=
REDIS_NODES=redis://user:password@redis-1:6379,redis://user:password@redis-2:6379,redis://user:password@redis-3:6379
REDIS_NAMESPACE=panel-a
```

集群模式会自动处理节点路由，并按 key slot 拆分 `MGET`、批量 `DEL` 和批量 `SET EX`。Cluster 节点只能使用 DB 0。

管理后台 → **系统设置** 另有 **「使用 Redis Cluster」** 开关：开启时使用 `REDIS_NODES`、关闭时使用 `REDIS_URL`，缓存启用中切换会先测试连接，失败自动回退原模式，无需重启即可跨实例生效。未保存过该开关的存量部署保持原行为：仅配置 `REDIS_NODES` 时默认 Cluster，否则单节点。

Redis 熔断期间的缓存失效标记会同时写入 PostgreSQL `v2_cache_pending_invalidation`，进程重启或其他副本恢复连接时都会按版本重放补偿，避免旧缓存被重新读出。

`REDIS_NAMESPACE` 为缓存键、队列键、锁和鉴权频道设置部署前缀。独占 Redis 可留空；多个面板共享同一 Redis/Cluster 时必须为每个面板设置不同命名空间。

### 反向代理注意事项（Nginx / Caddy）

使用 [宿主机部署指南中的 TLS 代理模板](docs/host-deployment.md#7-reverse-proxy--caddy-and-nginx)。应用在未设置 `TRUSTED_PROXIES` 时只信任回环地址 `127.0.0.0/8` 和 `::1/128`，显式设为空时会忽略转发的客户端 IP。代理在其他主机时，只加入实际代理地址；经 Cloudflare 时，按指南配置边缘地址。

保持所有请求路径不变，并为 `/ws` 与 `/api/v2/server/ws` 保留 WebSocket 升级支持。日志应过滤订阅路径、后台路径和认证信息。

---

## ⚙️ 高并发与安全工程设计

<details>
<summary><b>📊 点击展开：22 项高并发性能优化一览</b></summary>

1. **进程级全局限流 + 分类配额**：使用 `tower::limit::GlobalConcurrencyLimitLayer` 共享进程总并发，并为节点上报（`NODE_REPORT_MAX_CONCURRENCY`）和后台/订阅重查询（`HEAVY_QUERY_MAX_CONCURRENCY`）分配独立配额，防止慢查询或节点风暴耗尽 PG 连接池。
2. **节点热路径单次解析 + 零拷贝 + 批量写**：V2 `/server/report` 与 `/status` 通过类型化信封一次反序列化并**全报文前置校验再落库**；流量写入经服务层与存储层双重按 `user_id` 聚合后走单事务 `UNNEST`；流量更新不再改动 `v2_server.updated_at` 与 `config_version`。
3. **节点拉取零拷贝预序列化 ETag 缓存**：`/UniProxy/config` 与 `/UniProxy/user` 通过 `moka::try_get_with` 共享预序列化 `(bytes, sha1)` 快照（`Bytes::from_owner` 零拷贝响应，按字节限容 `64 MiB` / `16 MiB`）与 15s 心跳防抖；节点/路由/封禁/重置/超额变更时通过 `NodeRegistry` 纪元即时失效。
4. **机器鉴权单查 + 心跳节流**：`verify_node_v2` 以单条 `LEFT JOIN` + `to_jsonb` 获取机器与绑定节点，并将 `last_seen_at` 节流为每机每 30s 最多写一次。
5. **WebSocket 写任务先行 + 4 MiB 字节背压 + 合并广播 + 多实例 Outbox**：连接建立时先启动 `writer_task` 再异步流式推送初始 `sync.config`/`sync.users`；每连接强制 4 MiB 待发字节上限；`report.devices` 经 120ms 窗口合并与单条批量 SQL 查询；`v2_ws_node_outbox` + PostgreSQL `LISTEN/NOTIFY` 实现跨副本实时推送 `sync.user.delta`。
6. **订阅单飞去重 + 预解析模板 + 快速 `HEAD` + `spawn_blocking`**：节点列表与自定义模板改用 `try_get_with` 防缓存击穿；YAML/JSON 模板 AST 与正则全量缓存；代理组去重改为 `O(N)` 顺序保持 `HashSet`；`HEAD` 零查节点零渲染；大订阅在有界信号量下切入 `spawn_blocking`。
7. **密码哈希许可闭包所有权**：`OwnedSemaphorePermit` 移入 `spawn_blocking` 闭包内，客户端提前断连不会过早释放 Argon2id/Bcrypt 并发额度。
8. **设备心跳 60s 防抖与 100 用户小批量重置**：`v2_user_node_device` 仅对新连接/断开或超过 60s 的行刷新时间戳并失效缓存；定时流量重置改为 100 用户一组单事务 `ORDER BY id ASC FOR UPDATE` + `UNNEST` 批量更新与写日志。
9. **PG 异步任务队列拆分索引、业务键去重与非阻塞重试**：`idx_async_job_claim_high` / `idx_async_job_claim_notif` 拆分部分索引配合短路 `COALESCE` 消除 10 万行排序（单次 0.039 ms）；定时到期/流量提醒经 `dedup_key` 业务键去重入队并自动重试；空闲轮询 500ms→5s 指数退避+抖动；`send_email`/`send_telegram` 限制至多占用半数 Worker 且核心队列优先领取；`check:traffic-exceeded` 在 40s 预算内连续多批 500 用户排空。
10. **SMTP 连接池、仪表盘共享单飞缓存与预压缩 SPA**：`lettre` 开启 `pool` 按配置复用连接；后台 `/stat/getStats` 与 `/stat/getOverride` 共享 20s 单飞短缓存且冷查询分批并发 `tokio::try_join!`；宿主机安装脚本在构建期预压缩前端静态资源，[spa.rs](crates/api/src/spa.rs) 优先直出 `.zst`/`.br`/`.gz` 并附带 `Vary: Accept-Encoding` 与 64 MiB 有界内存缓存。

</details>

<details>
<summary><b>🔒 点击展开：安全与数据一致性核心防线</b></summary>

- **零 `unsafe` 与凭据隔离**：全局 `unsafe_code = "forbid"`；强熵 `JWT_SECRET` 校验；可吊销会话（`personal_access_tokens`）与 60s Sanctum `last_used_at` 写节流。
- **节点组 fail-closed 隔离与幂等记账**：空权限组节点无法拉取用户、上报流量、写入设备或触发广播；流量上报支持 `Idempotency-Key` / `X-Batch-Id` / `batch_id` 事务去重（`v2_traffic_report_dedup`）。
- **订单/容量/优惠券原子一致**：限量套餐采用「下单预留（含待付款与处理中）+ 开通前按 `v2_plan -> v2_order -> v2_user` 锁序复核」；用户/超时/后台三条取消路径统一同事务归还优惠券 `limit_use`；后台补单与流量重置合入同一事务。
- **防误删与防注入**：历史订单与佣金流水外键改为 `ON DELETE RESTRICT`；`clear-user` 自动保护资金账户、客服及有历史订单/佣金用户；后台用户筛选统一外层括号防 `OR` 游标绕过，拒绝未知字段并强类型绑定 `UUID`/`TIMESTAMPTZ`；全量防护 SSRF、开放重定向、CSV 公式注入、LIKE 通配符注入与订阅模板注入。

</details>

---

## 🗄️ 从原版 Xboard 迁移数据库（MySQL → PostgreSQL）

原版 Xboard 的 MySQL 数据通过**离线转换**迁移：不在运行中的面板容器里跑导出器，而是先 `mysqldump`，在本地把 dump 转换成迁移包（bundle），再上传到新面板主机单事务导入。

```bash
# 1) 导出原版面板 MySQL（必须包含 CREATE TABLE，列清单是解析前提）
mysqldump --single-transaction --routines=false --triggers=false \
  --default-character-set=utf8mb4 <panel-db> > panel-dump.sql

# 2) 本地离线转换（不需要面板、不联网、不需要任何凭据）
python3 tools/migrate/export_mysql.py --dump panel-dump.sql --out bundle-dir

# 3) 校验迁移包（清单哈希 + 逐表计数，不触碰任何数据库）
python3 tools/migrate/export_mysql.py --validate bundle-dir

# 4) 上传 bundle-dir.tar.gz 与 .sha256 到新主机，校验、解压后导入
sha256sum -c bundle-dir.tar.gz.sha256
mkdir bundle && tar -xzf bundle-dir.tar.gz -C bundle
xboard-cli migrate-from-v2b --input bundle
```

关键性质：

- **逐表对账**：manifest 记录每种数据的源行数、导出/丢弃/隔离计数与 SHA-256，校验工具做行数与金额对账，导入为单事务、只 upsert 不删除，失败整体回滚。
- **保留规则**：沿用原版自身的清理规则（统计 2 个月、审计日志 3 个月、机器负载历史 24 小时、邮件日志不删），其中用户流量统计只保留最近 **7 天**并按天聚合。
- **不迁移**：插件数据不迁移；订阅拉取/防共享历史不迁移（用户封禁状态本身会随用户表迁移）。
- **迁移包即全库机密**：bundle 含密码哈希、令牌与密钥，文件权限 0600、目录 0700，传输与存放按密钥材料对待，导入验证成功后删除。

格式细节见 [docs/migration-bundle.md](docs/migration-bundle.md)，切换与回滚流程见 [docs/migration-cutover.md](docs/migration-cutover.md)。

---

## 🔏 在线自更新

面板内置手动确认式自更新：后台检查 GitHub Releases 并展示新版本，**必须由管理员确认**才会下载、校验（SHA-256 + Ed25519 签名）、备份数据库、替换二进制、跑迁移并重启，健康检查不通过自动回滚，永不自动更新。

- 在 `.env` 设置 `UPDATE_REPO=emmaforge/Rust-Xboard` 启用检查（未设置则报告「未配置」并拒绝更新，绝不默认指向上游仓库）。
- 默认使用编译内公钥。只有需要使用另一个已独立确认的公钥时，才在 `.env` 设置 `UPDATE_SIGNING_PUBLIC_KEY` 和 `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`。启用覆盖后，格式无效的公钥会阻止更新。修改 `.env` 后重启 `xboard-api`。
- 完整运维手册：[docs/self-update.md](docs/self-update.md)。

---

## 📋 环境变量参考

<details>
<summary><b>点击展开完整 <code>.env</code> 配置项说明</b></summary>

| 变量名 | 必填 | 默认值 | 说明 |
| :--- | :---: | :--- | :--- |
| `APP_HOST` / `APP_PORT` | 否 | `0.0.0.0` / `7001` | HTTP & WebSocket 监听地址与端口 |
| `DATABASE_URL` | **是** | — | 运行时 PostgreSQL 连接串（推荐最小权限 DML 角色 `xboard_app`） |
| `MIGRATION_DATABASE_URL` | 推荐 | 空（复用 `DATABASE_URL`） | 仅用于启动执行 SQLx 迁移的非超管 schema 拥有者连接串（`xboard_migrator`），迁移完立即关闭 |
| `RUN_MIGRATIONS` | 否 | `true` | 是否在启动时自动运行 SQLx 迁移 |
| `DATABASE_MAX_CONNECTIONS` / `MIN` | 否 | `32` / `4` | PostgreSQL 连接池上下限 |
| `REDIS_URL` | 否 | 空 | 可选 Redis 读缓存地址；配合后台「启用 Redis 缓存」开关动态生效 |
| `REDIS_NODES` | 否 | 空 | 逗号分隔的原生 Redis Cluster 初始节点（仅 DB 0）；配合后台「使用 Redis Cluster」开关生效，未保存开关时非空即默认 Cluster |
| `REDIS_NAMESPACE` | 否 | 空 | 缓存、队列、锁和鉴权频道的部署前缀；共享 Redis 时必须按面板区分 |
| `JWT_SECRET` | **是** | — | `>= 32` 字节高熵随机签名密钥（启动强校验） |
| `JWT_TTL_SECONDS` | 否 | `604800` | JWT 有效期（秒，范围 `300..=2592000`） |
| `TRUSTED_PROXIES` | 否 | 未设置时为回环地址 | 逗号分隔可信反代 CIDR，显式空值关闭转发客户端 IP 信任 |
| `CORS_ALLOWED_ORIGINS` | 否 | 空 | 逗号分隔额外允许的跨域前端源 |
| `MAX_CONCURRENT_REQUESTS` | 否 | `1024` | 进程级全局最大并发请求数（`GlobalConcurrencyLimitLayer`） |
| `NODE_REPORT_MAX_CONCURRENCY` | 否 | `16` (`pool/2`) | 节点上报与拉取路由共享并发上限 |
| `HEAVY_QUERY_MAX_CONCURRENCY` | 否 | `8` (`pool/4`) | 后台与订阅重查询共享并发上限 |
| `PASSWORD_HASH_MAX_CONCURRENCY` | 否 | CPU 核数 (`2..=16`) | Argon2id / Bcrypt `spawn_blocking` 并发信号量上限 |
| `TRAFFIC_DEDUP_RETENTION_HOURS` | 否 | `24` | `v2_traffic_report_dedup` 幂等键保留小时数（`1..=168`） |
| `WEB_USER_DIST` / `WEB_ADMIN_DIST` | 否 | `./web-user/dist` 等 | 双端前端静态产物目录路径 |
| `RUST_LOG` | 否 | `info,xboard_core=info,xboard_api=info` | 结构化日志过滤级别 |
| `UPDATE_REPO` | 否 | 空 | 自更新的 GitHub 仓库 `owner/repo`（空 = 未配置、拒绝更新） |
| `UPDATE_SIGNING_PUBLIC_KEY` | 否 | 编译内公钥 | Ed25519 公钥，64 个十六进制字符。采用不同的公钥需要 `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1`。空值回退到编译内公钥 |
| `UPDATE_ALLOW_SIGNING_KEY_OVERRIDE` | 否 | 关闭 | 设为 `1` 允许替换编译内公钥。仅在已独立确认替换公钥后启用 |

</details>

---

## 🛠️ 运维 CLI 工具（`xboard-cli`）

| 命令 | 用途说明 |
| :--- | :--- |
| `xboard-cli install --email <e> --password <p>` | 执行迁移、创建初始管理员、生成随机节点 `server_token` 与后台安全路径 `secure_path` |
| `xboard-cli reset-password --email <e> --password <p>` | 命令行应急重置指定管理员或用户密码并吊销旧会话 |
| `xboard-cli reset-user` | 批量轮换用户订阅 `token` 与 `uuid` |
| `xboard-cli clear-user` | 安全清理长期无套餐、无流量、未登录的不活跃账号（自动跳过有余额/佣金、管理员/客服、有历史订单或佣金流水的账号） |
| `xboard-cli check-server` | 手动触发一次节点离线巡检并发送 Telegram 告警 |
| `xboard-cli migrate-from-v2b --input <bundle-dir>` | 导入原版 Xboard MySQL 离线转换的迁移包（单事务，见「数据库迁移」） |

---

## 📁 项目目录结构

```text
Rust-Xboard/
├── crates/
│   ├── core/            # 领域模型、SQLx/Redis 存储、最小权限认证、安全、7 支付网关、全部核心服务
│   ├── protocols/       # 11 种客户端订阅零 IO 纯函数引擎（含模板 AST / 正则缓存与 HEAD 快路径）
│   ├── jobs/            # 10 项定时任务（PG 分布式锁）与优先级隔离持久化异步工作池
│   └── api/             # Axum HTTP/WS 路由、限流与并发中间件、预压缩 SPA 托管、OpenAPI 导出与 CLI
├── migrations/          # SQLx 渐进式迁移（000001 初始化 ~ 000009 队列索引、去重与一致性加固）
├── rules/               # 编译期嵌入的客户端默认分流规则模板
├── web-user/            # React 19 + Vite + Tailwind v4 + TanStack 用户端（8 语言含 RTL）
├── web-admin/           # React 19 + Vite + Tailwind v4 + TanStack + Recharts 管理后台
├── docs/
│   ├── BENCHMARK.md     # Rust 重写性能提升对比与本地 PostgreSQL 18 吞吐量实测报告
│   ├── REWRITE_SPEC.md  # 架构设计规范与核心契约
│   ├── host-deployment.md # 宿主机源码部署指南
│   ├── migration-bundle.md / migration-cutover.md # 原版 MySQL 迁移格式与切换流程
│   ├── self-update.md   # 签名自更新运维手册
│   └── patches/         # Xboard-Node v1.13 适配 Xray-core v26.11.9 补丁
├── openapi.json         # 自动导出的 OpenAPI 3.0.3 规范
├── deploy/host/         # 宿主机部署（systemd、安装脚本、反代模板、PostgreSQL 双角色说明）
├── tools/migrate/       # 原版 MySQL 离线转换器与校验工具
└── LICENSE              # Apache-2.0
```

---

## 🔄 CI/CD 与发布（GitHub Actions）

| 工作流 | 文件路径 | 触发方式 | 产出内容 |
| :--- | :--- | :--- | :--- |
| **CI** | [.github/workflows/ci.yml](.github/workflows/ci.yml) | Push / PR (`main`)、手动触发 | `cargo clippy -- -D warnings` + 全工作区测试 + `web-user` & `web-admin` 类型检查与构建 |
| **Release** | [.github/workflows/release.yml](.github/workflows/release.yml) | Push `v*` tag、手动触发 | 自动发布 GitHub Release，附带双架构预编译压缩包、`SHA256SUMS.txt` 与 Ed25519 签名 `SHA256SUMS.txt.sig` |

```bash
# 推送版本标签即可自动触发 Release 发布
git tag v0.3.0
git push origin v0.3.0
```

---

## 💻 本地开发与测试

### 环境要求

- **Rust**：`1.88+`（Cargo Workspace 使用 Edition 2024）
- **Node.js**：推荐使用 `.nvmrc` 固定的 `22.14.0`。源码构建需要 `22.13.0` 以上的 22.x，或 `23.5.0` 及更新的正式版。**pnpm** 至少为 `12.10.0`，双端固定使用 `12.10.0`。
- **PostgreSQL**：`16+` / `17` / `18`
- **Redis**：`7+`（可选，用于高并发读缓存扩展）

### 后端校验与构建

```bash
# 1. 静态检查（零警告要求）
cargo clippy --workspace --all-targets -- -D warnings

# 2. 运行全工作区单元、集成、协议、支付与端到端测试
cargo test --workspace

# 3. 重新导出最新 OpenAPI 3.0.3 契约
cargo run -p xboard-api --bin export-openapi > openapi.json

# 4. 编译生产 Release 二进制
cargo build --release
```

### 前端开发与构建

```bash
# 用户端 (web-user)
cd web-user && pnpm install && pnpm run gen:api && pnpm run typecheck && pnpm run build

# 管理后台 (web-admin)
cd ../web-admin && pnpm install && pnpm run gen:api && pnpm run typecheck && pnpm run build
```

---

## 📚 相关文档

- ⚡ **性能基准与 Rust 重写提升报告**：[docs/BENCHMARK.md](docs/BENCHMARK.md)
- 📘 **架构设计规范**：[docs/REWRITE_SPEC.md](docs/REWRITE_SPEC.md)
- 🖥️ **宿主机部署指南**：[docs/host-deployment.md](docs/host-deployment.md)
- 🗄️ **数据库迁移格式与切换流程**：[docs/migration-bundle.md](docs/migration-bundle.md) · [docs/migration-cutover.md](docs/migration-cutover.md)
- 🔏 **签名自更新运维手册**：[docs/self-update.md](docs/self-update.md)
- ⬆️ **上游项目**：[huangming774/rust-xboard](https://github.com/huangming774/rust-xboard)
- 🧩 **Xboard-Node v1.13 → Xray v26.11.9 补丁**：[docs/patches/xboard-node-v1.13-xray-v26.patch](docs/patches/xboard-node-v1.13-xray-v26.patch)

---

<div align="center">
<sub>Built with ❤️ in Rust, PostgreSQL & React 19 · Released under the Apache-2.0 License · Fork of huangming774/rust-xboard</sub>
</div>
