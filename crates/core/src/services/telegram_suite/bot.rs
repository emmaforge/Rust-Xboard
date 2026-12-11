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

/// Maximum characters per `sendMessage` chunk (original: 3900).
pub const MAX_MESSAGE_CHARS: usize = 3900;

#[derive(Clone)]
pub struct SuiteBot {
    transport: Arc<dyn TelegramTransport>,
    settings: SettingService,
}

impl SuiteBot {
    pub fn new(transport: Arc<dyn TelegramTransport>, settings: SettingService) -> Self {
        Self {
            transport,
            settings,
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
        let mut first_id = None;
        // Split on char boundaries (never mid-codepoint).
        let chunks: Vec<&str> = split_chars(text, MAX_MESSAGE_CHARS);
        for (i, part) in chunks.iter().enumerate() {
            let mut params = json!({
                "chat_id": chat_id,
                "text": part,
                "parse_mode": "HTML",
                "disable_web_page_preview": true,
            });
            // The inline keyboard belongs on the last chunk only.
            if i == chunks.len() - 1
                && let Some(markup) = &reply_markup
                && let Some(map) = params.as_object_mut()
            {
                map.insert("reply_markup".to_string(), markup.clone());
            }
            let result = self.call("sendMessage", params).await?;
            if first_id.is_none() {
                first_id = result.get("message_id").and_then(Value::as_i64);
            }
        }
        Ok(first_id)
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

/// Split a string into chunks of at most `max` chars, on char
/// boundaries. Empty input yields one empty chunk (original sends one
/// empty message rather than none).
fn split_chars(text: &str, max: usize) -> Vec<&str> {
    if text.is_empty() {
        return vec![""];
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut count = 0;
    for (idx, _) in text.char_indices() {
        if count == max {
            chunks.push(&text[start..idx]);
            start = idx;
            count = 0;
        }
        count += 1;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_chars_respects_boundaries() {
        let s = "a".repeat(8000);
        let chunks = split_chars(&s, 3900);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), 3900);
        assert_eq!(chunks[2].len(), 200);
        // Multibyte: never split mid-codepoint.
        let s = "你".repeat(3000);
        let chunks = split_chars(&s, 3900);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks.concat(), s);
        assert_eq!(split_chars("", 3900), vec![""]);
    }
}
