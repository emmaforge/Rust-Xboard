//! Centralised Telegram message templates (beautified).
//!
//! The original plugin built its messages by concatenating plain-text
//! lines at each call site (`"经营报表与排查\n/admin report day|..."`).
//! Every message in this suite is built here instead, under one visual
//! system, so the wording and the decision logic never drift apart:
//!
//! * **Layout** — every message is `header + divider + grouped body +
//!   optional footer`. One message says one thing.
//! * **Format** — all messages use Telegram HTML (`parse_mode=HTML`).
//!   Titles and labels are `<b>`, numbers / order numbers / IDs / links
//!   are `<code>` (monospace, easy to copy and align). Ranked tables and
//!   period comparisons use a `<pre>` block with padded labels so the
//!   columns line up.
//! * **Emoji** — one fixed emoji per meaning (see [`EMOJI`]); never
//!   stacked, never varied for the same meaning.
//! * **Alignment** — label/value pairs are always `标签： 值` (full-width
//!   colon + one space); units are fixed (`GB` for usage, `MB` for
//!   traffic rewards, `元`, `天`); dates are
//!   always `YYYY-MM-DD HH:mm`.
//! * **Safety** — every user-supplied value goes through [`esc`] before
//!   it touches a template, so a crafted email / subject / remark cannot
//!   break the markup or inject tags.
//! * **Status** — success / failure / pending / expired always carry an
//!   explicit word plus the key numbers and time; error messages say
//!   what happened AND what to do next, never just "失败".
//!
//! Beautification changes presentation only: no decision logic, rule or
//! default was changed for it. Callback data prefixes (`ts:a:`,
//! `ts:r:`, `ts:m:`, `ts:self:`, `eng:`) and the reply markers
//! (`TS-TICKET#id`, `TS-YOUR-TICKET#id`) are kept byte-compatible with
//! the dispatchers, because the webhook routing depends on them.

// Template code composes messages by nesting `format!` calls (header +
// body + rows); inlining every inner format string into the outer one
// would hurt readability for no runtime gain, so the lint is allowed
// for this module. Decision logic never lives here.
#![allow(clippy::format_in_format_args)]
#![allow(clippy::to_string_in_format_args)]

use serde_json::{Value, json};

use super::service::CST;
use crate::security::frontend_page_url;

/// Fixed emoji per meaning. Do not add ad-hoc emoji at call sites.
pub mod emoji {
    pub const MENU: &str = "📋";
    pub const OK: &str = "✅";
    pub const DENY: &str = "❌";
    pub const WARN: &str = "⚠️";
    pub const BELL: &str = "🔔";
    pub const MONEY: &str = "💰";
    pub const ORDER: &str = "📦";
    pub const STATS: &str = "📊";
    pub const GIFT: &str = "🎁";
    pub const RANK: &str = "🏅";
    pub const LOTTERY: &str = "🎟️";
    pub const TICKET: &str = "📮";
    pub const LOCK: &str = "🔐";
    pub const BROADCAST: &str = "📣";
    pub const USER: &str = "👤";
    pub const NODE: &str = "📡";
    pub const INVITE: &str = "🤝";
    pub const LINK: &str = "🔗";
    pub const CLOCK: &str = "⏰";
    pub const USAGE: &str = "📉";
    pub const PENDING: &str = "⏳";
    pub const DETAIL: &str = "📝";
    pub const FIRE: &str = "🔥";
    pub const CHART: &str = "📈";
    pub const SEARCH: &str = "🔍";
    pub const MAIL: &str = "✉️";
    pub const EXPORT: &str = "📤";
    pub const BACKUP: &str = "💾";
    pub const GEAR: &str = "⚙️";
}

/// Thin divider used under every header.
pub const DIVIDER: &str = "────────────────";

/// HTML-escape user-supplied content. Telegram HTML supports only
/// `<b> <i> <u> <s> <a> <code> <pre>`; anything else must be escaped
/// or the whole message is rejected by the Bot API.
/// One delivery-outbox row as rendered by `delivery_status`:
/// (time, channel, kind, status, attempts, recipient, reason).
pub type DeliveryStatusRow = (String, String, String, String, i64, String, Option<String>);

pub fn esc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// `<b>emoji Title</b>\n────` header block.
pub fn header(emoji: &str, title: &str) -> String {
    format!("<b>{} {}</b>\n{}", emoji, esc(title), DIVIDER)
}

/// `label： <code>value</code>` pair (value already escaped by caller
/// through [`code`] / [`text`]).
pub fn kv(label: &str, value: &str) -> String {
    format!("<b>{}</b>： {}", esc(label), value)
}

/// Monospace value (numbers, order numbers, IDs, links, tokens).
pub fn code(value: &str) -> String {
    format!("<code>{}</code>", esc(value))
}

/// Plain escaped text value (names, prose).
pub fn text(value: &str) -> String {
    // Round-9 E9-P1-1: defang forged reply markers in user content
    // (zero-width break) so a subject/body can never impersonate the
    // real TS-TICKET# / TS-YOUR-TICKET# routing marker.
    // Round-10 E10-P2-1: legacy heading patterns defanged too.
    esc(value)
        .replace("TS-TICKET#", "TS-\u{200b}TICKET#")
        .replace("TS-YOUR-TICKET#", "TS-\u{200b}YOUR-TICKET#")
        .replace("工单ID:", "工单\u{200b}ID:")
        .replace("工单ID：", "工单\u{200b}ID：")
        .replace("工单提醒", "工单\u{200b}提醒")
}

/// Bold inline value.
pub fn bold(value: &str) -> String {
    format!("<b>{}</b>", esc(value))
}

/// Formats bytes as GB with 2 decimals.
pub fn fmt_gb(bytes: i64) -> String {
    let gb = bytes.max(0) as f64 / 1_073_741_824.0;
    format!("{gb:.2}")
}

/// Formats bytes as MB with 2 decimals (traffic reward amounts).
pub fn fmt_mb(bytes: i64) -> String {
    let mb = bytes.max(0) as f64 / 1_048_576.0;
    format!("{mb:.2}")
}

/// Formats cents as yuan with 2 decimals.
pub use crate::payments::format_cents_fixed_2 as fmt_money;

/// Formats a unix timestamp as `YYYY-MM-DD HH:mm` (Asia/Shanghai, the panel's
/// local time — same `CST` the rest of the crate uses). `0` / negative renders
/// as `长期有效` for expiry fields.
pub fn fmt_datetime(ts: i64) -> String {
    use chrono::TimeZone;
    CST.timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub fn fmt_date(ts: i64) -> String {
    use chrono::TimeZone;
    CST.timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "-".to_string())
}

/// Expiry rendering: `0` means never expires.
pub fn fmt_expiry(ts: i64) -> String {
    if ts <= 0 {
        "长期有效".to_string()
    } else {
        fmt_datetime(ts)
    }
}

/// Aligned two-column table inside `<pre>`: labels are padded to the
/// same display width so values line up. Values are plain text (no
/// HTML inside `<pre>` except what Telegram allows — keep it literal).
pub fn pre_table(rows: &[(String, String)]) -> String {
    let width = rows
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::from("<pre>");
    for (k, v) in rows {
        let pad = width.saturating_sub(k.chars().count());
        // R7/E-M29: pre_table content is escaped (masked emails /
        // labels may contain < > &).
        out.push_str(&format!("{}{}: {}\n", esc(k), " ".repeat(pad), esc(v)));
    }
    out.push_str("</pre>");
    out
}

/// Inline keyboard builder: rows of (button text, callback_data).
/// Button labels are kept short and in the same voice as the body.
pub fn inline_keyboard<S1: Into<String>, S2: Into<String>>(rows: Vec<Vec<(S1, S2)>>) -> Value {
    let keyboard: Vec<Vec<Value>> = rows
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|(text, data)| json!({"text": text.into(), "callback_data": data.into()}))
                .collect()
        })
        .collect();
    json!({"inline_keyboard": keyboard})
}

/// Single URL button row.
pub fn url_keyboard(text: &str, url: &str) -> Value {
    json!({"inline_keyboard": [[{"text": text, "url": url}]]})
}

/// Mask an email for public leaderboards (`a***@g***`), exactly as the
/// original `rankName` did.
/// Raw (unescaped) masked email for contexts that escape later
/// (pre_table); `mask_email` is the HTML-ready form. Round-5 U7:
/// rank boards double-escaped `&lt;` via pre_table.
pub fn mask_email_raw(email: &str) -> String {
    let Some((local, domain)) = email.split_once('@') else {
        return "***".to_string();
    };
    if local.is_empty() || domain.is_empty() {
        return "***".to_string();
    }
    format!(
        "{}***@{}***",
        local.chars().next().unwrap_or('#'),
        domain.chars().next().unwrap_or('#')
    )
}

pub fn mask_email(email: &str) -> String {
    // R7/E-M29: malformed addresses are masked wholesale, never
    // echoed back into rank boards.
    let Some((local, domain)) = email.split_once('@') else {
        return "***".to_string();
    };
    if local.is_empty() || domain.is_empty() {
        return "***".to_string();
    }
    let first_local = local.chars().next().unwrap_or('#');
    let first_domain = domain.chars().next().unwrap_or('#');
    // First chars may be `<`/`&`: this string lands in HTML messages.
    format!(
        "{}***@{}***",
        esc(&first_local.to_string()),
        esc(&first_domain.to_string())
    )
}

