//! Event notifications + scheduled runners (original
//! `Features/Notifications.php`, 751 lines).
//!
//! Events: payment success/failed/verified, order opened, ticket
//! create/reply, password change, Telegram bind/unbind, admin user
//! updates, admin token/secret reset, admin balance/traffic/ban
//! changes. Notifications go to Telegram; security events can also go
//! by email (subject/HTML templates with `{{site}} {{event}} {{email}}
//! {{detail}} {{time}}`).
//!
//! Scheduled runners (original schedule, local times):
//! reminders daily 09:00, alerts every 5 min, reports daily 00:08.
//! All three run through the delivery outbox, so a transient Telegram
//! outage does not lose the notification — the drain job retries it.
//!
//! Differences from the original, by necessity:
//! * The original dispatched to a Laravel queue (`send_telegram` /
//!   `send_email`); the fork queues into the suite delivery outbox and
//!   drains it every minute.
//! * Failed-job alerts read the persistent `v2_job_run_log` table when
//!   it exists (added by the system-logs feature); before that lands
//!   the count is 0 and the overview says so.
//! * Alert dedupe is one per user/kind per hour (the original sent
//!   every 5-minute cycle); without it a stuck node would spam admins
//!   288 times a day.

use chrono::Datelike;
use serde_json::json;

use crate::error::AppResult;
use crate::models::{Order, User};
use crate::services::telegram_suite::delivery;
use crate::services::telegram_suite::reports;
use crate::services::telegram_suite::service::{
    TelegramSuiteService, cst_now, cst_today_string, date_range_unix,
};
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates;

// ---------------------------------------------------------------------------
// payment / order events
// ---------------------------------------------------------------------------

pub async fn notify_payment_succeeded(svc: &TelegramSuiteService, order: &Order) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.payment_notify {
        return Ok(());
    }
    let user = store::find_user_by_id(&svc.pool, order.user_id).await?;
    let Some(user) = user else {
        return Ok(());
    };
    let plan_name = store::find_plan_by_id(&svc.pool, order.plan_id)
        .await?
        .map(|p| p.name)
        .unwrap_or_else(|| "未知套餐".to_string());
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
    let text = templates::payment_notify(
        "成功收款",
        order.id,
        &order.trade_no,
        &user.email,
        store::order_type_label(order.order_type),
        &plan_name,
        order.total_amount,
        &payment_name,
        inviter_email.as_deref(),
    );
    svc.notify_admins(&text, &format!("payment:success:{}", order.id), None)
        .await?;
    Ok(())
}

pub async fn notify_payment_failed(
    svc: &TelegramSuiteService,
    order: &Order,
    reason: &str,
) -> AppResult<()> {
    // Original: payment failures are only audited, never messaged.
    svc.audit(
        None,
        "payment.failed",
        Some(order.user_id),
        json!({"order_id": order.id, "trade_no": order.trade_no, "reason": reason}),
    )
    .await;
    Ok(())
}

pub async fn notify_order_opened(svc: &TelegramSuiteService, order: &Order) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.order_notify {
        return Ok(());
    }
    let user = store::find_user_by_id(&svc.pool, order.user_id).await?;
    let Some(user) = user else {
        return Ok(());
    };
    let plan_name = store::find_plan_by_id(&svc.pool, order.plan_id)
        .await?
        .map(|p| p.name)
        .unwrap_or_else(|| "未知套餐".to_string());
    let text = templates::payment_notify(
        "订单已开通",
        order.id,
        &order.trade_no,
        &user.email,
        store::order_type_label(order.order_type),
        &plan_name,
        order.total_amount,
        "—",
        None,
    );
    svc.notify_admins(&text, &format!("order:opened:{}", order.id), None)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// security / admin-mutation events (all best-effort)
// ---------------------------------------------------------------------------

pub async fn notify_password_changed(svc: &TelegramSuiteService, user: &User) -> AppResult<()> {
    svc.security_notice(
        user,
        "密码已修改",
        "账号密码已修改；如非本人操作，请立即联系管理员。",
    )
    .await
}

pub async fn notify_telegram_bound(svc: &TelegramSuiteService, user: &User) -> AppResult<()> {
    svc.security_notice(
        user,
        "Telegram 已绑定",
        "账号已绑定 Telegram，可在机器人中使用自助服务。",
    )
    .await
}

pub async fn notify_telegram_unbound(
    svc: &TelegramSuiteService,
    user: &User,
    old_telegram_id: i64,
) -> AppResult<()> {
    // The old TG id is notified too (original behaviour).
    let text = templates::security_notice(&user.email, "Telegram 已解绑", "账号已解绑 Telegram。");
    let _ = delivery::queue_telegram_text(
        &svc.pool,
        old_telegram_id,
        &text,
        &format!("security:{}:{}:unbind:old", user.id, cst_today_string()),
        None,
    )
    .await;
    svc.security_notice(
        user,
        "Telegram 已解绑",
        "账号已解绑 Telegram；如非本人操作，请立即联系管理员。",
    )
    .await
}

