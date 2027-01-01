# 余额充值（Top-up）资金流设计

> 2027-01-01 按现行实现补充。后端结算统一使用整数**分**（`i64`），前端以十进制字符串解析输入，并将整数分发送给后端。最终安全验证以冻结同版测试记录为准。

## 1. 订单表示

`v2_order` 复用现有字段。迁移移除了与无套餐哨兵值冲突的订单套餐外键，套餐订单仍由应用校验引用完整性。

| 字段 | 充值订单取值 | 依据 |
|---|---|---|
| `type` | `5`（新增 `Order::TYPE_TOPUP`） | 1 新购 / 2 续费 / 3 变更 / 4 重置流量；5 为新类型，DDL 注释同步更新 |
| `plan_id` | `0`（哨兵值，无套餐） | 列为 `BIGINT NOT NULL`；`20261201000002` 曾加过 `fk_v2_order_plan_id`（审计 B1），与充值哨兵 `0` 冲突——**迁移 `20261208000007_topup_plan_fk.sql` 已将其删除**（见审计 A-6）。套餐订单的引用完整性仍由应用层保证：`create_order_tx` 建单前锁行校验套餐存在，`drop_plan` 删套餐前检查订单引用。所有读路径必须把 `plan_id = 0` 当作“无套餐”处理，绝不能按套餐查 |
| `period` | `"topup"` | `VARCHAR(32)`；`PlanPeriod::parse_flexible("topup")` 返回 `None`，`OrderDto::from_order` 已有回退（原样透传 period 字符串），充值订单绝不能进入任何解析 period 的分支 |
| `total_amount` | 充值金额（分） | 结算总额为 `total_amount`：先抵扣 `balance_debt`，余款增加可用余额；手续费不计入 |
| `handling_amount` | 网关手续费（分，checkout 时填） | 复用现有 `prepare_checkout_tx` 计算；手续费归网关，**不计入余额** |
| `coupon_id` / `balance_amount` / `surplus_*` | `NULL` | 充值不用优惠券、不抵扣余额、不产生余量 |
| `commission_balance` / `invite_user_id` | `0` / `NULL` | **充值不产生邀请返佣**（显式决定：返佣只针对套餐购买；充值返佣是新的资金流，不在本功能内开启） |
| `status` | `0 → 1 → 3`，取消为 `2` | 复用现有状态机 |

## 2. 状态机

```
POST /order/topup                    → PENDING(0)
生成支付页                           PENDING(0) → PENDING(0)
用户取消或未付款超时                 PENDING(0) → CANCELLED(2)
回调验签及付款校验通过               PENDING(0) → PROCESSING(1)
锁内足额入账                         PROCESSING(1) → COMPLETED(3)
取消后收到已验签付款回调             CANCELLED(2) → 保持取消，只记待退款对账
```

- `PENDING → PROCESSING` 由金额等校验通过的支付回调触发。`mark_paid_and_open_tx` 使用 `UPDATE ... WHERE status = 0` 守卫和受影响行数检查。仅打开结账页仍保持 `PENDING`。
- `PROCESSING → COMPLETED`：只发生在 `open_topup_order_inner` 内（见 §4），与入账同一事务。
- `COMPLETED` 后再收到同一支付的重复回调 → `AlreadyProcessed`，不重复入账（见 §5）。
- `COMPLETED` 后收到**不同**支付的已验签回调 → reconciliation 记录，不入账（复用现有逻辑）。
- 取消：用户主动取消（仅 `PENDING` 可取消）或 2 小时超时任务（`cancel_expired_pending_orders_tx`，按状态 + 时间筛选，与类型无关——充值订单同样 2 小时过期）。

## 3. 金额口径与换算点

- 线上唯一口径：**分（`i64`）**。前端输入框收“元”（允许两位小数），通过 `parseYuanToCents` 的十进制字符串解析换算整数分；不使用浮点 `Math.round(yuan * 100)`；请求体只发 `amount_cents: i64`，不发浮点、不发字符串金额。
- 后端以 `amount_cents` 为准再校验一次，前端金额**不可信**。
- 下限 `MIN_TOPUP_CENTS = 100`（¥1）：配置里**没有**最小充值额设置（已 grep 核实），取 ¥1 起。
- 上限 `MAX_TOPUP_CENTS = 1_000_000`（¥10,000）：防误输封顶；超过则拒绝并提示。
- 应付金额 `payable = total_amount + handling_amount`（`prepare_checkout_tx` 已有逻辑，含固定 + 百分比手续费，整数分）。
- 结算本金为 `total_amount`，其中先偿还 `balance_debt`，剩余部分才增加可用余额。回调必须与**同渠道任一仍有效 checkout attempt** 的应付整数分和币种精确匹配；旧支付页面只要快照未过期仍可结算，少付、多付、已过期均不自动开通。现行实现为 `match_any_unexpired_attempt_exact_currency`；`match_latest_attempt_exact` 不是当前结算入口。历史快照查询先在完整渠道历史内匹配，再有界返回候选；支付响应缓存另绑定精确 attempt 身份。

