//! Telegram Suite configuration: the 36 items from the original
//! TelegramSuite 1.0.1 `config.json`, with identical keys, types and
//! defaults. Values live in the shared settings store under the
//! `telegram_suite_<key>` prefix (same pattern as the subscribe-guard
//! config), so no extra table is needed and the admin page edits them
//! through the normal settings path.
//!
//! `report_chats` is a retired field in the original ("报表推送会话（已
//! 停用）"); it is kept for compatibility and the reports are only ever
//! sent to bound admins' private chats.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::settings::SettingService;

/// One config item's static definition (label/description copied from
/// the original `config.json`; defaults identical).
#[derive(Debug, Clone, Copy)]
pub struct ConfigDef {
    pub key: &'static str,
    pub kind: ConfigKind,
    pub label: &'static str,
    pub description: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum ConfigKind {
    Boolean,
    Number,
    String,
    Text,
}

/// The 36 original config items, in `config.json` order, grouped by the
/// admin page: 基础 (0-5), 通知 (6-13), 签到与排行 (14-25), 奖池
/// (26-29), 报表与告警 (30-33), 广播 (34-35).
pub const CONFIG_DEFS: &[ConfigDef] = &[
    ConfigDef {
        key: "admin_enabled",
        kind: ConfigKind::Boolean,
        label: "启用 /admin 管理",
        description: "仅已绑定 Telegram 的 Xboard 管理员可用；高危操作还需二级密码与按钮确认",
    },
    ConfigDef {
        key: "self_service",
        kind: ConfigKind::Boolean,
        label: "启用用户自助",
        description: "查询账号、节点、邀请、工单和提醒设置；仅私聊可见",
    },
    ConfigDef {
        key: "ticket_notify",
        kind: ConfigKind::Boolean,
        label: "增强工单通知",
        description: "管理员收到可回复的工单通知；建议关闭官方 Telegram 插件的原版工单通知以免重复",
    },
    ConfigDef {
        key: "ticket_image_hosts_enabled",
        kind: ConfigKind::Boolean,
        label: "启用工单图片域名白名单",
        description: "开启时正文图片预览仅认本站 app_url 域名及下方列表里的域名；关闭时任何公开域名都可预览，但仍只认 HTTPS 并拦截 IP/内网地址",
    },
    ConfigDef {
        key: "ticket_image_hosts",
        kind: ConfigKind::Text,
        label: "工单图片允许域名",
        description: "正文中图片预览仅允许本站 app_url 域名及此处附加的 HTTPS 域名，一行一个",
    },
    ConfigDef {
        key: "group_join_url",
        kind: ConfigKind::String,
        label: "用户入群链接",
        description: "私聊 /group 返回的 HTTPS 群组邀请链接",
    },
    ConfigDef {
        key: "notify_staff",
        kind: ConfigKind::Boolean,
        label: "通知工作人员",
        description: "开启后一般运营通知也发给已绑定 TG 的工作人员；/admin 高危操作仍仅限管理员",
    },
    ConfigDef {
        key: "payment_notify",
        kind: ConfigKind::Boolean,
        label: "支付通知",
        description: "支付回调成功时发管理员通知，包含订单和邀请人邮箱",
    },
    ConfigDef {
        key: "order_notify",
        kind: ConfigKind::Boolean,
        label: "开通通知",
        description: "订单完成开通后通知管理员，包含套餐与邀请人邮箱",
    },
    ConfigDef {
        key: "reminder_enabled",
        kind: ConfigKind::Boolean,
        label: "自动到期和流量提醒",
        description: "启用后每日扫描到期前 7/3/1 天及流量 80%/95%；须运行定时任务和投递任务",
    },
    ConfigDef {
        key: "reminder_email",
        kind: ConfigKind::Boolean,
        label: "提醒同时发邮件",
        description: "复用 Xboard SMTP，发送前请确认邮件配置",
    },
    ConfigDef {
        key: "security_tg",
        kind: ConfigKind::Boolean,
        label: "账号安全 TG 通知",
        description: "订阅重置、封禁、密码与绑定变更等事件发给用户及管理员",
    },
    ConfigDef {
        key: "security_email",
        kind: ConfigKind::Boolean,
        label: "账号安全邮件",
        description: "复用 Xboard SMTP；可配置 HTML 模板",
    },
    ConfigDef {
        key: "security_mail_subject",
        kind: ConfigKind::String,
        label: "安全邮件主题",
        description: "变量：{{site}} {{event}} {{email}} {{time}}",
    },
    ConfigDef {
        key: "security_mail_html",
        kind: ConfigKind::Text,
        label: "安全邮件 HTML",
        description: "管理员自定义 HTML；变量：{{site}} {{event}} {{email}} {{detail}} {{time}}",
    },
    ConfigDef {
        key: "checkin_enabled",
        kind: ConfigKind::Boolean,
        label: "每日签到",
        description: "插件直接处理 /checkin；同一天不能重复领取",
    },
    ConfigDef {
        key: "checkin_reward_type",
        kind: ConfigKind::String,
        label: "签到奖励类型",
        description: "traffic=赠送流量 MB，balance=赠送余额元",
    },
    ConfigDef {
        key: "checkin_reward_min",
        kind: ConfigKind::Number,
        label: "签到最小奖励",
        description: "单位按奖励类型；和最大值相同即固定奖励",
    },
    ConfigDef {
        key: "checkin_reward_max",
        kind: ConfigKind::Number,
        label: "签到最大奖励",
        description: "单位按奖励类型；和最小值相同即固定奖励",
    },
    ConfigDef {
        key: "checkin_reward_decimals",
        kind: ConfigKind::Number,
        label: "签到奖励小数位",
        description: "0 至 2 位；流量 MB、余额元",
    },
    ConfigDef {
        key: "engagement_group_whitelist",
        kind: ConfigKind::Text,
        label: "群命令白名单",
        description: "群 chat_id，逗号分隔；留空允许所有群",
    },
    ConfigDef {
        key: "checkin_group_cleanup_seconds",
        kind: ConfigKind::Number,
        label: "签到群回复清理秒数",
        description: "0 不清理；Bot 需要删除群消息权限",
    },
    ConfigDef {
        key: "engagement_enabled",
        kind: ConfigKind::Boolean,
        label: "签到排行扩展",
        description: "独立管理签到记录，增加日周月签到次数榜和流量用量榜",
    },
    ConfigDef {
        key: "engagement_group_chats",
        kind: ConfigKind::Text,
        label: "排行推送群组",
        description: "群 chat_id，逗号分隔；留空仅允许命令查询",
    },
    ConfigDef {
        key: "engagement_group_cleanup_seconds",
        kind: ConfigKind::Number,
        label: "群回复清理秒数",
        description: "0 不清理；需要 Bot 在群内拥有删除消息权限",
    },
    ConfigDef {
        key: "engagement_pin_rank",
        kind: ConfigKind::Boolean,
        label: "自动置顶排行",
        description: "推送榜单后尝试置顶；需要 Bot 在群内拥有置顶权限",
    },
    ConfigDef {
        key: "engagement_summary_enabled",
        kind: ConfigKind::Boolean,
        label: "个人周月奖励总结",
        description: "定期私聊发送签到及奖励总结；须运行定时任务和投递任务",
    },
    ConfigDef {
        key: "jackpot_enabled",
        kind: ConfigKind::Boolean,
        label: "启用签到周期奖池",
        description: "从当期签到用户中随机选一人领取额外奖励，每周期只开奖一次",
    },
    ConfigDef {
        key: "jackpot_period",
        kind: ConfigKind::String,
        label: "奖池周期",
        description: "day / week / month",
    },
    ConfigDef {
        key: "jackpot_reward_type",
        kind: ConfigKind::String,
        label: "奖池奖励类型",
        description: "traffic 为 MB；balance 为元",
    },
    ConfigDef {
        key: "jackpot_reward_amount",
        kind: ConfigKind::Number,
        label: "奖池奖励额度",
        description: "按奖励类型填写 MB 或元，必须大于 0",
    },
    ConfigDef {
        key: "report_enabled",
        kind: ConfigKind::Boolean,
        label: "定时经营报表",
        description: "日周月报和时间段对比；须运行定时任务与投递任务",
    },
    ConfigDef {
        key: "report_chats",
        kind: ConfigKind::Text,
        label: "报表推送会话（已停用）",
        description: "旧配置保留以便兼容；经营报表现仅发送给已绑定管理员的 Telegram 私聊",
    },
    ConfigDef {
        key: "alert_enabled",
        kind: ConfigKind::Boolean,
        label: "异常扫描与告警",
        description: "扫描节点、失败作业、任务心跳和流量异常；须运行定时任务与投递任务",
    },
    ConfigDef {
        key: "alert_traffic_gb",
        kind: ConfigKind::Number,
        label: "单日流量异常阈值 GB",
        description: "用户单日用量达到此值后告警，0 关闭此项",
    },
    ConfigDef {
        key: "broadcast_enabled",
        kind: ConfigKind::Boolean,
        label: "启用广播",
        description: "管理员私聊预览、二级密码确认后分批推送给已绑定用户",
    },
    ConfigDef {
        key: "broadcast_batch_size",
        kind: ConfigKind::Number,
        label: "广播每批人数",
        description: "每分钟处理人数，范围 1-200；依赖投递任务",
    },
    // Fork additions (not part of the original 36): feature switches
    // for the three user-facing additions below (self reset, Bot
    // payments, group verify).
    ConfigDef {
        key: "self_reset_enabled",
        kind: ConfigKind::Boolean,
        label: "允许用户自助重置订阅",
        description: "开启后用户可在 Bot 里用 /resetsub 自助重置订阅链接；1 小时最多 1 次，旧链接立即失效",
    },
    ConfigDef {
        key: "bot_payment_enabled",
        kind: ConfigKind::Boolean,
        label: "Bot 内充值续费",
        description: "开启后用户可在 Bot 里用 /topup 充值余额、/renew 续费套餐；支付走现有订单与网关链路",
    },
    ConfigDef {
        key: "group_verify_enabled",
        kind: ConfigKind::Boolean,
        label: "入群验证",
        description: "开启后新成员进群时核查绑定与订阅状态，不合格踢出；仅对群命令白名单内的群生效，白名单为空则不验证",
    },
    // Fork additions: conversation auto-cleanup (bot + user messages,
    // both deleted after `chat_cleanup_delay_seconds`). Groups: only
    // messages directed at the bot (commands, replies to a bot message)
    // are registered; ordinary chatter between members is never deleted
    // (R-M2).
    ConfigDef {
        key: "chat_cleanup_enabled",
        kind: ConfigKind::Boolean,
        label: "自动清理对话信息",
        description: "开启后按下方延时自动删除机器人与用户在对话里的消息；私聊全部清理，群组只清理发给机器人的消息（命令、回复机器人消息），群成员之间的闲聊不清理；群组需 Bot 是管理员且有删消息权限",
    },
    ConfigDef {
        key: "chat_cleanup_delay_seconds",
        kind: ConfigKind::Number,
        label: "对话清理延时（秒）",
        description: "消息发出后多少秒删除；0 不清理；上限 169200 秒（47 小时，Bot API 只能删 48 小时内的消息）",
    },
];

pub fn config_def(key: &str) -> Option<&'static ConfigDef> {
    CONFIG_DEFS.iter().find(|d| d.key == key)
}

