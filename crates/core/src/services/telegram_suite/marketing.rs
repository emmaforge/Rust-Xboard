//! Marketing: broadcast, CSV export, config backup/restore,
//! commission review, KOL analysis.
//!
//! Original `Features/Marketing.php` (622 lines).
//!
//! * Broadcast: requires `broadcast_enabled` + unlock + confirm;
//!   creates a broadcast row, and the every-minute runner advances
//!   `cursor_user_id` in `broadcast_batch_size` steps over bound
//!   non-banned users ordered by id; dedupe
//!   `broadcast:<id>:<user_id>`; completion notice to the actor.
//! * CSV export: max 10000 rows, UTF-8 BOM, formula-injection guard
//!   (prefix `'` on cells starting with `=+-@`), excludes
//!   passwords/token/UUID.
//! * Backup: JSON `{format: "telegram_suite_config_v1", created_at,
//!   values}` — all 42 items typed, never password/token.
//! * Restore: validates format + whitelist + types, rejects
//!   `admin_password_hash`/`telegram_bot_token`, shows ≤12 changes
//!   preview, confirm, merges into stored config, password unchanged.
//! * Commission: `pending` lists the latest 10 completed orders with
//!   `commission_status`=0 and commission > 0; `approve` sets
//!   `commission_status`=1 (payout still by `check:commission`).
//! * KOL: top 5 coupons + top 5 inviters by completed-order revenue.

use serde_json::{Value, json};

use crate::error::AppResult;
use crate::models::User;
use crate::services::telegram_suite::config::{load_config, save_config, validate_restore};
use crate::services::telegram_suite::delivery;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates;

pub const EXPORT_MAX_ROWS: i64 = 10_000;

pub async fn handle_marketing_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    match args[0].as_str() {
        "broadcast" => cmd_broadcast(svc, chat_id, admin, args).await?,
        "broadcaststatus" => cmd_broadcast_status(svc, chat_id, args).await?,
        "export" => cmd_export(svc, chat_id, admin, args).await?,
        "backup" => cmd_backup(svc, chat_id, admin).await?,
        "restore" => cmd_restore(svc, chat_id, admin, args).await?,
        "commission" => cmd_commission(svc, chat_id, admin, args).await?,
        "kol" => cmd_kol(svc, chat_id, args).await?,
        _ => {
            svc.reply(chat_id, &templates::unknown_command()).await?;
        }
    }
    Ok(())
}

async fn require_unlock_for(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
) -> AppResult<bool> {
    let tg = admin.telegram_id.unwrap_or(chat_id);
    if svc.has_active_unlock(tg).await? {
        return Ok(true);
    }
    let text = if svc.password_hash().await?.is_some() {
        templates::admin_locked_hint()
    } else {
        templates::password_not_set()
    };
    svc.reply(chat_id, &text).await?;
    Ok(false)
}

/// Render a config value plainly for the restore preview (strings
/// without JSON quotes).
fn format_config_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "（未设置）".to_string(),
        other => other.to_string(),
    }
}