// ---------------------------------------------------------------------------
// Shared one-liners
// ---------------------------------------------------------------------------

pub fn not_bound() -> String {
    format!(
        "{}\n{}",
        header(emoji::LINK, "未绑定账号"),
        "请先发送 <code>/bind 订阅链接</code> 绑定账号，再使用此功能。"
    )
}

pub fn private_only() -> String {
    format!(
        "{}\n{}",
        header(emoji::LOCK, "仅限私聊"),
        "请在与机器人的私聊中使用此功能。"
    )
}

pub fn no_permission() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "无管理权限"),
        "请先将管理员账号绑定到当前 Telegram。"
    )
}

pub fn feature_disabled(name: &str) -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "功能未开放"),
        format!("{}目前未开放，请联系管理员。", esc(name))
    )
}

pub fn generic_failure() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "处理失败"),
        "处理失败，请稍后重试；如果一直失败，请联系管理员并提供操作时间。"
    )
}

pub fn unknown_command() -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "未知命令"),
        "未知命令，发送 <code>/start</code> 查看可用功能。"
    )
}

// ---------------------------------------------------------------------------
// Self-service: user menus
// ---------------------------------------------------------------------------

/// `/start` for an unbound visitor.
pub fn start_unbound(app_url: &str) -> (String, Option<Value>) {
    let text = format!(
        "{}\n{}\n\n{}",
        header(emoji::MENU, "欢迎使用"),
        "注册后复制订阅链接并绑定，即可查看套餐、流量与工单。",
        "绑定后可用：每日签到、流量查询、节点状态、工单、邀请收益。"
    );
    let rows: Vec<Vec<(&str, String)>> = Vec::new();
    if !app_url.is_empty() {
        let _ = rows;
        let keyboard = json!({"inline_keyboard": [
            [{"text": "注册新的账号", "url": frontend_page_url(app_url, "register", "register")}],
            [{"text": "绑定当前账号", "callback_data": "ts:self:bind"}],
        ]});
        return (text, Some(keyboard));
    }
    (
        text,
        Some(inline_keyboard(vec![vec![(
            "绑定当前账号",
            "ts:self:bind".to_string(),
        )]])),
    )
}

/// `/start` for a bound user (admin gets the extra admin entry).
pub fn start_bound(email: &str, is_admin: bool) -> (String, Value) {
    let text = format!(
        "{}\n{}\n\n{}",
        header(emoji::MENU, "服务菜单"),
        format!("欢迎回来，{}。请选择需要的服务。", code(email)),
        "签到、流量、账号、节点、工单、邀请、提醒都在下面。"
    );
    let mut rows: Vec<Vec<(&str, String)>> = vec![
        vec![
            ("每日签到", "eng:checkin".to_string()),
            ("流量与套餐", "eng:traffic".to_string()),
        ],
        vec![
            ("我的账号", "ts:self:account".to_string()),
            ("节点状态", "ts:self:nodes".to_string()),
        ],
        vec![
            ("工单", "ts:self:tickets".to_string()),
            ("邀请收益", "ts:self:invite".to_string()),
        ],
        vec![
            ("用量简报", "ts:self:digest".to_string()),
            ("提醒设置", "ts:self:reminders".to_string()),
        ],
        vec![("入群链接", "ts:self:group".to_string())],
    ];
    if is_admin {
        rows.push(vec![("管理入口", "ts:self:admin".to_string())]);
    }
    (text, inline_keyboard(rows))
}

/// `/account` — account overview.
#[allow(clippy::too_many_arguments)]
pub fn account(
    user_id: i64,
    email: &str,
    plan_name: &str,
    banned: bool,
    expired_at: i64,
    used_bytes: i64,
    total_bytes: i64,
    balance_cents: i64,
    inviter_email: Option<&str>,
    show_resetsub: bool,
    show_payments: bool,
) -> (String, Value) {
    let remaining = total_bytes.saturating_sub(used_bytes).max(0);
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::USER, "我的账号"),
        kv("用户", &code(&format!("#{user_id}"))),
        kv("邮箱", &code(email)),
        kv("套餐", &text(plan_name)),
        kv("状态", &text(if banned { "已封禁" } else { "正常" })),
        kv("到期", &text(&fmt_expiry(expired_at))),
        kv(
            "流量",
            &format!(
                "{} / {} GB，剩余 {} GB",
                fmt_gb(used_bytes),
                fmt_gb(total_bytes),
                fmt_gb(remaining)
            )
        ),
        kv("余额", &format!("{} 元", fmt_money(balance_cents))),
        kv("邀请人", &text(inviter_email.unwrap_or("无"))),
        "订阅链接：发送 /getlatesturl 获取",
    );
    let mut rows = vec![
        vec![
            ("每日签到", "eng:checkin".to_string()),
            ("流量与套餐", "eng:traffic".to_string()),
        ],
        vec![
            ("节点状态", "ts:self:nodes".to_string()),
            ("工单", "ts:self:tickets".to_string()),
        ],
        vec![
            ("邀请收益", "ts:self:invite".to_string()),
            ("提醒设置", "ts:self:reminders".to_string()),
        ],
        vec![
            ("用量简报", "ts:self:digest".to_string()),
            ("入群链接", "ts:self:group".to_string()),
        ],
    ];
    if show_resetsub {
        rows.push(vec![("重置订阅链接", "ts:self:resetsub".to_string())]);
    }
    if show_payments {
        rows.push(vec![
            ("充值", "ts:self:topup".to_string()),
            ("续费", "ts:self:renew".to_string()),
        ]);
    }
    let keyboard = inline_keyboard(rows);
    (text, keyboard)
}

/// Rich traffic panel (HTML version of the original TrafficPanel).
#[allow(clippy::too_many_arguments)]
pub fn traffic_panel(
    plan_name: Option<&str>,
    speed_limit: i64,
    device_limit: i64,
    reset_label: Option<&str>,
    reset_days: Option<i64>,
    expired_at: i64,
    upload_bytes: i64,
    download_bytes: i64,
    total_bytes: i64,
) -> String {
    let used = upload_bytes.saturating_add(download_bytes);
    let remaining = total_bytes.saturating_sub(used).max(0);
    let pct = if total_bytes > 0 {
        used as f64 / total_bytes as f64 * 100.0
    } else {
        0.0
    };
    let filled = ((pct / 10.0).round() as usize).min(10);
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(10 - filled));
    let mut lines = vec![header(emoji::STATS, "流量与套餐")];
    match plan_name {
        Some(name) => {
            lines.push(kv("套餐", &text(name)));
            let speed = if speed_limit > 0 {
                format!("{speed_limit} Mbps")
            } else {
                "不限速".to_string()
            };
            lines.push(kv("限速", &text(&speed)));
            let devices = if device_limit > 0 {
                format!("{device_limit} 台")
            } else {
                "不限制".to_string()
            };
            lines.push(kv("设备限制", &text(&devices)));
            if let Some(label) = reset_label {
                let suffix = reset_days
                    .map(|d| format!("（还有 {d} 天）"))
                    .unwrap_or_default();
                lines.push(kv("流量重置", &text(&format!("{label}{suffix}"))));
            }
        }
        None => lines.push(kv("套餐", &text("未订购任何套餐"))),
    }
    lines.push(kv("到期时间", &text(&fmt_expiry(expired_at))));
    lines.push(DIVIDER.to_string());
    lines.push(kv("上传", &format!("{} GB", fmt_gb(upload_bytes))));
    lines.push(kv("下载", &format!("{} GB", fmt_gb(download_bytes))));
    lines.push(kv(
        "已用",
        &format!("{} / {} GB", fmt_gb(used), fmt_gb(total_bytes)),
    ));
    lines.push(kv("剩余", &format!("{} GB", fmt_gb(remaining))));
    lines.push(format!("<code>{}</code> {:.2}%", bar, pct));
    lines.join("\n")
}

pub fn nodes_list(
    online: usize,
    total: usize,
    rows: &[(i64, String, String)],
    hidden: usize,
) -> String {
    let mut lines = vec![
        header(emoji::NODE, "节点状态"),
        kv("在线", &format!("{} / {} 个", online, total)),
        DIVIDER.to_string(),
    ];
    for (id, name, state) in rows {
        lines.push(format!(
            "{} {}：{}",
            code(&format!("#{id}")),
            text(name),
            text(state)
        ));
    }
    if hidden > 0 {
        lines.push(format!("另有 {hidden} 个节点未显示。"));
    }
    lines.join("\n")
}

pub fn no_nodes() -> String {
    format!(
        "{}\n{}",
        header(emoji::NODE, "节点状态"),
        "当前账号没有可用节点。"
    )
}

pub fn invite_summary(
    registered: i64,
    commission_cents: i64,
    pending_cents: i64,
    codes: &[String],
) -> String {
    let codes_text = if codes.is_empty() {
        "暂无，可在网站生成".to_string()
    } else {
        codes.join("、")
    };
    format!(
        "{}\n{}\n{}\n{}\n{}",
        header(emoji::INVITE, "邀请收益"),
        kv("已邀请注册", &format!("{registered} 人")),
        kv("可用佣金", &format!("{} 元", fmt_money(commission_cents))),
        kv("待审核佣金", &format!("{} 元", fmt_money(pending_cents))),
        kv("可用邀请码", &text(&codes_text)),
    )
}