/// Defaults, exactly as in the original `config.json`, except the three
/// traffic reward amounts: the original stored GB (0.1 / 1 / 1) and this
/// fork now stores MB (100 / 1024 / 1024) with identical granted bytes.
/// Stored GB values are converted on first load by
/// [`migrate_reward_units_to_mb`].
pub fn default_value(key: &str) -> Value {
    match key {
        "admin_enabled" => json!(true),
        "self_service" => json!(true),
        "ticket_notify" => json!(true),
        "ticket_image_hosts_enabled" => json!(true),
        "ticket_image_hosts" => json!(""),
        "group_join_url" => json!(""),
        "notify_staff" => json!(false),
        "payment_notify" => json!(true),
        "order_notify" => json!(true),
        "reminder_enabled" => json!(false),
        "reminder_email" => json!(false),
        "security_tg" => json!(true),
        "security_email" => json!(false),
        "security_mail_subject" => json!("{{site}} 账号安全提醒：{{event}}"),
        "security_mail_html" => {
            json!("<h2>{{event}}</h2><p>账号：{{email}}</p><p>{{detail}}</p><p>时间：{{time}}</p>")
        }
        "checkin_enabled" => json!(true),
        "checkin_reward_type" => json!("traffic"),
        "checkin_reward_min" => json!(100),
        "checkin_reward_max" => json!(1024),
        "checkin_reward_decimals" => json!(1),
        "engagement_group_whitelist" => json!(""),
        "checkin_group_cleanup_seconds" => json!(0),
        "engagement_enabled" => json!(true),
        "engagement_group_chats" => json!(""),
        "engagement_group_cleanup_seconds" => json!(0),
        "engagement_pin_rank" => json!(false),
        "engagement_summary_enabled" => json!(false),
        "jackpot_enabled" => json!(false),
        "jackpot_period" => json!("week"),
        "jackpot_reward_type" => json!("traffic"),
        "jackpot_reward_amount" => json!(1024),
        "report_enabled" => json!(false),
        "report_chats" => json!(""),
        "alert_enabled" => json!(false),
        "alert_traffic_gb" => json!(50),
        "broadcast_enabled" => json!(false),
        "broadcast_batch_size" => json!(50),
        // Fork additions (see CONFIG_DEFS).
        "self_reset_enabled" => json!(true),
        "bot_payment_enabled" => json!(true),
        "group_verify_enabled" => json!(false),
        "chat_cleanup_enabled" => json!(false),
        "chat_cleanup_delay_seconds" => json!(300),
        _ => Value::Null,
    }
}

