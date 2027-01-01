//! Telegram Bot API client for the Suite (original `Support/BotApi.php`).
//!
//! All calls go through the shared [`TelegramTransport::bot_api`] seam
//! (one generic JSON call + one multipart `sendDocument`), reusing the
//! production `reqwest` client and the configured `telegram_bot_token`.
//! Messages are always sent with `parse_mode=HTML` and
//! `disable_web_page_preview=true`; long texts are split at 3900
//! characters exactly like the original.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::{AppError, AppResult};
use crate::services::telegram::TelegramTransport;
use crate::settings::SettingService;

pub fn token_fingerprint(token: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in token.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash | 1
}

/// Maximum characters per `sendMessage` chunk (original: 3900).
pub const MAX_MESSAGE_CHARS: usize = 3900;

#[derive(Clone)]
pub struct SuiteBot {
    transport: Arc<dyn TelegramTransport>,
    settings: SettingService,
    // (token fingerprint, username); failures are not cached and
    // a token change invalidates (round-6 V7 E6-L1).
    username: Arc<tokio::sync::Mutex<Option<(u64, String)>>>,
}

impl SuiteBot {
    pub fn new(transport: Arc<dyn TelegramTransport>, settings: SettingService) -> Self {
        Self {
            transport,
            settings,
            username: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub async fn bot_token(&self) -> AppResult<String> {
        let token = self.settings.get_string("telegram_bot_token", "").await?;
        let token = token.trim().to_string();
        if token.is_empty() {
            return Err(AppError::validation("Telegram Bot Token 未配置"));
        }
        Ok(token)
    }

    /// Own @username via getMe, cached for the process. `None`
    /// when unknown (callers fail open to prior behaviour).
    pub async fn bot_username(&self) -> Option<String> {
        let token = self.bot_token().await.ok()?;
        let fingerprint = token_fingerprint(&token);
        if let Some((fp, name)) = self.username.lock().await.as_ref()
            && *fp == fingerprint
        {
            return Some(name.clone());
        }
        // E7-P2-2: same token snapshot for fingerprint + call.
        let name = self
            .transport
            .bot_api(&token, "getMe", json!({}))
            .await
            .ok()
            .and_then(|data| data.get("result").cloned())
            .and_then(|v| {
                v.get("username")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
            })?;
        *self.username.lock().await = Some((fingerprint, name.clone()));
        Some(name)
    }

    /// Raw Bot API call; returns the `result` field.
    pub async fn call(&self, method: &str, params: Value) -> AppResult<Value> {
        let token = self.bot_token().await?;
        let data = self.transport.bot_api(&token, method, params).await?;
        Ok(data.get("result").cloned().unwrap_or(Value::Null))
    }

    /// `sendMessage` with HTML parse mode. Returns the first message id.
    /// Long texts are split at 3900 chars (original behaviour).
    pub async fn send_text(
        &self,
        chat_id: i64,
        text: &str,
        reply_markup: Option<Value>,
    ) -> AppResult<Option<i64>> {
        Ok(self
            .send_text_ids(chat_id, text, reply_markup)
            .await?
            .into_iter()
            .next())
    }

    /// Like [`Self::send_text`] but returns every chunk's message id
    /// (cleanup registration must cover all chunks, R7/E-M28).
    pub async fn send_text_ids(
        &self,
        chat_id: i64,
        text: &str,
        reply_markup: Option<Value>,
    ) -> AppResult<Vec<i64>> {
        let mut ids = Vec::new();
        // R7/E-M29: HTML-aware split — never cut a tag/entity, close
        // and reopen open tags per chunk; empty text sends nothing.
        let chunks: Vec<String> = split_html_chunks(text, MAX_MESSAGE_CHARS);
        for (i, part) in chunks.iter().enumerate() {
            // The inline keyboard belongs on the last chunk only.
            let markup = if i == chunks.len() - 1 {
                normalize_reply_markup(reply_markup.clone())
            } else {
                None
            };
            let params = build_send_message_params(chat_id, part, markup);
            let result = self.call("sendMessage", params).await?;
            if let Some(id) = result.get("message_id").and_then(Value::as_i64) {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// `sendPhoto` by file_id or HTTPS URL (ticket image previews).
    pub async fn send_photo(
        &self,
        chat_id: i64,
        photo: &str,
        caption: &str,
    ) -> AppResult<Option<i64>> {
        let result = self
            .call(
                "sendPhoto",
                json!({
                    "chat_id": chat_id,
                    "photo": photo,
                    "caption": caption.chars().take(1000).collect::<String>(),
                }),
            )
            .await?;
        Ok(result.get("message_id").and_then(Value::as_i64))
    }

    /// Downloads a photo by file_id, capped at the ticket-image
    /// upload limit so the bytes can go straight into
    /// `store_ticket_image_owned` validation/compression.
    pub async fn download_photo(&self, file_id: &str) -> AppResult<Vec<u8>> {
        let token = self.bot_token().await?;
        self.transport
            .download_file(
                &token,
                file_id,
                crate::services::ticket_image::TICKET_IMAGE_MAX_BYTES,
            )
            .await
    }

    /// `banChatMember` (group verification kick). The caller unbans
    /// immediately afterwards so the user can rejoin after fixing the
    /// reason; a ban on its own would block rejoining.
    pub async fn ban_chat_member(&self, chat_id: i64, user_id: i64) -> AppResult<()> {
        self.call(
            "banChatMember",
            json!({"chat_id": chat_id, "user_id": user_id}),
        )
        .await?;
        Ok(())
    }

    /// `unbanChatMember` (group verification kick, second half).
    pub async fn unban_chat_member(&self, chat_id: i64, user_id: i64) -> AppResult<()> {
        self.call(
            "unbanChatMember",
            json!({"chat_id": chat_id, "user_id": user_id}),
        )
        .await?;
        Ok(())
    }

    /// `copyMessage` (ticket photos forwarded to admins).
    pub async fn copy_message(
        &self,
        to_chat: i64,
        from_chat: i64,
        message_id: i64,
    ) -> AppResult<Option<i64>> {
        let result = self
            .call(
                "copyMessage",
                json!({
                    "chat_id": to_chat,
                    "from_chat_id": from_chat,
                    "message_id": message_id,
                }),
            )
            .await?;
        Ok(result.get("message_id").and_then(Value::as_i64))
    }

    /// `answerCallbackQuery` (text truncated to 190 chars, original limit).
    pub async fn answer_callback(&self, callback_id: &str, text: &str) -> AppResult<()> {
        if callback_id.is_empty() {
            return Ok(());
        }
        let short: String = text.chars().take(190).collect();
        self.call(
            "answerCallbackQuery",
            json!({"callback_query_id": callback_id, "text": short}),
        )
        .await?;
        Ok(())
    }

    /// `deleteMessage`; returns false when Telegram refuses (e.g. the
    /// message is too old or the bot lacks the permission) instead of
    /// failing the caller — cleanup is always best-effort.
    pub async fn delete_message(&self, chat_id: i64, message_id: i64) -> bool {
        self.call(
            "deleteMessage",
            json!({"chat_id": chat_id, "message_id": message_id}),
        )
        .await
        .is_ok()
    }

    /// `pinChatMessage`; returns false on failure (missing permission).
    pub async fn pin_message(&self, chat_id: i64, message_id: i64) -> bool {
        self.call(
            "pinChatMessage",
            json!({"chat_id": chat_id, "message_id": message_id, "disable_notification": true}),
        )
        .await
        .is_ok()
    }

    /// Multipart `sendDocument` (CSV exports, config backups).
    pub async fn send_document(
        &self,
        chat_id: i64,
        file_name: &str,
        content: &[u8],
        caption: &str,
    ) -> AppResult<i64> {
        let token = self.bot_token().await?;
        let short: String = caption.chars().take(1000).collect();
        self.transport
            .send_document(&token, chat_id, file_name, content, &short)
            .await
    }

    /// `getMyCommands` (default scope).
    pub async fn get_my_commands(&self) -> AppResult<Value> {
        self.call(
            "getMyCommands",
            json!({"scope": json!({"type": "default"})}),
        )
        .await
    }

    /// `setMyCommands` (default scope). `/admin` is deliberately never
    /// listed (original: the public menu hides the admin entry).
    pub async fn set_my_commands(&self, commands: &[(String, String)]) -> AppResult<()> {
        let list: Vec<Value> = commands
            .iter()
            .map(|(name, desc)| json!({"command": name, "description": desc}))
            .collect();
        self.call(
            "setMyCommands",
            json!({"commands": list, "scope": json!({"type": "default"})}),
        )
        .await?;
        Ok(())
    }
}

/// Splits HTML text into chunks of at most `max` chars without
/// cutting inside a tag or entity, preferring newline/space breaks.
/// Tags left open at a cut are closed at the chunk end and reopened
/// at the next chunk start, so every chunk is valid Telegram HTML.
/// Empty input yields no chunks (sending an empty message always
/// fails at the Bot API).
fn split_html_chunks(text: &str, max: usize) -> Vec<String> {
    if text.is_empty() || max == 0 {
        return Vec::new();
    }
    // Tokenize into tags / entities / single chars with char counts.
    #[derive(Clone)]
    enum Tok {
        Tag(String, Option<String>, bool), // raw, name, is_close
        Text(String),
    }
    let mut toks: Vec<Tok> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && let Some(end) = chars[i..].iter().position(|c| *c == '>')
        {
            let raw: String = chars[i..=i + end].iter().collect();
            let inner = raw.trim_start_matches('<').trim_end_matches('>');
            let is_close = inner.starts_with('/');
            let name: String = inner
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect::<String>()
                .to_ascii_lowercase();
            let self_closing = inner.ends_with('/');
            toks.push(Tok::Tag(
                raw,
                if name.is_empty() || self_closing {
                    None
                } else {
                    Some(name)
                },
                is_close,
            ));
            i += end + 1;
            continue;
        }
        if chars[i] == '&'
            && let Some(end) = chars[i..].iter().take(12).position(|c| *c == ';')
        {
            toks.push(Tok::Text(chars[i..=i + end].iter().collect()));
            i += end + 1;
            continue;
        }
        toks.push(Tok::Text(chars[i].to_string()));
        i += 1;
    }
    let tok_len = |tok: &Tok| match tok {
        Tok::Tag(raw, ..) => raw.chars().count(),
        Tok::Text(s) => s.chars().count(),
    };
    let mut chunks = Vec::new();
    let mut idx = 0;
    let mut open: Vec<String> = Vec::new(); // raw opening tags
    while idx < toks.len() {
        let reopen: String = open.concat();
        let budget = max.saturating_sub(reopen.chars().count());
        // Greedy fill; remember last soft break (newline/space).
        let mut used = 0usize;
        let mut end = idx;
        let mut soft: Option<usize> = None;
        let mut trial_open = open.clone();
        while end < toks.len() {
            let len = tok_len(&toks[end]);
            // Reserve room for closing tags if more content follows.
            let close_len: usize = trial_open
                .iter()
                .map(|raw| {
                    let name: String = raw
                        .trim_start_matches('<')
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                        .collect();
                    name.chars().count() + 3
                })
                .sum();
            if used + len + close_len > budget && end > idx {
                break;
            }
            match &toks[end] {
                Tok::Tag(raw, Some(_), false) => trial_open.push(raw.clone()),
                Tok::Tag(_, Some(name), true) => {
                    if let Some(pos) = trial_open.iter().rposition(|raw| {
                        raw.trim_start_matches('<')
                            .to_ascii_lowercase()
                            .starts_with(name)
                    }) {
                        trial_open.remove(pos);
                    }
                }
                Tok::Text(s) if s == "\n" || s == " " => soft = Some(end + 1),
                _ => {}
            }
            used += len;
            end += 1;
            if used >= budget {
                break;
            }
        }
        if end == idx {
            end = idx + 1; // single oversized token: emit as-is
        }
        // Prefer a soft break when it keeps at least half the chunk.
        if end < toks.len()
            && let Some(s) = soft
            && s > idx
            && s < end
        {
            let soft_used: usize = toks[idx..s].iter().map(tok_len).sum();
            if soft_used * 2 >= used {
                end = s;
            }
        }
        // Recompute open stack at the chosen end.
        let mut stack = open.clone();
        let mut body = String::new();
        for tok in &toks[idx..end] {
            match tok {
                Tok::Tag(raw, Some(name), false) => {
                    body.push_str(raw);
                    stack.push(raw.clone());
                    let _ = name;
                }
                Tok::Tag(raw, Some(name), true) => {
                    body.push_str(raw);
                    if let Some(pos) = stack.iter().rposition(|r| {
                        r.trim_start_matches('<')
                            .to_ascii_lowercase()
                            .starts_with(name)
                    }) {
                        stack.remove(pos);
                    }
                }
                Tok::Tag(raw, None, _) => body.push_str(raw),
                Tok::Text(s) => body.push_str(s),
            }
        }
        let mut chunk = reopen;
        chunk.push_str(&body);
        if end < toks.len() {
            for raw in stack.iter().rev() {
                let name: String = raw
                    .trim_start_matches('<')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .collect();
                chunk.push_str(&format!("</{name}>"));
            }
        }
        if !chunk.trim().is_empty() || chunks.is_empty() {
            chunks.push(chunk);
        }
        open = stack;
        idx = end;
    }
    chunks
}

/// Round-5 U6: an empty markup object (`{}` from the delivery
/// outbox's no-keyboard shape) must never reach the wire as
/// `reply_markup: {}` — Telegram may reject the whole send.
pub fn normalize_reply_markup(markup: Option<Value>) -> Option<Value> {
    match markup {
        Some(Value::Object(map)) if !map.is_empty() => Some(Value::Object(map)),
        _ => None,
    }
}

pub fn build_send_message_params(chat_id: i64, text: &str, reply_markup: Option<Value>) -> Value {
    let mut params = json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
    });
    if let Some(markup) = normalize_reply_markup(reply_markup)
        && let Some(map) = params.as_object_mut()
    {
        map.insert("reply_markup".to_string(), markup);
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round5_empty_reply_markup_never_on_wire() {
        for markup in [None, Some(json!({})), Some(Value::Null)] {
            let params = build_send_message_params(1, "hi", markup);
            assert!(params.get("reply_markup").is_none(), "{params}");
        }
        let params = build_send_message_params(
            1,
            "hi",
            Some(json!({"inline_keyboard": [[{"text": "x", "callback_data": "y"}]]})),
        );
        assert!(params.get("reply_markup").is_some());
    }

    #[test]
    fn split_html_chunks_respects_boundaries() {
        let s = "a".repeat(8000);
        let chunks = split_html_chunks(&s, 3900);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[2].len(), 200);
        let s = "你".repeat(3000);
        assert_eq!(split_html_chunks(&s, 3900).len(), 1);
        // Empty sends nothing.
        assert!(split_html_chunks("", 3900).is_empty());
        // Never cut a tag/entity; open tags close + reopen per chunk.
        let html = format!("<b>{}</b> &amp; tail", "x".repeat(100));
        let chunks = split_html_chunks(&html, 40);
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(c.chars().count() <= 40, "chunk too long: {c}");
            assert!(!c.contains("&am") || c.contains("&amp;"), "entity cut: {c}");
        }
        assert!(chunks[0].ends_with("</b>"), "{}", chunks[0]);
        assert!(chunks[1].starts_with("<b>"), "{}", chunks[1]);
        // Link tag with attributes reopens intact.
        let html = format!("<a href=\"https://example.com\">{}</a>", "y".repeat(80));
        let chunks = split_html_chunks(&html, 60);
        assert!(chunks[1].starts_with("<a href="), "{}", chunks[1]);
    }
}