pub fn group_link(available: bool, url: Option<&str>) -> (String, Option<Value>) {
    match url {
        Some(link) => {
            let text = format!(
                "{}\n{}",
                header(emoji::LINK, "入群链接"),
                if available {
                    "点击下方链接申请加入群组。"
                } else {
                    "当前订阅不可用，入群申请可能不会通过。"
                }
            );
            (text, Some(url_keyboard("打开入群链接", link)))
        }
        None => (
            format!(
                "{}\n{}",
                header(emoji::LINK, "入群链接"),
                "管理员尚未配置入群链接。"
            ),
            None,
        ),
    }
}

pub fn reminders_settings(expire: bool, traffic: bool) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}",
        header(emoji::BELL, "提醒设置"),
        kv(
            "到期提醒",
            &text(if expire {
                "开启（到期前 7 / 3 / 1 天）"
            } else {
                "关闭"
            })
        ),
        kv(
            "流量提醒",
            &text(if traffic {
                "开启（使用 80% / 95%）"
            } else {
                "关闭"
            })
        ),
    );
    let keyboard = inline_keyboard(vec![
        vec![(
            if expire {
                "关闭到期提醒"
            } else {
                "开启到期提醒"
            },
            format!("ts:self:remind:expire:{}", if expire { 0 } else { 1 }),
        )],
        vec![(
            if traffic {
                "关闭流量提醒"
            } else {
                "开启流量提醒"
            },
            format!("ts:self:remind:traffic:{}", if traffic { 0 } else { 1 }),
        )],
    ]);
    (text, keyboard)
}

pub fn digest(days: i64, used_bytes: i64, remaining_bytes: i64, pct: f64) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        header(emoji::STATS, &format!("最近 {days} 天用量简报")),
        kv("流量", &format!("{} GB", fmt_gb(used_bytes))),
        kv("当前剩余", &format!("{} GB", fmt_gb(remaining_bytes))),
        kv("套餐使用率", &format!("{pct:.1}%")),
    )
}

// ---------------------------------------------------------------------------
// Tickets (user + admin share the same rendering)
// ---------------------------------------------------------------------------

pub fn tickets_list(rows: &[(i64, String, String)]) -> (String, Value) {
    let mut lines = vec![header(emoji::TICKET, "最近工单")];
    let mut buttons: Vec<Vec<(String, String)>> = Vec::new();
    for (id, status, subject) in rows {
        lines.push(format!(
            "{} {}：{}",
            code(&format!("#{id}")),
            text(status),
            text(subject)
        ));
        buttons.push(vec![(
            format!("查看 #{id}"),
            format!("ts:self:ticket:{id}"),
        )]);
    }
    lines.push("新建：/ticketnew 主题 | 内容".to_string());
    (lines.join("\n"), inline_keyboard(buttons))
}

pub fn no_tickets() -> String {
    format!(
        "{}\n{}",
        header(emoji::TICKET, "我的工单"),
        "暂无工单。新建：/ticketnew 主题 | 内容"
    )
}

/// Ticket detail. `admin` selects the reply marker the parsers match
/// on: admins reply to `TS-TICKET#id`, users to `TS-YOUR-TICKET#id`.
pub fn ticket_detail(
    ticket_id: i64,
    owner: &str,
    subject: &str,
    closed: bool,
    messages: &[(String, String)],
    admin: bool,
) -> String {
    let marker = if admin {
        format!("TS-TICKET#{ticket_id}")
    } else {
        format!("TS-YOUR-TICKET#{ticket_id}")
    };
    // Round-9 E9-P1-1: real marker BEFORE any user-controlled
    // content (subject/owner/messages).
    let mut lines = vec![
        header(emoji::TICKET, &format!("工单 #{ticket_id}")),
        code(&marker),
        kv("用户", &text(owner)),
        kv("主题", &text(subject)),
        kv("状态", &text(if closed { "已关闭" } else { "处理中" })),
        DIVIDER.to_string(),
    ];
    for (sender, body) in messages {
        lines.push(format!("<b>{}</b>：{}", esc(sender), text(body)));
    }
    lines.push(if admin {
        "直接回复本消息处理工单。".to_string()
    } else {
        "直接回复本消息，或发送 /ticket ID 内容。".to_string()
    });
    lines.join("\n")
}

pub fn ticket_created(ticket_id: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "工单已创建"),
        format!(
            "工单 {} 已创建。发送 /ticket {} 查看或回复。",
            code(&format!("#{ticket_id}")),
            code(&ticket_id.to_string())
        )
    )
}

pub fn ticket_reply_ok(ticket_id: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "回复已提交"),
        format!("工单 {} 回复已提交。", code(&format!("#{ticket_id}")))
    )
}

pub fn ticket_reply_failed_closed() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "工单已关闭"),
        "工单已关闭，不能回复。如需继续沟通，请新建工单。"
    )
}

/// Admin reply forwarded to the ticket owner.
pub fn ticket_admin_reply_to_user(ticket_id: i64, body: &str) -> String {
    // R7/E-M29: carry the TS-YOUR-TICKET marker so replying to this
    // notification actually routes back to the ticket.
    format!(
        "{}\n{}\n{}\n{}",
        header(emoji::TICKET, &format!("工单 #{} 管理员回复", ticket_id)),
        code(&format!("TS-YOUR-TICKET#{ticket_id}")),
        text(body),
        "直接回复本消息，或发送 /ticket ID 内容 继续沟通。"
    )
}

/// Admin ticket notification (reply-to-message flow). Keeps the
/// `TS-TICKET#id` marker and the `📮 工单提醒` heading the parsers
/// match on, plus a "查看工单" button.
pub fn ticket_notify_admin(
    ticket_id: i64,
    user_email: &str,
    user_id: i64,
    subject: &str,
    body: &str,
) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::TICKET, &format!("工单提醒 #{ticket_id}")),
        code(&format!("TS-TICKET#{ticket_id}")),
        kv("用户", &format!("{} (ID {})", code(user_email), user_id)),
        kv("主题", &text(subject)),
        kv("内容", &text(body)),
        "直接回复本通知即可处理工单。",
    );
    let keyboard = inline_keyboard(vec![vec![(
        "查看工单",
        format!("ts:self:admin_ticket:{ticket_id}"),
    )]]);
    (text, keyboard)
}

// ---------------------------------------------------------------------------
// Engagement: check-in / ranks / lottery
// ---------------------------------------------------------------------------

pub fn checkin_success(
    reward: &str,
    streak: i64,
    remaining_gb: &str,
    balance: &str,
    jackpot_note: bool,
) -> String {
    let mut lines = vec![
        header(emoji::OK, "签到成功"),
        kv("奖励", &text(reward)),
        kv("连续签到", &format!("{streak} 天")),
        kv("剩余流量", &format!("{remaining_gb} GB")),
        kv("当前余额", &format!("{balance} 元")),
    ];
    if jackpot_note {
        lines.push(format!("{} 已自动参与本期签到奖池", emoji::LOTTERY));
    }
    lines.join("\n")
}

pub fn checkin_already(streak: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "今天已签到"),
        format!("今天已经签到过了。连续签到 {streak} 天，明天再来吧。")
    )
}

pub fn checkin_banned() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "无法签到"),
        "账号已封禁，无法签到领取奖励。"
    )
}

pub fn my_rewards(week: &str, month: &str) -> String {
    format!(
        "{}\n{}\n\n{}",
        header(emoji::GIFT, "我的奖励总结"),
        week,
        month,
    )
}

/// Leaderboard: two aligned `<pre>` tables (check-ins + traffic) plus
/// the jackpot line when the period has a winner.
pub fn rank_board(
    cycle_name: &str,
    period_label: &str,
    checkin_rows: &[(String, i64)],
    traffic_rows: &[(String, i64)],
    jackpot_line: Option<String>,
) -> String {
    let mut out = format!(
        "{}\n\n{}",
        header(
            emoji::STATS,
            &format!("签到与流量{cycle_name} · {period_label}")
        ),
        format!("<b>{} 签到榜 TOP 5</b>", emoji::RANK),
    );
    if checkin_rows.is_empty() {
        out.push_str("\n暂无签到记录");
    } else {
        let rows: Vec<(String, String)> = checkin_rows
            .iter()
            .enumerate()
            .map(|(i, (name, days))| (format!("{}. {}", i + 1, name), format!("{days} 天")))
            .collect();
        out.push('\n');
        out.push_str(&pre_table(&rows));
    }
    out.push_str(&format!("\n\n<b>{} 流量用量榜 TOP 5</b>", emoji::USAGE));
    if traffic_rows.is_empty() {
        out.push_str("\n暂无流量统计");
    } else {
        let rows: Vec<(String, String)> = traffic_rows
            .iter()
            .enumerate()
            .map(|(i, (name, bytes))| {
                (
                    format!("{}. {}", i + 1, name),
                    format!("{} GB", fmt_gb(*bytes)),
                )
            })
            .collect();
        out.push('\n');
        out.push_str(&pre_table(&rows));
    }
    if let Some(line) = jackpot_line {
        out.push_str(&format!("\n\n{} {}", emoji::GIFT, line));
    }
    out
}