fn setting_key(key: &str) -> String {
    format!("telegram_suite_{key}")
}

/// Bot API 只能删除 48 小时（172800 秒）内发送的消息；对话清理延时
/// 上限留 1 小时余量（47 小时），保证正常到期的登记行一定落在可删
/// 窗口内。超过上限的值保存时会被拒绝（见 [`validate_value`] 与管理端
/// 保存接口的报错），而不是静默截断。
pub const MAX_CHAT_CLEANUP_DELAY_SECS: i64 = 169_200;

/// Bot API 的删除窗口（48 小时）；超过此窗口的消息再也删不掉，清理
/// 任务会直接丢弃这类登记行。
pub const TELEGRAM_DELETE_WINDOW_SECS: i64 = 172_800;

/// Validated, typed view of the 42 settings (36 original + 6 fork
/// additions). Loading never fails: any
/// unreadable or out-of-range value falls back to the original default
/// (same fail-safe posture as the subscribe-guard config loader).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramSuiteConfig {
    pub admin_enabled: bool,
    pub self_service: bool,
    pub ticket_notify: bool,
    pub ticket_image_hosts_enabled: bool,
    pub ticket_image_hosts: String,
    pub group_join_url: String,
    pub notify_staff: bool,
    pub payment_notify: bool,
    pub order_notify: bool,
    pub reminder_enabled: bool,
    pub reminder_email: bool,
    pub security_tg: bool,
    pub security_email: bool,
    pub security_mail_subject: String,
    pub security_mail_html: String,
    pub checkin_enabled: bool,
    pub checkin_reward_type: String,
    pub checkin_reward_min: f64,
    pub checkin_reward_max: f64,
    pub checkin_reward_decimals: i64,
    pub engagement_group_whitelist: String,
    pub checkin_group_cleanup_seconds: i64,
    pub engagement_enabled: bool,
    pub engagement_group_chats: String,
    pub engagement_group_cleanup_seconds: i64,
    pub engagement_pin_rank: bool,
    pub engagement_summary_enabled: bool,
    pub jackpot_enabled: bool,
    pub jackpot_period: String,
    pub jackpot_reward_type: String,
    pub jackpot_reward_amount: f64,
    pub report_enabled: bool,
    pub report_chats: String,
    pub alert_enabled: bool,
    pub alert_traffic_gb: f64,
    pub broadcast_enabled: bool,
    pub broadcast_batch_size: i64,
    // Fork additions (see CONFIG_DEFS).
    pub self_reset_enabled: bool,
    pub bot_payment_enabled: bool,
    pub group_verify_enabled: bool,
    pub chat_cleanup_enabled: bool,
    pub chat_cleanup_delay_seconds: i64,
}

impl Default for TelegramSuiteConfig {
    fn default() -> Self {
        serde_json::from_value(Self::default_json()).expect("defaults are valid")
    }
}

