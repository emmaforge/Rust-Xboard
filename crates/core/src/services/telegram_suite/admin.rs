//! Admin commands (`/admin` in a bound admin's private chat).
//!
//! Original `Features/AdminCommands.php` (812 lines). Dispatch order
//! inside the suite: Reports → Marketing → AdminCommands →
//! SelfService → Engagement — so `/admin report ...` etc. are routed
//! in `webhook.rs` before this module sees them.
//!
//! High-risk actions (balance, traffic, reset, ban/unban, testmail,
//! broadcast, export, config restore, commission approve) require the
//! secondary password unlock (`/admin setpass` ≥ 12 chars, unlock valid
//! 10 minutes) plus a one-time confirm button valid 5 minutes. The
//! confirm nonce is claimed atomically, so a Telegram retry cannot
//! double-execute.

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::error::AppResult;
use crate::models::{Order, User};
use crate::services::random_hex_32;
use crate::services::telegram_suite::marketing;
use crate::services::telegram_suite::notifications;
use crate::services::telegram_suite::reports;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates::{self, inline_keyboard};

pub const MAX_BALANCE_YUAN: f64 = 10_000.0;
pub const MAX_TRAFFIC_GB: f64 = 10_000.0;
pub const PASSWORD_ATTEMPTS: i64 = 5;
/// Round-8 E8-P1-1: global budget is separate (10), not 5.
pub const PASSWORD_ATTEMPTS_GLOBAL: i64 = 10;
pub const PASSWORD_ATTEMPT_WINDOW_SECS: i64 = 900; // original 900s

// ---------------------------------------------------------------------------
// user reference resolution
// ---------------------------------------------------------------------------

pub async fn resolve_user_ref(pool: &PgPool, arg: &str) -> AppResult<Option<User>> {
    let arg = arg.trim();
    if arg.is_empty() {
        return Ok(None);
    }
    if let Some(rest) = arg.strip_prefix("tg:") {
        if let Ok(tg) = rest.parse::<i64>() {
            return store::find_user_by_telegram_id(pool, tg).await;
        }
        return Ok(None);
    }
    if arg.contains('@') {
        return store::find_user_by_email(pool, arg).await;
    }
    if let Ok(id) = arg.parse::<i64>() {
        return store::find_user_by_id(pool, id).await;
    }
    Ok(None)
}

fn parse_yuan(arg: &str) -> Option<i64> {
    let v: f64 = arg.trim().parse().ok()?;
    if v <= 0.0 || v > MAX_BALANCE_YUAN {
        return None;
    }
    let cents = (v * 100.0).round() as i64;
    if cents <= 0 { None } else { Some(cents) }
}

fn parse_gb(arg: &str) -> Option<i64> {
    let v: f64 = arg.trim().parse().ok()?;
    if v <= 0.0 || v > MAX_TRAFFIC_GB {
        return None;
    }
    let bytes = (v * 1024.0 * 1024.0 * 1024.0).round() as i64;
    if bytes <= 0 { None } else { Some(bytes) }
}

// ---------------------------------------------------------------------------
// unlock / password attempts
// ---------------------------------------------------------------------------

/// Gate for high-risk actions: returns `Ok(true)` when the admin is
/// unlocked, otherwise sends the unlock prompt and returns `Ok(false)`.
async fn require_unlock(svc: &TelegramSuiteService, chat_id: i64, admin: &User) -> AppResult<bool> {
    let tg = admin.telegram_id.unwrap_or(chat_id);
    if svc.has_active_unlock(tg).await? {
        return Ok(true);
    }
    let has_pass = svc.password_hash().await?.is_some();
    let text = if has_pass {
        templates::admin_locked_hint()
    } else {
        templates::password_not_set()
    };
    svc.reply(chat_id, &text).await?;
    Ok(false)
}