## 4. 入账点（唯一写余额的地方）

新增 `open_topup_order_inner(order_id, now)`，只在 `open_order_inner` 入口处按 `order_type == TYPE_TOPUP` 分流调用（分流点在 plan 查询**之前**——plan 查询会对 `plan_id = 0` 报错“订阅不存在”，充值绝不能走到那一步）。分流同时覆盖两条调用链：

1. 回调链：`handle_payment_notify` → `mark_paid_and_open_verified` → `mark_paid_and_open_tx`（PENDING→PROCESSING）→ `open_order_inner` → 分流 → `open_topup_order_inner`。
2. 任务重试链：`OrderHandle` job → `open_processing_order_tx` → `open_order_inner` → 分流 → `open_topup_order_inner`。

`open_topup_order_inner` 经有界重试进入单事务。现行先取资金图事务锁，预读并锁用户当前套餐的 KEY SHARE，再按 `v2_order → v2_user` 锁行；用户当前套餐变化时回滚重试。当前套餐锁用于开通快照外键，不是把充值当套餐开通。核心流程为：

```
BEGIN
SELECT * FROM v2_order WHERE id = $1 FOR UPDATE
  -- 不存在 → 回滚，Ok(None)（与现有 open_order_inner 一致）
  -- status != PROCESSING → 提交，Ok(None)（已完成/已取消，幂等重入无操作）
SELECT * FROM v2_user WHERE id = $1 FOR UPDATE
  -- 用户不存在 → 回滚并报错，订单保留 PROCESSING
principal = max(order.total_amount, 0)
debt = max(user.balance_debt, 0)
offset = min(debt, principal)
new_balance = checked_add(max(user.balance, 0), principal - offset)
  -- 超出 i64 范围 → 回滚并报错，不写开通快照或余额
INSERT 开通前快照
UPDATE v2_user SET balance = new_balance, balance_debt = debt - offset,
  updated_at = NOW() WHERE id = $1
UPDATE v2_order SET status = COMPLETED, updated_at = NOW()
  WHERE id = $1 AND status = PROCESSING
  -- rows_affected != 1 → 回滚，报错（并发冲突）
关闭该订单的 open_failed 对账记录
COMMIT
```

快照、入账、债务、订单完成状态与 `open_failed` 关闭在同一事务里提交。下单、生成新支付页和返回缓存支付页前，各自检查本金能否完整入账。若期间余额增长，最终按锁内实值重新计算。已校验的付款凭据仍保存在 `PROCESSING` 订单，可继续重试。后台扫描在持续失败超过阈值时只登记一条 `open_failed` 对账记录，恢复后只结算一次。

充值不按订单哨兵值查套餐，不解析 `period` 或修改套餐、用户组、有效期、流量、速率和设备上限，不发套餐开通通知，也不写返佣。对用户现有套餐的锁仅用于保护开通快照引用。

## 5. 回调幂等键与并发

复用现有 `mark_paid_and_open_tx` 的全部防线，充值订单不新增防线、不绕过防线：

| 防线 | 位置 | 行为 |
|---|---|---|
| 订单行锁 | `SELECT ... FOR UPDATE`（trade_no） | 同一订单的并发回调串行化 |
| 付款用户身份校验（AQ-L1） | `mark_paid_and_open_tx` 对照 `verified_user_id` 和订单所有者 | 网关提供的付款用户与订单所有者不符，登记 `user_mismatch` 并应答，不入账。缺身份标记的旧会话保留兼容行为，畸形标记按不符处理（F-AT-7） |
| 金额精确匹配 | `match_any_unexpired_attempt_exact_currency`（同渠道任一未过期精确快照） | 不符记录对账原因并 ack；不入账、不自动开通 |
| 币种匹配 | `currency_matches`（B-L-1） | 回调币种与 checkout 快照不一致 → 拒绝 |
| 跨订单 callback_no 重放 | `v2_order` 全表 `callback_no` 唯一性检查（M2） | 另一订单已用该 callback_no → 409 |
| PENDING→PROCESSING 守卫更新 | `WHERE status = 0` + `rows_affected == 1` | 败者返回 `AlreadyProcessed{PROCESSING}` |
| PROCESSING 重入 | `open_topup_order_inner` 的 `status != PROCESSING → Ok(None)` + COMPLETED 守卫更新 | 第二次进入无操作、不重复入账 |
| COMPLETED 同支付重放 | `same_channel && same_callback → AlreadyProcessed` | 不重复入账 |
| COMPLETED 不同支付 | reconciliation 记录（`duplicate_payment_after_complete`） | 不入账，留待人工退款 |
| CANCELLED 后回调 | reconciliation 记录（`late_payment_after_cancel`） | 不入账，留待人工退款 |
| 用户行锁 | `SELECT ... FOR UPDATE`（`v2_user`） | 并发入账串行化，净额必须能完整写入余额 |