impl TelegramSuiteConfig {
    pub fn default_json() -> Value {
        let mut map = serde_json::Map::new();
        for def in CONFIG_DEFS {
            map.insert(def.key.to_string(), default_value(def.key));
        }
        Value::Object(map)
    }

    /// Raw map of all 42 values (for the admin page and backup/restore).
    pub fn to_map(&self) -> serde_json::Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    }

    /// Reward type normalised to `traffic` | `balance` (original:
    /// anything other than `balance` is treated as `traffic`).
    pub fn checkin_type(&self) -> &'static str {
        if self
            .checkin_reward_type
            .trim()
            .eq_ignore_ascii_case("balance")
        {
            "balance"
        } else {
            "traffic"
        }
    }

    pub fn jackpot_type(&self) -> &'static str {
        if self
            .jackpot_reward_type
            .trim()
            .eq_ignore_ascii_case("balance")
        {
            "balance"
        } else {
            "traffic"
        }
    }

    /// Jackpot cycle normalised to `day` | `week` | `month` (default week).
    pub fn jackpot_cycle(&self) -> &'static str {
        match self.jackpot_period.trim().to_ascii_lowercase().as_str() {
            "day" => "day",
            "month" => "month",
            _ => "week",
        }
    }

    /// Parse a comma/whitespace-separated chat-id list (original splits
    /// on `[\s,;]+`); invalid entries are dropped.
    pub fn chat_id_list(raw: &str) -> Vec<i64> {
        // E7-P2-27: dedup, first-seen order.
        let mut seen = std::collections::HashSet::new();
        raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter_map(|s| s.parse::<i64>().ok())
            .filter(|v| *v != 0 && seen.insert(*v))
            .collect()
    }

    pub fn group_whitelist(&self) -> Vec<i64> {
        Self::chat_id_list(&self.engagement_group_whitelist)
    }

    pub fn rank_push_chats(&self) -> Vec<i64> {
        Self::chat_id_list(&self.engagement_group_chats)
    }

    /// Effective chat-cleanup delay: `Some(seconds)` only when the
    /// switch is on and the delay is positive; `None` means "do not
    /// clean" (switch off, or delay 0). The delay is already bounded
    /// by [`MAX_CHAT_CLEANUP_DELAY_SECS`] at save time.
    pub fn chat_cleanup_delay(&self) -> Option<i64> {
        if self.chat_cleanup_enabled && self.chat_cleanup_delay_seconds > 0 {
            Some(
                self.chat_cleanup_delay_seconds
                    .min(MAX_CHAT_CLEANUP_DELAY_SECS),
            )
        } else {
            None
        }
    }

    /// UA blacklist keywords are NOT part of this plugin (they belong to
    /// subscription risk control); kept here only as a reminder that the
    /// suite must not invent one.
    pub fn image_hosts(&self) -> Vec<String> {
        self.ticket_image_hosts
            .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    }
}

/// Clamp + validate one raw JSON value against its definition. Returns
/// `None` when the value is unusable (caller keeps the current value).
pub fn validate_value(def: &ConfigDef, value: &Value) -> Option<Value> {
    match def.kind {
        ConfigKind::Boolean => match value {
            Value::Bool(b) => Some(json!(*b)),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(json!(true)),
                "0" | "false" | "no" | "off" => Some(json!(false)),
                _ => None,
            },
            Value::Number(n) => n.as_i64().map(|v| json!(v != 0)),
            _ => None,
        },
        ConfigKind::Number => {
            let n = value.as_f64()?;
            if !n.is_finite() {
                return None;
            }
            let clamped = match def.key {
                // Reward amounts are MB now (were GB); the numeric range
                // is unchanged, only the unit moved.
                "checkin_reward_min" | "checkin_reward_max" => n.clamp(0.0, 10000.0),
                "checkin_reward_decimals" => n.clamp(0.0, 2.0).round(),
                "checkin_group_cleanup_seconds" | "engagement_group_cleanup_seconds" => {
                    n.clamp(0.0, 600.0).round()
                }
                // Chat cleanup delay: negative clamps to 0 (off); over
                // the 47-hour cap is rejected outright (the caller
                // reports the reason) instead of silently truncated.
                "chat_cleanup_delay_seconds" => {
                    if n > MAX_CHAT_CLEANUP_DELAY_SECS as f64 {
                        return None;
                    }
                    n.clamp(0.0, MAX_CHAT_CLEANUP_DELAY_SECS as f64).round()
                }
                "jackpot_reward_amount" => n.clamp(0.0, 10000.0),
                "alert_traffic_gb" => n.clamp(0.0, 100000.0),
                "broadcast_batch_size" => n.clamp(1.0, 200.0).round(),
                _ => n,
            };
            // Integer-valued keys must serialise as JSON integers: the
            // config struct holds them as i64 and serde_json rejects a
            // float (e.g. 30.0) for an integer field, which would make
            // the whole load fall back to defaults.
            if matches!(
                def.key,
                "checkin_reward_decimals"
                    | "checkin_group_cleanup_seconds"
                    | "engagement_group_cleanup_seconds"
                    | "chat_cleanup_delay_seconds"
                    | "broadcast_batch_size"
            ) {
                return Some(json!(clamped as i64));
            }
            Some(json!(clamped))
        }
        ConfigKind::String => {
            let s = value.as_str()?;
            if s.chars().count() > 1000 {
                return None;
            }
            // Enum-like string keys are normalised to the original's
            // accepted values; anything else falls back to default.
            match def.key {
                "checkin_reward_type" | "jackpot_reward_type" => {
                    let t = s.trim().to_ascii_lowercase();
                    if t == "balance" {
                        Some(json!("balance"))
                    } else {
                        Some(json!("traffic"))
                    }
                }
                "jackpot_period" => {
                    let t = s.trim().to_ascii_lowercase();
                    if matches!(t.as_str(), "day" | "week" | "month") {
                        Some(json!(t))
                    } else {
                        Some(json!("week"))
                    }
                }
                _ => Some(json!(s)),
            }
        }
        ConfigKind::Text => {
            let s = value.as_str()?;
            if s.chars().count() > 15000 {
                return None;
            }
            Some(json!(s))
        }
    }
}