async fn ask_confirm(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    action: &str,
    args: Value,
    op_desc: &str,
    target: Option<&User>,
) -> AppResult<()> {
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let nonce = svc.create_confirm(tg, action, args).await?;
    let (text, keyboard) = match target {
        Some(user) => templates::admin_confirm(op_desc, user.id, &user.email, &nonce),
        None => templates::admin_confirm_generic(op_desc, &nonce),
    };
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// /admin command dispatcher
// ---------------------------------------------------------------------------

/// Handles `/admin ...` (args after the command). Returns `true` when
/// the text was an admin command (even when it errored with a usage
/// message); `false` when it is not an admin command at all.
pub async fn handle_admin_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<bool> {
    if args.is_empty() {
        send_menu(svc, chat_id, admin).await?;
        return Ok(true);
    }
    let sub = args[0].to_ascii_lowercase();
    match sub.as_str() {
        "menu" | "help" => {
            send_menu(svc, chat_id, admin).await?;
        }
        "find" => cmd_find(svc, chat_id, args).await?,
        "user" => cmd_user(svc, chat_id, args).await?,
        "order" => cmd_order(svc, chat_id, args).await?,
        "tickets" => cmd_tickets(svc, chat_id).await?,
        "ticket" => cmd_ticket(svc, chat_id, args).await?,
        "balance" => cmd_balance(svc, chat_id, admin, args).await?,
        "traffic" => cmd_traffic(svc, chat_id, admin, args).await?,
        "reset" => cmd_reset(svc, chat_id, admin, args).await?,
        "ban" => cmd_ban(svc, chat_id, admin, args, true).await?,
        "unban" => cmd_ban(svc, chat_id, admin, args, false).await?,
        "setpass" => cmd_setpass(svc, chat_id, admin, args).await?,
        "changepass" => cmd_changepass(svc, chat_id, admin, args).await?,
        "unlock" => cmd_unlock(svc, chat_id, admin, args).await?,
        "lock" => {
            let tg = admin.telegram_id.unwrap_or(chat_id);
            svc.revoke_unlock(tg).await?;
            svc.reply(chat_id, &templates::admin_locked_now()).await?;
        }
        // Reports / Marketing subcommands are routed here so that
        // `/admin report ...` works from one entry point (original
        // dispatch: Reports → Marketing → AdminCommands).
        "report" | "compare" | "conversion" | "alerts" | "failures" | "payment" | "delivery"
        | "plans" | "coupons" => {
            reports::handle_report_command(svc, chat_id, admin, args).await?;
        }
        "broadcast" | "broadcaststatus" | "export" | "backup" | "restore" | "commission"
        | "kol" => {
            marketing::handle_marketing_command(svc, chat_id, admin, args).await?;
        }
        "testmail" => {
            if require_unlock(svc, chat_id, admin).await? {
                ask_confirm(
                    svc,
                    chat_id,
                    admin,
                    "testmail",
                    json!({}),
                    "发送测试邮件到你的绑定邮箱",
                    None,
                )
                .await?;
            }
        }
        _ => {
            svc.reply(chat_id, &templates::admin_unknown_command(&sub))
                .await?;
        }
    }
    Ok(true)
}

async fn send_menu(svc: &TelegramSuiteService, chat_id: i64, admin: &User) -> AppResult<()> {
    let has_pass = svc.password_hash().await?.is_some();
    let _ = admin;
    let (text, keyboard) = templates::admin_menu(has_pass);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// lookups
// ---------------------------------------------------------------------------

async fn cmd_find(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let Some(query) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_find()).await?;
        return Ok(());
    };
    let user = if let Some(rest) = query.strip_prefix("order:") {
        let order = store::find_order_by_trade_no(&svc.pool, rest).await?;
        match order {
            Some(order) => {
                let user = store::find_user_by_id(&svc.pool, order.user_id).await?;
                send_order_detail(svc, chat_id, &order, user.as_ref()).await?;
                return Ok(());
            }
            None => {
                svc.reply(chat_id, &templates::order_not_found()).await?;
                return Ok(());
            }
        }
    } else {
        resolve_user_ref(&svc.pool, query).await?
    };
    match user {
        Some(user) => send_user_detail(svc, chat_id, &user).await?,
        None => {
            svc.reply(chat_id, &templates::user_not_found()).await?;
        }
    }
    Ok(())
}

async fn cmd_user(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let Some(arg) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_user()).await?;
        return Ok(());
    };
    match resolve_user_ref(&svc.pool, arg).await? {
        Some(user) => send_user_detail(svc, chat_id, &user).await?,
        None => {
            svc.reply(chat_id, &templates::user_not_found()).await?;
        }
    }
    Ok(())
}

async fn cmd_order(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let Some(arg) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_order()).await?;
        return Ok(());
    };
    let order = if let Ok(id) = arg.parse::<i64>() {
        store::find_order_by_id(&svc.pool, id).await?
    } else {
        store::find_order_by_trade_no(&svc.pool, arg).await?
    };
    match order {
        Some(order) => {
            let user = store::find_user_by_id(&svc.pool, order.user_id).await?;
            send_order_detail(svc, chat_id, &order, user.as_ref()).await?;
        }
        None => {
            svc.reply(chat_id, &templates::order_not_found()).await?;
        }
    }
    Ok(())
}

