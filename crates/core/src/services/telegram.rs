use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use dashmap::DashMap;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use crate::crypto::constant_time_eq_str;
use crate::db::pg_kv_set_nx;
use crate::error::{AppError, AppResult};
use crate::models::{Order, Payment, Plan, Ticket, User};
use crate::plugins::is_enabled_or_default;
use crate::redis_pool::RuntimeRedisCache;
use crate::security::{origin_url, validate_public_http_url};
use crate::services::mail::MailService;
use crate::services::order::OrderService;
use crate::services::random_hex_32;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::settings::SettingService;

/// Round-10 E10-P2-1: legacy reply routing accepts ONLY the
/// first non-empty line as the heading (`TS-TICKET#id` whole line,
/// `📮 …工单提醒… #id`, or `工单ID: id`). List messages and
/// user subject/body lines later in the message can no longer
/// impersonate a ticket heading (the old any-line anchor +
/// whole-text capture could be crossed by a forged subject).
pub fn parse_legacy_ticket_reply_id(reply_text: &str) -> Option<i64> {
    let line = reply_text.lines().map(str::trim).find(|l| !l.is_empty())?;
    if let Some(rest) = line.strip_prefix("TS-TICKET#")
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        return rest.parse().ok();
    }
    if let Some(rest) = line
        .strip_prefix("工单ID:")
        .or_else(|| line.strip_prefix("工单ID："))
    {
        // Round-11 E observation: whole-line strict -- "工单ID: 9abc"
        // is not a heading for ticket 9.
        let rest = rest.trim();
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.parse().ok();
        }
        return None;
    }
    if line.starts_with('📮') && line.contains("工单提醒") {
        // Exactly one '#', digits to end of line: "#42#99" and
        // "#42abc" do not route.
        let mut hashes = line.match_indices('#');
        let (hash, _) = hashes.next()?;
        if hashes.next().is_some() {
            return None;
        }
        let rest = line[hash + 1..].trim();
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.parse().ok();
        }
    }
    None
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Logs (once per process) that Telegram webhook deliveries are protected only by
/// the legacy `md5(bot_token)` query param because no `telegram_webhook_secret` is
/// registered (F-26). The operator should run `setWebhook` so a 256-bit secret is
/// generated and the MD5 fallback is no longer the gate.
fn warn_no_webhook_secret_once() {
    static WARN_ONCE: std::sync::Once = std::sync::Once::new();
    WARN_ONCE.call_once(|| {
        warn!(
            "Telegram webhook has no telegram_webhook_secret configured; deliveries are \
             authenticated only by the deprecated md5(bot_token) query param — run \
             setTelegramWebhook to register a secret token"
        );
    });
}

/// Decoupled ticket reply callback for Telegram reply-to-message ticket workflow.
pub trait TelegramTicketReplier: Send + Sync {
    fn reply_ticket<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        admin_user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Creates a user ticket from the Telegram Suite (`/ticketnew`).
    /// Default impl reports "not supported" so existing repliers
    /// (e.g. AdminOpsService, which only needs admin replies) keep
    /// compiling; `TicketService` overrides it.
    fn create_ticket<'a>(
        &'a self,
        _user_id: i64,
        _subject: &'a str,
        _message: &'a str,
    ) -> BoxFuture<'a, AppResult<Ticket>> {
        Box::pin(async { Err(AppError::validation("工单创建未配置")) })
    }

    /// User reply to their own ticket (`/ticket ID 内容`, reply-to-message).
    fn reply_ticket_as_user<'a>(
        &'a self,
        _ticket_id: i64,
        _message: &'a str,
        _user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async { Err(AppError::validation("工单回复未配置")) })
    }

    /// Admin reply carrying stored ticket-image URLs (`images` column).
    /// Default keeps the image reachable via markdown in the body so
    /// repliers without image-column support still render it.
    fn reply_ticket_with_images<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        images: Vec<String>,
        admin_user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let body = append_image_markdown(message, &images);
            self.reply_ticket(ticket_id, &body, admin_user_id).await
        })
    }

    /// User reply carrying stored ticket-image URLs. Default as above.
    fn reply_ticket_as_user_with_images<'a>(
        &'a self,
        ticket_id: i64,
        message: &'a str,
        images: Vec<String>,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let body = append_image_markdown(message, &images);
            self.reply_ticket_as_user(ticket_id, &body, user_id).await
        })
    }
}

/// Body plus `![image](url)` lines for stored ticket images.
pub fn append_image_markdown(message: &str, images: &[String]) -> String {
    let mut body = message.trim().to_string();
    for url in images {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("![image]({url})"));
    }
    body
}

/// Strict shape for a Bot API `file_path` (`photos/file_123.jpg`):
/// relative, no traversal, no scheme/host smuggling into the file URL.
pub fn valid_telegram_file_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && !path.starts_with('/')
        && !path.contains("..")
        && !path.contains('\\')
        && !path.contains("://")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'))
}

/// Escapes legacy Telegram Markdown special characters (`Helper::escapeMarkdown`).
pub fn escape_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        if matches!(ch, '_' | '*' | '[' | ']' | '`' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Formats bytes to GB with 2 decimal places using exact integer math.
pub fn bytes_to_gb_string(bytes: i64) -> String {
    let neg = bytes < 0;
    let abs = bytes.unsigned_abs();
    const GB: u128 = 1_073_741_824;
    let hundredths = (u128::from(abs) * 100 + GB / 2) / GB;
    let whole = hundredths / 100;
    let frac = hundredths % 100;
    if neg {
        format!("-{whole}.{frac:02}")
    } else {
        format!("{whole}.{frac:02}")
    }
}

/// Formats cents (`i64`) to yuan string (`1234 -> "12.34"`, `1000 -> "10.00"`).
pub use crate::payments::format_cents_fixed_2 as cents_to_yuan_string;

fn receipt_amount(principal: i64, handling: Option<i64>) -> String {
    let amount = cents_to_yuan_string(principal);
    let Some(fee) = handling.filter(|&n| n != 0) else {
        return format!("{amount}元");
    };
    format!(
        "{}元（订单金额{amount}元，手续费{}元）",
        cents_to_yuan_string(principal.saturating_add(fee)),
        cents_to_yuan_string(fee),
    )
}

/// Extracts subscription token from either `?token=<tok>` or the final path segment (`Plugin::extractTokenFromUrl`).
pub fn extract_subscribe_token_from_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        for (k, v) in parsed.query_pairs() {
            if k == "token" && !v.trim().is_empty() {
                return Some(v.into_owned());
            }
        }
        if let Some(last) = parsed
            .path_segments()
            .and_then(|mut segs| segs.rfind(|s| !s.is_empty()))
        {
            return Some(last.to_string());
        }
    }
    // Fallback: relative path or bare token
    if let Some((_, query)) = trimmed.split_once('?') {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "token"
                && !v.trim().is_empty()
            {
                return Some(v.trim().to_string());
            }
        }
    }
    let last = trimmed.trim_end_matches('/').rsplit('/').next()?.trim();
    if last.is_empty() {
        None
    } else {
        Some(last.to_string())
    }
}