pub fn lottery_status(
    cycle_name: &str,
    period_label: &str,
    reward: &str,
    participants: i64,
    joined: bool,
) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        header(
            emoji::LOTTERY,
            &format!("{cycle_name}签到奖池 · {period_label}")
        ),
        kv("奖品", &text(reward)),
        kv("参与人数", &format!("{participants}")),
        if joined {
            "你已通过本期签到自动参与。"
        } else {
            "你尚未参与；使用 /checkin 签到后自动参与。"
        },
    )
}

pub fn lottery_closed() -> String {
    format!(
        "{}\n{}",
        header(emoji::LOTTERY, "奖池状态"),
        "周期奖池目前未开放。"
    )
}

pub fn jackpot_win(period_label: &str, reward: &str) -> String {
    format!(
        "{}\n{}",
        header(emoji::GIFT, "恭喜中奖"),
        format!(
            "你在 {} 的签到奖池中奖，获得 {}。",
            esc(period_label),
            esc(reward)
        )
    )
}

// ---------------------------------------------------------------------------
// Admin commands
// ---------------------------------------------------------------------------

pub fn admin_menu(password_ready: bool) -> (String, Value) {
    let mut lines = vec![
        header(emoji::MENU, "管理员入口"),
        "查询、工单、调账、报表、广播都在下面，先选分类再按提示操作。".to_string(),
        DIVIDER.to_string(),
        "<b>查询</b>".to_string(),
        "用户：/admin user 邮箱或用户ID（TG 用 tg:数字）".to_string(),
        "订单：/admin order 完整订单号".to_string(),
        "综合：/admin find 邮箱、用户ID、tg:TGID 或 order:订单号".to_string(),
        "<b>工单</b>".to_string(),
        "列表：/admin tickets；详情：/admin ticket 工单ID".to_string(),
        "<b>调账（需先解锁）</b>".to_string(),
        "补余额：/admin balance 用户ID 金额（元）".to_string(),
        "补流量：/admin traffic 用户ID 流量（GB）".to_string(),
        "重置订阅：/admin reset 用户ID（只重置 token）".to_string(),
        "封禁 / 解封：/admin ban 用户ID、/admin unban 用户ID".to_string(),
    ];
    if password_ready {
        lines.push("高危操作：先 /admin unlock 二级密码（有效 10 分钟），再点确认按钮。/admin lock 可立即锁定。".to_string());
    } else {
        lines.push(
            "首次使用：/admin setpass 至少 12 位二级密码。设置命令会尝试从私聊删除。".to_string(),
        );
    }
    lines.push("修改密码：/admin changepass 旧密码 新密码".to_string());
    lines.push("测试邮件：/admin testmail".to_string());
    let text = lines.join("\n");
    let keyboard = inline_keyboard(vec![
        vec![
            ("查询用户", "ts:a:help:user".to_string()),
            ("查询订单", "ts:a:help:order".to_string()),
        ],
        vec![
            ("工单", "ts:a:tickets".to_string()),
            ("经营报表", "ts:r:menu".to_string()),
        ],
        vec![
            ("异常告警", "ts:r:alerts".to_string()),
            ("通知状态", "ts:r:delivery".to_string()),
        ],
        vec![
            ("广播与导出", "ts:a:help:marketing".to_string()),
            ("管理操作", "ts:a:help:actions".to_string()),
        ],
        vec![
            ("测试邮件", "ts:a:prep:testmail".to_string()),
            ("锁定管理", "ts:a:lock".to_string()),
        ],
    ]);
    (text, keyboard)
}

#[allow(clippy::too_many_arguments)]
pub fn admin_user_detail(
    user_id: i64,
    email: &str,
    tg_id: Option<i64>,
    banned: bool,
    plan_name: &str,
    expired_at: i64,
    balance_cents: i64,
    commission_cents: i64,
    used_bytes: i64,
    total_bytes: i64,
    upload_bytes: i64,
    download_bytes: i64,
    inviter_email: Option<&str>,
    invite_count: i64,
    recent_invited: &[String],
    recent_orders: &[(String, String, i64)],
) -> (String, Value) {
    let remaining = total_bytes.saturating_sub(used_bytes).max(0);
    let mut lines = vec![
        header(emoji::USER, &format!("用户 #{user_id}")),
        kv("邮箱", &code(email)),
        kv(
            "TG ID",
            &text(
                &tg_id
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "未绑定".to_string()),
            ),
        ),
        kv("状态", &text(if banned { "已封禁" } else { "正常" })),
        kv("套餐", &text(plan_name)),
        kv("到期", &text(&fmt_expiry(expired_at))),
        kv("余额", &format!("{} 元", fmt_money(balance_cents))),
        kv("佣金余额", &format!("{} 元", fmt_money(commission_cents))),
        kv(
            "流量",
            &format!(
                "已用 {} / 总计 {} GB，剩余 {} GB",
                fmt_gb(used_bytes),
                fmt_gb(total_bytes),
                fmt_gb(remaining)
            ),
        ),
        kv(
            "上传 / 下载",
            &format!("{} / {} GB", fmt_gb(upload_bytes), fmt_gb(download_bytes)),
        ),
        kv("邀请人", &text(inviter_email.unwrap_or("无"))),
        kv(
            "邀请用户",
            &format!(
                "{invite_count} 人{}",
                if recent_invited.is_empty() {
                    String::new()
                } else {
                    format!(
                        "；最近：{}",
                        recent_invited
                            .iter()
                            .map(|e| esc(e))
                            .collect::<Vec<_>>()
                            .join("、")
                    )
                }
            ),
        ),
    ];
    if !recent_orders.is_empty() {
        lines.push("<b>最近订单</b>".to_string());
        for (trade_no, status, amount_cents) in recent_orders {
            lines.push(format!(
                "{} · {} · {} 元",
                code(trade_no),
                text(status),
                fmt_money(*amount_cents)
            ));
        }
    }
    let text = lines.join("\n");
    let keyboard = inline_keyboard(vec![
        vec![
            ("补余额", format!("ts:a:guide:balance:{user_id}")),
            ("补流量", format!("ts:a:guide:traffic:{user_id}")),
        ],
        vec![
            ("重置订阅 token", format!("ts:a:prep:reset:{user_id}")),
            (
                if banned { "解封" } else { "封禁" },
                format!(
                    "ts:a:prep:{}:{user_id}",
                    if banned { "unban" } else { "ban" }
                ),
            ),
        ],
        vec![("返回管理菜单", "ts:a:menu".to_string())],
    ]);
    (text, keyboard)
}

#[allow(clippy::too_many_arguments)]
pub fn admin_order_detail(
    trade_no: &str,
    status: &str,
    order_type: &str,
    user_email: &str,
    plan_name: &str,
    period: &str,
    total_cents: i64,
    balance_cents: i64,
    payment_name: &str,
    inviter_email: Option<&str>,
    created_at: i64,
    paid_at: i64,
    user_id: i64,
) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::ORDER, "订单详情"),
        kv("订单号", &code(trade_no)),
        kv("状态", &text(status)),
        kv("类型", &text(order_type)),
        kv("用户", &code(user_email)),
        kv("套餐", &text(plan_name)),
        kv("周期", &text(period)),
        kv("应付", &format!("{} 元", fmt_money(total_cents))),
        kv("余额抵扣", &format!("{} 元", fmt_money(balance_cents))),
        kv("支付方式", &text(payment_name)),
        kv("邀请人", &text(inviter_email.unwrap_or("无"))),
        kv(
            "创建 / 支付",
            &format!(
                "{} / {}",
                fmt_datetime(created_at),
                if paid_at > 0 {
                    fmt_datetime(paid_at)
                } else {
                    "-".to_string()
                }
            )
        ),
    );
    let keyboard = inline_keyboard(vec![vec![
        ("查看用户", format!("ts:a:user:{user_id}")),
        ("管理菜单", "ts:a:menu".to_string()),
    ]]);
    (text, keyboard)
}

pub fn admin_tickets_list(rows: &[(i64, String, String, String)]) -> (String, Value) {
    let mut lines = vec![header(emoji::TICKET, "未关闭工单")];
    let mut buttons: Vec<Vec<(String, String)>> = Vec::new();
    for (id, state, email, subject) in rows {
        lines.push(format!(
            "{} [{}] {}：{}",
            code(&format!("#{id}")),
            text(state),
            code(email),
            text(subject)
        ));
        buttons.push(vec![(
            format!("查看工单 #{id}"),
            format!("ts:a:ticket:{id}"),
        )]);
    }
    buttons.push(vec![("返回管理菜单".to_string(), "ts:a:menu".to_string())]);
    (lines.join("\n"), inline_keyboard(buttons))
}

pub fn no_open_tickets() -> String {
    format!(
        "{}\n{}",
        header(emoji::TICKET, "工单"),
        "当前没有未关闭的工单。按编号查看：/admin ticket 工单ID"
    )
}

/// High-risk operation confirmation card (5-minute validity).
pub fn admin_confirm(
    op_desc: &str,
    target_id: i64,
    target_email: &str,
    nonce: &str,
) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}",
        header(emoji::WARN, "请确认操作"),
        kv("操作", &text(op_desc)),
        kv(
            "目标",
            &format!("{} {}", code(&format!("#{target_id}")), code(target_email))
        ),
        "5 分钟内有效，确认后立即执行。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("✅ 确认执行", format!("ts:a:confirm:{nonce}")),
        ("取消", format!("ts:a:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn admin_done(target_id: i64, target_email: &str, desc: &str) -> String {
    format!(
        "{}\n{}\n{}",
        header(emoji::OK, "操作完成"),
        kv(
            "目标",
            &format!("{} {}", code(&format!("#{target_id}")), code(target_email))
        ),
        text(desc),
    )
}

pub fn admin_locked_hint() -> String {
    format!(
        "{}\n{}",
        header(emoji::LOCK, "高危操作已锁定"),
        "请先发送 /admin unlock 二级密码，解锁有效 10 分钟。"
    )
}

pub fn unlock_ok() -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "已解锁"),
        "已解锁 10 分钟。每项高危操作仍需点击确认按钮。"
    )
}

