//! Business reports (`/admin report ...` and friends).
//!
//! Original `Features/Reports.php` (652 lines). Historic periods
//! prefer the archived text in the suite `report` table and fall back
//! to recomputing from orders/users by `paid_at`/`created_at`.
//! Revenue = sum `total_amount`; average order value = revenue / paid
//! orders; type breakdown = new/renewal/upgrade.
//!
//! The archived text is stored as the rendered message (the original
//! stored the same), so a historic report shows exactly what was sent
//! that day.

use chrono::NaiveDate;

use crate::error::AppResult;
use crate::models::User;
use crate::services::telegram_suite::service::{
    TelegramSuiteService, cst_now, date_range_unix, parse_date_arg, parse_month_arg,
    parse_week_arg, period_key, period_range,
};
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates;

pub async fn handle_report_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    args: &[String],
) -> AppResult<()> {
    let _ = admin;
    if args.is_empty() {
        let (text, keyboard) = templates::report_menu();
        svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
        return Ok(());
    }
    match args[0].as_str() {
        "report" => {
            let arg = args.get(1).map(String::as_str);
            match arg {
                None => {
                    let (text, keyboard) = templates::report_menu();
                    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
                }
                Some("day") => {
                    let text = build_report_text(svc, "day", cst_now().date_naive()).await?;
                    svc.reply(chat_id, &text).await?;
                }
                Some("week") => {
                    let text = build_report_text(svc, "week", cst_now().date_naive()).await?;
                    svc.reply(chat_id, &text).await?;
                }
                Some("month") => {
                    let text = build_report_text(svc, "month", cst_now().date_naive()).await?;
                    svc.reply(chat_id, &text).await?;
                }
                Some(other) => {
                    if let Some(date) = parse_date_arg(other) {
                        let text = build_report_text(svc, "day", date).await?;
                        svc.reply(chat_id, &text).await?;
                    } else if let Some(date) = parse_month_arg(other) {
                        let text = build_report_text(svc, "month", date).await?;
                        svc.reply(chat_id, &text).await?;
                    } else if let Some((start, _)) = parse_week_arg(other) {
                        let text = build_report_text(svc, "week", start).await?;
                        svc.reply(chat_id, &text).await?;
                    } else {
                        svc.reply(
                            chat_id,
                            "用法：/admin report day|week|month|YYYY-MM-DD|YYYY-MM|YYYY-Www",
                        )
                        .await?;
                    }
                }
            }
        }
        "compare" => cmd_compare(svc, chat_id, args).await?,
        "conversion" => cmd_conversion(svc, chat_id, args).await?,
        "alerts" => cmd_alerts(svc, chat_id).await?,
        "failures" => cmd_failures(svc, chat_id).await?,
        "payment" => cmd_payment(svc, chat_id, args).await?,
        "delivery" => cmd_delivery(svc, chat_id, args).await?,
        "plans" => cmd_plans(svc, chat_id).await?,
        "coupons" => cmd_coupons(svc, chat_id, args).await?,
        _ => {
            svc.reply(chat_id, &templates::unknown_command()).await?;
        }
    }
    Ok(())
}