/// Default Telegram Bot command list (`plugins-core/Telegram/Plugin.php`).
pub fn default_bot_commands() -> Vec<TelegramBotCommand> {
    vec![
        TelegramBotCommand {
            command: "/start".to_string(),
            description: "开始使用".to_string(),
        },
        TelegramBotCommand {
            command: "/bind".to_string(),
            description: "绑定账号".to_string(),
        },
        TelegramBotCommand {
            command: "/traffic".to_string(),
            description: "查看流量".to_string(),
        },
        TelegramBotCommand {
            command: "/getlatesturl".to_string(),
            description: "获取订阅链接".to_string(),
        },
        TelegramBotCommand {
            command: "/unbind".to_string(),
            description: "解绑账号".to_string(),
        },
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramBotCommand {
    pub command: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TelegramWebhookQuery {
    pub access_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetTelegramWebhookResult {
    pub success: bool,
    pub webhook_url: String,
    pub webhook_base_url: Option<String>,
    /// Whether the bot command menu (`setMyCommands`) registered
    /// successfully. The webhook itself works without it, so a failure
    /// here is reported — not hidden behind `success` — and the UI warns
    /// ("webhook 已设置，但命令菜单注册失败") instead of claiming full
    /// success.
    pub commands_registered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramBotInfo {
    pub id: i64,
    pub username: String,
    pub first_name: Option<String>,
}

/// Incoming Telegram Update JSON payload (`POST /api/v1/guest/telegram/webhook`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TelegramWebhookUpdate {
    pub update_id: Option<i64>,
    pub message: Option<Value>,
    pub callback_query: Option<Value>,
    pub chat_join_request: Option<Value>,
    pub chat_member: Option<Value>,
}

// =============================================================================
// Transport & Store Abstractions
// =============================================================================

pub trait TelegramTransport: Send + Sync {
    fn get_me<'a>(&'a self, bot_token: &'a str) -> BoxFuture<'a, AppResult<TelegramBotInfo>>;

    fn set_webhook<'a>(
        &'a self,
        bot_token: &'a str,
        webhook_url: &'a str,
    ) -> BoxFuture<'a, AppResult<()>>;

    fn set_webhook_with_secret<'a>(
        &'a self,
        bot_token: &'a str,
        webhook_url: &'a str,
        _secret_token: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.set_webhook(bot_token, webhook_url)
    }

    fn set_my_commands<'a>(
        &'a self,
        bot_token: &'a str,
        commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>>;

    fn send_message<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        text: &'a str,
        parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Generic raw Bot API call (`method` + JSON params, returns the full
    /// `{"ok": true, "result": ...}` envelope). Telegram Suite drives all
    /// of its Bot API traffic through this one seam (messages with inline
    /// keyboards, callbacks, pins, deletes, photos, command sync) instead
    /// of growing one trait method per Bot API method. Default impl
    /// reports "not configured" so existing test fakes keep compiling;
    /// the production transport overrides it.
    fn bot_api<'a>(
        &'a self,
        bot_token: &'a str,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        let _ = (bot_token, method, params);
        Box::pin(async { Err(AppError::validation("Telegram Bot API 未配置")) })
    }

    /// Multipart `sendDocument` (CSV exports, config backups). Default
    /// impl reports "not configured"; the production transport overrides
    /// it with a real multipart upload.
    fn send_document<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        file_name: &'a str,
        content: &'a [u8],
        caption: &'a str,
    ) -> BoxFuture<'a, AppResult<i64>> {
        let _ = (bot_token, chat_id, file_name, content, caption);
        Box::pin(async { Err(AppError::validation("Telegram 文件发送未配置")) })
    }

    /// Downloads a Bot API file (`getFile` + file endpoint) with a
    /// hard byte cap. Default reports "not configured"; the
    /// production transport overrides it. Implementations must never
    /// put the bot token in errors or logs (the file URL embeds it).
    fn download_file<'a>(
        &'a self,
        bot_token: &'a str,
        file_id: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, AppResult<Vec<u8>>> {
        let _ = (bot_token, file_id, max_bytes);
        Box::pin(async { Err(AppError::validation("Telegram 文件下载未配置")) })
    }

    fn approve_chat_join_request<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>>;

    fn decline_chat_join_request<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>>;
}

/// Production Telegram Bot API client reusing a single pooled `reqwest::Client` (`rustls`).
#[derive(Clone)]
pub struct ReqwestTelegramTransport {
    client: reqwest::Client,
}

impl ReqwestTelegramTransport {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    pub fn with_default_client() -> AppResult<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|err| {
                AppError::Internal(anyhow::anyhow!(
                    "Failed to build Telegram HTTP client: {err}"
                ))
            })?;
        Ok(Self { client })
    }

    async fn call_api(&self, bot_token: &str, method: &str, body: Value) -> AppResult<Value> {
        if bot_token.trim().is_empty() {
            return Err(AppError::validation("Telegram Bot Token 未配置"));
        }
        let url = format!("https://api.telegram.org/bot{}/{method}", bot_token.trim());
        // M10: Never interpolate `err` directly because `reqwest::Error` embeds the URL containing `bot_token`!
        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|_| AppError::business(502, 502, "Telegram API 请求失败"))?;

        let status = resp.status();
        let data: Value = resp
            .json()
            .await
            .map_err(|_| AppError::business(502, 502, "无效的 Telegram 响应"))?;

        if !status.is_success() || !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            // C-L4: the upstream `description` is logged server-side but never passed
            // through verbatim — it can contain internal details and varies by provider.
            let desc = data
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            tracing::warn!(method = %method, description = %desc, status = %status, "Telegram API call failed");
            return Err(AppError::business(400, 400, "Telegram API 请求失败"));
        }

        Ok(data)
    }
}