/// Marker recording that stored traffic reward amounts are already MB
/// (see [`migrate_reward_units_to_mb`]). It is a plain settings key, not
/// one of the 42 config items, so config save/backup never touches it.
const REWARD_UNIT_MARKER_KEY: &str = "telegram_suite_reward_unit";
const REWARD_UNIT_MB: &str = "mb";

/// One-time migration of stored traffic reward amounts from GB to MB.
///
/// Stored `checkin_reward_min` / `checkin_reward_max` /
/// `jackpot_reward_amount` were GB; they are now MB, so traffic-typed
/// values are multiplied by 1024 (0.1 GB -> 102.4 MB, 1 GB -> 1024 MB)
/// and the marker is recorded. Balance-typed amounts (yuan) are
/// untouched, as are missing or unparsable values (loading then falls
/// back to the new MB defaults).
///
/// The migrated values and the marker are written in a single
/// `save_batch` call (one upsert statement), so a concurrent reader
/// either sees the old values without the marker or the new values with
/// it — the migration can never run twice on the same value.
/// Best-effort: any failure leaves the values as-is and the next load
/// retries; a failed migration never breaks config loading.
pub async fn migrate_reward_units_to_mb(settings: &SettingService) {
    // E7-P2-8: serialize concurrent loaders in-process and
    // re-check the marker inside the lock (two loaders could both
    // read GB values and double-multiply). Multi-instance still
    // relies on the single save_batch; noted in round-7 report.
    static MIGRATE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = MIGRATE_LOCK.lock().await;
    let marker = settings
        .get_opt_string(REWARD_UNIT_MARKER_KEY)
        .await
        .ok()
        .flatten();
    if marker.as_deref() == Some(REWARD_UNIT_MB) {
        return;
    }
    let mut entries: HashMap<String, Value> = HashMap::new();
    for (amount_key, type_key) in [
        ("checkin_reward_min", "checkin_reward_type"),
        ("checkin_reward_max", "checkin_reward_type"),
        ("jackpot_reward_amount", "jackpot_reward_type"),
    ] {
        // Absent type defaults to traffic (same as the config loader).
        let is_traffic = settings
            .get_opt_string(&setting_key(type_key))
            .await
            .ok()
            .flatten()
            .map(|t| !t.trim().eq_ignore_ascii_case("balance"))
            .unwrap_or(true);
        if !is_traffic {
            continue;
        }
        let Some(raw) = settings
            .get_opt_string(&setting_key(amount_key))
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let Ok(old) = raw.trim().parse::<f64>() else {
            continue;
        };
        if !old.is_finite() {
            continue;
        }
        // Keep the migrated value inside the new MB clamp range.
        let migrated = (old * 1024.0).clamp(0.0, 10000.0);
        entries.insert(setting_key(amount_key), json!(migrated));
    }
    entries.insert(REWARD_UNIT_MARKER_KEY.to_string(), json!(REWARD_UNIT_MB));
    let _ = settings.save_batch(&entries).await;
}

/// Loads the full config from settings (never fails; bad values fall
/// back to the original defaults).
pub async fn load_config(settings: &SettingService) -> TelegramSuiteConfig {
    // One-time GB -> MB migration of stored reward amounts (best-effort;
    // a no-op once the marker is recorded).
    migrate_reward_units_to_mb(settings).await;
    let mut map = serde_json::Map::new();
    for def in CONFIG_DEFS {
        let key = setting_key(def.key);
        let value = match def.kind {
            ConfigKind::Boolean => {
                let d = default_value(def.key).as_bool().unwrap_or(false);
                settings
                    .get_bool(&key, d)
                    .await
                    .map(|v| json!(v))
                    .unwrap_or_else(|_| default_value(def.key))
            }
            ConfigKind::Number => {
                // The default goes through validate_value too: integer
                // keys (broadcast_batch_size et al.) must be JSON
                // integers, or the struct deserialisation below fails
                // and the whole config falls back to defaults.
                let dflt = validate_value(def, &default_value(def.key))
                    .unwrap_or_else(|| default_value(def.key));
                match settings.get_string(&key, "").await {
                    Ok(s) if !s.trim().is_empty() => s
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .and_then(|v| validate_value(def, &json!(v)))
                        .unwrap_or_else(|| dflt.clone()),
                    _ => dflt,
                }
            }
            // R7/E-M28: a stored empty string is a deliberate clear
            // (e.g. security_mail_html) — only an ABSENT key defaults.
            _ => match settings.get_opt_string(&key).await {
                Ok(Some(s)) => json!(s),
                _ => default_value(def.key),
            },
        };
        map.insert(def.key.to_string(), value);
    }
    serde_json::from_value(Value::Object(map)).unwrap_or_default()
}