pub async fn send_user_detail(
    svc: &TelegramSuiteService,
    chat_id: i64,
    user: &User,
) -> AppResult<()> {
    let plan = match user.plan_id {
        Some(pid) => store::find_plan_by_id(&svc.pool, pid).await?,
        None => None,
    };
    let plan_name = plan
        .as_ref()
        .map(|p| p.name.as_str())
        .unwrap_or("未订购任何套餐");
    let inviter = match user.invite_user_id {
        Some(id) => store::find_user_by_id(&svc.pool, id).await?,
        None => None,
    };
    let inviter_email = inviter.as_ref().map(|u| u.email.as_str());
    let invited = store::count_invited(&svc.pool, user.id).await.unwrap_or(0);
    let recent_invited = store::list_invited_emails(&svc.pool, user.id, 5)
        .await
        .unwrap_or_default();
    let recent_orders = store::list_user_orders(&svc.pool, user.id, 3)
        .await
        .unwrap_or_default();
    let (text, keyboard) = templates::admin_user_detail(
        user.id,
        &user.email,
        user.telegram_id,
        user.banned,
        plan_name,
        user.expired_at.map(|d| d.timestamp()).unwrap_or(0),
        user.balance,
        user.commission_balance,
        user.u.saturating_add(user.d),
        user.transfer_enable,
        user.u,
        user.d,
        inviter_email,
        invited,
        &recent_invited,
        &recent_orders,
    );
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

pub async fn send_order_detail(
    svc: &TelegramSuiteService,
    chat_id: i64,
    order: &Order,
    user: Option<&User>,
) -> AppResult<()> {
    let plan = store::find_plan_by_id(&svc.pool, order.plan_id).await?;
    let plan_name = plan.as_ref().map(|p| p.name.as_str()).unwrap_or("未知套餐");
    let payment_name = match order.payment_id {
        Some(pid) => store::find_payment_name(&svc.pool, pid)
            .await?
            .unwrap_or_else(|| "未知".to_string()),
        None => "未知".to_string(),
    };
    let inviter_email = match order.invite_user_id {
        Some(id) => store::find_user_by_id(&svc.pool, id)
            .await?
            .map(|u| u.email),
        None => None,
    };
    let user_email = user.map(|u| u.email.as_str()).unwrap_or("未知用户");
    let (text, keyboard) = templates::admin_order_detail(
        &order.trade_no,
        store::order_status_label(order.status),
        store::order_type_label(order.order_type),
        user_email,
        plan_name,
        &order.period,
        order.total_amount,
        order.balance_amount.unwrap_or(0),
        &payment_name,
        inviter_email.as_deref(),
        order.created_at.timestamp(),
        order.paid_at.map(|d| d.timestamp()).unwrap_or(0),
        order.user_id,
    );
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_tickets(svc: &TelegramSuiteService, chat_id: i64) -> AppResult<()> {
    let tickets = store::list_open_tickets(&svc.pool, 10).await?;
    if tickets.is_empty() {
        svc.reply(chat_id, &templates::no_open_tickets()).await?;
        return Ok(());
    }
    let mut rows: Vec<(i64, String, String, String)> = Vec::new();
    for t in &tickets {
        let email = store::find_user_by_id(&svc.pool, t.user_id)
            .await?
            .map(|u| u.email)
            .unwrap_or_else(|| "未知".to_string());
        let state = if t.reply_status == 0 {
            "待回复"
        } else {
            "已回复"
        };
        rows.push((t.id, state.to_string(), email, t.subject.clone()));
    }
    let (text, keyboard) = templates::admin_tickets_list(&rows);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn cmd_ticket(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let Some(arg) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_ticket()).await?;
        return Ok(());
    };
    let Ok(id) = arg.parse::<i64>() else {
        svc.reply(chat_id, &templates::usage_admin_ticket()).await?;
        return Ok(());
    };
    send_ticket_detail(svc, chat_id, id).await?;
    Ok(())
}

pub async fn send_ticket_detail(
    svc: &TelegramSuiteService,
    chat_id: i64,
    ticket_id: i64,
) -> AppResult<()> {
    let Some(ticket) = store::find_ticket(&svc.pool, ticket_id).await? else {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    };
    let user = store::find_user_by_id(&svc.pool, ticket.user_id).await?;
    let messages = store::find_ticket_messages(&svc.pool, ticket_id, 3).await?;
    let owner = user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("未知用户");
    let mut msg_rows: Vec<(String, String)> = Vec::new();
    for m in messages.iter().rev() {
        let sender = if m.user_id == ticket.user_id {
            owner.to_string()
        } else {
            "管理员".to_string()
        };
        msg_rows.push((sender, m.message.clone()));
    }
    let text = templates::ticket_detail(
        ticket_id,
        owner,
        &ticket.subject,
        ticket.status == 1,
        &msg_rows,
        true,
    );
    let keyboard = inline_keyboard(vec![vec![(
        "💬 回复工单".to_string(),
        format!("ts:a:ticketreply:{ticket_id}"),
    )]]);
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// high-risk actions (unlock + confirm)
// ---------------------------------------------------------------------------

async fn cmd_balance(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let (Some(user_arg), Some(amount_arg)) = (args.get(1), args.get(2)) else {
        svc.reply(chat_id, &templates::usage_admin_balance())
            .await?;
        return Ok(());
    };
    let Some(user) = resolve_user_ref(&svc.pool, user_arg).await? else {
        svc.reply(chat_id, &templates::user_not_found()).await?;
        return Ok(());
    };
    let Some(cents) = parse_yuan(amount_arg) else {
        svc.reply(chat_id, &templates::usage_admin_balance())
            .await?;
        return Ok(());
    };
    if !require_unlock(svc, chat_id, admin).await? {
        return Ok(());
    }
    let summary = format!("给用户加余额 {}", templates::fmt_money(cents));
    ask_confirm(
        svc,
        chat_id,
        admin,
        "balance",
        json!({"user_id": user.id, "cents": cents}),
        &summary,
        Some(&user),
    )
    .await?;
    Ok(())
}

async fn cmd_traffic(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let (Some(user_arg), Some(amount_arg)) = (args.get(1), args.get(2)) else {
        svc.reply(chat_id, &templates::usage_admin_traffic())
            .await?;
        return Ok(());
    };
    let Some(user) = resolve_user_ref(&svc.pool, user_arg).await? else {
        svc.reply(chat_id, &templates::user_not_found()).await?;
        return Ok(());
    };
    let Some(bytes) = parse_gb(amount_arg) else {
        svc.reply(chat_id, &templates::usage_admin_traffic())
            .await?;
        return Ok(());
    };
    if !require_unlock(svc, chat_id, admin).await? {
        return Ok(());
    }
    let summary = format!("给用户加流量 {}", templates::fmt_gb(bytes));
    ask_confirm(
        svc,
        chat_id,
        admin,
        "traffic",
        json!({"user_id": user.id, "bytes": bytes}),
        &summary,
        Some(&user),
    )
    .await?;
    Ok(())
}

async fn cmd_reset(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let Some(user_arg) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_reset()).await?;
        return Ok(());
    };
    let Some(user) = resolve_user_ref(&svc.pool, user_arg).await? else {
        svc.reply(chat_id, &templates::user_not_found()).await?;
        return Ok(());
    };
    if !require_unlock(svc, chat_id, admin).await? {
        return Ok(());
    }
    ask_confirm(
        svc,
        chat_id,
        admin,
        "reset",
        json!({"user_id": user.id}),
        "重置订阅 token（节点 UUID 不变）",
        Some(&user),
    )
    .await?;
    Ok(())
}