async fn cmd_broadcast(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.broadcast_enabled {
        svc.reply(chat_id, &templates::broadcast_disabled()).await?;
        return Ok(());
    }
    let content = args[1..].join(" ");
    if content.trim().is_empty() {
        svc.reply(chat_id, "用法：/admin broadcast 广播内容（最多 3500 字）")
            .await?;
        return Ok(());
    }
    if content.chars().count() > 3500 {
        svc.reply(chat_id, "广播内容最多 3500 字，请缩短后重试。")
            .await?;
        return Ok(());
    }
    if !require_unlock_for(svc, chat_id, admin).await? {
        return Ok(());
    }
    let total = store::count_bound_users(&svc.pool).await?;
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let nonce = svc
        .create_confirm(tg, "broadcast", json!({"content": content}))
        .await?;
    let (text, keyboard) = templates::broadcast_preview(&content, total, &nonce);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_broadcast_status(
    svc: &TelegramSuiteService,
    chat_id: i64,
    args: &[String],
) -> AppResult<()> {
    let bc = match args.get(1).and_then(|s| s.parse::<i64>().ok()) {
        Some(id) => store::broadcast_get(&svc.pool, id).await?,
        None => store::broadcast_latest(&svc.pool).await?,
    };
    let Some(bc) = bc else {
        svc.reply(chat_id, "暂无广播记录。用法：/admin broadcast 内容")
            .await?;
        return Ok(());
    };
    let prefix = format!("broadcast:{}:", bc.id);
    let sent: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE dedupe_key LIKE $1 AND status = 'sent'",
    )
    .bind(format!("{prefix}%"))
    .fetch_one(&svc.pool)
    .await?;
    let failed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE dedupe_key LIKE $1 AND status = 'failed'",
    )
    .bind(format!("{prefix}%"))
    .fetch_one(&svc.pool)
    .await?;
    let delivery_skipped: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_plugin_telegram_suite_delivery
         WHERE dedupe_key LIKE $1 AND status = 'skipped'",
    )
    .bind(format!("{prefix}%"))
    .fetch_one(&svc.pool)
    .await?;
    let waiting = (bc.total - bc.queued - bc.skipped).max(0);
    let text = templates::broadcast_status_text(
        bc.id,
        &bc.status,
        bc.total,
        bc.queued,
        bc.skipped,
        sent,
        failed,
        delivery_skipped,
        waiting,
    );
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_export(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let kind = args.get(1).map(String::as_str).unwrap_or("");
    if !["users", "orders", "checkins"].contains(&kind) {
        svc.reply(
            chat_id,
            "用法：/admin export users|orders|checkins [天数，默认 30，最多 3650]",
        )
        .await?;
        return Ok(());
    }
    let days: i64 = args
        .get(2)
        .and_then(|s| s.parse().ok())
        .filter(|d| (1..=3650).contains(d))
        .unwrap_or(30);
    if !require_unlock_for(svc, chat_id, admin).await? {
        return Ok(());
    }
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let nonce = svc
        .create_confirm(tg, "export", json!({"kind": kind, "days": days}))
        .await?;
    let (text, keyboard) = templates::export_preview(kind, days, &nonce);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_backup(svc: &TelegramSuiteService, chat_id: i64, admin: &User) -> AppResult<()> {
    if !require_unlock_for(svc, chat_id, admin).await? {
        return Ok(());
    }
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let nonce = svc.create_confirm(tg, "backup", json!({})).await?;
    let (text, keyboard) = templates::backup_preview(&nonce);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_restore(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let raw = args[1..].join(" ");
    if raw.trim().is_empty() {
        svc.reply(
            chat_id,
            "用法：/admin restore <配置 JSON>（先用 /admin backup 导出一份备份）",
        )
        .await?;
        return Ok(());
    }
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => {
            svc.reply(
                chat_id,
                "恢复失败：JSON 格式无效，请粘贴 /admin backup 导出的完整内容。",
            )
            .await?;
            return Ok(());
        }
    };
    let current = svc.config().await;
    // E7-P2-9: effective range check at preview time (restore of
    // only min against a stored smaller max failed only at save).
    if let Ok(validated) = validate_restore(&parsed) {
        let eff_min = validated
            .get("checkin_reward_min")
            .and_then(Value::as_f64)
            .unwrap_or(current.checkin_reward_min);
        let eff_max = validated
            .get("checkin_reward_max")
            .and_then(Value::as_f64)
            .unwrap_or(current.checkin_reward_max);
        if eff_min > eff_max {
            svc.reply(chat_id, "恢复失败：签到奖励最小值不能大于最大值。")
                .await?;
            return Ok(());
        }
    }
    let changes = match validate_restore(&parsed) {
        Ok(validated) => {
            // Old -> new preview, computed against the live config.
            let current_map = current.to_map();
            validated
                .into_iter()
                .filter_map(|(k, v)| {
                    let old_v = current_map.get(&k);
                    if old_v == Some(&v) {
                        return None;
                    }
                    let old_s = old_v
                        .map(format_config_value)
                        .unwrap_or_else(|| "（未设置）".to_string());
                    Some((k, old_s, format_config_value(&v)))
                })
                .collect::<Vec<(String, String, String)>>()
        }
        Err(e) => {
            svc.reply(
                chat_id,
                &format!("恢复失败：{}", templates::esc(&e.to_string())),
            )
            .await?;
            return Ok(());
        }
    };
    if changes.is_empty() {
        svc.reply(chat_id, &templates::restore_no_change()).await?;
        return Ok(());
    }
    if !require_unlock_for(svc, chat_id, admin).await? {
        return Ok(());
    }
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let nonce = svc
        .create_confirm(
            tg,
            "restore",
            json!({"values": parsed.get("values").cloned().unwrap_or(Value::Null)}),
        )
        .await?;
    let change_lines: Vec<String> = changes
        .iter()
        .take(12)
        .map(|(key, old, new)| format!("{key}：{old} → {new}"))
        .collect();
    let hidden = changes.len().saturating_sub(12);
    let (text, keyboard) = templates::restore_preview(&change_lines, hidden, &nonce);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_commission(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    match args.get(1).map(String::as_str) {
        Some("pending") => {
            #[derive(sqlx::FromRow)]
            struct Row {
                order_id: i64,
                trade_no: String,
                user_email: String,
                inviter_email: Option<String>,
                cents: i64,
            }
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT o.id AS order_id, o.trade_no, u.email AS user_email,
                        inv.email AS inviter_email, o.commission_balance AS cents
                 FROM v2_order o
                 JOIN v2_user u ON u.id = o.user_id
                 LEFT JOIN v2_user inv ON inv.id = o.invite_user_id
                 WHERE o.status IN (3, 4) AND o.commission_status = 0 AND o.commission_balance > 0
                   AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
                 ORDER BY o.id DESC LIMIT 10",
            )
            .fetch_all(&svc.pool)
            .await?;
            let view: Vec<(i64, String, String, String, i64)> = rows
                .into_iter()
                .map(|r| {
                    (
                        r.order_id,
                        r.trade_no,
                        r.user_email,
                        r.inviter_email.unwrap_or_else(|| "未知".to_string()),
                        r.cents,
                    )
                })
                .collect();
            let text = templates::commission_pending(&view);
            svc.reply(chat_id, &text).await?;
        }
        Some("approve") => {
            let Some(id_arg) = args.get(2) else {
                svc.reply(chat_id, "用法：/admin commission approve 订单ID")
                    .await?;
                return Ok(());
            };
            let Ok(order_id) = id_arg.parse::<i64>() else {
                svc.reply(chat_id, "用法：/admin commission approve 订单ID")
                    .await?;
                return Ok(());
            };
            let Some(order) = store::find_order_by_id(&svc.pool, order_id).await? else {
                svc.reply(chat_id, &templates::order_not_found()).await?;
                return Ok(());
            };
            // Round-8 E8-P2-13: DISCOUNTED (4) orders appear in the
            // pending list and must be approvable too.
            if !matches!(order.status, 3 | 4)
                || order.commission_status != 0
                || order.commission_balance <= 0
                || order.invite_user_id.is_none()
            {
                svc.reply(chat_id, "该订单没有待审核佣金。").await?;
                return Ok(());
            }
            if !require_unlock_for(svc, chat_id, admin).await? {
                return Ok(());
            }
            let inviter_email = match order.invite_user_id {
                Some(id) => store::find_user_by_id(&svc.pool, id)
                    .await?
                    .map(|u| u.email),
                None => None,
            };
            let tg = admin.telegram_id.unwrap_or(chat_id);
            let nonce = svc
                .create_confirm(tg, "commission_approve", json!({"order_id": order_id}))
                .await?;
            let (text, keyboard) = templates::commission_preview(
                order_id,
                &order.trade_no,
                inviter_email.as_deref().unwrap_or("未知"),
                order.commission_balance,
                &nonce,
            );
            svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
        }
        _ => {
            svc.reply(
                chat_id,
                "用法：/admin commission pending 或 /admin commission approve 订单ID",
            )
            .await?;
        }
    }
    Ok(())
}

async fn cmd_kol(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let days: i64 = args
        .get(1)
        .and_then(|s| s.parse().ok())
        .filter(|d| (1..=365).contains(d))
        .unwrap_or(30);
    let since_unix = store::now_unix() - days * 86400;
    #[derive(sqlx::FromRow)]
    struct CouponRow {
        code: String,
        name: String,
        orders: i64,
        revenue: i64,
    }
    let coupons: Vec<CouponRow> = sqlx::query_as(
        "SELECT c.code, c.name, COUNT(o.id)::bigint AS orders,
                COALESCE(SUM(o.total_amount), 0)::bigint AS revenue
         FROM v2_coupon c JOIN v2_order o ON o.coupon_id = c.id
         WHERE o.paid_at >= to_timestamp($1) AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
         GROUP BY c.id, c.code, c.name ORDER BY revenue DESC LIMIT 5",
    )
    .bind(since_unix)
    .fetch_all(&svc.pool)
    .await?;
    #[derive(sqlx::FromRow)]
    struct InviterRow {
        email: String,
        orders: i64,
        revenue: i64,
    }
    let inviters: Vec<InviterRow> = sqlx::query_as(
        "SELECT inv.email, COUNT(o.id)::bigint AS orders,
                COALESCE(SUM(o.total_amount), 0)::bigint AS revenue
         FROM v2_order o JOIN v2_user inv ON inv.id = o.invite_user_id
         WHERE o.paid_at >= to_timestamp($1) AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
         GROUP BY inv.id, inv.email ORDER BY revenue DESC LIMIT 5",
    )
    .bind(since_unix)
    .fetch_all(&svc.pool)
    .await?;
    let coupon_view: Vec<(String, String, i64, i64)> = coupons
        .into_iter()
        .map(|r| (r.code, r.name, r.orders, r.revenue))
        .collect();
    let inviter_view: Vec<(String, i64, i64)> = inviters
        .into_iter()
        .map(|r| (r.email, r.orders, r.revenue))
        .collect();
    let text = templates::kol_text(days, &coupon_view, &inviter_view);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// confirmed execution (ts:m:confirm:<nonce>)
// ---------------------------------------------------------------------------

pub async fn execute_broadcast(
    svc: &TelegramSuiteService,
    admin: &User,
    args: &Value,
) -> AppResult<String> {
    let cfg = svc.config().await;
    if !cfg.broadcast_enabled {
        return Ok(templates::broadcast_disabled());
    }
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let total = store::count_bound_users(&svc.pool).await?;
    let id =
        store::broadcast_insert(&svc.pool, admin.telegram_id.unwrap_or(0), content, total).await?;
    svc.audit(
        admin.telegram_id,
        "broadcast.create",
        None,
        json!({"broadcast_id": id, "total": total}),
    )
    .await;
    Ok(templates::broadcast_created(id, total))
}

pub async fn execute_export(
    svc: &TelegramSuiteService,
    admin: &User,
    args: &Value,
) -> AppResult<String> {
    let kind = args.get("kind").and_then(Value::as_str).unwrap_or("users");
    let days = args.get("days").and_then(Value::as_i64).unwrap_or(30);
    let csv = build_csv(&svc.pool, kind, days).await?;
    let file_name = format!("telegram_suite_{kind}_{days}d.csv");
    let rows = csv
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        .saturating_sub(1);
    let caption = format!("导出 {kind}（最近 {days} 天），共 {rows} 行");
    let Some(tg) = admin.telegram_id.filter(|&tg| tg > 0) else {
        return Ok(templates::generic_failure());
    };
    match svc.bot.send_document(tg, &file_name, &csv, &caption).await {
        Ok(mid) => {
            svc.cleanup_registrar()
                .register_bot_message(tg, Some(mid))
                .await;
            svc.audit(
                admin.telegram_id,
                "admin.export",
                None,
                json!({"kind": kind, "days": days}),
            )
            .await;
            Ok(format!("✅ 导出完成：{file_name} 已发送到本私聊。"))
        }
        Err(e) => {
            tracing::warn!("suite export send failed: {e}");
            Ok("导出已生成，但发送失败（Bot 可能无法发送文件），请稍后重试。".to_string())
        }
    }
}

pub async fn execute_restore(
    svc: &TelegramSuiteService,
    admin: &User,
    args: &Value,
) -> AppResult<String> {
    let values = args.get("values").cloned().unwrap_or(Value::Null);
    // `current` is unused now that validate_restore takes only the
    // payload; kept out of the call to match config.rs exactly.
    let _current = load_config(&svc.settings).await;
    match validate_restore(&json!({"format": "telegram_suite_config_v1", "values": values})) {
        Ok(validated) => {
            save_config(&svc.settings, &validated).await?;
            svc.audit(admin.telegram_id, "admin.restore_config", None, json!({}))
                .await;
            Ok(templates::restore_done())
        }
        Err(e) => Ok(format!("恢复失败：{}", templates::esc(&e.to_string()))),
    }
}

pub async fn execute_commission_approve(
    svc: &TelegramSuiteService,
    admin: &User,
    args: &Value,
) -> AppResult<String> {
    let Some(order_id) = args.get("order_id").and_then(Value::as_i64) else {
        return Ok(templates::admin_confirm_invalid());
    };
    let updated = sqlx::query(
        "UPDATE v2_order SET commission_status = 1, updated_at = NOW()
         WHERE id = $1 AND commission_status = 0 AND status IN (3, 4)
           AND commission_balance > 0 AND invite_user_id IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c
                           WHERE c.order_id = v2_order.id)",
    )
    .bind(order_id)
    .execute(&svc.pool)
    .await?;
    if updated.rows_affected() == 0 {
        return Ok("该订单没有待审核佣金（可能已被审核）。".to_string());
    }
    svc.audit(
        admin.telegram_id,
        "admin.commission_approve",
        None,
        json!({"order_id": order_id}),
    )
    .await;
    Ok(templates::commission_approved(order_id))
}

/// Executes a claimed marketing confirm (broadcast/export/backup/
/// restore/commission_approve). `backup` sends the config JSON file.
pub async fn execute_marketing_confirm(
    svc: &TelegramSuiteService,
    admin: &User,
    action: &str,
    args: &Value,
) -> AppResult<String> {
    match action {
        "broadcast" => execute_broadcast(svc, admin, args).await,
        "export" => execute_export(svc, admin, args).await,
        "restore" => execute_restore(svc, admin, args).await,
        "commission_approve" => execute_commission_approve(svc, admin, args).await,
        "backup" => {
            let cfg = svc.config().await;
            let json = serde_json::to_string_pretty(&json!({
                "format": "telegram_suite_config_v1",
                "created_at": store::now_unix(),
                "values": cfg.to_map(),
            }))
            .unwrap_or_default();
            let Some(tg) = admin.telegram_id.filter(|&tg| tg > 0) else {
                return Ok(templates::generic_failure());
            };
            match svc
                .bot
                .send_document(
                    tg,
                    "telegram_suite_config.json",
                    json.as_bytes(),
                    "TelegramSuite 配置备份",
                )
                .await
            {
                Ok(mid) => {
                    svc.cleanup_registrar()
                        .register_bot_message(tg, Some(mid))
                        .await;
                    Ok("✅ 配置备份已发送到本私聊（JSON，不含二级密码与 Bot Token）。".to_string())
                }
                Err(e) => {
                    tracing::warn!("suite backup send failed: {e}");
                    Ok("备份已生成，但发送失败，请稍后重试。".to_string())
                }
            }
        }
        _ => Ok(templates::admin_confirm_invalid()),
    }
}

pub async fn handle_marketing_callback(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    callback_query_id: &str,
    data: &str,
) -> AppResult<()> {
    let rest = data.strip_prefix("ts:m:").unwrap_or(data);
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.first().copied() {
        Some("confirm") => {
            let nonce = parts.get(1).copied().unwrap_or("");
            let tg = admin.telegram_id.unwrap_or(chat_id);
            match svc.claim_confirm(nonce, tg).await? {
                Some(payload) => {
                    let action = payload
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let args = payload.get("args").cloned().unwrap_or(Value::Null);
                    // Re-check the unlock at confirm time (original).
                    if !svc.has_active_unlock(tg).await? {
                        svc.answer_callback(callback_query_id, "解锁已过期").await?;
                        svc.reply(chat_id, &templates::admin_unlock_expired())
                            .await?;
                        return Ok(());
                    }
                    let msg = execute_marketing_confirm(svc, admin, &action, &args).await?;
                    svc.answer_callback(callback_query_id, "已处理").await?;
                    svc.reply(chat_id, &msg).await?;
                }
                None => {
                    svc.answer_callback(callback_query_id, "确认已过期或已处理")
                        .await?;
                    svc.reply(chat_id, &templates::confirm_expired()).await?;
                }
            }
        }
        Some("cancel") => {
            let nonce = parts.get(1).copied().unwrap_or("");
            let tg = admin.telegram_id.unwrap_or(chat_id);
            svc.cancel_confirm(nonce, tg).await?;
            svc.answer_callback(callback_query_id, "已取消").await?;
            svc.reply(chat_id, &templates::confirm_cancelled()).await?;
        }
        _ => {
            svc.answer_callback(callback_query_id, "未知操作").await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// broadcast runner (every minute)
// ---------------------------------------------------------------------------

/// One runner pass: advances the oldest queued/running broadcast by
/// one `broadcast_batch_size` batch. Returns the broadcast id and
/// whether it finished, or `None` when nothing is queued.
pub async fn run_broadcast(svc: &TelegramSuiteService) -> AppResult<Option<(i64, bool)>> {
    let cfg = svc.config().await;
    if !cfg.broadcast_enabled {
        return Ok(None);
    }
    let Some(bc) = store::broadcast_claim(&svc.pool).await? else {
        return Ok(None);
    };
    let batch_size = cfg.broadcast_batch_size.max(1) as i64;
    let batch = store::list_bound_user_ids(&svc.pool, bc.cursor_user_id, batch_size).await?;
    if batch.is_empty() {
        if store::broadcast_update_progress(
            &svc.pool,
            bc.id,
            bc.cursor_user_id,
            0,
            0,
            "done",
            bc.updated_at,
        )
        .await?
        .is_some()
        {
            notify_broadcast_done(svc, &bc).await;
        }
        return Ok(Some((bc.id, true)));
    }
    let mut queued = 0i64;
    let mut skipped = 0i64;
    let mut last_id = bc.cursor_user_id;
    // Broadcasts are plain text: escape so a `<` in the content cannot
    // break the HTML parse mode (or inject markup).
    let text = templates::esc(&bc.content);
    let mut queue_err = None;
    for (uid, tg) in &batch {
        let key = format!("broadcast:{}:{uid}", bc.id);
        match delivery::queue_telegram_text(&svc.pool, *tg, &text, &key, None).await {
            Ok(Some(_)) => queued += 1,
            Ok(None) => skipped += 1,
            Err(e) => {
                // R7/E-M27: stop at the failure and persist progress
                // up to the last queued user; retry resumes there
                // instead of recounting the whole batch as skipped.
                queue_err = Some(e);
                break;
            }
        }
        last_id = *uid;
    }
    let finished = queue_err.is_none() && (batch.len() as i64) < batch_size;
    let progress = store::broadcast_update_progress(
        &svc.pool,
        bc.id,
        last_id,
        queued,
        skipped,
        // Release the claim back to 'queued' for the next runner pass.
        if finished { "done" } else { "queued" },
        bc.updated_at,
    )
    .await?;
    if progress.is_none() {
        // Lease lost to another runner; it owns completion now.
        return Ok(Some((bc.id, false)));
    }
    if let Some(e) = queue_err {
        return Err(e);
    }
    if finished {
        notify_broadcast_done(svc, &bc).await;
    }
    Ok(Some((bc.id, finished)))
}

async fn notify_broadcast_done(svc: &TelegramSuiteService, bc: &store::BroadcastRow) {
    let fresh = store::broadcast_get(&svc.pool, bc.id).await.ok().flatten();
    let (queued, skipped) = fresh
        .map(|b| (b.queued, b.skipped))
        .unwrap_or((bc.queued, bc.skipped));
    let text = templates::broadcast_done(bc.id, queued, skipped);
    let _ = delivery::queue_telegram_text(
        &svc.pool,
        bc.actor_telegram_id,
        &text,
        &format!("broadcast:done:{}", bc.id),
        None,
    )
    .await;
}

// ---------------------------------------------------------------------------
// CSV export
// ---------------------------------------------------------------------------

fn csv_escape(cell: &str) -> String {
    // Formula-injection guard (original): prefix ' on = + - @ cells.
    let mut cell = cell.to_string();
    // R7/E-M27: leading spaces/tabs do not stop spreadsheet formula
    // parsing; | and % are also formula starters in some locales.
    let trimmed = cell.trim_start_matches([' ', '\t', '\r', '\n']);
    if trimmed.starts_with(['=', '+', '-', '@', '|', '%']) {
        cell.insert(0, '\'');
    }
    if cell.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", cell.replace('"', "\"\""))
    } else {
        cell
    }
}

fn csv_row(cells: &[String]) -> String {
    cells
        .iter()
        .map(|c| csv_escape(c))
        .collect::<Vec<_>>()
        .join(",")
}

pub async fn build_csv(pool: &sqlx::PgPool, kind: &str, days: i64) -> AppResult<Vec<u8>> {
    let since_unix = store::now_unix() - days * 86400;
    let mut out = String::from("\u{feff}"); // UTF-8 BOM (original)
    match kind {
        "users" => {
            out.push_str(&csv_row(&[
                "ID".into(),
                "邮箱".into(),
                "套餐".into(),
                "余额（元）".into(),
                "总流量（GB）".into(),
                "已用（GB）".into(),
                "到期".into(),
                "邀请人".into(),
                "TG ID".into(),
                "注册时间".into(),
            ]));
            out.push('\n');
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                email: String,
                plan_name: Option<String>,
                balance: i64,
                transfer_enable: i64,
                used: i64,
                expired_at: Option<chrono::DateTime<chrono::Utc>>,
                inviter_email: Option<String>,
                telegram_id: Option<i64>,
                created_at: chrono::DateTime<chrono::Utc>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT u.id, u.email, p.name AS plan_name, u.balance, u.transfer_enable,
                        (u.u + u.d) AS used, u.expired_at, inv.email AS inviter_email,
                        u.telegram_id, u.created_at
                 FROM v2_user u
                 LEFT JOIN v2_plan p ON p.id = u.plan_id
                 LEFT JOIN v2_user inv ON inv.id = u.invite_user_id
                 WHERE u.created_at >= to_timestamp($1)
                 ORDER BY u.id ASC LIMIT $2",
            )
            .bind(since_unix)
            .bind(EXPORT_MAX_ROWS)
            .fetch_all(pool)
            .await?;
            for r in rows {
                out.push_str(&csv_row(&[
                    r.id.to_string(),
                    r.email,
                    r.plan_name.unwrap_or_default(),
                    templates::fmt_money(r.balance),
                    templates::fmt_gb(r.transfer_enable),
                    templates::fmt_gb(r.used),
                    r.expired_at
                        .map(|d| templates::fmt_datetime(d.timestamp()))
                        .unwrap_or_default(),
                    r.inviter_email.unwrap_or_default(),
                    r.telegram_id
                        .filter(|&t| t > 0)
                        .map(|t| t.to_string())
                        .unwrap_or_default(),
                    templates::fmt_datetime(r.created_at.timestamp()),
                ]));
                out.push('\n');
            }
        }
        "orders" => {
            out.push_str(&csv_row(&[
                "ID".into(),
                "订单号".into(),
                "用户".into(),
                "套餐".into(),
                "类型".into(),
                "状态".into(),
                "金额（元）".into(),
                "优惠券".into(),
                "邀请人".into(),
                "创建时间".into(),
                "支付时间".into(),
            ]));
            out.push('\n');
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                trade_no: String,
                user_email: String,
                plan_name: Option<String>,
                order_type: i16,
                status: i16,
                total_amount: i64,
                coupon_code: Option<String>,
                inviter_email: Option<String>,
                created_at: chrono::DateTime<chrono::Utc>,
                paid_at: Option<chrono::DateTime<chrono::Utc>>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT o.id, o.trade_no, u.email AS user_email, p.name AS plan_name,
                        o.type AS order_type, o.status, o.total_amount, c.code AS coupon_code,
                        inv.email AS inviter_email, o.created_at, o.paid_at
                 FROM v2_order o
                 JOIN v2_user u ON u.id = o.user_id
                 LEFT JOIN v2_plan p ON p.id = o.plan_id
                 LEFT JOIN v2_coupon c ON c.id = o.coupon_id
                 LEFT JOIN v2_user inv ON inv.id = o.invite_user_id
                 WHERE o.created_at >= to_timestamp($1)
                 ORDER BY o.id ASC LIMIT $2",
            )
            .bind(since_unix)
            .bind(EXPORT_MAX_ROWS)
            .fetch_all(pool)
            .await?;
            for r in rows {
                out.push_str(&csv_row(&[
                    r.id.to_string(),
                    r.trade_no,
                    r.user_email,
                    r.plan_name.unwrap_or_default(),
                    store::order_type_label(r.order_type).to_string(),
                    store::order_status_label(r.status).to_string(),
                    templates::fmt_money(r.total_amount),
                    r.coupon_code.unwrap_or_default(),
                    r.inviter_email.unwrap_or_default(),
                    templates::fmt_datetime(r.created_at.timestamp()),
                    r.paid_at
                        .map(|d| templates::fmt_datetime(d.timestamp()))
                        .unwrap_or_default(),
                ]));
                out.push('\n');
            }
        }
        "checkins" => {
            out.push_str(&csv_row(&[
                "用户ID".into(),
                "邮箱".into(),
                "日期".into(),
                "奖励类型".into(),
                "奖励".into(),
                "原始数量".into(),
                "创建时间".into(),
            ]));
            out.push('\n');
            #[derive(sqlx::FromRow)]
            struct Row {
                user_id: i64,
                email: Option<String>,
                checkin_date: String,
                reward_type: String,
                reward_amount: i64,
                created_at: i64,
            }
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT c.user_id, u.email, c.checkin_date, c.reward_type, c.reward_amount, c.created_at
                 FROM v2_plugin_telegram_suite_checkin c
                 LEFT JOIN v2_user u ON u.id = c.user_id
                 WHERE c.created_at >= $1
                 ORDER BY c.id ASC LIMIT $2",
            )
            .bind(since_unix)
            .bind(EXPORT_MAX_ROWS)
            .fetch_all(pool)
            .await?;
            for r in rows {
                let reward = if r.reward_type == "balance" {
                    format!("{} 元", templates::fmt_money(r.reward_amount))
                } else {
                    format!("{} GB", templates::fmt_gb(r.reward_amount))
                };
                out.push_str(&csv_row(&[
                    r.user_id.to_string(),
                    r.email.unwrap_or_default(),
                    r.checkin_date,
                    r.reward_type,
                    reward,
                    r.reward_amount.to_string(),
                    templates::fmt_datetime(r.created_at),
                ]));
                out.push('\n');
            }
        }
        _ => {}
    }
    Ok(out.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_formula_guard() {
        assert_eq!(csv_escape("=1+1"), "'=1+1");
        assert_eq!(csv_escape("@x"), "'@x");
        assert_eq!(csv_escape("  =1+1"), "'  =1+1");
        assert_eq!(csv_escape("\t@x"), "'\t@x");
        assert_eq!(csv_escape("|calc"), "'|calc");
        assert_eq!(csv_escape("%1"), "'%1");
        assert_eq!(csv_escape("a,b"), "\"a,b\"");
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
    }

    #[test]
    fn csv_row_joins() {
        assert_eq!(csv_row(&["a".to_string(), "b,c".to_string()]), "a,\"b,c\"");
    }
}