幂等键：`(trade_no, payment_id, callback_no)` + 订单状态机。已验签回调的 `callback_no` 为空时，现行代码登记 `empty_callback_no` 对账并 ack，不入账；不能把缺少幂等身份作为正常自动结算路径。

## 6. 异常分支清单

| 场景 | 行为 |
|---|---|
| 金额 < ¥1 / > ¥10,000 / 非整数 / ≤ 0 | 下单接口 400 拒绝，不建订单 |
| 已有未支付/处理中订单（含套餐订单） | 下单接口 400（复用现有“已有未支付订单”规则，充值订单与套餐订单共享该互斥） |
| 支付方式不存在 / 未启用 | checkout 400（复用 `require_enabled_payment`） |
| 支付中途用户取消订单 | 仅 PENDING 可取消；取消后回调按 §5 记 reconciliation，不入账 |
| 订单 2h 超时未支付 | 超时任务取消订单；之后回调同上，不入账 |
| 回调验签失败 | `verify_notify` 拒绝，根本不到入账逻辑（按各网关驱动现有验签，不自造验签） |
| 回调未匹配同渠道任一有效快照（含多付、少付或仅匹配已过期快照） | 记录金额/过期等对账原因并 ack，不入账；未过期旧快照可正常精确结算 |
| 回调币种与快照不符 | `Payment currency mismatch`，拒绝入账 |
| 回调 stamped 用户与订单 owner 不符 | `user_mismatch` reconciliation 行 + ack，不入账；之后同一支付用正确用户仍可结算 |
| 重复回调（同支付） | `AlreadyProcessed`，余额只加一次 |
| 入账事务中用户行丢失 | 回滚报错；订单停在 PROCESSING，`OrderHandle` job 重试（与套餐订单同一重试链） |
| 入账事务中订单状态已被并发改掉 | 守卫更新 `rows_affected != 1` → 回滚报错，不重复入账 |
| 他人订单操作/查看 | 全部用户侧订单接口按 `user_id` 过滤（`prepare_checkout_tx` / `find_user_order_*` / `cancel_order_tx` 的 `user_id_filter`）；他人 trade_no 视为“订单不存在” |
| 前端金额被篡改 | 后端只认自己校验过的 `amount_cents`；checkout 的应付金额以后端订单 `total_amount + handling` 为准，与前端显示无关 |
| 余额无法容纳抵债后的本金 | 下单或结账前返回 409。若付款已确认，入账事务回滚，订单及付款凭据保持 `PROCESSING`，不写快照，不改余额及债务。隔离 PostgreSQL 的差 1 分和并发恢复证据见[安全记录](review/security.md) |

## 7. 接口与页面

- `POST /api/v1/user/order/topup`（新）：`{amount_cents: i64}` → `{trade_no}`。AuthUser；后端校验金额范围；建 `TYPE_TOPUP` 订单（新 `OrderStore::create_topup_order_tx`，默认实现返回未实现错误，仅 `PgOrderStore` 与测试 harness 实现）。
- `POST /api/v1/user/order/checkout`（复用）：`{trade_no, method}` → `PaymentPayResult`（`type -1/0/1`：已完成 / 二维码 / 跳转链接）。
- `GET /api/v1/user/order/check`（复用）：轮询状态 `0..=4`。
- `GET /api/v1/user/order/detail`（改）：`plan == None` 时，`TYPE_TOPUP` 订单不再报错“订阅不存在”，返回 `plan: null` 的 DTO；非充值订单仍报错。
- `GET /api/v1/user/order/fetch`（复用）：列表已容忍 `plan: null`；前端 `order.type.5` 显示“余额充值”。
- `POST /api/v1/user/order/cancel`（复用）：仅 PENDING 可取消。
- 前端 `/topup` 新页：①输金额（快捷 10/50/100/200/500 元）→ ②选支付方式（`getPaymentMethod`，显示手续费与应付）→ ③ checkout 展示二维码/跳转链接 → 3s 轮询 `order/check` → 成功显示到账金额与当前余额（`GET /api/v1/user/info` 刷新），失败/超时给提示与重试入口。入口：仪表盘余额卡片（新增）+ 订单页。
- OpenAPI：新接口加 utoipa 注解 → `export-openapi` 重新导出 `openapi.json` → `web-user` 的 `gen:api` 重新生成 `schema.d.ts`。

## 8. 审计计划（硬性要求）

代码完成后做三遍通读审计，每遍换角度，问题修掉并记录到汇报：

1. **资金流与状态机**：对照 §2 逐分支核对充值与套餐开通的分流、本金精确分配、余额上界及失败恢复。已确认的本地结果和未验证范围见[安全记录](review/security.md)。
2. **并发 / 幂等 / 事务**：对照 §5 逐条防线走查；确认入账与状态翻转同一事务；确认重复回调、并发回调、取消后回调都不重复入账。
3. **输入校验与权限**：对照 §6 逐项走查；确认金额只信后端、他人订单不可见不可操作、前端篡改无效。

最后跑 `cargo test`（含新增单测与集成测试）+ `cargo clippy`，再部署验证。