/// Saves the supplied subset (unknown keys and invalid values are
/// ignored, exactly like the original backup/restore whitelist).
pub async fn save_config(
    settings: &SettingService,
    values: &serde_json::Map<String, Value>,
) -> AppResult<Vec<String>> {
    // R7/E-M26/E-M28: cross-field reward range check against the
    // effective (stored-or-incoming) values.
    let current = load_config(settings).await;
    let eff_min = values
        .get("checkin_reward_min")
        .and_then(Value::as_f64)
        .unwrap_or(current.checkin_reward_min);
    let eff_max = values
        .get("checkin_reward_max")
        .and_then(Value::as_f64)
        .unwrap_or(current.checkin_reward_max);
    if eff_min > eff_max {
        return Err(AppError::validation("签到奖励最小值不能大于最大值"));
    }
    // R7/E-M28: one atomic save_batch instead of per-key writes that
    // could leave a half-applied config on failure.
    let mut entries: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut saved = Vec::new();
    for (key, raw) in values {
        let Some(def) = config_def(key) else { continue };
        let Some(valid) = validate_value(def, raw) else {
            continue;
        };
        let stored = match def.kind {
            ConfigKind::Boolean => json!(valid.as_bool().unwrap_or(false)),
            ConfigKind::Number => valid,
            _ => valid,
        };
        entries.insert(setting_key(key), stored);
        saved.push(key.clone());
    }
    if !entries.is_empty() {
        settings.save_batch(&entries).await.map_err(|e| {
            AppError::Internal(anyhow::anyhow!("保存 Telegram Suite 配置失败：{e}"))
        })?;
    }
    Ok(saved)
}