/// Builds a report for a period: archived text when present, else
/// recomputed from the current database state.
pub async fn build_report_text(
    svc: &TelegramSuiteService,
    period: &str,
    date: NaiveDate,
) -> AppResult<String> {
    let key = period_key(period, date);
    if let Some(archived) = store::report_get(&svc.pool, period, &key).await? {
        return Ok(archived.content);
    }
    let (start, end) = period_range(period, date);
    let (start_unix, end_unix) = date_range_unix(start, end);
    let summary = store::range_summary(&svc.pool, start_unix, end_unix).await?;
    let title = match period {
        "day" => format!("日报 · {}", start.format("%Y-%m-%d")),
        "week" => format!("周报 · {key}"),
        _ => format!("月报 · {key}"),
    };
    Ok(templates::report_summary(
        &title,
        &start.format("%Y-%m-%d").to_string(),
        &(end - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string(),
        summary.registrations,
        summary.invited,
        summary.orders,
        summary.paid,
        summary.revenue_cents,
        summary.new,
        summary.renewal,
        summary.upgrade,
        Some("实时重算"),
    ))
}

/// Archives (if not already archived) and sends a report to all bound
/// admins. Dedupe `report:<type>:<key>` prevents double sends.
pub async fn send_archived_report(
    svc: &TelegramSuiteService,
    period: &str,
    date: NaiveDate,
) -> AppResult<()> {
    let key = period_key(period, date);
    let text = build_report_text(svc, period, date).await?;
    store::report_insert_ignore(&svc.pool, period, &key, &text).await?;
    svc.notify_admins(&text, &format!("report:{period}:{key}"), None)
        .await?;
    Ok(())
}

async fn cmd_compare(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let dates: Vec<Option<NaiveDate>> = args[1..5.min(args.len())]
        .iter()
        .map(|a| parse_date_arg(a))
        .collect();
    if dates.len() < 4 || dates.iter().any(|d| d.is_none()) {
        svc.reply(chat_id, "用法：/admin compare 起1 止1 起2 止2（日期格式 YYYY-MM-DD，每段不超过 366 天，不可是未来日期）").await?;
        return Ok(());
    }
    let [s1, e1, s2, e2] = [
        dates[0].unwrap(),
        dates[1].unwrap(),
        dates[2].unwrap(),
        dates[3].unwrap(),
    ];
    let today = cst_now().date_naive();
    for (s, e) in [(s1, e1), (s2, e2)] {
        if e < s || (e - s).num_days() > 366 || e > today {
            svc.reply(
                chat_id,
                "日期范围无效：每段不超过 366 天，结束日期不可是未来日期，且结束不早于开始。",
            )
            .await?;
            return Ok(());
        }
    }
    let (s1u, e1u) = date_range_unix(s1, e1 + chrono::Duration::days(1));
    let (s2u, e2u) = date_range_unix(s2, e2 + chrono::Duration::days(1));
    let a = store::range_summary(&svc.pool, s1u, e1u).await?;
    let b = store::range_summary(&svc.pool, s2u, e2u).await?;
    let rows = vec![
        (
            "注册".to_string(),
            a.registrations.to_string(),
            b.registrations.to_string(),
            pct_change(a.registrations, b.registrations),
        ),
        (
            "付款订单".to_string(),
            a.paid.to_string(),
            b.paid.to_string(),
            pct_change(a.paid, b.paid),
        ),
        (
            "实收（元）".to_string(),
            templates::fmt_money(a.revenue_cents),
            templates::fmt_money(b.revenue_cents),
            pct_change(a.revenue_cents, b.revenue_cents),
        ),
        (
            "新订单".to_string(),
            a.orders.to_string(),
            b.orders.to_string(),
            pct_change(a.orders, b.orders),
        ),
    ];
    let text = templates::compare_text(
        (
            &s1.format("%Y-%m-%d").to_string(),
            &e1.format("%Y-%m-%d").to_string(),
        ),
        (
            &s2.format("%Y-%m-%d").to_string(),
            &e2.format("%Y-%m-%d").to_string(),
        ),
        &rows,
    );
    svc.reply(chat_id, &text).await?;
    Ok(())
}

fn pct_change(base: i64, other: i64) -> String {
    if base == 0 {
        return "基期为 0".to_string();
    }
    let pct = (other - base) as f64 / base as f64 * 100.0;
    format!("{pct:+.1}%")
}

async fn cmd_conversion(
    svc: &TelegramSuiteService,
    chat_id: i64,
    args: &[String],
) -> AppResult<()> {
    let days: i64 = args
        .get(1)
        .and_then(|s| s.parse().ok())
        .filter(|d| (1..=365).contains(d))
        .unwrap_or(30);
    let since_unix = store::now_unix() - days * 86400;
    let registered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_user WHERE created_at >= to_timestamp($1)",
    )
    .bind(since_unix)
    .fetch_one(&svc.pool)
    .await?;
    // First-paid users: registered in the window with a paid order.
    let converted: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT o.user_id)::bigint FROM v2_order o
         JOIN v2_user u ON u.id = o.user_id
         WHERE u.created_at >= to_timestamp($1) AND o.paid_at IS NOT NULL AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)",
    )
    .bind(since_unix)
    .fetch_one(&svc.pool)
    .await?;
    let rate = if registered > 0 {
        converted as f64 / registered as f64 * 100.0
    } else {
        0.0
    };
    let avg_hours: Option<f64> = sqlx::query_scalar(
        "SELECT AVG(EXTRACT(EPOCH FROM (o.paid_at - u.created_at)) / 3600)::float8
         FROM v2_order o JOIN v2_user u ON u.id = o.user_id
         WHERE u.created_at >= to_timestamp($1) AND o.paid_at IS NOT NULL AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
         AND o.paid_at = (SELECT MIN(o2.paid_at) FROM v2_order o2 WHERE o2.user_id = o.user_id AND o2.paid_at IS NOT NULL AND o2.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o2.id))",
    )
    .bind(since_unix)
    .fetch_one(&svc.pool)
    .await?;
    #[derive(sqlx::FromRow)]
    struct Sample {
        email: String,
        hours: Option<f64>,
        inviter_email: Option<String>,
    }
    let samples: Vec<Sample> = sqlx::query_as(
        "SELECT u.email, EXTRACT(EPOCH FROM (o.paid_at - u.created_at)) / 3600 AS hours,
                inv.email AS inviter_email
         FROM v2_order o JOIN v2_user u ON u.id = o.user_id
         LEFT JOIN v2_user inv ON inv.id = u.invite_user_id
         WHERE u.created_at >= to_timestamp($1) AND o.paid_at IS NOT NULL AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
         AND o.paid_at = (SELECT MIN(o2.paid_at) FROM v2_order o2 WHERE o2.user_id = o.user_id AND o2.paid_at IS NOT NULL AND o2.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o2.id))
         ORDER BY o.paid_at DESC LIMIT 5",
    )
    .bind(since_unix)
    .fetch_all(&svc.pool)
    .await?;
    let sample_rows: Vec<(String, f64, Option<String>)> = samples
        .into_iter()
        .map(|s| (s.email, s.hours.unwrap_or(0.0), s.inviter_email))
        .collect();
    let text =
        templates::conversion_text(days, registered, converted, rate, avg_hours, &sample_rows);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_alerts(svc: &TelegramSuiteService, chat_id: i64) -> AppResult<()> {
    let now = store::now_unix();
    let (total, ok, no_push, offline, bad_names) =
        store::node_status_counts(&svc.pool, now).await?;
    let device = store::device_over_limit_users(&svc.pool).await?;
    let failed_jobs = store::failed_jobs_recent(&svc.pool, now - 86400).await?;
    let delivery_failed = store::delivery_failed_recent(&svc.pool, now - 86400).await?;
    let schedule_heartbeat = heartbeat_text(&svc.pool, "heartbeat:schedule").await;
    let queue_heartbeat = heartbeat_text(&svc.pool, "heartbeat:queue").await;
    let mut samples: Vec<String> = bad_names;
    for (uid, email, online, limit) in device.iter().take(3) {
        let _ = uid;
        // Admin-only overview: full email, same as the anomaly alert.
        samples.push(format!(
            "设备超限：{email} 在线 {online} 台 / 限制 {limit} 台"
        ));
    }
    let (text, keyboard) = templates::alerts_overview(
        total,
        ok,
        no_push,
        offline,
        device.len() as i64,
        failed_jobs,
        delivery_failed,
        &schedule_heartbeat,
        &queue_heartbeat,
        &samples,
    );
    svc.send_interactive(chat_id, &text, Some(keyboard)).await?;
    Ok(())
}