pub fn unlock_failed() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "二级密码错误"),
        "二级密码错误，请重新输入。连续输错 5 次会被暂时锁定。"
    )
}

pub fn password_not_set() -> String {
    format!(
        "{}\n{}",
        header(emoji::LOCK, "尚未设置二级密码"),
        "请先发送 /admin setpass 至少 12 位的二级密码。"
    )
}

pub fn too_many_attempts() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "尝试次数过多"),
        "密码尝试次数过多，请 15 分钟后再试。"
    )
}

pub fn setpass_ok() -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "二级密码已设置"),
        "高危操作先用 /admin unlock 密码 解锁，有效 10 分钟。"
    )
}

pub fn setpass_exists() -> String {
    format!(
        "{}\n{}",
        header(emoji::LOCK, "二级密码已设置"),
        "请用 /admin changepass 旧密码 新密码 修改。"
    )
}

pub fn changepass_ok() -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "二级密码已修改"),
        "所有旧解锁会话立即失效，请重新解锁。"
    )
}

pub fn admin_locked_now() -> String {
    format!("{}\n{}", header(emoji::LOCK, "已锁定"), "管理操作已锁定。")
}

pub fn confirm_expired() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "确认已过期"),
        "确认已过期或不属于当前管理员，请重新发起操作。"
    )
}

pub fn confirm_already_handled() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "已处理"),
        "该操作已处理，请勿重复点击。"
    )
}

pub fn confirm_cancelled() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "已取消"),
        "操作已取消，未执行任何更改。"
    )
}

pub fn usage_admin_user() -> String {
    "用法：/admin user 邮箱或用户ID；TG ID 用 tg:数字".to_string()
}

pub fn usage_admin_order() -> String {
    "用法：/admin order 完整订单号".to_string()
}

pub fn usage_admin_find() -> String {
    "用法：/admin find 邮箱、用户ID、tg:TGID 或 order:订单号".to_string()
}

pub fn user_not_found() -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "未找到用户"),
        "未找到用户。请使用完整邮箱、用户 ID 或 tg:TGID。"
    )
}

pub fn order_not_found() -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "未找到订单"),
        "未找到订单，请核对完整订单号。"
    )
}

// ---------------------------------------------------------------------------
// Notifications: payment / order / security / reminders / alerts
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn payment_notify(
    heading: &str,
    order_id: i64,
    trade_no: &str,
    user_email: &str,
    order_type: &str,
    plan_name: &str,
    amount_cents: i64,
    payment_name: &str,
    inviter_email: Option<&str>,
) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::MONEY, heading),
        kv(
            "订单",
            &format!("{} · {}", code(&format!("#{order_id}")), code(trade_no))
        ),
        kv("用户", &code(user_email)),
        kv("类型", &text(order_type)),
        kv("套餐", &text(plan_name)),
        kv("金额", &format!("{} 元", fmt_money(amount_cents))),
        kv("渠道", &text(payment_name)),
        kv("邀请人", &text(inviter_email.unwrap_or("无"))),
        format!("排查：/admin payment {}", code(trade_no)),
        DIVIDER,
    )
}

pub fn security_notice(email: &str, event: &str, detail: &str) -> String {
    format!(
        "{}\n{}\n{}\n{}",
        header(emoji::LOCK, "账号安全提醒"),
        kv("账号", &code(email)),
        kv("事件", &text(event)),
        text(detail),
    )
}

pub fn security_notice_admin(email: &str, event: &str, detail: &str, user_id: i64) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}",
        header(emoji::LOCK, "账号安全提醒"),
        kv("账号", &code(email)),
        kv("事件", &text(event)),
        text(detail),
        format!("排查：/admin user {}", code(&user_id.to_string())),
    )
}

pub fn reminder_expire(days: i64, expired_at: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::CLOCK, "订阅即将到期"),
        format!(
            "订阅还有 <b>{days} 天</b>到期（{}）。请及时续费。",
            fmt_datetime(expired_at)
        )
    )
}

pub fn reminder_traffic(pct: f64, threshold: i64, remaining_gb: &str) -> String {
    format!(
        "{}\n{}",
        header(emoji::USAGE, "流量提醒"),
        format!(
            "套餐流量已使用 <b>{pct:.1}%</b>（达到 {threshold}% 提醒），剩余 {remaining_gb} GB。"
        )
    )
}

/// Alert message: heading + grouped lines + footer with the lookup hint.
pub fn alert_message(title: &str, lines: &[String], hint: &str) -> String {
    let mut out = vec![header(emoji::WARN, title)];
    // R7/E-M27: alert lines carry emails / node names — escape them.
    out.extend(lines.iter().map(|l| esc(l)));
    out.push(DIVIDER.to_string());
    out.push(text(hint));
    out.join("\n")
}

// ---------------------------------------------------------------------------
// Reports
// ---------------------------------------------------------------------------

pub fn report_menu() -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}",
        header(emoji::STATS, "经营报表与排查"),
        "日报、周报、月报按周期归档；历史报表显示归档内容，否则按当前数据重算。",
        "对比、转化、异常、失败任务、支付排查、投递状态、套餐用量、优惠券效果都在下面。",
    );
    let keyboard = inline_keyboard(vec![
        vec![
            ("日报", "ts:r:day".to_string()),
            ("周报", "ts:r:week".to_string()),
            ("月报", "ts:r:month".to_string()),
        ],
        vec![
            ("注册转化", "ts:r:conversion".to_string()),
            ("异常概览", "ts:r:alerts".to_string()),
        ],
        vec![
            ("失败任务", "ts:r:failures".to_string()),
            ("通知状态", "ts:r:delivery".to_string()),
        ],
        vec![
            ("套餐用量", "ts:r:plans".to_string()),
            ("优惠券效果", "ts:r:coupons".to_string()),
        ],
    ]);
    (text, keyboard)
}

/// Business summary (day/week/month). Numbers in one aligned `<pre>` block.
#[allow(clippy::too_many_arguments)]
pub fn report_summary(
    title: &str,
    start_date: &str,
    end_date: &str,
    registrations: i64,
    invited: i64,
    orders: i64,
    paid: i64,
    revenue_cents: i64,
    new: i64,
    renewal: i64,
    upgrade: i64,
    source_note: Option<&str>,
) -> String {
    let avg = if paid > 0 {
        revenue_cents as f64 / paid as f64
    } else {
        0.0
    };
    let rows = vec![
        (
            "注册".to_string(),
            format!("{registrations}（邀请注册 {invited}）"),
        ),
        ("新订单".to_string(), format!("{orders}")),
        ("付款订单".to_string(), format!("{paid}")),
        (
            "实收".to_string(),
            format!("{} 元", fmt_money(revenue_cents)),
        ),
        (
            "付款客单价".to_string(),
            format!("{} 元", fmt_money(avg as i64)),
        ),
        (
            "已付款类型".to_string(),
            format!("新购 {new} / 续费 {renewal} / 升级 {upgrade}"),
        ),
    ];
    let mut out = format!(
        "{}\n{}\n{}",
        header(emoji::STATS, title),
        kv("统计区间", &text(&format!("{start_date} 至 {end_date}"))),
        pre_table(&rows),
    );
    out.push_str("\n口径：按订单 paid_at 和当前状态统计，金额为订单 total_amount。");
    if let Some(note) = source_note {
        out.push_str(&format!("\n数据：{}", esc(note)));
    }
    out
}

pub fn compare_text(
    range1: (&str, &str),
    range2: (&str, &str),
    rows: &[(String, String, String, String)],
) -> String {
    let mut out = format!(
        "{}\n{}\n{}\n",
        header(emoji::CHART, "经营对比"),
        kv("第一段", &text(&format!("{} 至 {}", range1.0, range1.1))),
        kv("第二段", &text(&format!("{} 至 {}", range2.0, range2.1))),
    );
    let table: Vec<(String, String)> = rows
        .iter()
        .map(|(label, a, b, change)| (label.clone(), format!("{a} vs {b}（{change}）")))
        .collect();
    out.push_str(&pre_table(&table));
    out.push_str("\n历史区间按当前数据库状态重算。");
    out
}