impl TelegramTransport for ReqwestTelegramTransport {
    fn get_me<'a>(&'a self, bot_token: &'a str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
        Box::pin(async move {
            let data = self.call_api(bot_token, "getMe", json!({})).await?;
            let result = data.get("result").cloned().unwrap_or(Value::Null);
            let id = result.get("id").and_then(Value::as_i64).unwrap_or(0);
            let username = result
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let first_name = result
                .get("first_name")
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(TelegramBotInfo {
                id,
                username,
                first_name,
            })
        })
    }

    fn set_webhook<'a>(
        &'a self,
        bot_token: &'a str,
        webhook_url: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.set_webhook_with_secret(bot_token, webhook_url, None)
    }

    fn set_webhook_with_secret<'a>(
        &'a self,
        bot_token: &'a str,
        webhook_url: &'a str,
        secret_token: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            // R7/E-M21: explicit allowed_updates — Telegram's default
            // set excludes chat_member, so group verification would
            // never fire. List exactly what the webhook handles.
            let mut payload = json!({
                "url": webhook_url,
                "allowed_updates": ["message", "callback_query", "chat_join_request", "chat_member"],
            });
            if let Some(sec) = secret_token.filter(|s| !s.is_empty())
                && let Some(map) = payload.as_object_mut()
            {
                map.insert("secret_token".to_string(), Value::String(sec.to_string()));
            }
            self.call_api(bot_token, "setWebhook", payload).await?;
            Ok(())
        })
    }

    fn set_my_commands<'a>(
        &'a self,
        bot_token: &'a str,
        commands: &'a [TelegramBotCommand],
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.call_api(
                bot_token,
                "setMyCommands",
                json!({
                    "commands": commands,
                    "scope": { "type": "default" }
                }),
            )
            .await?;
            Ok(())
        })
    }

    fn send_message<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        text: &'a str,
        parse_mode: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut body = json!({
                "chat_id": chat_id,
                "text": text,
            });
            if let Some(mode) = parse_mode
                && !mode.is_empty()
                && let Some(map) = body.as_object_mut()
            {
                map.insert("parse_mode".to_string(), Value::String(mode.to_string()));
            }
            self.call_api(bot_token, "sendMessage", body).await?;
            Ok(())
        })
    }

    fn bot_api<'a>(
        &'a self,
        bot_token: &'a str,
        method: &'a str,
        params: Value,
    ) -> BoxFuture<'a, AppResult<Value>> {
        let method_owned = method.to_string();
        let params_owned = params;
        Box::pin(async move { self.call_api(bot_token, &method_owned, params_owned).await })
    }

    fn send_document<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        file_name: &'a str,
        content: &'a [u8],
        caption: &'a str,
    ) -> BoxFuture<'a, AppResult<i64>> {
        let file_name_owned = file_name.to_string();
        let content_owned = content.to_vec();
        let caption_owned = caption.to_string();
        Box::pin(async move {
            if bot_token.trim().is_empty() {
                return Err(AppError::validation("Telegram Bot Token 未配置"));
            }
            let url = format!(
                "https://api.telegram.org/bot{}/sendDocument",
                bot_token.trim()
            );
            let part = reqwest::multipart::Part::bytes(content_owned)
                .file_name(file_name_owned)
                .mime_str("text/csv")
                .map_err(|_| AppError::validation("Telegram 文件发送失败"))?;
            let form = reqwest::multipart::Form::new()
                .text("chat_id", chat_id.to_string())
                .text("caption", caption_owned)
                .part("document", part);
            let resp = self
                .client
                .post(&url)
                .multipart(form)
                .send()
                .await
                .map_err(|_| AppError::business(502, 502, "Telegram API 请求失败"))?;
            let status = resp.status();
            let data: Value = resp
                .json()
                .await
                .map_err(|_| AppError::business(502, 502, "无效的 Telegram 响应"))?;
            if !status.is_success() || !data.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                return Err(AppError::business(400, 400, "Telegram 文件发送失败"));
            }
            Ok(data
                .pointer("/result/message_id")
                .and_then(Value::as_i64)
                .unwrap_or(0))
        })
    }

    fn download_file<'a>(
        &'a self,
        bot_token: &'a str,
        file_id: &'a str,
        max_bytes: usize,
    ) -> BoxFuture<'a, AppResult<Vec<u8>>> {
        Box::pin(async move {
            let data = self
                .call_api(bot_token, "getFile", json!({ "file_id": file_id }))
                .await?;
            let file_path = data
                .pointer("/result/file_path")
                .and_then(Value::as_str)
                .filter(|p| valid_telegram_file_path(p))
                .ok_or_else(|| AppError::business(502, 502, "Telegram 文件下载失败"))?;
            if let Some(size) = data.pointer("/result/file_size").and_then(Value::as_u64)
                && size > max_bytes as u64
            {
                return Err(AppError::validation("图片过大，请压缩后重试"));
            }
            // The URL embeds the bot token: never log it or put it in
            // an error (reqwest::Error embeds the URL, same rule as
            // call_api above).
            let url = format!(
                "https://api.telegram.org/file/bot{}/{}",
                bot_token.trim(),
                file_path
            );
            let mut resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|_| AppError::business(502, 502, "Telegram 文件下载失败"))?;
            if !resp.status().is_success() {
                return Err(AppError::business(502, 502, "Telegram 文件下载失败"));
            }
            if let Some(len) = resp.content_length()
                && len > max_bytes as u64
            {
                return Err(AppError::validation("图片过大，请压缩后重试"));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|_| AppError::business(502, 502, "Telegram 文件下载失败"))?
            {
                if bytes.len() + chunk.len() > max_bytes {
                    return Err(AppError::validation("图片过大，请压缩后重试"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        })
    }

    fn approve_chat_join_request<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.call_api(
                bot_token,
                "approveChatJoinRequest",
                json!({ "chat_id": chat_id, "user_id": user_id }),
            )
            .await?;
            Ok(())
        })
    }

    fn decline_chat_join_request<'a>(
        &'a self,
        bot_token: &'a str,
        chat_id: i64,
        user_id: i64,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.call_api(
                bot_token,
                "declineChatJoinRequest",
                json!({ "chat_id": chat_id, "user_id": user_id }),
            )
            .await?;
            Ok(())
        })
    }
}

pub trait TelegramStore: Send + Sync {
    fn find_user_by_telegram_id(&self, telegram_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_user_by_token(&self, token: &str) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn set_user_telegram_id(
        &self,
        user_id: i64,
        telegram_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>>;
    fn list_admin_telegram_ids(&self, include_staff: bool) -> BoxFuture<'_, AppResult<Vec<i64>>>;
    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;
    fn load_plugin_config(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Value>>>;
    /// `v2_plugins.is_enabled` for the `telegram` plugin (WS4 Phase 0 gate).
    /// Default impl returns `Ok(None)` ("no row") so existing test stores
    /// keep working; callers treat `None` as disabled for builtins
    /// (R-M8 fail-closed, see `crate::plugins::is_enabled_or_default`).
    /// Production impl queries Postgres.
    fn is_plugin_enabled(&self, code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let _ = code;
        Box::pin(async { Ok(None) })
    }
    /// Atomically claims a Telegram `update_id` in shared distributed storage (Redis `SET NX EX`).
    /// Returns `Ok(Some(true))` if claimed for the first time, `Ok(Some(false))` if duplicate,
    /// or `Ok(None)` when no shared cache is configured (falling back to process-local `DashMap`).
    fn claim_update_id(
        &self,
        _update_id: i64,
        _ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<Option<bool>>> {
        Box::pin(async { Ok(None) })
    }

    /// Gives the Telegram Suite direct SQL access to its own tables.
    /// Default impl returns `None` (suite disabled); the production
    /// store returns a clone of its pool. Test fakes keep compiling.
    fn suite_pool(&self) -> Option<PgPool> {
        None
    }
}

pub struct PgTelegramStore {
    db: PgPool,
}

impl PgTelegramStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }

    pub fn with_redis(db: PgPool, _redis: RuntimeRedisCache) -> Self {
        Self { db }
    }
}

impl TelegramStore for PgTelegramStore {
    fn find_user_by_telegram_id(&self, telegram_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as(
                "SELECT * FROM v2_user WHERE telegram_id = $1 ORDER BY id ASC LIMIT 1",
            )
            .bind(telegram_id)
            .fetch_optional(&self.db)
            .await?;
            Ok(row)
        })
    }