pub async fn notify_admin_user_updated(
    svc: &TelegramSuiteService,
    old: &User,
    new: &User,
    changes: &[&str],
) -> AppResult<()> {
    if changes.is_empty() {
        return Ok(());
    }
    let detail = format!("管理员修改了账号信息：{}", changes.join("、"));
    svc.security_notice(new, "账号信息变更", &detail).await?;
    // Old email / old TG id get their own notice (original behaviour).
    if changes.contains(&"email") {
        let _ = delivery::queue_email(
            &svc.pool,
            &old.email,
            "账号安全提醒：邮箱已变更",
            "账号邮箱已被管理员修改；如非本人操作，请立即联系管理员。",
            &format!(
                "security:{}:{}:email-change:mail",
                old.id,
                cst_today_string()
            ),
        )
        .await;
    }
    if changes.contains(&"telegram_id")
        && let Some(old_tg) = old.telegram_id
    {
        let text =
            templates::security_notice(&old.email, "Telegram 已解绑", "账号已解绑原 Telegram。");
        let _ = delivery::queue_telegram_text(
            &svc.pool,
            old_tg,
            &text,
            &format!("security:{}:{}:tg-change:old", old.id, cst_today_string()),
            None,
        )
        .await;
    }
    Ok(())
}

pub async fn notify_token_reset(svc: &TelegramSuiteService, user: &User) -> AppResult<()> {
    svc.security_notice(
        user,
        "订阅已重置",
        "订阅 token 已重置，旧订阅链接立即失效。",
    )
    .await
}

pub async fn notify_secret_reset(svc: &TelegramSuiteService, user: &User) -> AppResult<()> {
    svc.security_notice(
        user,
        "安全信息已重置",
        "订阅 token 与节点 UUID 已重置，旧订阅链接立即失效。",
    )
    .await
}

pub async fn notify_balance_added(
    svc: &TelegramSuiteService,
    user: &User,
    cents: i64,
) -> AppResult<()> {
    svc.security_notice(
        user,
        "管理员调整余额",
        &format!("余额增加 {}", templates::fmt_money(cents)),
    )
    .await
}

pub async fn notify_traffic_added(
    svc: &TelegramSuiteService,
    user: &User,
    bytes: i64,
) -> AppResult<()> {
    svc.security_notice(
        user,
        "管理员调整流量",
        &format!("流量增加 {}", templates::fmt_gb(bytes)),
    )
    .await
}

pub async fn notify_ban_changed(
    svc: &TelegramSuiteService,
    user: &User,
    banned: bool,
) -> AppResult<()> {
    if banned {
        svc.security_notice(user, "账号被封禁", "账号已被管理员封禁。")
            .await
    } else {
        svc.security_notice(user, "账号已解封", "账号已被管理员解封。")
            .await
    }
}

// ---------------------------------------------------------------------------
// testmail (admin confirm flow)
// ---------------------------------------------------------------------------

pub async fn execute_testmail(svc: &TelegramSuiteService, admin: &User) -> AppResult<String> {
    let cfg = svc.config().await;
    let subject = cfg
        .security_mail_subject
        .replace("{{site}}", &svc.site_name().await)
        .replace("{{event}}", "测试邮件")
        .replace("{{email}}", &admin.email)
        .replace("{{detail}}", "这是一封 Telegram 增强套件发送的测试邮件。")
        .replace("{{time}}", &templates::fmt_datetime(store::now_unix()))
        .replace('\n', " ");
    let html = cfg
        .security_mail_html
        .replace("{{site}}", &svc.site_name().await)
        .replace("{{event}}", "测试邮件")
        .replace("{{email}}", &admin.email)
        .replace("{{detail}}", "这是一封 Telegram 增强套件发送的测试邮件。")
        .replace("{{time}}", &templates::fmt_datetime(store::now_unix()));
    let key = format!("testmail:{}:{}", admin.id, cst_now().format("%Y-%m-%d"));
    delivery::queue_email(&svc.pool, &admin.email, &subject, &html, &key).await?;
    svc.audit(
        Some(admin.telegram_id.unwrap_or(0)),
        "admin.testmail",
        None,
        json!({}),
    )
    .await;
    Ok(templates::testmail_queued(&admin.email, &key))
}

// ---------------------------------------------------------------------------
// scheduled runners
// ---------------------------------------------------------------------------