async fn heartbeat_text(pool: &sqlx::PgPool, key: &str) -> String {
    match store::kv_get(pool, key).await.ok().flatten() {
        Some(raw) => match raw.parse::<i64>() {
            Ok(ts) => {
                let mins = (store::now_unix() - ts) / 60;
                format!("{mins} 分钟前")
            }
            Err(_) => "未记录".to_string(),
        },
        None => "未记录".to_string(),
    }
}

async fn cmd_failures(svc: &TelegramSuiteService, chat_id: i64) -> AppResult<()> {
    let now = store::now_unix();
    let mut count = 0i64;
    let mut rows: Vec<(i64, String, String, String)> = Vec::new();
    let mut history_available = true;
    if store::table_exists(&svc.pool, "v2_job_run_log").await? {
        let queried: AppResult<()> = async {
            count = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_job_run_log WHERE status = 'failed' AND started_at >= to_timestamp($1)",
            )
            .bind(now - 86400)
            .fetch_one(&svc.pool)
            .await?;
            #[derive(sqlx::FromRow)]
            struct FailRow {
                id: i64,
                queue: Option<String>,
                error: Option<String>,
                started_at: chrono::DateTime<chrono::Utc>,
            }
            let db_rows: Vec<FailRow> = sqlx::query_as(
                "SELECT id, queue, error, started_at FROM v2_job_run_log
                 WHERE status = 'failed' AND started_at >= to_timestamp($1)
                 ORDER BY id DESC LIMIT 10",
            )
            .bind(now - 86400)
            .fetch_all(&svc.pool)
            .await?;
            for r in db_rows {
                // Exception class only — never the payload or stack.
                let exception = r
                    .error
                    .as_deref()
                    .unwrap_or("未知错误")
                    .split([':', '\n'])
                    .next()
                    .unwrap_or("未知错误")
                    .chars()
                    .take(80)
                    .collect::<String>();
                rows.push((
                    r.id,
                    r.queue.unwrap_or_else(|| "default".to_string()),
                    exception,
                    templates::fmt_datetime(r.started_at.timestamp()),
                ));
            }
            Ok(())
        }
        .await;
        if queried.is_err() {
            // The logs feature owns this table's columns; a mismatch
            // must not break the command — say so instead of showing 0.
            history_available = false;
        }
    } else {
        history_available = false;
    }
    let mut text = templates::failures_text(count, &rows);
    if !history_available {
        text.push_str("\n作业历史表暂不可用（系统日志功能尚未部署），此处仅显示套件内记录。");
    }
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_payment(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let Some(trade_no) = args.get(1) else {
        svc.reply(chat_id, "用法：/admin payment 完整订单号")
            .await?;
        return Ok(());
    };
    let Some(order) = store::find_order_by_trade_no(&svc.pool, trade_no).await? else {
        svc.reply(chat_id, &templates::order_not_found()).await?;
        return Ok(());
    };
    let user = store::find_user_by_id(&svc.pool, order.user_id).await?;
    let user_email = user
        .as_ref()
        .map(|u| u.email.as_str())
        .unwrap_or("未知用户");
    let payment_name = match order.payment_id {
        Some(pid) => store::find_payment_name(&svc.pool, pid)
            .await?
            .unwrap_or_else(|| "未知".to_string()),
        None => "未知".to_string(),
    };
    let callback_no_masked = order
        .callback_no
        .as_deref()
        .map(|c| {
            // R7/E-M27: char-safe tail (byte slicing panicked on
            // multibyte callback numbers; panic=abort kills process).
            let tail: String = c
                .chars()
                .rev()
                .take(4)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if c.chars().count() > 4 {
                format!("******{tail}")
            } else {
                "******".to_string()
            }
        })
        .unwrap_or_else(|| "-".to_string());
    let inviter_email = match order.invite_user_id {
        Some(id) => store::find_user_by_id(&svc.pool, id)
            .await?
            .map(|u| u.email),
        None => None,
    };
    // Callback audit events for this order (event + time only, no raw payload).
    let mut audits: Vec<(String, String)> = Vec::new();
    if store::table_exists(&svc.pool, "v2_admin_audit_log").await? {
        #[derive(sqlx::FromRow)]
        struct AuditRow {
            action: String,
            created_at: chrono::DateTime<chrono::Utc>,
        }
        let db_rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT action, created_at FROM v2_admin_audit_log
             WHERE request_data LIKE $1 ESCAPE '\\' ORDER BY id DESC LIMIT 10",
        )
        .bind(format!(
            "%{}%",
            trade_no
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        ))
        .fetch_all(&svc.pool)
        .await?;
        for r in db_rows {
            audits.push((templates::fmt_datetime(r.created_at.timestamp()), r.action));
        }
    }
    let text = templates::payment_lookup(
        &order.trade_no,
        user_email,
        store::order_status_label(order.status),
        order.total_amount,
        &payment_name,
        order.paid_at.map(|d| d.timestamp()).unwrap_or(0),
        &callback_no_masked,
        inviter_email.as_deref(),
        &audits,
    );
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_delivery(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
    let rows = match args.get(1) {
        Some(key) => match store::delivery_by_key(&svc.pool, key).await? {
            Some(row) => vec![row],
            None => Vec::new(),
        },
        None => store::delivery_list(&svc.pool, None, None, 8, 0).await?.0,
    };
    let single = args.get(1).is_some();
    let view: Vec<templates::DeliveryStatusRow> = rows
        .iter()
        .map(|r| {
            (
                templates::fmt_datetime(r.updated_at),
                r.channel.clone(),
                r.kind.clone(),
                r.status.clone(),
                r.attempts,
                r.recipient.clone(),
                r.reason.clone(),
            )
        })
        .collect();
    let text = templates::delivery_status(&view, single);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_plans(svc: &TelegramSuiteService, chat_id: i64) -> AppResult<()> {
    #[derive(sqlx::FromRow)]
    struct PlanRow {
        name: String,
        active: i64,
        capacity_limit: Option<i64>,
    }
    let rows: Vec<PlanRow> = sqlx::query_as(
        "SELECT p.name, COUNT(u.id)::bigint AS active, p.capacity_limit
         FROM v2_plan p
         LEFT JOIN v2_user u ON u.plan_id = p.id AND u.banned = FALSE
             AND (u.expired_at IS NULL OR u.expired_at > NOW())
         GROUP BY p.id, p.name, p.capacity_limit
         ORDER BY active DESC LIMIT 10",
    )
    .fetch_all(&svc.pool)
    .await?;
    let view: Vec<(String, i64, i64, Option<i64>)> = rows
        .into_iter()
        .map(|r| (r.name, r.active, r.active, r.capacity_limit))
        .collect();
    let text = templates::plans_text(&view);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

async fn cmd_coupons(svc: &TelegramSuiteService, chat_id: i64, args: &[String]) -> AppResult<()> {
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
        discount: i64,
    }
    let rows: Vec<CouponRow> = sqlx::query_as(
        "SELECT c.code, c.name, COUNT(o.id)::bigint AS orders,
                COALESCE(SUM(o.total_amount), 0)::bigint AS revenue,
                COALESCE(SUM(o.discount_amount), 0)::bigint AS discount
         FROM v2_coupon c
         JOIN v2_order o ON o.coupon_id = c.id
         WHERE o.paid_at >= to_timestamp($1) AND o.status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)
         GROUP BY c.id, c.code, c.name
         ORDER BY orders DESC LIMIT 10",
    )
    .bind(since_unix)
    .fetch_all(&svc.pool)
    .await?;
    let view: Vec<(String, String, i64, i64, i64)> = rows
        .into_iter()
        .map(|r| (r.code, r.name, r.orders, r.revenue, r.discount))
        .collect();
    let text = templates::coupons_text(days, &view);
    svc.reply(chat_id, &text).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// callbacks (ts:r:*)
// ---------------------------------------------------------------------------

pub async fn handle_report_callback(
    svc: &TelegramSuiteService,
    chat_id: i64,
    admin: &User,
    callback_query_id: &str,
    data: &str,
) -> AppResult<()> {
    let rest = data.strip_prefix("ts:r:").unwrap_or(data);
    let parts: Vec<&str> = rest.split(':').collect();
    let args: Vec<String> = match parts.first().copied() {
        Some("menu") => vec!["report".to_string()],
        Some("day") => vec!["report".to_string(), "day".to_string()],
        Some("week") => vec!["report".to_string(), "week".to_string()],
        Some("month") => vec!["report".to_string(), "month".to_string()],
        Some("conversion") => vec!["conversion".to_string()],
        Some("alerts") => vec!["alerts".to_string()],
        Some("failures") => vec!["failures".to_string()],
        Some("delivery") => vec!["delivery".to_string()],
        Some("plans") => vec!["plans".to_string()],
        Some("coupons") => vec!["coupons".to_string()],
        _ => {
            svc.answer_callback(callback_query_id, "未知操作").await?;
            return Ok(());
        }
    };
    handle_report_command(svc, chat_id, admin, &args).await?;
    svc.answer_callback(callback_query_id, "").await?;
    Ok(())
}
