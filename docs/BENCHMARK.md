# ⚡ Xboard Rust vs 原版 PHP Xboard 同机性能基准报告

本文记录 **Xboard Rust**（`--release` LTO + PostgreSQL 18，**默认无 Redis**、`synchronous_commit=on`）与**原版 PHP Xboard**（官方镜像 `cedar2025/xboard:latest`：PHP 8.2 + **Swoole / Laravel Octane 16 workers** + **Horizon 16 data-pipeline workers** + Redis 7 + MySQL 8.4）在**同一台机器、同一套 10,001 用户 / 50 节点数据集、同一个 Go Keep-Alive 压测器**下的全链路端到端实测对比。

---

## 1. 一览：同机同数据实测对比（全场景 0 错误）

> [!NOTE]
> 为保证对比绝对公平且偏向原版最强的生产形态，原版 PHP Xboard 已开启全部官方性能优化：`RESOURCE_PROFILE=performance`、`OCTANE_WORKERS=16`、`OCTANE_MAX_REQUESTS=50000`、`HORIZON_DATA_PIPELINE_MAX=16`、`APP_DEBUG=false`、`php artisan config:cache && event:cache`、关闭内嵌 Caddy **直连 Octane 跳过反代**，且 MySQL 8.4 与 PostgreSQL 18 缓冲池统一为 `256 MB`。

| 压测场景 | 并发 | 原版 PHP Xboard<br>*(Swoole/Octane 16w + Redis 7 + MySQL 8.4)* | Xboard Rust<br>*(单二进制 + PG 18，无 Redis)* | Rust 实测提升 |
| :--- | ---: | :--- | :--- | :--- |
| **轻量接口基线**<br>*(PHP `guest/comm/config` vs Rust `/health`)* | 64 | **1,581.1 RPS**<br>p50 `38.58 ms` / p99 `68.78 ms` | **7,831.3 RPS**<br>p50 `8.14 ms` / p99 `9.99 ms` | **5.0× 吞吐**<br>p99 降 **6.9×** |
| **节点配置 `UniProxy/config 200`**<br>*(50 节点轮询)* | 64 | **1,195.6 RPS**<br>p50 `50.98 ms` / p99 `89.75 ms` | **9,118.0 RPS**<br>p50 `6.88 ms` / p99 `11.36 ms` | **7.6× 吞吐**<br>p99 降 **7.9×** |
| **节点配置 `UniProxy/config 304`**<br>*(ETag 命中)* | 64 | **1,151.4 RPS**<br>p50 `52.94 ms` / p99 `96.28 ms` | **9,470.3 RPS**<br>p50 `6.74 ms` / p99 `9.07 ms` | **8.2× 吞吐**<br>p99 降 **10.6×** |
| **1 万用户全量拉取 `UniProxy/user 200`**<br>*(10,001 用户 ≈ 907–946 KB JSON)* | 32 | **216.6 RPS** (`191.90 MB/s`)<br>p50 `142.31 ms` / p99 `228.77 ms` | **1,965.4 RPS** (**`1,816.22 MB/s` ≈ 1.77 GB/s**)<br>p50 `14.99 ms` / p99 `35.01 ms` | **9.1× 吞吐** / **9.5× 带宽**<br>p50 降 **9.5×** |
| **1 万用户常态轮询 `UniProxy/user 304`**<br>*(ETag 命中)* | 64 | **319.5 RPS**<br>p50 `195.21 ms` / p99 `253.90 ms` | **9,571.4 RPS**<br>p50 `6.56 ms` / p99 `10.13 ms` | **30.0× 吞吐**<br>p50 降 **29.8×** / p99 降 **25.1×** |
| **客户端订阅 `Clash Meta YAML`**<br>*(50 节点 / 1,000 轮询用户 ≈ 22–25 KB)* | 32 | **54.5 RPS** (`1.32 MB/s`)<br>p50 `581.46 ms` / p99 `651.49 ms` | **2,807.4 RPS** (`61.28 MB/s`)<br>p50 `11.34 ms` / p99 `13.12 ms` | **51.5× 吞吐**<br>p50 降 **51.3×** / p99 降 **49.7×** |
| **管理端仪表盘 `/stat/getStats` 冷查**<br>*(紧接 `/stat/getOverride`)* | 1 | `79.48 ms`（紧接 `getOverride` `40.48 ms`） | **`19.16 ms`**（紧接 `getOverride` 共享缓存 **`3.96 ms`**） | **4.1×** / **10.2×** |
| **管理端仪表盘 `/stat/getStats` 并发** | 64 | **185.3 RPS**<br>p50 `336.97 ms` / p99 `430.30 ms` | **7,732.0 RPS**<br>p50 `8.16 ms` / p99 `10.75 ms` | **41.7× 吞吐**<br>p99 降 **40.0×** |
| **节点流量合并上报 `POST /v2/server/report`**<br>*(每请求 100 用户流量 + 负载, `8s`)* | 16 | **HTTP 仅异步丢进 Redis**：`455.3 RPS` (`p50=33.98 ms`)<br>**Horizon 真实落库**：**~367 用户行/秒**（8s 结束后 Redis 瞬间积压 **13,782 条 Job**，16 个 Horizon worker 排空 ~168s 仅落库 617 批，排完 8s 突发约需 **20 分钟**） | **HTTP 同步全量落盘 PG18**：**`706.6 RPS`** (`p50=23.72 ms`)<br>**真实落库**：净新 **`56,630 用户行/秒`**（HTTP 200 返回即落盘完毕，**0 积压**） | HTTP 仍快 **1.55×**<br>**真实落库吞吐 ~154×** |
| **整套部署栈内存占用** | — | 空闲 **`1.64 GiB`**（仅 PHP 容器 `1.09 GiB`）<br>读压测 **`1.96 GiB`**（PHP `1.40 GiB`）<br>上报积压期 **`2.68 GiB`**（PHP `1.92 GiB` + MySQL `597 MiB` + Redis `168 MiB`） | **单二进制 `xboard-api` 约数十 MB** + PostgreSQL<br>（无 Redis、无 Horizon、无多进程 PHP 副本膨胀） | **内存大幅收缩**<br>组件数 **5+ → 2** |