/// Daily 09:00 (CST) reminders: expiry 7/3/1 days, traffic 80%/95%.
/// Per-user prefs decide; dedupe keys include the expiry date / cycle /
/// threshold so a user is reminded once per cycle.
pub async fn run_reminders(svc: &TelegramSuiteService) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.reminder_enabled {
        return Ok(());
    }
    let now = store::now_unix();
    let today = cst_now().format("%Y-%m-%d").to_string();

    // Expiry reminders.
    let expiring = store::users_expiring_between(&svc.pool, now, now + 7 * 86400).await?;
    for user in expiring {
        let Some(expired_at) = user.expired_at else {
            continue;
        };
        let days_left = ((expired_at.timestamp() - now) as f64 / 86400.0).ceil() as i64;
        if ![1, 3, 7].contains(&days_left) {
            continue;
        }
        let prefs = store::prefs_get(&svc.pool, user.id).await?;
        if !prefs.expire_enabled {
            continue;
        }
        let Some(tg) = user.telegram_id else {
            continue;
        };
        let text = templates::reminder_expire(days_left, expired_at.timestamp());
        let key = format!(
            "reminder:expire:{}:{}",
            user.id,
            expired_at.format("%Y-%m-%d")
        );
        delivery::queue_telegram_text(&svc.pool, tg, &text, &key, None).await?;
        if cfg.reminder_email {
            delivery::queue_email(
                &svc.pool,
                &user.email,
                "订阅即将到期",
                &text,
                &format!("{key}:mail"),
            )
            .await?;
        }
    }

    // Traffic reminders (80% then 95%).
    for threshold in [80.0, 95.0] {
        let users = store::users_over_traffic_threshold(&svc.pool, threshold).await?;
        for user in users {
            let prefs = store::prefs_get(&svc.pool, user.id).await?;
            if !prefs.traffic_enabled {
                continue;
            }
            let Some(tg) = user.telegram_id else {
                continue;
            };
            let pct = (user.u + user.d) as f64 / user.transfer_enable as f64 * 100.0;
            let remaining =
                templates::fmt_gb(user.transfer_enable.saturating_sub(user.u + user.d).max(0));
            let text = templates::reminder_traffic(pct, threshold as i64, &remaining);
            let key = format!("reminder:traffic:{}:{}:{today}", user.id, threshold as i64);
            delivery::queue_telegram_text(&svc.pool, tg, &text, &key, None).await?;
            if cfg.reminder_email {
                delivery::queue_email(
                    &svc.pool,
                    &user.email,
                    "流量使用提醒",
                    &text,
                    &format!("{key}:mail"),
                )
                .await?;
            }
        }
    }
    Ok(())
}

/// Renders the node-anomaly block of the alerts message: one
/// header line with the counts, then one line per bad node
/// (offline / no-push). Every bad node is listed — the counts and
/// the names always agree — because the old `、`-joined single
/// line showed only 5 names for 28 offline nodes and squeezed
/// them unreadably.
fn node_alert_lines(
    total: i64,
    ok: i64,
    no_push: i64,
    offline: i64,
    bad_names: &[String],
) -> Vec<String> {
    let mut lines = vec![format!(
        "节点异常：正常 {ok}/{total}；离线 {offline}；无推送 {no_push}"
    )];
    lines.extend(bad_names.iter().cloned());
    lines
}