async fn cmd_ban(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
    ban: bool,
) -> AppResult<()> {
    let Some(user_arg) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_ban(ban)).await?;
        return Ok(());
    };
    let Some(user) = resolve_user_ref(&svc.pool, user_arg).await? else {
        svc.reply(chat_id, &templates::user_not_found()).await?;
        return Ok(());
    };
    if user.is_admin {
        svc.reply(chat_id, &templates::admin_cannot_ban_admin())
            .await?;
        return Ok(());
    }
    if user.id == admin.id {
        svc.reply(chat_id, &templates::admin_cannot_ban_self())
            .await?;
        return Ok(());
    }
    if !require_unlock(svc, chat_id, admin).await? {
        return Ok(());
    }
    let action = if ban { "ban" } else { "unban" };
    let op_desc = if ban { "封禁用户" } else { "解封用户" };
    ask_confirm(
        svc,
        chat_id,
        admin,
        action,
        json!({"user_id": user.id}),
        op_desc,
        Some(&user),
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// secondary password commands
// ---------------------------------------------------------------------------

async fn cmd_setpass(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let Some(pass) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_setpass())
            .await?;
        return Ok(());
    };
    if pass.chars().count() < 12 {
        svc.reply(chat_id, &templates::admin_password_too_short())
            .await?;
        return Ok(());
    }
    if svc.password_hash().await?.is_some() {
        svc.reply(chat_id, &templates::setpass_exists()).await?;
        return Ok(());
    }
    svc.set_password(pass).await?;
    svc.reply(chat_id, &templates::setpass_ok()).await?;
    svc.audit(
        Some(admin.telegram_id.unwrap_or(chat_id)),
        "admin.setpass",
        None,
        json!({}),
    )
    .await;
    Ok(())
}