/// Validates a backup/restore payload (`{"format": "telegram_suite_config_v1",
/// "values": {...}}`). Returns the validated subset or an error string.
/// Security keys are never part of the 36 items and are rejected outright.
pub fn validate_restore(payload: &Value) -> Result<serde_json::Map<String, Value>, String> {
    let format = payload.get("format").and_then(Value::as_str).unwrap_or("");
    if format != "telegram_suite_config_v1" {
        return Err("备份格式无效，只接受本插件导出的安全配置。".to_string());
    }
    let values = payload
        .get("values")
        .and_then(Value::as_object)
        .ok_or_else(|| "备份中没有 values。".to_string())?;
    if values.is_empty() {
        return Err("备份中没有可恢复的配置项。".to_string());
    }
    let mut out = serde_json::Map::new();
    for (key, raw) in values {
        if matches!(key.as_str(), "admin_password_hash" | "telegram_bot_token") {
            return Err(format!("备份包含不允许恢复的键：{key}"));
        }
        let Some(def) = config_def(key) else {
            return Err(format!("备份包含未知配置项：{key}"));
        };
        let Some(valid) = validate_value(def, raw) else {
            return Err(format!("配置项 {key} 的值无效。"));
        };
        out.insert(key.clone(), valid);
    }
    if let (Some(min), Some(max)) = (
        out.get("checkin_reward_min").and_then(Value::as_f64),
        out.get("checkin_reward_max").and_then(Value::as_f64),
    ) && min > max
    {
        return Err("签到奖励最小值不能大于最大值。".to_string());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::settings::{SettingService, SettingStore};

    /// In-memory settings store for config tests.
    struct MemStore {
        rows: Mutex<HashMap<String, Option<String>>>,
    }

    impl SettingStore for MemStore {
        fn load_from_cache(
            &self,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<HashMap<String, String>>>> + Send + '_>>
        {
            Box::pin(async { Ok(None) })
        }
        fn save_to_cache(
            &self,
            _raw: &HashMap<String, String>,
        ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn invalidate_cache(&self) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn load_all_from_db(
            &self,
        ) -> Pin<Box<dyn Future<Output = AppResult<HashMap<String, Option<String>>>> + Send + '_>>
        {
            let m = self.rows.lock().unwrap().clone();
            Box::pin(async move { Ok(m) })
        }
        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
            let mut m = self.rows.lock().unwrap();
            for (k, v) in entries {
                m.insert(k.clone(), v.clone());
            }
            Box::pin(async { Ok(()) })
        }
        fn delete_entry(
            &self,
            name: &str,
        ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
            self.rows.lock().unwrap().remove(name);
            Box::pin(async { Ok(()) })
        }
    }

    fn mem_settings() -> SettingService {
        SettingService::with_store(
            Arc::new(MemStore {
                rows: Mutex::new(HashMap::new()),
            }),
            Duration::from_secs(60),
        )
    }

    #[test]
    fn defaults_match_original_config_json() {
        // (Length is asserted in `new_feature_switches_defaults`.)
        let cfg = TelegramSuiteConfig::default();
        assert!(cfg.admin_enabled);
        assert!(cfg.self_service);
        assert!(cfg.ticket_notify);
        assert!(!cfg.notify_staff);
        assert!(cfg.payment_notify);
        assert!(cfg.order_notify);
        assert!(!cfg.reminder_enabled);
        assert!(!cfg.reminder_email);
        assert!(cfg.security_tg);
        assert!(!cfg.security_email);
        assert_eq!(
            cfg.security_mail_subject,
            "{{site}} 账号安全提醒：{{event}}"
        );
        assert!(cfg.checkin_enabled);
        assert_eq!(cfg.checkin_reward_type, "traffic");
        // Reward defaults are MB now (were 0.1 / 1 GB); granted bytes
        // are identical (100 MB = 0.1 GB, 1024 MB = 1 GB).
        assert!((cfg.checkin_reward_min - 100.0).abs() < f64::EPSILON);
        assert!((cfg.checkin_reward_max - 1024.0).abs() < f64::EPSILON);
        assert_eq!(cfg.checkin_reward_decimals, 1);
        assert!(cfg.engagement_enabled);
        assert!(!cfg.engagement_pin_rank);
        assert!(!cfg.engagement_summary_enabled);
        assert!(!cfg.jackpot_enabled);
        assert_eq!(cfg.jackpot_period, "week");
        assert_eq!(cfg.jackpot_reward_type, "traffic");
        assert!((cfg.jackpot_reward_amount - 1024.0).abs() < f64::EPSILON);
        assert!(!cfg.report_enabled);
        assert!(!cfg.alert_enabled);
        assert!((cfg.alert_traffic_gb - 50.0).abs() < f64::EPSILON);
        assert!(!cfg.broadcast_enabled);
        assert_eq!(cfg.broadcast_batch_size, 50);
    }

    #[test]
    fn validate_clamps_ranges_like_original() {
        let def = config_def("broadcast_batch_size").unwrap();
        assert_eq!(validate_value(def, &json!(500)), Some(json!(200)));
        assert_eq!(validate_value(def, &json!(0)), Some(json!(1)));
        let def = config_def("checkin_reward_decimals").unwrap();
        assert_eq!(validate_value(def, &json!(9)), Some(json!(2)));
        let def = config_def("jackpot_period").unwrap();
        assert_eq!(validate_value(def, &json!("year")), Some(json!("week")));
        let def = config_def("admin_enabled").unwrap();
        assert_eq!(validate_value(def, &json!("yes")), Some(json!(true)));
        assert_eq!(validate_value(def, &json!("maybe")), None);
        // Unknown keys are rejected by the restore validator.
        assert!(
            validate_restore(
                &json!({"format": "telegram_suite_config_v1", "values": {"nope": true}})
            )
            .is_err()
        );
        assert!(validate_restore(&json!({"format": "other", "values": {}})).is_err());
        let ok = validate_restore(
            &json!({"format": "telegram_suite_config_v1", "values": {"broadcast_batch_size": 30}}),
        )
        .unwrap();
        assert_eq!(ok["broadcast_batch_size"], json!(30));
    }

    /// Fork additions: the four feature switches (self reset, Bot
    /// payments, group verify, ticket image-host allowlist) default to
    /// on / on / off / on, are present in CONFIG_DEFS as Booleans, and
    /// are accepted by the backup validator. Pure (no settings harness):
    /// the save/load round-trip for these keys flows through the same
    /// `save_config`/`load_config` path covered by
    /// `save_load_and_restore_roundtrip`.
    #[test]
    fn new_feature_switches_defaults() {
        assert_eq!(CONFIG_DEFS.len(), 42);
        let cfg = TelegramSuiteConfig::default();
        assert!(cfg.self_reset_enabled);
        assert!(cfg.bot_payment_enabled);
        assert!(!cfg.group_verify_enabled);
        assert!(cfg.ticket_image_hosts_enabled);
        for (key, default) in [
            ("self_reset_enabled", json!(true)),
            ("bot_payment_enabled", json!(true)),
            ("group_verify_enabled", json!(false)),
            ("ticket_image_hosts_enabled", json!(true)),
        ] {
            assert_eq!(default_value(key), default);
            let def = config_def(key).expect("switch is in CONFIG_DEFS");
            assert!(matches!(def.kind, ConfigKind::Boolean));
        }
        let backup = json!({
            "format": "telegram_suite_config_v1",
            "values": {
                "self_reset_enabled": false,
                "bot_payment_enabled": false,
                "group_verify_enabled": true,
            },
        });
        let validated = validate_restore(&backup).unwrap();
        assert_eq!(validated["self_reset_enabled"], json!(false));
        assert_eq!(validated["bot_payment_enabled"], json!(false));
        assert_eq!(validated["group_verify_enabled"], json!(true));
    }

    /// Chat cleanup: off by default, 300s delay; the delay is rejected
    /// above the 47-hour cap (never silently truncated), 0 disables
    /// cleanup, and `chat_cleanup_delay()` gates on the switch.
    #[test]
    fn chat_cleanup_defaults_and_delay_validation() {
        let cfg = TelegramSuiteConfig::default();
        assert!(!cfg.chat_cleanup_enabled);
        assert_eq!(cfg.chat_cleanup_delay_seconds, 300);
        assert_eq!(cfg.chat_cleanup_delay(), None);
        let def = config_def("chat_cleanup_delay_seconds").unwrap();
        assert!(matches!(def.kind, ConfigKind::Number));
        // Over the cap: rejected (the save endpoint reports the reason).
        assert_eq!(
            validate_value(def, &json!(MAX_CHAT_CLEANUP_DELAY_SECS + 1)),
            None
        );
        assert_eq!(validate_value(def, &json!(172800)), None);
        // At the cap and below: accepted as integers; negative clamps to 0.
        assert_eq!(
            validate_value(def, &json!(MAX_CHAT_CLEANUP_DELAY_SECS)),
            Some(json!(MAX_CHAT_CLEANUP_DELAY_SECS))
        );
        assert_eq!(validate_value(def, &json!(300)), Some(json!(300)));
        assert_eq!(validate_value(def, &json!(0)), Some(json!(0)));
        assert_eq!(validate_value(def, &json!(-5)), Some(json!(0)));
        // Non-numeric is rejected like any other number key.
        assert_eq!(validate_value(def, &json!("soon")), None);
        // Enabled + positive delay yields the delay; off or 0 yields None.
        let mut on = TelegramSuiteConfig {
            chat_cleanup_enabled: true,
            ..Default::default()
        };
        assert_eq!(on.chat_cleanup_delay(), Some(300));
        on.chat_cleanup_delay_seconds = 0;
        assert_eq!(on.chat_cleanup_delay(), None);
        // Backup/restore accepts the new keys and rejects an over-cap value.
        let ok = validate_restore(&json!({
            "format": "telegram_suite_config_v1",
            "values": {"chat_cleanup_enabled": true, "chat_cleanup_delay_seconds": 600},
        }))
        .unwrap();
        assert_eq!(ok["chat_cleanup_enabled"], json!(true));
        assert_eq!(ok["chat_cleanup_delay_seconds"], json!(600));
        assert!(
            validate_restore(&json!({
                "format": "telegram_suite_config_v1",
                "values": {"chat_cleanup_delay_seconds": 999999},
            }))
            .is_err()
        );
    }

    #[test]
    fn chat_id_list_parsing() {
        assert_eq!(
            TelegramSuiteConfig::chat_id_list("-100123, 456;789"),
            vec![-100123, 456, 789]
        );
        assert!(TelegramSuiteConfig::chat_id_list("").is_empty());
        assert_eq!(TelegramSuiteConfig::chat_id_list("abc, 12"), vec![12]);
    }

    /// Save -> load roundtrip through an in-memory settings store, plus a
    /// backup/restore roundtrip (the same path the admin page and the
    /// `/admin backup` Bot command use).
    #[tokio::test]
    async fn save_load_and_restore_roundtrip() {
        let settings = mem_settings();
        // First load runs the (no-op) GB -> MB migration and records the
        // marker, exactly like the first load after deploy; later saves
        // are then already MB and must not be migrated.
        let _ = load_config(&settings).await;
        let mut values = serde_json::Map::new();
        values.insert("broadcast_batch_size".to_string(), json!(30));
        values.insert("checkin_reward_min".to_string(), json!(500));
        values.insert("jackpot_period".to_string(), json!("month"));
        values.insert("unknown_key".to_string(), json!(true));
        let saved = save_config(&settings, &values).await.unwrap();
        assert!(saved.contains(&"broadcast_batch_size".to_string()));
        assert!(saved.contains(&"jackpot_period".to_string()));
        assert!(!saved.contains(&"unknown_key".to_string()));
        let cfg = load_config(&settings).await;
        assert_eq!(cfg.broadcast_batch_size, 30);
        assert!((cfg.checkin_reward_min - 500.0).abs() < f64::EPSILON);
        assert_eq!(cfg.jackpot_period, "month");
        // Defaults survive for untouched keys (MB defaults for rewards).
        assert_eq!(cfg.alert_traffic_gb, 50.0);
        assert!((cfg.checkin_reward_max - 1024.0).abs() < f64::EPSILON);
        // Backup/restore roundtrip over the saved values.
        let backup = json!({
            "format": "telegram_suite_config_v1",
            "values": cfg.to_map(),
        });
        let validated = validate_restore(&backup).unwrap();
        assert_eq!(validated["broadcast_batch_size"], json!(30));
        assert_eq!(validated["jackpot_period"], json!("month"));
        // A restore must never smuggle the secondary password or token.
        let bad = json!({
            "format": "telegram_suite_config_v1",
            "values": { "admin_password_hash": "x" },
        });
        assert!(validate_restore(&bad).is_err());
    }

    /// GB -> MB migration: stored traffic rewards are multiplied by 1024
    /// once (0.1 GB -> 102.4 MB, 1 GB -> 1024 MB), balance amounts are
    /// untouched, and a second load does not migrate again.
    #[tokio::test]
    async fn reward_units_migrate_gb_to_mb_once() {
        let settings = mem_settings();
        // Values as the old (GB) code stored them.
        settings
            .set("telegram_suite_checkin_reward_type", json!("traffic"))
            .await
            .unwrap();
        settings
            .set("telegram_suite_checkin_reward_min", json!("0.1"))
            .await
            .unwrap();
        settings
            .set("telegram_suite_checkin_reward_max", json!("1"))
            .await
            .unwrap();
        settings
            .set("telegram_suite_jackpot_reward_type", json!("balance"))
            .await
            .unwrap();
        settings
            .set("telegram_suite_jackpot_reward_amount", json!("5"))
            .await
            .unwrap();

        let cfg = load_config(&settings).await;
        assert!((cfg.checkin_reward_min - 102.4).abs() < 1e-9);
        assert!((cfg.checkin_reward_max - 1024.0).abs() < f64::EPSILON);
        // Balance amount (yuan) is untouched by the migration.
        assert!((cfg.jackpot_reward_amount - 5.0).abs() < f64::EPSILON);

        // The stored values were rewritten and the marker recorded...
        assert_eq!(
            settings
                .get_opt_string("telegram_suite_checkin_reward_min")
                .await
                .unwrap()
                .as_deref(),
            Some("102.4")
        );
        assert_eq!(
            settings
                .get_opt_string(REWARD_UNIT_MARKER_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("mb")
        );

        // ...so a second load migrates nothing (no 1024x shrink twice).
        let cfg2 = load_config(&settings).await;
        assert!((cfg2.checkin_reward_min - 102.4).abs() < 1e-9);
        assert!((cfg2.checkin_reward_max - 1024.0).abs() < f64::EPSILON);
        assert!((cfg2.jackpot_reward_amount - 5.0).abs() < f64::EPSILON);
    }

    /// Fresh store (nothing saved yet): first load records the marker and
    /// serves the new MB defaults.
    #[tokio::test]
    async fn reward_units_fresh_store_serves_mb_defaults() {
        let settings = mem_settings();
        let cfg = load_config(&settings).await;
        assert!((cfg.checkin_reward_min - 100.0).abs() < f64::EPSILON);
        assert!((cfg.checkin_reward_max - 1024.0).abs() < f64::EPSILON);
        assert!((cfg.jackpot_reward_amount - 1024.0).abs() < f64::EPSILON);
        assert_eq!(
            settings
                .get_opt_string(REWARD_UNIT_MARKER_KEY)
                .await
                .unwrap()
                .as_deref(),
            Some("mb")
        );
    }
}