/// Every-5-min anomaly alerts (dedupe: one per user/kind per hour).
pub async fn run_alerts(svc: &TelegramSuiteService) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.alert_enabled {
        return Ok(());
    }
    let now = store::now_unix();
    let hour = cst_now().format("%Y-%m-%d-%H").to_string();
    let mut lines: Vec<String> = Vec::new();

    // Device over-limit.
    let over = store::device_over_limit_users(&svc.pool).await?;
    for (uid, email, online, limit) in &over {
        let key = format!("alert:device:{uid}:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            // Admin-only alert: full email so the admin can identify
            // the user (masked `1***@q***` was unactionable).
            lines.push(format!(
                "设备超限：{email} 在线 {online} 台 / 限制 {limit} 台"
            ));
        }
    }

    // Nodes offline / no push.
    let (total, ok, no_push, offline, bad_names) =
        store::node_status_counts(&svc.pool, now).await?;
    if offline > 0 || no_push > 0 {
        let key = format!("alert:nodes:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            lines.extend(node_alert_lines(total, ok, no_push, offline, &bad_names));
        }
    }

    // Failed jobs (last 5 min).
    let failed_jobs = store::failed_jobs_recent(&svc.pool, now - 300).await?;
    if failed_jobs > 0 {
        let key = format!("alert:jobs:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            lines.push(format!("失败任务：最近 5 分钟 {failed_jobs} 个"));
        }
    }

    // Risk-control denies (last 5 min).
    let denies = store::risk_denies_recent(&svc.pool, now - 300).await?;
    if denies > 0 {
        let key = format!("alert:risk:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            lines.push(format!("订阅风控拒绝：最近 5 分钟 {denies} 次"));
        }
    }

    // Traffic spike (single-day >= threshold; 0 disables).
    if cfg.alert_traffic_gb > 0.0 {
        let today = cst_now().date_naive();
        let (start_unix, end_unix) = date_range_unix(today, today + chrono::Duration::days(1));
        let threshold = (cfg.alert_traffic_gb * 1024.0 * 1024.0 * 1024.0) as i64;
        let spike = store::traffic_spike_users(&svc.pool, start_unix, end_unix, threshold).await?;
        for (uid, bytes) in &spike {
            let key = format!("alert:spike:{uid}:{hour}");
            if store::kv_get(&svc.pool, &key).await?.is_none() {
                store::kv_set(&svc.pool, &key, "1").await?;
                let name = store::find_user_by_id(&svc.pool, *uid)
                    .await?
                    .map(|u| u.email)
                    .unwrap_or_else(|| format!("用户 #{uid}"));
                lines.push(format!(
                    "单日流量异常：{name} 今日已用 {} GB（阈值 {} GB）",
                    templates::fmt_gb(*bytes),
                    cfg.alert_traffic_gb
                ));
            }
        }
    }

    // Payment callback failures (last 5 min, from the delivery outbox).
    let delivery_failed = store::delivery_failed_recent(&svc.pool, now - 300).await?;
    if delivery_failed > 0 {
        let key = format!("alert:delivery:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            lines.push(format!("通知投递失败：最近 5 分钟 {delivery_failed} 条"));
        }
    }

    // Queue backlog (queued/sending > 15 min).
    let backlog = store::delivery_backlog_old(&svc.pool, 15 * 60).await?;
    if backlog > 0 {
        let key = format!("alert:backlog:{hour}");
        if store::kv_get(&svc.pool, &key).await?.is_none() {
            store::kv_set(&svc.pool, &key, "1").await?;
            lines.push(format!("投递积压：{backlog} 条通知等待超过 15 分钟"));
        }
    }

    if !lines.is_empty() {
        let text = templates::alert_message("异常告警", &lines, "排查：/admin alerts");
        svc.notify_admins(&text, &format!("alert:batch:{hour}"), None)
            .await?;
    }
    Ok(())
}

/// Daily 00:08 (CST) business reports: yesterday's day report, last
/// week's on Monday, last month's on the 1st. Archived in the report
/// table and sent to bound admins (dedupe `report:<type>:<key>`).
pub async fn run_reports(svc: &TelegramSuiteService) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.report_enabled {
        return Ok(());
    }
    let today = cst_now().date_naive();
    let yesterday = today - chrono::Duration::days(1);
    reports::send_archived_report(svc, "day", yesterday).await?;
    if today.weekday() == chrono::Weekday::Mon {
        let last_week_monday = today - chrono::Duration::days(7);
        reports::send_archived_report(svc, "week", last_week_monday).await?;
    }
    if today.day() == 1 {
        let last_month = if today.month() == 1 {
            chrono::NaiveDate::from_ymd_opt(today.year() - 1, 12, 1).unwrap_or(today)
        } else {
            chrono::NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1).unwrap_or(today)
        };
        reports::send_archived_report(svc, "month", last_month).await?;
    }
    Ok(())
}

/// The every-minute delivery drain: outbox + group cleanup. Outbox
/// messages are proactive pushes and exempt from chat auto-cleanup.
pub async fn run_delivery(svc: &TelegramSuiteService) -> AppResult<(i64, i64, i64)> {
    let mail = svc.mail.as_deref();
    let site_name = svc.site_name().await;
    let result = delivery::drain_batch(
        &svc.pool,
        &svc.bot,
        mail,
        &site_name,
        delivery::DELIVERY_BATCH,
    )
    .await?;
    let _ = crate::services::telegram_suite::engagement::drain_group_cleanup(svc).await;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::node_alert_lines;

    #[test]
    fn node_alert_lines_lists_every_bad_node_one_per_line() {
        // 28 offline + 2 no-push: the old code capped the list at 5
        // names and squeezed them into one `、`-joined line.
        let bad_names: Vec<String> = (1..=28)
            .map(|i| format!("节点{i:02}（离线）"))
            .chain([
                "测试节点A（无推送）".to_string(),
                "测试节点B（无推送）".to_string(),
            ])
            .collect();
        let lines = node_alert_lines(30, 0, 2, 28, &bad_names);
        assert_eq!(lines.len(), 1 + bad_names.len());
        assert_eq!(lines[0], "节点异常：正常 0/30；离线 28；无推送 2");
        for (line, name) in lines[1..].iter().zip(bad_names.iter()) {
            assert_eq!(line, name, "each bad node gets its own line");
        }
        assert!(
            !lines[1..].iter().any(|l| l.contains('、')),
            "names must not be squeezed onto one line with 、"
        );
    }
}