async fn cmd_changepass(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let (Some(old), Some(new)) = (args.get(1), args.get(2)) else {
        svc.reply(chat_id, &templates::usage_admin_changepass())
            .await?;
        return Ok(());
    };
    // E6-L6: changepass old-password verify shares the budget.
    let tg = admin.telegram_id.unwrap_or(chat_id);
    if !store::claim_password_attempt(
        &svc.pool,
        tg,
        PASSWORD_ATTEMPTS,
        PASSWORD_ATTEMPTS_GLOBAL,
        PASSWORD_ATTEMPT_WINDOW_SECS,
    )
    .await?
    {
        svc.reply(chat_id, &templates::too_many_attempts()).await?;
        return Ok(());
    }
    if !svc.verify_password(old).await? {
        svc.reply(chat_id, &templates::unlock_failed()).await?;
        return Ok(());
    }
    store::clear_password_attempts(&svc.pool, tg).await?;
    if new.chars().count() < 12 {
        svc.reply(chat_id, &templates::admin_password_too_short())
            .await?;
        return Ok(());
    }
    svc.set_password(new).await?;
    svc.reply(chat_id, &templates::changepass_ok()).await?;
    svc.audit(
        Some(admin.telegram_id.unwrap_or(chat_id)),
        "admin.changepass",
        None,
        json!({}),
    )
    .await;
    Ok(())
}