---

## 2. 测试环境与基准数据集

两组测试均在同一台消费级笔记本上**同机环回**完成（应用、数据库与 Go 压测程序共享同一颗 CPU 与内存，未关闭事务落盘）：

- **硬件环境**：AMD Ryzen 7 4800H（16 逻辑核）/ 15.4 GB RAM，Windows 环回网络
- **统一基准数据集**（两边 1:1 灌入）：
  - 活跃用户：**`10,001`**（1 管理员 + 10,000 有效套餐用户，`group_id = 1`，约半数 600s 内在线）
  - 代理节点：**`50`** 台（覆盖 VLESS REALITY / Trojan / Hysteria2 / Shadowsocks 四种协议）
  - 历史订单：**`10,000`** 笔（分布于近 90 天，已完成状态）
  - 节点日统计：**`4,500`** 条（50 节点 × 90 天）
  - Rust 专项队列压测额外在 `v2_async_job` 预置 **`120,000`** 条混合任务（60,000 就绪高优 + 50,000 延迟重试 + 10,000 就绪通知）
- **被测配置对照**：
  - **Xboard Rust**：`cargo build --release --locked --bin xboard-api`（LTO 开启）、**默认纯 PostgreSQL 18（未启用 Redis）**、`DATABASE_MAX_CONNECTIONS=32`、`shared_buffers=256MB`、`synchronous_commit=on`、`RUST_LOG=warn`、`TRUSTED_PROXIES=127.0.0.1/32`（完整经过并发限额、GCRA IP 限流与压缩/安全头链路）。
  - **原版 PHP Xboard**：官方镜像 `ghcr.io/cedar2025/xboard:latest`（PHP 8.2 + Swoole / Laravel Octane + Horizon）+ `redis:7-alpine` + `mysql:8.4`（`--innodb-buffer-pool-size=256M --max-connections=200`）；`RESOURCE_PROFILE=performance`、`OCTANE_WORKERS=16`、`OCTANE_TASK_WORKERS=4`、`OCTANE_MAX_REQUESTS=50000`、`HORIZON_DATA_PIPELINE_MAX=16`、`ENABLE_CADDY=false`（直连 Octane）、`APP_DEBUG=false`、`config:cache` + `event:cache`。

---

## 3. Xboard Rust 全场景明细（含 PG18 队列实测）

全部 9 项压测均在 2s 预热后采样，**`237,053` 次 HTTP 请求 + `24,000` 次队列领取全部 0 错误（`0.000%` 失败率）**：