#[allow(clippy::too_many_arguments)]
pub fn conversion_text(
    days: i64,
    registered: i64,
    converted: i64,
    rate: f64,
    avg_hours: Option<f64>,
    samples: &[(String, f64, Option<String>)],
) -> String {
    let mut lines = vec![
        header(emoji::CHART, &format!("近 {days} 天注册转化")),
        kv("注册", &format!("{registered}")),
        kv("已首次购买", &format!("{converted}")),
        kv("转化率", &format!("{rate:.1}%")),
        kv(
            "首次购买平均耗时",
            &text(
                &avg_hours
                    .map(|h| format!("{h:.1} 小时"))
                    .unwrap_or_else(|| "-".to_string()),
            ),
        ),
        DIVIDER.to_string(),
        "<b>样本：最近 5 位已转化用户</b>".to_string(),
    ];
    if samples.is_empty() {
        lines.push("暂无已转化样本。".to_string());
    } else {
        for (email, hours, inviter) in samples {
            lines.push(format!(
                "{}：{hours:.1} 小时；邀请人 {}",
                code(email),
                text(inviter.as_deref().unwrap_or("无"))
            ));
        }
    }
    lines.push(
        "口径：首次 paid_at 非空且当前订单不是待付或取消；未购买用户仍计入注册分母。".to_string(),
    );
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
pub fn alerts_overview(
    node_total: i64,
    node_ok: i64,
    node_no_push: i64,
    node_offline: i64,
    device_count: i64,
    failed_jobs: i64,
    delivery_failed: i64,
    schedule_heartbeat: &str,
    queue_heartbeat: &str,
    samples: &[String],
) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::WARN, "异常概览 · 最近 24 小时"),
        kv(
            "节点",
            &format!("正常 {node_ok} / {node_total}；无推送 {node_no_push}；离线 {node_offline}")
        ),
        kv(
            "设备超限候选",
            &format!("{device_count} 人（按最近 10 分钟在线上报计数）")
        ),
        kv("失败任务", &format!("{failed_jobs}")),
        kv("通知失败", &format!("{delivery_failed}")),
        kv("计划任务心跳", &text(schedule_heartbeat)),
        kv("队列执行心跳", &text(queue_heartbeat)),
        if samples.is_empty() {
            String::new()
        } else {
            samples
                .iter()
                .map(|s| esc(s))
                .collect::<Vec<_>>()
                .join("\n")
        },
        "排查：/admin failures、/admin delivery；节点状态以 5 分钟检查窗口为准。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("失败任务", "ts:r:failures".to_string()),
        ("通知状态", "ts:r:delivery".to_string()),
    ]]);
    (text, keyboard)
}

pub fn failures_text(count: i64, rows: &[(i64, String, String, String)]) -> String {
    let mut lines = vec![
        header(emoji::WARN, "失败任务"),
        kv("最近 24 小时", &format!("{count} 条")),
        "<b>最新样本（不显示任务载荷和完整异常）</b>".to_string(),
    ];
    if rows.is_empty() {
        lines.push("暂无失败任务。".to_string());
    } else {
        for (id, queue, exception, failed_at) in rows {
            lines.push(format!(
                "{} {} · {} · {}",
                code(&format!("#{id}")),
                text(queue),
                text(failed_at),
                text(exception)
            ));
        }
    }
    lines.push("完整堆栈请在后台作业详情查看。".to_string());
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
pub fn payment_lookup(
    trade_no: &str,
    user_email: &str,
    status: &str,
    amount_cents: i64,
    payment_name: &str,
    paid_at: i64,
    callback_no_masked: &str,
    inviter_email: Option<&str>,
    audits: &[(String, String)],
) -> String {
    let mut lines = vec![
        header(emoji::SEARCH, "支付回调排查"),
        kv("订单号", &code(trade_no)),
        kv("用户", &code(user_email)),
        kv("状态", &text(status)),
        kv("金额", &format!("{} 元", fmt_money(amount_cents))),
        kv("支付方式", &text(payment_name)),
        kv(
            "支付时间",
            &text(&if paid_at > 0 {
                fmt_datetime(paid_at)
            } else {
                "-".to_string()
            }),
        ),
        kv("回调交易号", &code(callback_no_masked)),
        kv("邀请人", &text(inviter_email.unwrap_or("无"))),
    ];
    if audits.is_empty() {
        lines.push(
            "插件中没有找到与此订单关联的回调审计记录；订单状态本身不能证明回调是否到达。"
                .to_string(),
        );
    } else {
        lines.push("<b>回调审计（仅事件和时间，不展示原始载荷）</b>".to_string());
        for (time, action) in audits {
            lines.push(format!("{} · {}", text(time), text(action)));
        }
    }
    lines.join("\n")
}

pub fn delivery_status(rows: &[DeliveryStatusRow], single: bool) -> String {
    let mut lines = vec![header(
        emoji::MAIL,
        if single {
            "通知状态"
        } else {
            "最近 8 条通知状态"
        },
    )];
    if rows.is_empty() {
        lines.push("没有匹配记录。".to_string());
    }
    for (updated_at, channel, kind, status, attempts, recipient, reason) in rows {
        lines.push(format!(
            "{} {} {} · {} · {} · 尝试 {} 次",
            text(updated_at),
            text(channel),
            text(kind),
            text(status),
            code(recipient),
            attempts
        ));
        if let Some(r) = reason {
            lines.push(format!("原因：{}", text(r)));
        }
    }
    lines.push("可复制完整去重键执行 /admin delivery 键 查看单条邮件 / TG 状态。".to_string());
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Marketing: broadcast / export / backup / restore / commission / KOL
// ---------------------------------------------------------------------------

pub fn broadcast_preview(content: &str, total: i64, nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}",
        header(emoji::BROADCAST, "广播预览"),
        text(content),
        DIVIDER,
        format!("预计接收：{total} 位已绑定且未封禁用户。确认后按批次发送。"),
    );
    let keyboard = inline_keyboard(vec![vec![
        ("确认广播", format!("ts:m:confirm:{nonce}")),
        ("取消", format!("ts:m:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn broadcast_created(broadcast_id: i64, total: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "广播已排队"),
        format!(
            "广播 {} 已排队，预计 {total} 人。使用 /admin broadcaststatus {} 查看进度。",
            code(&format!("#{broadcast_id}")),
            code(&broadcast_id.to_string())
        )
    )
}

#[allow(clippy::too_many_arguments)]
pub fn broadcast_status_text(
    broadcast_id: i64,
    status: &str,
    total: i64,
    queued: i64,
    skipped: i64,
    sent: i64,
    failed: i64,
    delivery_skipped: i64,
    waiting: i64,
) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
        header(emoji::BROADCAST, &format!("广播 #{broadcast_id}")),
        kv("状态", &text(status)),
        kv("目标", &format!("{total}")),
        kv("已入队", &format!("{queued}")),
        kv("跳过", &format!("{skipped}")),
        kv("送达", &format!("{sent}")),
        kv("失败", &format!("{failed}")),
        kv("投递跳过", &format!("{delivery_skipped}")),
        kv("等待中", &format!("{waiting}")),
    )
}

pub fn broadcast_done(broadcast_id: i64, queued: i64, skipped: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "广播处理完成"),
        format!(
            "广播 {} 已处理完成。排队 {queued}，跳过 {skipped}。发送结果请查看 /admin broadcaststatus {}。",
            code(&format!("#{broadcast_id}")),
            code(&broadcast_id.to_string())
        )
    )
}

pub fn broadcast_disabled() -> String {
    format!(
        "{}\n{}",
        header(emoji::BROADCAST, "广播未启用"),
        "广播功能未启用，请在后台 Telegram 增强设置中开启。"
    )
}