async fn cmd_unlock(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let tg = admin.telegram_id.unwrap_or(chat_id);
    let Some(pass) = args.get(1) else {
        svc.reply(chat_id, &templates::usage_admin_unlock()).await?;
        return Ok(());
    };
    if svc.password_hash().await?.is_none() {
        svc.reply(chat_id, &templates::password_not_set()).await?;
        return Ok(());
    }
    // E6-L6: claim (pre-increment) before verify; concurrent
    // guesses cannot all pass the lock check.
    if !store::claim_password_attempt(
        &svc.pool,
        tg,
        PASSWORD_ATTEMPTS,
        PASSWORD_ATTEMPTS_GLOBAL,
        PASSWORD_ATTEMPT_WINDOW_SECS,
    )
    .await?
    {
        svc.reply(chat_id, &templates::too_many_attempts()).await?;
        return Ok(());
    }
    if svc.verify_password(pass).await? {
        store::clear_password_attempts(&svc.pool, tg).await?;
        svc.grant_unlock(tg).await?;
        svc.reply(chat_id, &templates::unlock_ok()).await?;
    } else {
        svc.reply(chat_id, &templates::unlock_failed()).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// confirmed execution
// ---------------------------------------------------------------------------

/// Executes a claimed confirm action. Returns the result message to
/// send back to the admin.
pub async fn execute_confirmed(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    action: &str,
    args: &Value,
) -> AppResult<String> {
    let tg = admin.telegram_id.unwrap_or(chat_id);
    // Re-check the unlock at confirm time (original behaviour).
    if !svc.has_active_unlock(tg).await? {
        return Ok(templates::admin_unlock_expired());
    }
    let user_id = args.get("user_id").and_then(Value::as_i64);
    match action {
        "balance" => {
            let (Some(uid), Some(cents)) = (user_id, args.get("cents").and_then(Value::as_i64))
            else {
                return Ok(templates::admin_confirm_invalid());
            };
            let user = store::find_user_by_id(&svc.pool, uid).await?;
            let Some(user) = user else {
                return Ok(templates::admin_user_gone());
            };
            // R2/P1-1: admin-added balance repays balance_debt first;
            // report the actual resulting balance.
            let new_balance: i64 = sqlx::query_scalar(
                "UPDATE v2_user SET balance = balance + GREATEST($2 - balance_debt, 0), \
                 balance_debt = GREATEST(balance_debt - $2, 0), updated_at = NOW() \
                 WHERE id = $1 RETURNING balance",
            )
            .bind(uid)
            .bind(cents)
            .fetch_one(&svc.pool)
            .await?;
            svc.audit(
                Some(tg),
                "admin.balance",
                Some(uid),
                json!({"cents": cents}),
            )
            .await;
            if let Err(e) = svc
                .security_notice(
                    &user,
                    "管理员调整余额",
                    &format!("余额增加 {}", templates::fmt_money(cents)),
                )
                .await
            {
                tracing::warn!(error = %e, "admin action done but security notice failed");
            }
            Ok(templates::admin_done(
                user.id,
                &user.email,
                &format!(
                    "已加余额 {}，当前余额 {}",
                    templates::fmt_money(cents),
                    templates::fmt_money(new_balance)
                ),
            ))
        }
        "traffic" => {
            let (Some(uid), Some(bytes)) = (user_id, args.get("bytes").and_then(Value::as_i64))
            else {
                return Ok(templates::admin_confirm_invalid());
            };
            let user = store::find_user_by_id(&svc.pool, uid).await?;
            let Some(user) = user else {
                return Ok(templates::admin_user_gone());
            };
            sqlx::query(
                "UPDATE v2_user SET transfer_enable = CASE WHEN $2 > 0 AND transfer_enable > 4611686018427387903 - $2 THEN 4611686018427387903 ELSE transfer_enable + $2 END, updated_at = NOW() WHERE id = $1",
            )
            .bind(uid)
            .bind(bytes)
            .execute(&svc.pool)
            .await?;
            svc.audit(
                Some(tg),
                "admin.traffic",
                Some(uid),
                json!({"bytes": bytes}),
            )
            .await;
            if let Err(e) = svc
                .security_notice(
                    &user,
                    "管理员调整流量",
                    &format!("流量增加 {}", templates::fmt_gb(bytes)),
                )
                .await
            {
                tracing::warn!(error = %e, "admin action done but security notice failed");
            }
            Ok(templates::admin_done(
                user.id,
                &user.email,
                &format!(
                    "已加流量 {}，当前套餐流量 {}",
                    templates::fmt_gb(bytes),
                    templates::fmt_gb(user.transfer_enable.saturating_add(bytes))
                ),
            ))
        }
        "reset" => {
            let Some(uid) = user_id else {
                return Ok(templates::admin_confirm_invalid());
            };
            let user = store::find_user_by_id(&svc.pool, uid).await?;
            let Some(user) = user else {
                return Ok(templates::admin_user_gone());
            };
            let mut tx = svc.pool.begin().await?;
            let updated =
                sqlx::query("UPDATE v2_user SET token = $2, updated_at = NOW() WHERE id = $1")
                    .bind(uid)
                    .bind(random_hex_32())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
            if updated == 0 {
                tx.rollback().await?;
                return Ok(templates::admin_user_gone());
            }
            // Publish the new token and clear old risk state together. The
            // user-row lock also serializes this with first-pull burn arming.
            sqlx::query("DELETE FROM v2_subscription_risk_burns WHERE user_id = $1")
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM v2_subscribe_abuse WHERE user_id = $1")
                .bind(uid)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            svc.audit(Some(tg), "admin.reset_token", Some(uid), json!({}))
                .await;
            if let Err(e) = svc
                .security_notice(
                    &user,
                    "管理员重置订阅",
                    "订阅 token 已重置，旧订阅链接立即失效",
                )
                .await
            {
                tracing::warn!(error = %e, "admin action done but security notice failed");
            }
            Ok(templates::admin_done(
                user.id,
                &user.email,
                "订阅 token 已重置，节点 UUID 不变，旧订阅链接立即失效",
            ))
        }
        "ban" | "unban" => {
            let Some(uid) = user_id else {
                return Ok(templates::admin_confirm_invalid());
            };
            let user = store::find_user_by_id(&svc.pool, uid).await?;
            let Some(user) = user else {
                return Ok(templates::admin_user_gone());
            };
            let ban = action == "ban";
            // R7/E-M24: re-check at execute time — target may have
            // become admin (or be the actor) since the confirm card.
            if ban && (user.is_admin || user.id == admin.id) {
                return Ok(templates::admin_cannot_ban_admin());
            }
            sqlx::query("UPDATE v2_user SET banned = $2, updated_at = NOW() WHERE id = $1")
                .bind(uid)
                .bind(ban)
                .execute(&svc.pool)
                .await?;
            if ban {
                // Revoke all login sessions (original: ban also revokes sessions).
                sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1 AND tokenable_type = 'App\\Models\\User'")
                    .bind(uid)
                    .execute(&svc.pool)
                    .await?;
            }
            svc.audit(
                Some(tg),
                if ban { "admin.ban" } else { "admin.unban" },
                Some(uid),
                json!({}),
            )
            .await;
            if let Err(e) = svc
                .security_notice(
                    &user,
                    if ban {
                        "账号被封禁"
                    } else {
                        "账号已解封"
                    },
                    if ban {
                        "账号已被管理员封禁"
                    } else {
                        "账号已被管理员解封"
                    },
                )
                .await
            {
                tracing::warn!(error = %e, "admin action done but security notice failed");
            }
            Ok(templates::admin_done(
                user.id,
                &user.email,
                if ban {
                    "账号已封禁，登录会话已撤销"
                } else {
                    "账号已解封"
                },
            ))
        }
        "testmail" => notifications::execute_testmail(svc, admin).await,
        "broadcast" => marketing::execute_broadcast(svc, admin, args).await,
        "export" => marketing::execute_export(svc, admin, args).await,
        "restore" => marketing::execute_restore(svc, admin, args).await,
        "commission_approve" => marketing::execute_commission_approve(svc, admin, args).await,
        _ => Ok(templates::admin_confirm_invalid()),
    }
}

// ---------------------------------------------------------------------------
// callbacks (ts:a:*)
// ---------------------------------------------------------------------------

pub async fn handle_admin_callback(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    callback_query_id: &str,
    data: &str,
) -> AppResult<()> {
    let rest = data.strip_prefix("ts:a:").unwrap_or(data);
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.first().copied() {
        Some("menu") => {
            send_menu(svc, chat_id, admin).await?;
        }
        Some("lock") => {
            let tg = admin.telegram_id.unwrap_or(chat_id);
            svc.revoke_unlock(tg).await?;
            svc.answer_callback(callback_query_id, "已锁定").await?;
            svc.reply(chat_id, &templates::admin_locked_now()).await?;
        }
        Some("cancel") => {
            let nonce = parts.get(1).copied().unwrap_or("");
            let tg = admin.telegram_id.unwrap_or(chat_id);
            svc.cancel_confirm(nonce, tg).await?;
            svc.answer_callback(callback_query_id, "已取消").await?;
            svc.reply(chat_id, &templates::confirm_cancelled()).await?;
        }
        Some("help") => {
            let topic = parts.get(1).copied().unwrap_or("");
            let text = match topic {
                "user" => templates::admin_help_user(),
                "order" => templates::admin_help_order(),
                "marketing" => templates::admin_help_marketing(),
                "actions" => templates::admin_help_actions(),
                _ => templates::admin_unknown_command(topic),
            };
            svc.answer_callback(callback_query_id, "").await?;
            svc.reply(chat_id, &text).await?;
        }
        Some("user") => {
            if let Some(uid) = parts.get(1).and_then(|s| s.parse::<i64>().ok())
                && let Some(user) = store::find_user_by_id(&svc.pool, uid).await?
            {
                send_user_detail(svc, chat_id, &user).await?;
            }
        }
        Some("guide") => {
            // Button on the user detail: show the command syntax for
            // balance/traffic (amounts come from the command line).
            let kind = parts.get(1).copied().unwrap_or("");
            let uid = parts.get(2).copied().unwrap_or("");
            let text = match kind {
                "balance" => format!("补余额：/admin balance {uid} 金额（元）"),
                "traffic" => format!("补流量：/admin traffic {uid} 流量（GB）"),
                _ => templates::admin_unknown_command(kind),
            };
            svc.answer_callback(callback_query_id, "").await?;
            svc.reply(chat_id, &text).await?;
        }
        Some("prep") => {
            // Button on the user detail: jump straight to the confirm
            // card for reset/ban/unban (unlock is still required).
            let kind = parts.get(1).copied().unwrap_or("");
            let uid = parts.get(2).and_then(|s| s.parse::<i64>().ok());
            let Some(uid) = uid else {
                return Ok(());
            };
            let Some(user) = store::find_user_by_id(&svc.pool, uid).await? else {
                svc.reply(chat_id, &templates::admin_user_gone()).await?;
                return Ok(());
            };
            match kind {
                "reset" | "ban" | "unban" => {
                    if kind == "ban" && (user.is_admin || user.id == admin.id) {
                        svc.reply(chat_id, &templates::admin_cannot_ban_admin())
                            .await?;
                        return Ok(());
                    }
                    if !require_unlock(svc, chat_id, admin).await? {
                        return Ok(());
                    }
                    let op_desc = match kind {
                        "reset" => "重置订阅 token（节点 UUID 不变）",
                        "ban" => "封禁用户",
                        _ => "解封用户",
                    };
                    ask_confirm(
                        svc,
                        chat_id,
                        admin,
                        kind,
                        json!({"user_id": uid}),
                        op_desc,
                        Some(&user),
                    )
                    .await?;
                }
                "testmail" if require_unlock(svc, chat_id, admin).await? => {
                    ask_confirm(
                        svc,
                        chat_id,
                        admin,
                        "testmail",
                        json!({}),
                        "发送测试邮件到你的绑定邮箱",
                        None,
                    )
                    .await?;
                }
                _ => {}
            }
        }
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
                    let msg = execute_confirmed(svc, chat_id, admin, &action, &args).await?;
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
        Some("report") => {
            reports::handle_report_command(svc, chat_id, admin, &["report".to_string()]).await?;
        }
        Some("tickets") => {
            cmd_tickets(svc, chat_id).await?;
        }
        Some("ticket") => {
            if let Some(id) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
                send_ticket_detail(svc, chat_id, id).await?;
            }
        }
        Some("ticketreply") => {
            if let Some(id) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
                store::kv_set_expiring(
                    &svc.pool,
                    &format!(
                        "pending_ticket_reply:{}",
                        admin.telegram_id.unwrap_or(chat_id)
                    ),
                    json!({"ticket_id": id}),
                    600,
                )
                .await?;
                svc.answer_callback(callback_query_id, "请直接发送回复内容")
                    .await?;
                svc.reply(chat_id, &templates::admin_ticket_reply_prompt(id))
                    .await?;
            }
        }
        Some("usertickets") => {
            if let Some(uid) = parts.get(1).and_then(|s| s.parse::<i64>().ok()) {
                let tickets = store::list_user_tickets(&svc.pool, uid, 8).await?;
                let rows: Vec<(i64, String, String)> = tickets
                    .iter()
                    .map(|t| {
                        (
                            t.id,
                            if t.status == 1 {
                                "已关闭".to_string()
                            } else {
                                "处理中".to_string()
                            },
                            t.subject.clone(),
                        )
                    })
                    .collect();
                let text = templates::admin_user_tickets(&rows);
                svc.reply(chat_id, &text).await?;
            }
        }
        Some("act") => {
            // Legacy button-initiated high-risk action on a user id.
            let kind = parts.get(1).copied().unwrap_or("");
            let uid = parts.get(2).and_then(|s| s.parse::<i64>().ok());
            let Some(uid) = uid else {
                return Ok(());
            };
            let Some(user) = store::find_user_by_id(&svc.pool, uid).await? else {
                svc.reply(chat_id, &templates::admin_user_gone()).await?;
                return Ok(());
            };
            match kind {
                "reset" | "ban" | "unban" => {
                    if kind == "ban" && (user.is_admin || user.id == admin.id) {
                        svc.reply(chat_id, &templates::admin_cannot_ban_admin())
                            .await?;
                        return Ok(());
                    }
                    if !require_unlock(svc, chat_id, admin).await? {
                        return Ok(());
                    }
                    let op_desc = match kind {
                        "reset" => "重置订阅 token（节点 UUID 不变）",
                        "ban" => "封禁用户",
                        _ => "解封用户",
                    };
                    ask_confirm(
                        svc,
                        chat_id,
                        admin,
                        kind,
                        json!({"user_id": uid}),
                        op_desc,
                        Some(&user),
                    )
                    .await?;
                }
                _ => {}
            }
        }
        Some("broadcaststatus") => {
            marketing::handle_marketing_command(
                svc,
                chat_id,
                admin,
                &["broadcaststatus".to_string()],
            )
            .await?;
        }
        Some("export") => {
            svc.reply(chat_id, &templates::admin_export_hint()).await?;
        }
        Some("backup") => {
            marketing::handle_marketing_command(svc, chat_id, admin, &["backup".to_string()])
                .await?;
        }
        _ => {
            svc.answer_callback(callback_query_id, "未知操作").await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_amounts() {
        assert_eq!(parse_yuan("10.5"), Some(1050));
        assert_eq!(parse_yuan("0"), None);
        assert_eq!(parse_yuan("10000.01"), None);
        assert_eq!(parse_yuan("abc"), None);
        assert_eq!(parse_gb("1.5"), Some(1_610_612_736));
        assert_eq!(parse_gb("0"), None);
        assert_eq!(parse_gb("10001"), None);
    }

    #[test]
    fn resolve_ref_shape() {
        // Pure shape checks (DB resolution is covered by integration tests).
        assert!("tg:123".strip_prefix("tg:").is_some());
        assert!("user@example.com".contains('@'));
    }
}