| # | 压测场景 | 并发 | 总请求数 | 实测吞吐 (RPS / TPS) | 有效带宽 | p50 | p95 | p99 |
| :-: | :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **1** | `GET /health`（框架与中间件基线） | 64 | 39,194 | **7,831.3 RPS** | 5.88 MB/s | 8.14 ms | 9.13 ms | 9.99 ms |
| **2** | `GET /api/v1/server/UniProxy/config` `200`（50 节点轮询，零拷贝 `Bytes`） | 64 | 54,747 | **9,118.0 RPS** | 2.92 MB/s | 6.88 ms | 9.02 ms | 11.36 ms |
| **3** | `GET /api/v1/server/UniProxy/config` `304`（ETag 命中） | 64 | 56,861 | **9,470.3 RPS** | — | 6.74 ms | 8.19 ms | 9.07 ms |
| **4** | `GET /api/v1/server/UniProxy/user` `200`（10,001 用户 ≈ 946.3 KB/次） | 32 | 11,815 | **1,965.4 RPS** | **1,816.22 MB/s** | 14.99 ms | 28.98 ms | 35.01 ms |
| **5** | `GET /api/v1/server/UniProxy/user` `304`（10k 用户 ETag 常态轮询） | 64 | 57,468 | **9,571.4 RPS** | — | 6.56 ms | 8.59 ms | 10.13 ms |
| **6** | `POST /api/v2/server/report`（100 用户流量 + 状态同步入库） | 16 | 5,663 | **706.6 RPS** *(净新全写 **566.3 批/s = 56,630 用户流量条/s**)* | — | 23.72 ms | 48.87 ms | 63.20 ms |
| **7** | `GET /api/v1/client/subscribe` Clash Meta（50 节点 / 1,000 轮询用户，22.4 KB/次） | 32 | 16,873 | **2,807.4 RPS** | 61.28 MB/s | 11.34 ms | 12.45 ms | 13.12 ms |
| **8** | `GET /api/v2/<admin>/stat/getStats`（20s 共享缓存 + 单飞） | 64 | 46,436 | **7,732.0 RPS** | 5.50 MB/s | 8.16 ms | 9.59 ms | 10.75 ms |
| **9** | PG18 异步队列并发领取（12 万混合队列，8 worker `pgbench`） | 8 | 24,000 | **7,262.4 TPS** | — | avg **1.102 ms** | — | — |

---

## 4. 为什么关键路径相差 30×～154×？（源码级与数据核验）

### 4.1 流量上报落库：~154×（56,630 行/秒 vs ~367 行/秒）
- **原版 PHP Xboard**：`POST /api/v2/server/report` 仅往 Redis 推入 3 条异步任务（`TrafficFetchJob` + `StatUserJob` + `StatServerJob`）便返回 HTTP 200；后台 Horizon 消费 `TrafficFetchJob` 时在 `foreach` 循环内**逐用户执行单条 `UPDATE v2_user`**（100 用户 = 100 次独立 SQL/行锁/事务），导致 8 秒 `C=16` 压测瞬间积压 **13,782 条 Job**（`traffic_fetch=4,587` + `stat=9,195`），Redis 内存由 `8.5 MiB` 飙升至 `167.7 MiB`，16 个 Horizon Worker 持续满载 ~168 秒后仅消化 617 批（~367 用户行/秒）。
- **Xboard Rust**：类型化信封单次解析 + **全报文前置校验再落库** + 服务层与存储层双重按 `user_id` 排序聚合 + 单事务 PostgreSQL `UNNEST` 批量原子更新 `v2_user` / `v2_stat_user` / `v2_stat_server` / `v2_server`。压测结束后核对 PostgreSQL 18：
  - 落盘去重批次数：**`5,663`**（覆盖全部 `10,000` 用户）
  - 累计入账上行字节：**`579,891,200`** = `5,663 × 100 × 1,024`，**字节级精确吻合、零偏差、零积压**。

### 4.2 客户端 Clash Meta 订阅渲染：51.5×（2,807.4 RPS vs 54.5 RPS）
- **原版 PHP Xboard**：每次订阅均查询数据库构造 50 个 `Server` 模型、逐个走 Eloquent `append` 并触发多次 Redis 状态读取、再通过 PHP 对象图拼装 YAML（`C=32` 下 p50 高达 `581.46 ms`）。
- **Xboard Rust**：`crates/protocols` 零 IO 纯函数编译引擎 + 模板 AST/正则缓存 + 节点列表单飞去重 + `HEAD` 零正文快路径，同数据集 `C=32` 稳定 **`2,807.4 RPS` / p50 `11.34 ms`**。