pub fn export_preview(kind: &str, days: i64, nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}",
        header(emoji::EXPORT, "确认导出"),
        format!(
            "准备导出最近 {days} 天的 {} 数据，最多 10000 行；不包含密码、订阅 token 或节点 UUID。",
            esc(kind)
        ),
    );
    let keyboard = inline_keyboard(vec![vec![
        ("确认导出", format!("ts:m:confirm:{nonce}")),
        ("取消", format!("ts:m:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn backup_preview(nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}",
        header(emoji::BACKUP, "确认导出配置"),
        "导出 TelegramSuite 配置 JSON。不会包含管理员二级密码或 Bot Token。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("确认导出", format!("ts:m:confirm:{nonce}")),
        ("取消", format!("ts:m:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn restore_preview(changes: &[String], hidden: usize, nonce: &str) -> (String, Value) {
    let mut lines = vec![
        header(emoji::BACKUP, "配置恢复预览"),
        kv("变化项", &format!("{} 项", changes.len() + hidden)),
    ];
    for c in changes {
        lines.push(text(c));
    }
    if hidden > 0 {
        lines.push(format!("另有 {hidden} 项未显示。"));
    }
    lines.push("仅恢复 TelegramSuite 白名单配置，现有二级密码不变。".to_string());
    let text = lines.join("\n");
    let keyboard = inline_keyboard(vec![vec![
        ("确认恢复", format!("ts:m:confirm:{nonce}")),
        ("取消", format!("ts:m:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn restore_no_change() -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "无需恢复"),
        "配置内容与当前设置相同，无需恢复。"
    )
}

pub fn restore_done() -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "配置已恢复"),
        "配置已生效；定时任务与消息开关在下次执行时按新配置运行。"
    )
}

pub fn commission_pending(rows: &[(i64, String, String, String, i64)]) -> String {
    let mut lines = vec![header(emoji::MONEY, "待审核佣金 · 最近 10 笔")];
    if rows.is_empty() {
        lines.push("暂无待审核佣金。".to_string());
    } else {
        for (order_id, trade_no, user_email, inviter_email, cents) in rows {
            lines.push(format!(
                "{} {} 订单用户：{}，邀请人：{}，佣金 {} 元",
                code(&format!("#{order_id}")),
                code(trade_no),
                code(user_email),
                code(inviter_email),
                fmt_money(*cents)
            ));
        }
    }
    lines.push("审核：/admin commission approve 订单ID".to_string());
    lines.join("\n")
}

pub fn commission_preview(
    order_id: i64,
    trade_no: &str,
    inviter_email: &str,
    cents: i64,
    nonce: &str,
) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}",
        header(emoji::MONEY, "审核佣金预览"),
        kv(
            "订单",
            &format!("{} · {}", code(&format!("#{order_id}")), code(trade_no))
        ),
        kv("邀请人", &code(inviter_email)),
        kv("金额", &format!("{} 元", fmt_money(cents))),
        "确认后状态变为已审核，正式发放由 check:commission 作业执行。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("确认审核", format!("ts:m:confirm:{nonce}")),
        ("取消", format!("ts:m:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn commission_approved(order_id: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "佣金已审核"),
        format!(
            "订单 {} 佣金已审核；发放由 check:commission 作业处理。",
            code(&format!("#{order_id}"))
        )
    )
}

pub fn kol_text(
    days: i64,
    coupons: &[(String, String, i64, i64)],
    inviters: &[(String, i64, i64)],
) -> String {
    let mut lines = vec![
        header(emoji::CHART, &format!("近 {days} 天优惠券 / KOL 效果")),
        "<b>优惠券 Top 5</b>".to_string(),
    ];
    if coupons.is_empty() {
        lines.push("暂无数据".to_string());
    } else {
        for (code_, name, count, revenue) in coupons {
            lines.push(format!(
                "{} {}：{count} 单，{} 元",
                code(code_),
                text(name),
                fmt_money(*revenue)
            ));
        }
    }
    lines.push("<b>邀请人 Top 5</b>".to_string());
    if inviters.is_empty() {
        lines.push("暂无数据".to_string());
    } else {
        for (email, count, revenue) in inviters {
            lines.push(format!(
                "{}：{count} 单，{} 元",
                code(email),
                fmt_money(*revenue)
            ));
        }
    }
    lines.join("\n")
}

pub fn testmail_preview(email: &str, nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}",
        header(emoji::MAIL, "测试邮件"),
        format!(
            "将使用当前安全通知模板发送一封测试邮件至 {}。确认后入队，5 分钟内有效。",
            code(email)
        ),
    );
    let keyboard = inline_keyboard(vec![vec![
        ("确认发送", format!("ts:a:confirm:{nonce}")),
        ("取消", format!("ts:a:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn testmail_queued(email: &str, key: &str) -> String {
    format!(
        "{}\n{}",
        header(emoji::OK, "测试邮件已入队"),
        format!(
            "测试邮件已入队：{}\n查询结果：/admin delivery {}",
            code(email),
            code(key)
        ),
    )
}

pub fn plans_text(rows: &[(String, i64, i64, Option<i64>)]) -> String {
    let mut lines = vec![header(emoji::STATS, "套餐用量 · 活跃用户 Top 10")];
    if rows.is_empty() {
        lines.push("暂无套餐数据。".to_string());
    } else {
        for (name, active, _total, capacity) in rows {
            let usage = match capacity {
                Some(cap) if *cap > 0 => format!("{:.1}%", *active as f64 / *cap as f64 * 100.0),
                Some(_) => "已售罄".to_string(),
                None => "不限".to_string(),
            };
            lines.push(format!("{}：{active} 人，用量 {usage}", text(name)));
        }
    }
    lines.push("口径：活跃用户指未过期且未封禁的订阅用户。".to_string());
    lines.join("\n")
}

pub fn coupons_text(days: i64, rows: &[(String, String, i64, i64, i64)]) -> String {
    let mut lines = vec![header(
        emoji::CHART,
        &format!("近 {days} 天优惠券效果 Top 10"),
    )];
    if rows.is_empty() {
        lines.push("暂无数据。".to_string());
    } else {
        for (code_, name, count, revenue, discount) in rows {
            lines.push(format!(
                "{} {}：{count} 单，实收 {} 元，优惠 {} 元",
                code(code_),
                text(name),
                fmt_money(*revenue),
                fmt_money(*discount)
            ));
        }
    }
    lines.push("口径：已付款订单（不含待付与取消）。".to_string());
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// Admin one-liners: usage, errors, confirm variants
// ---------------------------------------------------------------------------

pub fn ticket_not_found() -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "未找到工单"),
        "未找到该工单，请核对工单编号。"
    )
}

pub fn usage_admin_balance() -> String {
    "用法：/admin balance 用户ID或邮箱 金额（元），单次最多 10000 元".to_string()
}

pub fn usage_admin_traffic() -> String {
    "用法：/admin traffic 用户ID或邮箱 流量（GB），单次最多 10000 GB".to_string()
}

pub fn usage_admin_reset() -> String {
    "用法：/admin reset 用户ID或邮箱（只重置订阅 token，节点 UUID 不变）".to_string()
}

pub fn usage_admin_ban(ban: bool) -> String {
    if ban {
        "用法：/admin ban 用户ID或邮箱（封禁后同时撤销全部登录会话）".to_string()
    } else {
        "用法：/admin unban 用户ID或邮箱".to_string()
    }
}

pub fn usage_admin_ticket() -> String {
    "用法：/admin ticket 工单ID".to_string()
}

pub fn usage_admin_setpass() -> String {
    "用法：/admin setpass 新密码（至少 12 位）。设置后请删除本条消息。".to_string()
}

pub fn usage_admin_changepass() -> String {
    "用法：/admin changepass 旧密码 新密码（新密码至少 12 位）".to_string()
}

pub fn usage_admin_unlock() -> String {
    "用法：/admin unlock 二级密码（解锁有效 10 分钟）".to_string()
}

pub fn admin_password_too_short() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "密码太短"),
        "二级密码至少 12 位，请重新设置。"
    )
}

pub fn admin_unlock_expired() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "解锁已过期"),
        "解锁已过期（有效 10 分钟），请重新发送 /admin unlock 二级密码 后再确认。"
    )
}

pub fn admin_confirm_invalid() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "确认内容无效"),
        "确认内容已失效或参数不完整，请重新发起操作。"
    )
}

pub fn admin_user_gone() -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "用户不存在"),
        "该用户已被删除或无法找到，操作未执行。"
    )
}

pub fn admin_cannot_ban_admin() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "无法封禁管理员"),
        "管理员账号不能被封禁。"
    )
}

pub fn admin_cannot_ban_self() -> String {
    format!(
        "{}\n{}",
        header(emoji::DENY, "无法封禁自己"),
        "不能封禁自己的账号。"
    )
}

/// Generic (non-user) confirm card, e.g. testmail / broadcast / export.
pub fn admin_confirm_generic(op_desc: &str, nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}",
        header(emoji::WARN, "请确认操作"),
        kv("操作", &text(op_desc)),
        "5 分钟内有效，确认后立即执行。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("✅ 确认执行", format!("ts:a:confirm:{nonce}")),
        ("取消", format!("ts:a:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

pub fn admin_ticket_reply_prompt(ticket_id: i64) -> String {
    format!(
        "{}\n{}",
        header(emoji::TICKET, &format!("回复工单 #{ticket_id}")),
        "请直接发送回复内容（10 分钟内有效）。回复将发送给用户。"
    )
}

pub fn admin_user_tickets(rows: &[(i64, String, String)]) -> String {
    let mut lines = vec![header(emoji::TICKET, "该用户最近工单")];
    if rows.is_empty() {
        lines.push("该用户暂无工单。".to_string());
    } else {
        for (id, status, subject) in rows {
            lines.push(format!(
                "{} {}：{}",
                code(&format!("#{id}")),
                text(status),
                text(subject)
            ));
        }
    }
    lines.join("\n")
}

pub fn admin_export_hint() -> String {
    format!(
        "{}\n{}",
        header(emoji::EXPORT, "导出数据"),
        "用法：/admin export users|orders|checkins 天数（默认 30 天，最多 3650 天）\n导出为 CSV 文件发送到本私聊，最多 10000 行。"
    )
}

pub fn admin_unknown_command(sub: &str) -> String {
    format!(
        "{}\n{}",
        header(emoji::SEARCH, "未知管理命令"),
        format!("未知管理命令 {}，发送 /admin 查看可用命令。", code(sub))
    )
}

pub fn admin_help_user() -> String {
    "查用户：/admin user 邮箱或用户ID（TG 用 tg:数字）\n综合查询：/admin find 邮箱、用户ID、tg:TGID 或 order:订单号".to_string()
}

pub fn admin_help_order() -> String {
    "查订单：/admin order 完整订单号\n支付排查：/admin payment 完整订单号".to_string()
}

pub fn admin_help_marketing() -> String {
    "广播：/admin broadcast 内容（默认关闭，需解锁+确认）\n广播状态：/admin broadcaststatus [广播ID]\n导出：/admin export users|orders|checkins [天数]\n配置备份：/admin backup；恢复：/admin restore JSON\n佣金：/admin commission pending；审核：/admin commission approve 订单ID\nKOL：/admin kol [天数]".to_string()
}

pub fn admin_help_actions() -> String {
    "高危操作（需先 /admin unlock 解锁，再点确认按钮）：\n补余额：/admin balance 用户 金额（元）\n补流量：/admin traffic 用户 流量（GB）\n重置订阅：/admin reset 用户（只重置 token）\n封禁 / 解封：/admin ban 用户、/admin unban 用户\n测试邮件：/admin testmail".to_string()
}

/// Self-service subscription reset: confirm card (5-minute validity),
/// mirroring [`admin_confirm`] but for the user's own token.
pub fn self_reset_confirm(nonce: &str) -> (String, Value) {
    let text = format!(
        "{}\n{}\n{}\n{}",
        header(emoji::WARN, "请确认操作"),
        kv("操作", &text("重置订阅链接")),
        "确认后旧订阅链接立即失效，节点 UUID 不变。",
        "5 分钟内有效，确认后立即执行。",
    );
    let keyboard = inline_keyboard(vec![vec![
        ("✅ 确认重置", format!("ts:self:resetsub:confirm:{nonce}")),
        ("取消", format!("ts:self:resetsub:cancel:{nonce}")),
    ]]);
    (text, keyboard)
}

/// New subscribe link after a self-service reset.
pub fn self_reset_done(sub_url: &str) -> String {
    if sub_url.is_empty() {
        return format!(
            "{}\n旧订阅链接已失效，节点 UUID 不变。\n暂时无法生成新链接，请联系管理员检查订阅地址配置。配置恢复后发送 /getlatesturl 即可获取，无需再次重置。",
            header(emoji::OK, "订阅链接已重置"),
        );
    }
    format!(
        "{}\n{}\n{}\n{}",
        header(emoji::OK, "订阅链接已重置"),
        "旧订阅链接已失效，请使用下方的新链接重新订阅。",
        kv("新订阅链接", &code(sub_url)),
        "节点 UUID 不变，客户端只需更新订阅链接。",
    )
}

/// Self-reset rate limit (1 per hour).
pub fn self_reset_too_frequent() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "操作太频繁"),
        "操作太频繁，请稍后再试。订阅链接 1 小时内最多重置 1 次。",
    )
}