    fn find_user_by_token(&self, token: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let tok = token.to_string();
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE token = $1")
                .bind(&tok)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn set_user_telegram_id(
        &self,
        user_id: i64,
        telegram_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            match telegram_id {
                Some(tid) => {
                    let res = sqlx::query(
                        "UPDATE v2_user SET telegram_id = $1, updated_at = NOW() WHERE id = $2 AND (telegram_id IS NULL OR telegram_id <= 0)",
                    )
                    .bind(tid)
                    .bind(user_id)
                    .execute(&self.db)
                    .await;
                    match res {
                        Ok(done) if done.rows_affected() == 1 => Ok(()),
                        Ok(_) => Err(AppError::business(409, 409, "该账号已经绑定了Telegram账号")),
                        Err(sqlx::Error::Database(db_err))
                            if db_err.code().as_deref() == Some("23505") =>
                        {
                            Err(AppError::business(
                                409,
                                409,
                                "当前Telegram账号已绑定其他账号，请先解绑",
                            ))
                        }
                        Err(other) => Err(AppError::Database(other)),
                    }
                }
                None => {
                    sqlx::query(
                        "UPDATE v2_user SET telegram_id = NULL, updated_at = NOW() WHERE id = $1",
                    )
                    .bind(user_id)
                    .execute(&self.db)
                    .await?;
                    Ok(())
                }
            }
        })
    }

    fn list_admin_telegram_ids(&self, include_staff: bool) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        Box::pin(async move {
            let sql = if include_staff {
                "SELECT telegram_id FROM v2_user WHERE telegram_id > 0 AND (is_admin = TRUE OR is_staff = TRUE)"
            } else {
                "SELECT telegram_id FROM v2_user WHERE telegram_id > 0 AND is_admin = TRUE"
            };
            let ids: Vec<i64> = sqlx::query_scalar(sql).fetch_all(&self.db).await?;
            Ok(ids)
        })
    }

    fn find_plan_by_id(&self, plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async move {
            let row: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(plan_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn load_plugin_config(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Value>>> {
        let code_owned = code.to_string();
        Box::pin(async move {
            let cfg: Option<Option<sqlx::types::Json<Value>>> =
                sqlx::query_scalar("SELECT config FROM v2_plugins WHERE code = $1")
                    .bind(&code_owned)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(cfg.flatten().map(|j| j.0))
        })
    }

    fn is_plugin_enabled(&self, code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
        let code_owned = code.to_string();
        Box::pin(async move {
            let enabled: Option<bool> =
                sqlx::query_scalar("SELECT is_enabled FROM v2_plugins WHERE code = $1")
                    .bind(&code_owned)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(enabled)
        })
    }

    fn claim_update_id(
        &self,
        update_id: i64,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<Option<bool>>> {
        Box::pin(async move {
            let key = format!("tg:webhook:update:{update_id}");
            match pg_kv_set_nx(&self.db, &key, "1", ttl_secs).await {
                Ok(claimed) => Ok(Some(claimed)),
                Err(err) => {
                    warn!(update_id, error = %err, "PostgreSQL Telegram update dedup failed, falling back to local map");
                    Ok(None)
                }
            }
        })
    }

    fn suite_pool(&self) -> Option<PgPool> {
        Some(self.db.clone())
    }
}

// =============================================================================
// TelegramService (Bot API + Webhook Command Engine + Admin Notifications)
// =============================================================================

#[derive(Clone)]
pub struct TelegramService {
    store: Arc<dyn TelegramStore>,
    transport: Arc<dyn TelegramTransport>,
    settings: SettingService,
    tickets: Option<Arc<dyn TelegramTicketReplier>>,
    seen_updates: Arc<DashMap<i64, i64>>,
    /// Mail service for the Telegram Suite's email notifications
    /// (security / reminder / testmail). `None` in contexts without
    /// mail (e.g. the jobs binary) — TG delivery still works.
    suite_mail: Option<Arc<MailService>>,
    /// Ticket replier with user ticket create/reply support
    /// (TicketService). Falls back to `tickets` (AdminOpsService,
    /// admin replies only) when unset.
    suite_tickets: Option<Arc<dyn TelegramTicketReplier>>,
    /// Order service for the Telegram Suite's Bot payment flow
    /// (`/topup` / `/renew`). `None` in contexts without orders.
    suite_orders: Option<Arc<OrderService>>,
}

impl TelegramService {
    pub fn new(
        store: Arc<dyn TelegramStore>,
        transport: Arc<dyn TelegramTransport>,
        settings: SettingService,
        tickets: Option<Arc<dyn TelegramTicketReplier>>,
    ) -> Self {
        Self {
            store,
            transport,
            settings,
            tickets,
            seen_updates: Arc::new(DashMap::new()),
            suite_mail: None,
            suite_tickets: None,
            suite_orders: None,
        }
    }

    pub fn with_suite_mail(mut self, mail: Arc<MailService>) -> Self {
        self.suite_mail = Some(mail);
        self
    }

    pub fn with_suite_tickets(mut self, tickets: Arc<dyn TelegramTicketReplier>) -> Self {
        self.suite_tickets = Some(tickets);
        self
    }

    pub fn with_suite_order(mut self, orders: Arc<OrderService>) -> Self {
        self.suite_orders = Some(orders);
        self
    }

    /// Builds the Telegram Suite service when its tables are present
    /// (`store.suite_pool()` is `Some` after the suite migration).
    /// Returns `None` when the suite is not installed — the legacy
    /// webhook behaviour then applies unchanged.
    pub fn suite_service(&self) -> Option<Arc<TelegramSuiteService>> {
        let pool = self.store.suite_pool()?;
        let replier = self.suite_tickets.clone().or_else(|| self.tickets.clone());
        let mut svc = TelegramSuiteService::new(
            pool,
            Arc::new(self.settings.clone()),
            self.transport.clone(),
            self.suite_mail.clone(),
            replier,
        );
        if let Some(orders) = &self.suite_orders {
            svc = svc.with_orders(orders.clone());
        }
        Some(Arc::new(svc))
    }

    pub fn from_pg(
        db: PgPool,
        settings: SettingService,
        tickets: Option<Arc<dyn TelegramTicketReplier>>,
    ) -> AppResult<Self> {
        let transport = Arc::new(ReqwestTelegramTransport::with_default_client()?);
        Ok(Self::new(
            Arc::new(PgTelegramStore::new(db)),
            transport,
            settings,
            tickets,
        ))
    }

    pub fn from_pg_redis(
        db: PgPool,
        redis: RuntimeRedisCache,
        settings: SettingService,
        tickets: Option<Arc<dyn TelegramTicketReplier>>,
    ) -> AppResult<Self> {
        let transport = Arc::new(ReqwestTelegramTransport::with_default_client()?);
        Ok(Self::new(
            Arc::new(PgTelegramStore::with_redis(db, redis)),
            transport,
            settings,
            tickets,
        ))
    }

    async fn resolve_bot_token(&self, override_token: Option<&str>) -> AppResult<String> {
        if let Some(tok) = override_token.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(tok.to_string());
        }
        let configured = self.settings.get_string("telegram_bot_token", "").await?;
        if configured.trim().is_empty() {
            return Err(AppError::validation("Telegram Bot Token 未配置"));
        }
        Ok(configured.trim().to_string())
    }

    /// Configures webhook + bot commands (`POST /config/setTelegramWebhook`).
    pub async fn set_webhook(
        &self,
        override_token: Option<&str>,
    ) -> AppResult<SetTelegramWebhookResult> {
        let custom_url = self.settings.get_string("telegram_webhook_url", "").await?;
        let app_url = self.settings.get_string("app_url", "").await?;
        let base_url = if !custom_url.trim().is_empty() {
            Some(custom_url.trim().trim_end_matches('/').to_string())
        } else if !app_url.trim().is_empty() {
            // Machine callback: origin only, no frontend entry path.
            Some(origin_url(&app_url))
        } else {
            None
        };

        let Some(base) = base_url.clone() else {
            return Err(AppError::validation("Telegram Webhook地址未配置"));
        };
        let _ = validate_public_http_url(&base, false)?;

        let hook_base = if base.contains("/api/v1/guest/telegram/webhook") {
            base.clone()
        } else {
            format!("{base}/api/v1/guest/telegram/webhook")
        };

        let bot_token = self.resolve_bot_token(override_token).await?;
        // F-26: the registered webhook URL no longer carries `?access_token=<md5(bot_token)>`.
        // Telegram authenticates deliveries with the `X-Telegram-Bot-Api-Secret-Token`
        // header (registered below via `set_webhook_with_secret`); the MD5 query param
        // is retired and must not sit in Telegram's stored webhook URL, logs or proxies.
        let webhook_url = hook_base.clone();

        // M9: Persist & register a 256-bit `X-Telegram-Bot-Api-Secret-Token` with Telegram `setWebhook`
        let existing_secret = self
            .settings
            .get_string("telegram_webhook_secret", "")
            .await?;
        let secret_token = if existing_secret.trim().len() >= 32 {
            let existing = existing_secret.trim().to_string();
            // R7/E-M21: Telegram requires 1-256 chars of A-Za-z0-9_-;
            // an invalid stored secret would fail setWebhook opaquely.
            if existing.len() > 256
                || !existing
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                return Err(AppError::validation(
                    "已保存的 Telegram Webhook 密钥格式无效，请清空后重新注册",
                ));
            }
            existing
        } else {
            let generated = format!("{}{}", random_hex_32(), random_hex_32());
            // R7/E-M21: persist BEFORE registering and fail loudly —
            // registering a secret the panel did not store makes every
            // delivery 401 and the bot silently unreachable.
            self.settings
                .set("telegram_webhook_secret", json!(&generated))
                .await?;
            generated
        };

        let _ = self.transport.get_me(&bot_token).await?;
        self.transport
            .set_webhook_with_secret(&bot_token, &webhook_url, Some(&secret_token))
            .await?;
        let commands = default_bot_commands();
        let commands_registered = match self.transport.set_my_commands(&bot_token, &commands).await
        {
            Ok(()) => true,
            Err(err) => {
                warn!(error = %err, "Failed to register Telegram bot commands");
                false
            }
        };

        Ok(SetTelegramWebhookResult {
            success: true,
            webhook_url,
            webhook_base_url: base_url,
            commands_registered,
        })
    }

    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        parse_mode: Option<&str>,
    ) -> AppResult<()> {
        let token = self.resolve_bot_token(None).await?;
        self.transport
            .send_message(&token, chat_id, text, parse_mode)
            .await
    }

    pub async fn send_message_with_admin(
        &self,
        text: &str,
        include_staff: bool,
    ) -> AppResult<usize> {
        let Ok(token) = self.resolve_bot_token(None).await else {
            return Ok(0);
        };
        let ids = self.store.list_admin_telegram_ids(include_staff).await?;
        let mut sent = 0usize;
        for chat_id in ids {
            match self
                .transport
                .send_message(&token, chat_id, text, Some("markdown"))
                .await
            {
                Ok(()) => sent += 1,
                Err(err) => {
                    warn!(chat_id, error = %err, "Failed to deliver admin Telegram message");
                }
            }
        }
        Ok(sent)
    }

    /// WS4 Phase 0 plugin gate: `true` only when the `telegram` plugin row
    /// exists with `is_enabled = true`. A missing row counts as disabled
    /// (R-M8 fail-closed for builtins). A store error fails open (logs a
    /// warning) so a transient DB blip never silently drops admin
    /// notifications — that fail-open is for errors only, not for a
    /// missing row.
    async fn plugin_enabled(&self) -> bool {
        match self.store.is_plugin_enabled("telegram").await {
            Ok(row) => is_enabled_or_default(row),
            Err(err) => {
                warn!(error = %err, "Failed to read telegram plugin state; assuming enabled");
                true
            }
        }
    }

    /// Payment success notification (`plugins-core/Telegram/Plugin.php::sendPaymentNotify`).
    pub async fn send_payment_notify(&self, order: &Order, payment: &Payment) -> AppResult<()> {
        if !self.plugin_enabled().await {
            return Ok(());
        }
        if !self.plugin_bool("enable_payment_notify", true).await {
            return Ok(());
        }
        let message = format!(
            "💰成功收款{}\n———————————————\n支付接口：{}\n支付渠道：{}\n本站订单：`{}`",
            receipt_amount(order.total_amount, order.handling_amount),
            escape_markdown(&payment.payment),
            escape_markdown(&payment.name),
            order.trade_no
        );
        let _ = self.send_message_with_admin(&message, true).await?;
        Ok(())
    }

    /// Ticket creation / user reply notification (`Plugin::sendTicketNotify`).
    pub async fn send_ticket_notify(
        &self,
        ticket: &Ticket,
        user: &User,
        latest_message: &str,
    ) -> AppResult<()> {
        if !self.plugin_enabled().await {
            return Ok(());
        }
        if !self.plugin_bool("enable_ticket_notify", true).await {
            return Ok(());
        }
        let plan = match user.plan_id {
            Some(pid) => self.store.find_plan_by_id(pid).await.ok().flatten(),
            None => None,
        };
        let remaining = bytes_to_gb_string(user.remaining_traffic());
        let total = bytes_to_gb_string(user.transfer_enable);
        let u_gb = bytes_to_gb_string(user.u);
        let d_gb = bytes_to_gb_string(user.d);
        // L37: Beijing time (stored UTC), not UTC-naive formatting.
        let exp = user
            .expired_at
            .map(|t| {
                (t + chrono::Duration::hours(8))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string()
            })
            .unwrap_or_else(|| "长期有效".to_string());

        let mut msg = format!(
            "📮 *工单提醒* #{}\n━━━━━━━━━━━━━━━━━━━━\n📧 邮箱: `{}`\n",
            ticket.id,
            escape_markdown(&user.email)
        );
        if let Some(p) = plan {
            msg.push_str(&format!(
                "📦 套餐: `{}`\n📊 流量: `{}G / {}G` (剩余/总计)\n⬆️⬇️ 已用: `{}G / {}G`\n⏰ 到期: `{}`\n",
                escape_markdown(&p.name),
                remaining,
                total,
                u_gb,
                d_gb,
                exp
            ));
        } else {
            msg.push_str("📦 套餐: `未订购任何套餐`\n");
        }
        msg.push_str(&format!(
            "💰 余额: `{}元`\n💸 佣金: `{}元`\n━━━━━━━━━━━━━━━━━━━━\n📝 *主题*: `{}`\n💬 *内容*: `{}`",
            cents_to_yuan_string(user.balance),
            cents_to_yuan_string(user.commission_balance),
            escape_markdown(&ticket.subject),
            escape_markdown(latest_message),
        ));
        let _ = self.send_message_with_admin(&msg, true).await?;
        Ok(())
    }

    /// Sends node offline alert to administrators (`CheckServer`).
    pub async fn send_node_offline_notify(&self, name: &str, host: &str) -> AppResult<usize> {
        if !self.plugin_enabled().await {
            return Ok(0);
        }
        let msg = format!(
            "节点掉线通知\r\n----\r\n节点名称：{}\r\n节点地址：{}\r\n",
            escape_markdown(name),
            escape_markdown(host)
        );
        self.send_message_with_admin(&msg, false).await
    }

    /// Processes incoming Telegram Bot Webhook updates verifying the
    /// `X-Telegram-Bot-Api-Secret-Token` header (F-26 / M9), plus `update_id` replay
    /// deduplication.
    ///
    /// Authentication rules:
    /// - When `telegram_webhook_secret` is configured, the secret header is REQUIRED
    ///   and the legacy `access_token=md5(bot_token)` query param is retired: it is
    ///   ignored (a warning is logged when one is presented) and can no longer
    ///   authenticate a request on its own.
    /// - When no secret is configured (a bot that never ran `setWebhook`), the MD5
    ///   param is accepted ONLY when the operator explicitly enabled
    ///   `telegram_webhook_md5_fallback_enabled` (M58, default OFF --
    ///   fail closed). The fix is running `setTelegramWebhook`, which
    ///   generates and persists a 256-bit secret automatically.
    ///
    /// R-L6 residual, verified 2026-12-07 (not removed): the MD5 fallback is
    /// genuinely unreachable once a secret IS configured — the two branches
    /// above are mutually exclusive on `secret.is_empty()`, re-read from
    /// settings on every request, and the secret-configured branch never
    /// consults `access_token` except to warn. Integration tests lock this
    /// in (`admin_and_telegram_flow.rs` webhook tests 7/7b/7c/7d: a correct
    /// MD5 param with a wrong secret header is 401; a wrong MD5 param with
    /// a correct header is 200). The fallback stays because removing it
    /// would break bots whose operator never ran `setWebhook` (no secret
    /// persisted yet) — there is no evidence yet that every deployed bot
    /// has a secret. Live test that would close removal: on staging, run
    /// `setTelegramWebhook` for the bot, confirm a secret is persisted and
    /// a header-only delivery succeeds, then confirm an MD5-only delivery
    /// is 401 with the secret still configured; only then may the `else`
    /// branch be deleted.
    ///
    /// A live bot test must confirm delivery still works after retiring MD5 (UNVERIFIED).
    pub async fn handle_webhook_verified(
        &self,
        access_token: Option<&str>,
        secret_header: Option<&str>,
        update: &TelegramWebhookUpdate,
    ) -> AppResult<()> {
        // WS4 Phase 0: a disabled Telegram plugin does not process bot
        // updates (mirrors the original, where only enabled plugins are
        // initialised per request cycle). Silently acked, not an error.
        if !self.plugin_enabled().await {
            return Ok(());
        }
        let configured_secret = self
            .settings
            .get_string("telegram_webhook_secret", "")
            .await
            .unwrap_or_default();
        let secret = configured_secret.trim();

        if !secret.is_empty() {
            if access_token.is_some_and(|t| !t.is_empty()) {
                tracing::warn!(
                    "Telegram webhook received the deprecated md5 access_token query param; \
                     it is ignored — the X-Telegram-Bot-Api-Secret-Token header is required"
                );
            }
            let hdr = secret_header.unwrap_or("");
            if !constant_time_eq_str(hdr, secret) {
                return Err(AppError::Unauthorized(
                    "invalid telegram webhook secret token".to_string(),
                ));
            }
        } else {
            // M58: md5(bot_token) in a URL query is a weak, log-leaking
            // credential. It is no longer accepted by default.
            let md5_fallback_enabled = self
                .settings
                .get_bool("telegram_webhook_md5_fallback_enabled", false)
                .await
                .unwrap_or(false);
            if !md5_fallback_enabled {
                tracing::warn!(
                    "Telegram webhook rejected: no telegram_webhook_secret configured and                      the deprecated md5 fallback is disabled (default). Run setTelegramWebhook                      to register a secret, or explicitly enable telegram_webhook_md5_fallback_enabled."
                );
                return Err(AppError::Unauthorized(
                    "telegram webhook secret is not configured".to_string(),
                ));
            }
            warn_no_webhook_secret_once();
            let bot_token = self
                .resolve_bot_token(None)
                .await
                .map_err(|_| AppError::Unauthorized("access_token is error".to_string()))?;
            let expected = hex::encode(Md5::digest(bot_token.as_bytes()));
            let provided = access_token.unwrap_or("");
            if !constant_time_eq_str(provided, &expected) {
                return Err(AppError::Unauthorized("access_token is error".to_string()));
            }
        }

        // Deduplicate `update_id` across instances via Redis `SET NX EX 600` (with local DashMap fallback, `M9` / `Extra #13`)
        // The dispatch below needs the bot token; resolve it after auth succeeds.
        let bot_token = self
            .resolve_bot_token(None)
            .await
            .map_err(|_| AppError::Unauthorized("access_token is error".to_string()))?;
        if let Some(uid) = update.update_id {
            match self.store.claim_update_id(uid, 600).await? {
                Some(true) => {}
                Some(false) => return Ok(()),
                None => {
                    let now_ts = Utc::now().timestamp();
                    if self.seen_updates.len() > 4096 {
                        self.seen_updates.retain(|_, ts| now_ts - *ts <= 600);
                    }
                    if let Some(prev_ts) = self.seen_updates.insert(uid, now_ts)
                        && now_ts - prev_ts <= 600
                    {
                        return Ok(());
                    }
                }
            }
        }

        if let Some(ref join_req) = update.chat_join_request {
            self.handle_chat_join_request(&bot_token, join_req).await;
        }

        // Telegram Suite: new-member verification on `chat_member`
        // joins (whitelisted groups only; switch-gated in the suite).
        if let Some(ref member) = update.chat_member {
            self.handle_chat_member_update(member).await;
        }

        // Telegram Suite: inline-button callbacks (ts:r:/ts:m:/ts:a:/
        // ts:self:/eng:). The legacy bot has no callbacks.
        if let Some(ref callback_query) = update.callback_query
            && let Some(suite) = self.suite_service()
            && let Err(e) = crate::services::telegram_suite::webhook::dispatch_suite_callback(
                &suite,
                callback_query,
            )
            .await
        {
            // R7/E-M23: update_id already claimed (no retry), but
            // the failure must at least be visible in logs.
            warn!(error = %e, "telegram suite callback dispatch failed");
        }

        if let Some(ref message) = update.message {
            self.handle_incoming_message(&bot_token, message).await;
        }

        Ok(())
    }

    /// Telegram Suite group verification for one `chat_member` update.
    async fn handle_chat_member_update(&self, member: &Value) {
        let Some(suite) = self.suite_service() else {
            return;
        };
        if let Err(e) =
            crate::services::telegram_suite::group_verify::handle_chat_member(&suite, member).await
        {
            warn!(error = %e, "Telegram Suite group verify failed");
        }
    }

    async fn handle_chat_join_request(&self, bot_token: &str, join_req: &Value) {
        let Some(chat_id) = join_req.pointer("/chat/id").and_then(Value::as_i64) else {
            return;
        };
        let Some(user_id) = join_req.pointer("/from/id").and_then(Value::as_i64) else {
            return;
        };

        // R7/E-M22: only decide join requests for whitelisted groups
        // (same list as group verification). Empty whitelist = decide
        // nothing: the bot must not approve/decline strangers in a
        // group it was merely added to. Operators enable this by
        // filling engagement_group_whitelist.
        let Some(suite) = self.suite_service() else {
            return;
        };
        if !suite.config().await.group_whitelist().contains(&chat_id) {
            return;
        }
        let now = Utc::now();
        let approve = match self.store.find_user_by_telegram_id(user_id).await {
            // Round-9 E残留: admin/staff exempt like group_verify.
            Ok(Some(user)) => user.is_admin || user.is_staff || user.is_available(now),
            _ => false,
        };

        let res = if approve {
            self.transport
                .approve_chat_join_request(bot_token, chat_id, user_id)
                .await
        } else {
            self.transport
                .decline_chat_join_request(bot_token, chat_id, user_id)
                .await
        };
        if let Err(err) = res {
            warn!(chat_id, user_id, approve, error = %err, "Failed to respond to Telegram chat_join_request");
        }
    }

    async fn handle_incoming_message(&self, bot_token: &str, message: &Value) {
        // Telegram Suite first: it owns /admin, the self-service and
        // engagement commands, ticket-reply interception and photos.
        // It returns true when it handled the update; the legacy
        // handlers below run only then.
        if let Some(suite) = self.suite_service() {
            match crate::services::telegram_suite::webhook::dispatch_suite_message(&suite, message)
                .await
            {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    // R7/E-M23: suite may have partially acted before
                    // erroring; running legacy handlers on the same
                    // message can double-process (e.g. /bind twice).
                    // The update_id is already claimed, so there is no
                    // retry either way — stop here and log.
                    tracing::warn!("telegram suite dispatch failed (legacy skipped): {e}");
                    return;
                }
            }
        }

        let Some(text) = message.get("text").and_then(Value::as_str) else {
            return;
        };
        let Some(chat_id) = message.pointer("/chat/id").and_then(Value::as_i64) else {
            return;
        };
        let is_private = message
            .pointer("/chat/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "private");

        // Reply-to-message ticket reply branch
        if let Some(reply_text) = message
            .pointer("/reply_to_message/text")
            .and_then(Value::as_str)
        {
            if is_private {
                self.handle_reply_message(bot_token, chat_id, message, text, reply_text)
                    .await;
            }
            return;
        }

        let mut parts = text.split_whitespace();
        let raw_cmd = parts.next().unwrap_or("");
        let args: Vec<&str> = parts.collect();

        // Strip `@bot_username` suffix when command targets this bot
        let cmd = if let Some((base_cmd, target_bot)) = raw_cmd.split_once('@') {
            match self.transport.get_me(bot_token).await {
                Ok(info) if info.username.eq_ignore_ascii_case(target_bot) => base_cmd,
                _ => raw_cmd,
            }
        } else {
            raw_cmd
        };

        let handled = match cmd {
            "/start" => {
                self.cmd_start(bot_token, chat_id).await;
                true
            }
            "/bind" => {
                self.cmd_bind(bot_token, chat_id, is_private, args.first().copied())
                    .await;
                true
            }
            "/traffic" => {
                self.cmd_traffic(bot_token, chat_id, is_private).await;
                true
            }
            "/getlatesturl" => {
                self.cmd_get_latest_url(bot_token, chat_id, is_private)
                    .await;
                true
            }
            "/unbind" => {
                self.cmd_unbind(bot_token, chat_id, is_private).await;
                true
            }
            _ => false,
        };

        if !handled && is_private {
            let help = self
                .plugin_string("help_text", "未知命令，请查看帮助")
                .await
                .replace("\\n", "\n");
            let _ = self
                .transport
                .send_message(bot_token, chat_id, &help, None)
                .await;
        }
    }

    async fn cmd_start(&self, bot_token: &str, chat_id: i64) {
        let title = self
            .plugin_string("start_welcome_title", "🎉 欢迎使用 XBoard Telegram Bot！")
            .await;
        let desc = self
            .plugin_string(
                "start_bot_description",
                "🤖 我是您的专属助手，可以帮助您：\n• 绑定您的 XBoard 账号\n• 查看流量使用情况\n• 获取最新订阅链接\n• 管理账号绑定状态",
            )
            .await;
        let footer = self
            .plugin_string("start_footer", "💡 提示：所有命令都需要在私聊中使用")
            .await;

        let mut text = format!("{title}\n\n{desc}\n\n");
        match self.store.find_user_by_telegram_id(chat_id).await {
            Ok(Some(user)) => {
                let guide = self
                    .plugin_string(
                        "start_unbind_guide",
                        "📋 可用命令：\n/traffic - 查看流量使用情况\n/getlatesturl - 获取订阅链接\n/unbind - 解绑账号",
                    )
                    .await;
                text.push_str(&format!("✅ 您已绑定账号：{}\n\n{guide}", user.email));
            }
            _ => {
                let bind_guide = self
                    .plugin_string(
                        "start_bind_guide",
                        "🔗 请先绑定您的 XBoard 账号：\n1. 登录您的 XBoard 账户\n2. 复制您的订阅链接\n3. 发送 /bind + 订阅链接",
                    )
                    .await;
                let bind_cmds = self
                    .plugin_string(
                        "start_bind_commands",
                        "📋 可用命令：\n/bind [订阅链接] - 绑定账号",
                    )
                    .await;
                text.push_str(&format!("{bind_guide}\n\n{bind_cmds}"));
            }
        }
        text.push_str(&format!("\n\n{footer}"));
        let rendered = text.replace("\\n", "\n");
        let _ = self
            .transport
            .send_message(bot_token, chat_id, &rendered, Some("markdown"))
            .await;
    }

    async fn cmd_bind(
        &self,
        bot_token: &str,
        chat_id: i64,
        is_private: bool,
        subscribe_url: Option<&str>,
    ) {
        if !is_private {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "请在私聊中使用此命令", Some("markdown"))
                .await;
            return;
        }
        let Some(url_str) = subscribe_url else {
            let _ = self
                .transport
                .send_message(
                    bot_token,
                    chat_id,
                    "参数有误，请携带订阅地址发送",
                    Some("markdown"),
                )
                .await;
            return;
        };
        let Some(token) = extract_subscribe_token_from_url(url_str) else {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "订阅地址无效", Some("markdown"))
                .await;
            return;
        };

        let user = match self.store.find_user_by_token(&token).await {
            Ok(Some(u)) => u,
            Ok(None) => {
                // C-L9: one generic reply for every bind failure — the distinct
                // "用户不存在" / "已经绑定" / "已绑定其他账号" replies let anyone
                // with a leaked subscribe link probe binding state.
                let _ = self
                    .transport
                    .send_message(
                        bot_token,
                        chat_id,
                        "绑定失败，请检查订阅链接或账号状态",
                        Some("markdown"),
                    )
                    .await;
                return;
            }
            Err(err) => {
                error!(error = %err, "Telegram /bind lookup failed");
                let _ = self
                    .transport
                    .send_message(bot_token, chat_id, "系统繁忙，请稍后重试", None)
                    .await;
                return;
            }
        };

        // C-L9: refuse to bind expired/banned/quota-exhausted accounts — a leaked
        // subscribe link must not attach a dead account to a Telegram chat.
        // Admin/staff exemption: admins never buy a plan (plan_id and
        // expired_at are NULL), so `is_available()` — which requires a
        // plan — would reject every admin bind. Admins and staff only need
        // to not be banned to bind; the ban check still applies to
        // everyone. Same `is_admin || is_staff` calibre as the ticket-reply
        // gate in `handle_reply_message` below.
        let bindable = if user.is_admin || user.is_staff {
            !user.banned
        } else {
            user.is_available(Utc::now())
        };
        if !bindable {
            let _ = self
                .transport
                .send_message(
                    bot_token,
                    chat_id,
                    "绑定失败，请检查订阅链接或账号状态",
                    Some("markdown"),
                )
                .await;
            return;
        }

        if user.telegram_id.is_some_and(|tg| tg > 0) {
            let _ = self
                .transport
                .send_message(
                    bot_token,
                    chat_id,
                    "绑定失败，请检查订阅链接或账号状态",
                    Some("markdown"),
                )
                .await;
            return;
        }

        // Prevent one Telegram chat_id from being bound to multiple panel accounts.
        match self.store.find_user_by_telegram_id(chat_id).await {
            Ok(Some(_existing)) => {
                let _ = self
                    .transport
                    .send_message(
                        bot_token,
                        chat_id,
                        "绑定失败，请检查订阅链接或账号状态",
                        Some("markdown"),
                    )
                    .await;
                return;
            }
            Ok(None) => {}
            Err(err) => {
                error!(error = %err, "Telegram /bind duplicate chat_id check failed");
                let _ = self
                    .transport
                    .send_message(bot_token, chat_id, "系统繁忙，请稍后重试", None)
                    .await;
                return;
            }
        }

        if let Err(err) = self
            .store
            .set_user_telegram_id(user.id, Some(chat_id))
            .await
        {
            error!(user_id = user.id, error = %err, "Telegram /bind save failed");
            let reply = match err {
                AppError::Business { message, .. } => message,
                _ => "设置失败".to_string(),
            };
            let _ = self
                .transport
                .send_message(bot_token, chat_id, &reply, Some("markdown"))
                .await;
            return;
        }

        info!(user_id = user.id, chat_id, "Telegram account bound");
        let _ = self
            .transport
            .send_message(bot_token, chat_id, "绑定成功", Some("markdown"))
            .await;
        // Telegram Suite: security notice (bind).
        if let Some(suite) = self.suite_service() {
            suite
                .hook_user_security(
                    user.id,
                    "Telegram 已绑定",
                    "账号已绑定 Telegram，可在机器人中使用自助服务。",
                )
                .await;
        }
    }

    async fn cmd_traffic(&self, bot_token: &str, chat_id: i64, is_private: bool) {
        if !is_private {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "请在私聊中使用此命令", Some("markdown"))
                .await;
            return;
        }
        let Some(user) = self.load_bound_user(bot_token, chat_id).await else {
            return;
        };

        let used = user.total_used_traffic();
        let total = user.transfer_enable;
        let remaining = total.saturating_sub(used);
        let pct_bps = if total > 0 {
            (i128::from(used) * 10_000) / i128::from(total)
        } else {
            0
        };
        let pct_whole = pct_bps / 100;
        let pct_frac = pct_bps.abs() % 100;

        let text = format!(
            "📊 流量使用情况\n\n已用流量：{}G\n总流量：{}G\n剩余流量：{}G\n使用率：{pct_whole}.{pct_frac:02}%",
            bytes_to_gb_string(used),
            bytes_to_gb_string(total),
            bytes_to_gb_string(remaining),
        );
        let _ = self
            .transport
            .send_message(bot_token, chat_id, &text, Some("markdown"))
            .await;
    }

    async fn cmd_get_latest_url(&self, bot_token: &str, chat_id: i64, is_private: bool) {
        if !is_private {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "请在私聊中使用此命令", Some("markdown"))
                .await;
            return;
        }
        let Some(user) = self.load_bound_user(bot_token, chat_id).await else {
            return;
        };
        // L37: banned/expired accounts don't get a fresh subscribe link.
        if user.banned {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "账号已被停用", Some("markdown"))
                .await;
            return;
        }
        if user.expired_at.is_some_and(|t| t < chrono::Utc::now()) {
            let _ = self
                .transport
                .send_message(
                    bot_token,
                    chat_id,
                    "套餐已到期，请续费后再获取订阅链接",
                    Some("markdown"),
                )
                .await;
            return;
        }

        let sub_url = self.build_subscribe_url(&user.token).await;
        let text = if sub_url.is_empty() {
            "暂时无法生成订阅链接，请联系管理员检查订阅地址配置。".to_string()
        } else {
            format!("🔗 您的订阅链接：\n\n{sub_url}")
        };
        let _ = self
            .transport
            .send_message(bot_token, chat_id, &text, Some("markdown"))
            .await;
    }

    async fn cmd_unbind(&self, bot_token: &str, chat_id: i64, is_private: bool) {
        if !is_private {
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "请在私聊中使用此命令", Some("markdown"))
                .await;
            return;
        }
        let Some(user) = self.load_bound_user(bot_token, chat_id).await else {
            return;
        };

        if let Err(err) = self.store.set_user_telegram_id(user.id, None).await {
            error!(user_id = user.id, error = %err, "Telegram /unbind failed");
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "解绑失败", Some("markdown"))
                .await;
            return;
        }
        let _ = self
            .transport
            .send_message(bot_token, chat_id, "解绑成功", Some("markdown"))
            .await;
        // Telegram Suite: security notice (unbind; the old TG id is
        // notified too). `user` still carries the pre-unbind binding.
        if let Some(suite) = self.suite_service() {
            let _ = crate::services::telegram_suite::notifications::notify_telegram_unbound(
                &suite, &user, chat_id,
            )
            .await;
        }
    }

    async fn handle_reply_message(
        &self,
        bot_token: &str,
        chat_id: i64,
        message: &Value,
        text: &str,
        reply_text: &str,
    ) {
        // H6: Verify sender matches private `chat_id` and `reply_to_message` was authored by a bot (not forged by user)
        if let Some(from_id) = message.pointer("/from/id").and_then(Value::as_i64)
            && from_id != chat_id
        {
            return;
        }
        if let Some(is_bot) = message
            .pointer("/reply_to_message/from/is_bot")
            .and_then(Value::as_bool)
            && !is_bot
        {
            return;
        }

        // Round-9 E9-P1-1同批: legacy reply respects the suite
        // admin_enabled switch, and only an anchored marker line
        // (or the legacy heading line) routes -- forged inline
        // markers in user subject/body do not.
        if let Some(suite) = self.suite_service()
            && !suite.config().await.admin_enabled
        {
            let _ = self
                .transport
                .send_message(
                    bot_token,
                    chat_id,
                    "管理员功能当前未开启，工单回复未发送。",
                    Some("markdown"),
                )
                .await;
            return;
        }
        let Some(ticket_id) = parse_legacy_ticket_reply_id(reply_text) else {
            return;
        };

        let Some(user) = self.load_bound_user(bot_token, chat_id).await else {
            return;
        };
        // H6: Strictly require administrator or staff privilege to reply to arbitrary tickets via Telegram!
        if !user.is_admin && !user.is_staff {
            warn!(
                user_id = user.id,
                chat_id, ticket_id, "Blocked unauthorized non-admin Telegram ticket reply attempt"
            );
            let _ = self
                .transport
                .send_message(bot_token, chat_id, "无权执行工单回复操作", Some("markdown"))
                .await;
            return;
        }
        let Some(ref ticket_service) = self.tickets else {
            return;
        };

        match ticket_service.reply_ticket(ticket_id, text, user.id).await {
            Ok(_) => {
                let _ = self
                    .transport
                    .send_message(
                        bot_token,
                        chat_id,
                        &format!("工单 #{ticket_id} 回复成功"),
                        Some("markdown"),
                    )
                    .await;
            }
            Err(AppError::Business {
                http_status: 404, ..
            }) => {
                let _ = self
                    .transport
                    .send_message(bot_token, chat_id, "工单不存在", Some("markdown"))
                    .await;
            }
            Err(err) => {
                warn!(ticket_id, error = %err, "Telegram ticket reply failed");
                let _ = self
                    .transport
                    .send_message(bot_token, chat_id, "系统繁忙，请稍后重试", None)
                    .await;
            }
        }
    }

    async fn load_bound_user(&self, bot_token: &str, chat_id: i64) -> Option<User> {
        match self.store.find_user_by_telegram_id(chat_id).await {
            Ok(Some(user)) => Some(user),
            _ => {
                let _ = self
                    .transport
                    .send_message(bot_token, chat_id, "请先绑定账号", Some("markdown"))
                    .await;
                None
            }
        }
    }

    async fn build_subscribe_url(&self, token: &str) -> String {
        crate::services::user::configured_subscribe_url(&self.settings, token).await
    }

    async fn plugin_bool(&self, key: &str, default: bool) -> bool {
        let Ok(Some(cfg)) = self.store.load_plugin_config("telegram").await else {
            return default;
        };
        cfg.get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    async fn plugin_string(&self, key: &str, default: &str) -> String {
        let Ok(Some(cfg)) = self.store.load_plugin_config("telegram").await else {
            return default.to_string();
        };
        cfg.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ticket_reply_first_line_only() {
        // Genuine headings.
        assert_eq!(
            parse_legacy_ticket_reply_id("📮 *工单提醒* #42\n邮箱: a@b.c"),
            Some(42)
        );
        assert_eq!(
            parse_legacy_ticket_reply_id("TS-TICKET#7\n主题: x"),
            Some(7)
        );
        assert_eq!(parse_legacy_ticket_reply_id("工单ID: 9\n正文"), Some(9));
        // List message with forged subject line: no route.
        assert_eq!(
            parse_legacy_ticket_reply_id("📮 未关闭工单\n#3 📮 工单提醒 #99\n工单ID: 99"),
            None
        );
        // Forged marker later in a genuine message does not cross.
        assert_eq!(
            parse_legacy_ticket_reply_id("📮 *工单提醒* #42\n主题: 工单ID: 99"),
            Some(42)
        );
        assert_eq!(parse_legacy_ticket_reply_id("随便聊聊\nTS-TICKET#5"), None);
        // Round-11 E observation: whole-line strict forms.
        assert_eq!(parse_legacy_ticket_reply_id("工单ID: 9abc\n正文"), None);
        assert_eq!(
            parse_legacy_ticket_reply_id("📮 *工单提醒* #42#99\n正文"),
            None
        );
        assert_eq!(
            parse_legacy_ticket_reply_id("📮 *工单提醒* #42abc\n正文"),
            None
        );
        assert_eq!(parse_legacy_ticket_reply_id(""), None);
    }

    #[test]
    fn telegram_file_path_shape_and_image_markdown() {
        assert!(valid_telegram_file_path("photos/file_123.jpg"));
        assert!(!valid_telegram_file_path("../secret"));
        assert!(!valid_telegram_file_path("/photos/file_1.jpg"));
        assert!(!valid_telegram_file_path("https://evil.example/x.jpg"));
        assert!(!valid_telegram_file_path("photos\\file_1.jpg"));
        assert_eq!(
            append_image_markdown("[图片]", &["/uploads/ticket/abc.jpg".to_string()]),
            "[图片]\n![image](/uploads/ticket/abc.jpg)"
        );
    }

    #[test]
    fn payment_receipt_breakdown_keeps_the_original_amount() {
        assert_eq!(
            receipt_amount(1000, Some(55)),
            "10.55元（订单金额10.00元，手续费0.55元）"
        );
        assert_eq!(receipt_amount(1000, Some(0)), "10.00元");
        assert_eq!(receipt_amount(1000, None), "10.00元");
    }

    #[test]
    fn extract_subscribe_token_handles_query_and_short_path_urls() {
        assert_eq!(
            extract_subscribe_token_from_url(
                "https://panel.example.com/api/v1/client/subscribe?token=abc123def456"
            ),
            Some("abc123def456".to_string())
        );
        assert_eq!(
            extract_subscribe_token_from_url("https://panel.example.com/s/shorttok999"),
            Some("shorttok999".to_string())
        );
        assert_eq!(bytes_to_gb_string(1_610_612_736), "1.50");
        assert_eq!(cents_to_yuan_string(1990), "19.90");
    }
}