### 4.3 1 万用户下发与 `304 ETag` 轮询：9.1×（200）/ 30.0×（304）
- **原版 PHP Xboard**：`UniProxyController::user` 无序列化缓存，哪怕返回 `304 Not Modified`，每次请求也必须**全量查出 10,001 行用户 → 构造集合 → `json_encode` → `sha1` 计算 ETag**，因此 `304` 仅跑出 `319.5 RPS`（p50 `195.21 ms`）。
- **Xboard Rust**：将预序列化 JSON 与 SHA-1 ETag 封装为 `Arc<CachedJsonPayload>`（64 MiB 按字节限容缓存），HTTP 层通过 `Bytes::from_owner` **零拷贝**直出：`200` 达 **1,965.4 RPS / 1,816.22 MB/s（~1.77 GB/s）**，`304` 达 **9,571.4 RPS**（p50 `6.56 ms`）。

### 4.4 管理端仪表盘统计：4.1×（冷查）/ 41.7×（稳态并发）
- **原版 PHP Xboard**：`StatController::getStats()` 无缓存且串行执行 **20 条 SQL + 50 次 Redis 查询**，冷查 `79.48 ms`（紧接 `getOverride` 仍需 `40.48 ms`），`C=64` 仅 `185.3 RPS`（p50 `336.97 ms`）。
- **Xboard Rust**：6 条聚合 SQL 拆分为两组 3 并发 `tokio::try_join!`（冷查 **`19.16 ms`**），`/stat/getStats` 与 `/stat/getOverride` 共享 20 秒 Moka 单飞短缓存（紧接 `getOverride` **`3.96 ms`**，`C=64` **`7,732.0 RPS`** / p99 **`10.75 ms`**）。

### 4.5 PostgreSQL 异步任务队列领取：43.8 ms → 0.039 ms（>1,100×）
- 将旧单索引替换为与 `ORDER BY available_at ASC, id ASC` 完全对齐的两个部分索引（`idx_async_job_claim_high` / `idx_async_job_claim_notif`）及短路 `COALESCE` 领取 SQL。
- 在 **11 万行混合队列**（5 万就绪高优 + 5 万延迟重试 + 1 万就绪通知）上执行 `EXPLAIN (ANALYZE, BUFFERS)`：
  - 高优队列：`Index Scan using idx_async_job_claim_high`，`Buffers: shared hit=4`，无 `Sort`、无临时文件，**`Execution Time: 0.039 ms`**
  - 10 万延迟高优 + 1 万就绪通知：`Index Scan using idx_async_job_claim_notif`，`Buffers: shared hit=4`，**`Execution Time: 0.043 ms`**
  - 8 worker 并发 `pgbench` 领取 24,000 次：**`7,262.4 TPS`**，平均耗时 **`1.102 ms`**，`0` 失败、`0` 重复领取。

---

## 5. 真实运营容量换算与客观边界

### 按真实节点周期（60 秒）换算的单机承载上限（Xboard Rust）
- **节点配置 / 用户同步**：稳态 `304` 轮询 >9,500 RPS，单机可支撑数千台节点高频轮询，实际瓶颈先落在公网出口带宽。
- **节点流量上报**：净新同步落盘 **56,630 条用户流量/秒 ≈ 340 万条/分钟**，单实例即可支撑例如 **1,000 台节点 × 每台 3,000 名活跃用户** 的每分钟同步写入且无队列积压。
- **客户端订阅刷新**：50 节点 Clash Meta 达 **2,807 RPS**，晚高峰数千用户并发刷新仍保持 **13 ms** 级 p99 延迟。

### 客观测试边界说明
1. **Linux 生产环境通常优于本次 Windows 同机结果**：本次测试中应用、数据库与压测端共享同一台 Windows 主机 CPU，且 Windows 环回网络栈延迟高于 Linux `epoll`；部署至独立 Linux VPS（如 2C4G / 4C8G + NVMe SSD）时，纯 CPU/网络路径通常还有 **30%–100%** 的提升空间。
2. **磁盘 `fsync` 影响纯写上限**：在开启 `synchronous_commit=on` 时，低配云盘（高 IOPS 抖动）会直接决定 `POST /v2/server/report` 的最高写库 TPS；生产建议为 PostgreSQL 挂载独立 SSD / NVMe 卷。
3. **20 万+ 超大存量用户演进方向**：当前 20 秒共享单飞缓存已将仪表盘全表聚合压力降低 99% 以上（20 万用户下每 20 秒刷新一次约 ~76 ms）；未来面向百万级存量用户时，可将实时在线计数与历史汇总拆表或引入增量物化表。