/// Self-reset confirm nonce expired / already claimed / wrong owner.
pub fn self_reset_expired() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "确认已过期"),
        "确认已过期或已被使用，请重新发送 /resetsub。",
    )
}

// ---------------------------------------------------------------------------
// Bot payments (/topup /renew)
// ---------------------------------------------------------------------------

/// Amount picker for /topup.
pub fn topup_choose_amount(balance_cents: i64) -> String {
    format!(
        "{}\n{}\n{}",
        header(emoji::MONEY, "充值余额"),
        kv("当前余额", &format!("{} 元", fmt_money(balance_cents))),
        "请选择充值金额（与网页版一致）。",
    )
}

/// Payment-method picker after an order was created.
pub fn pay_choose_method(trade_no: &str, amount_cents: i64) -> String {
    if amount_cents == 0 {
        return format!(
            "{}\n{}\n应付 0.00 元，确认后完成结算。",
            header(emoji::ORDER, "确认订单"),
            kv("订单号", &code(trade_no))
        );
    }
    format!(
        "{}\n{}\n{}\n{}",
        header(emoji::MONEY, "选择支付方式"),
        kv("订单号", &code(trade_no)),
        kv("应付", &format!("{} 元", fmt_money(amount_cents))),
        "请选择支付方式，确认后生成支付链接。",
    )
}

/// Plan picker for /renew.
pub fn renew_choose_plan() -> String {
    format!(
        "{}\n{}",
        header(emoji::ORDER, "续费套餐"),
        "请选择要购买的套餐。",
    )
}

/// Period picker after a plan was chosen.
pub fn renew_choose_period(plan_name: &str) -> String {
    format!(
        "{}\n{}\n{}",
        header(emoji::ORDER, "选择周期"),
        kv("套餐", &text(plan_name)),
        "请选择购买周期。",
    )
}

/// Redirect-type pay result: the pay link, sent as chat text.
pub fn pay_link(trade_no: &str, amount_cents: i64, method_name: &str) -> String {
    format!(
        "{}\n{}\n{}\n{}\n{}",
        header(emoji::MONEY, "请完成支付"),
        kv("订单号", &code(trade_no)),
        kv("应付", &format!("{} 元", fmt_money(amount_cents))),
        kv("支付方式", &text(method_name)),
        "请在浏览器中打开链接完成支付；支付成功后会有通知。",
    )
}

/// Caption for the QR-code PNG document (pay_type 0).
pub fn pay_qr_caption(trade_no: &str, amount_cents: i64, method_name: &str) -> String {
    format!(
        "请扫码支付\n订单号：{}\n应付：{} 元\n支付方式：{}\n支付成功后会有通知。",
        esc(trade_no),
        fmt_money(amount_cents),
        esc(method_name)
    )
}

/// Zero-amount checkout completed immediately (pay_type -1).
pub fn pay_completed(trade_no: &str) -> String {
    format!(
        "{}\n{}\n{}",
        header(emoji::OK, "支付完成"),
        kv("订单号", &code(trade_no)),
        "订单已完成，无需再支付。",
    )
}

/// No enabled payment method exists.
pub fn no_payment_methods() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "暂无可用支付方式"),
        "管理员尚未开启任何支付方式，请稍后再试或联系管理员。",
    )
}

/// No plan is on sale right now.
pub fn no_plans() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "暂无可购买套餐"),
        "目前没有在售套餐，请稍后再试或联系管理员。",
    )
}

/// The order service is not wired into this Bot process.
pub fn payments_unavailable() -> String {
    format!(
        "{}\n{}",
        header(emoji::PENDING, "支付服务暂不可用"),
        "支付服务暂不可用，请稍后再试或在网页版充值。",
    )
}

// ---------------------------------------------------------------------------
// Group verification
// ---------------------------------------------------------------------------

/// DM sent to a member kicked by group verification: the reason plus
/// where to bind / register. `app_url` may be empty (panel URL unset).
pub fn group_verify_kick_dm(reason: &str, app_url: &str) -> String {
    let mut text = format!(
        "{}\n{}\n{}",
        header(emoji::DENY, "您已被移出群组"),
        text(reason),
        "处理后可重新申请入群。",
    );
    if app_url.trim().is_empty() {
        text.push_str("\n请在 Bot 里发送 /bind 绑定账号，或在网站注册后绑定。");
    } else {
        text.push_str(&format!(
            "\n请先在网站注册 / 绑定账号：{}，然后在 Bot 里发送 /bind 绑定。",
            esc(app_url.trim())
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3_templates_escape_user_controlled_fields() {
        // E3-M6/A3-15: samples, recent_invited, app_url, report
        // dates/note, export kind, pay caption must not inject HTML.
        let evil = "<a href=\"https://evil.example\">x</a>";
        let (alerts, _) = alerts_overview(1, 1, 0, 0, 0, 0, 0, "ok", "ok", &[evil.to_string()]);
        assert!(!alerts.contains("<a href"), "{alerts}");
        let dm = group_verify_kick_dm("reason", evil);
        assert!(!dm.contains("<a href"), "{dm}");
        let report = report_summary("t", evil, evil, 0, 0, 0, 0, 0, 0, 0, 0, Some(evil));
        assert!(!report.contains("<a href"), "{report}");
        let (export, _) = export_preview(evil, 7, "nonce");
        assert!(!export.contains("<a href"), "{export}");
        let caption = pay_qr_caption(evil, 100, evil);
        assert!(!caption.contains("<a href"), "{caption}");
    }

    #[test]
    fn esc_neutralises_html_injection() {
        assert_eq!(
            esc("<b>hi</b> & \"x\""),
            "&lt;b&gt;hi&lt;/b&gt; &amp; \"x\""
        );
        let t = security_notice("a@b.com", "<script>alert(1)</script>", "x");
        assert!(!t.contains("<script>"));
        assert!(t.contains("&lt;script&gt;"));
    }

    #[test]
    fn money_and_gb_formatting() {
        assert_eq!(fmt_money(1234), "12.34");
        assert_eq!(fmt_money(1000), "10.00");
        assert_eq!(fmt_gb(1_073_741_824), "1.00");
        assert_eq!(fmt_gb(1_610_612_736), "1.50");
    }

    #[test]
    fn mb_formatting_for_rewards() {
        assert_eq!(fmt_mb(104_857_600), "100.00");
        assert_eq!(fmt_mb(1_073_741_824), "1024.00");
        assert_eq!(fmt_mb(0), "0.00");
    }

    #[test]
    fn mask_email_matches_original() {
        assert_eq!(mask_email("alice@gmail.com"), "a***@g***");
        // R7/P1-24: malformed input must not echo back unmasked.
        assert_eq!(mask_email("no-at-sign"), "***");
    }

    #[test]
    fn pre_table_aligns_columns() {
        let t = pre_table(&[
            ("注册".to_string(), "10".to_string()),
            ("付款订单".to_string(), "3".to_string()),
        ]);
        assert!(t.starts_with("<pre>"));
        assert!(t.contains("注册  : 10"));
        assert!(t.contains("付款订单: 3"));
    }

    #[test]
    fn ticket_notify_keeps_reply_marker() {
        let (t, _) = ticket_notify_admin(42, "u@x.com", 7, "主题", "内容");
        assert!(t.contains("TS-TICKET#42"));
        assert!(t.contains("📮"));
    }

    #[test]
    fn report_summary_uses_pre_block() {
        let t = report_summary(
            "今日",
            "2026-12-08",
            "2026-12-08",
            5,
            1,
            3,
            2,
            19900,
            1,
            1,
            0,
            None,
        );
        assert!(t.contains("<pre>"));
        assert!(t.contains("实收"));
        assert!(t.contains("199.00"));
    }
}
