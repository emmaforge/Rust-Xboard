//! Webhook dispatcher for the Telegram Suite.
//!
//! The fork's legacy webhook (`TelegramService::handle_incoming_message`)
//! calls [`dispatch_suite_message`] first; the suite returns `true`
//! when it handled the update, and the legacy handlers (`/bind`,
//! `/getlatesturl`, `/unbind`, the legacy ticket-reply regex, the help
//! text) run only when the suite did not.
//!
//! Dispatch order inside the suite (original `Plugin::handleMessage`):
//! Reports → Marketing → AdminCommands → SelfService → Engagement.
//! In this Rust port the order is expressed as: `/admin ...` first,
//! then self-service commands, then engagement commands — Reports and
//! Marketing are subcommands of `/admin`, so they are reached through
//! the admin dispatcher.
//!
//! Security notes (same as the original):
//! * Admin rights are re-checked on every command and every inline
//!   button click (Telegram sender ID → bound Xboard user → `is_admin`).
//! * Ticket replies only count when the replied-to message was
//!   authored by the bot (`reply_to_message.from.is_bot`) and the
//!   sender matches the private `chat_id` — the same H6 checks the
//!   legacy handler applies.
//! * Password-bearing messages (`setpass` / `changepass` / `unlock`)
//!   are deleted best-effort after handling.

use std::sync::atomic::Ordering;

use serde_json::Value;

use crate::error::AppResult;
use crate::models::User;
use crate::services::telegram_suite::admin;
use crate::services::telegram_suite::engagement;
use crate::services::telegram_suite::marketing;
use crate::services::telegram_suite::reports;
use crate::services::telegram_suite::self_service;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates;

static COMMANDS_SYNCED_FOR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Syncs the public bot command menu once per process (best effort,
/// never fails the webhook). `/admin` is deliberately never listed.
pub async fn maybe_sync_commands(svc: &TelegramSuiteService) {
    // Round-6 V7 (E6-L1): keyed by token fingerprint -- a token
    // change re-syncs; failure retries on a later message.
    let Ok(token) = svc.bot.bot_token().await else {
        return;
    };
    let fingerprint = crate::services::telegram_suite::bot::token_fingerprint(&token);
    if COMMANDS_SYNCED_FOR.load(Ordering::SeqCst) == fingerprint {
        return;
    }
    match svc.sync_public_commands().await {
        Ok(()) => COMMANDS_SYNCED_FOR.store(fingerprint, Ordering::SeqCst),
        Err(e) => {
            tracing::warn!("telegram suite: sync public commands failed: {e}");
        }
    }
}

fn msg_i64(message: &Value, pointer: &str) -> Option<i64> {
    message.pointer(pointer).and_then(Value::as_i64)
}

fn msg_str<'a>(message: &'a Value, pointer: &str) -> Option<&'a str> {
    message.pointer(pointer).and_then(Value::as_str)
}

fn is_private(message: &Value) -> bool {
    msg_str(message, "/chat/type") == Some("private")
}

fn is_group(message: &Value) -> bool {
    matches!(
        msg_str(message, "/chat/type"),
        Some("group") | Some("supergroup")
    )
}

/// Largest photo in the message (Telegram sorts sizes ascending), or
/// `None` when the message has no photos.
fn largest_photo_file_id(message: &Value) -> Option<String> {
    message
        .get("photo")
        .and_then(Value::as_array)
        .and_then(|photos| photos.last())
        .and_then(|p| p.get("file_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Extracts `TS-TICKET#<id>` / `TS-YOUR-TICKET#<id>` markers from a
/// replied-to message's text (or caption).
fn ticket_marker(text: &str) -> Option<(bool, i64)> {
    // Round-9 E9-P1-1: only a marker ALONE on its own line counts
    // (the real templates emit it that way); inline/forged markers
    // inside user subject/body never route. First such line wins,
    // and templates put the real marker before user content.
    for line in text.lines() {
        let line = line.trim();
        for (admin, marker) in [(true, "TS-TICKET#"), (false, "TS-YOUR-TICKET#")] {
            if let Some(rest) = line.strip_prefix(marker)
                && !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_digit())
                && let Ok(id) = rest.parse::<i64>()
            {
                return Some((admin, id));
            }
        }
    }
    None
}

/// Downloads a Telegram photo and stores it as a ticket image.
/// Returns `(body, images)`: on success the caption (or `[图片]`)
/// plus the stored `/uploads/ticket/...` URL for the `images`
/// column; on any failure a vague notice — the raw `file_id` must
/// never reach the ticket body (it rendered as a long placeholder
/// string in the panel).
async fn resolve_ticket_photo(
    svc: &TelegramSuiteService,
    file_id: &str,
    caption: &str,
    owner_id: i64,
) -> (String, Vec<String>) {
    let caption = caption.trim();
    let fallback = if caption.is_empty() {
        "[图片发送失败，请稍后重试]".to_string()
    } else {
        format!("{caption}\n[图片发送失败，请稍后重试]")
    };
    if !self_service::valid_photo_file_id(file_id) {
        return (fallback, Vec::new());
    }
    let bytes = match svc.bot.download_photo(file_id).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("telegram ticket photo download failed: {e}");
            return (fallback, Vec::new());
        }
    };
    let uploads_dir = std::env::var("TICKET_UPLOADS_DIR")
        .unwrap_or_else(|_| crate::services::ticket_image::DEFAULT_TICKET_UPLOADS_DIR.to_string());
    match crate::services::ticket_image::store_ticket_image_owned(
        std::path::Path::new(&uploads_dir),
        &bytes,
        Some(owner_id),
    )
    .await
    {
        Ok((url, _)) => {
            let body = if caption.is_empty() {
                "[图片]".to_string()
            } else {
                caption.to_string()
            };
            (body, vec![url])
        }
        Err(e) => {
            tracing::warn!("telegram ticket photo store failed: {e}");
            (fallback, Vec::new())
        }
    }
}

/// Handles one incoming `message` update. Returns `true` when the
/// suite handled it (legacy handlers must then skip it).
pub async fn dispatch_suite_message(
    svc: &TelegramSuiteService,
    message: &Value,
) -> AppResult<bool> {
    maybe_sync_commands(svc).await;
    let Some(chat_id) = msg_i64(message, "/chat/id") else {
        return Ok(false);
    };
    let Some(sender_id) = msg_i64(message, "/from/id") else {
        return Ok(false);
    };
    let private = is_private(message);
    let group = is_group(message);
    let message_id = msg_i64(message, "/message_id");
    let text = msg_str(message, "/text").unwrap_or("").to_string();
    let caption = msg_str(message, "/caption").unwrap_or("").to_string();
    let photo_id = largest_photo_file_id(message);
    let has_photo = photo_id.is_some();
    let has_text = !text.is_empty();

    // Group chats: only engagement commands in whitelisted groups.
    if group {
        return dispatch_group_message(svc, message, chat_id, sender_id, message_id).await;
    }
    if !private {
        return Ok(false);
    }

    let cfg = svc.config().await;
    // Register the incoming user message for auto-cleanup
    // (best-effort; no-op when the switch is off). `date` is
    // Telegram's send time for the 48-hour delete window.
    if let Some(mid) = message_id {
        let sent_at = msg_i64(message, "/date").unwrap_or_else(store::now_unix);
        svc.cleanup_registrar()
            .register_with_config(&cfg, chat_id, Some(mid), sent_at)
            .await;
    }
    let bound = svc.bound_user(sender_id).await?;
    let is_admin = bound.as_ref().map(|u| u.is_admin).unwrap_or(false);

    // 1. Pending ticket reply (admin clicked "回复工单", then typed).
    if has_text
        && !text.starts_with('/')
        && let Some(state) =
            store::kv_get_expiring(&svc.pool, &format!("pending_ticket_reply:{sender_id}")).await?
        && let Some(ticket_id) = state.get("ticket_id").and_then(Value::as_i64)
    {
        // R7/E-M23: only an admin's message consumes the pending
        // state; a non-admin text must not eat it and fall to legacy.
        // Round-8 E8-P2-3: admin_enabled off -> do not consume the
        // pending state either (it survives until re-enable/expiry).
        if is_admin && !cfg.admin_enabled {
            svc.reply(chat_id, "管理员功能当前未开启，工单回复未发送。")
                .await?;
            return Ok(true);
        }
        if is_admin {
            store::kv_del(&svc.pool, &format!("pending_ticket_reply:{sender_id}")).await?;
            reply_as_admin(
                svc,
                chat_id,
                sender_id,
                bound.as_ref(),
                ticket_id,
                &text,
                Vec::new(),
                None,
                message_id.unwrap_or(0),
            )
            .await?;
            return Ok(true);
        }
    }
    if has_photo
        && cfg.admin_enabled
        && let Some(state) =
            store::kv_get_expiring(&svc.pool, &format!("pending_ticket_reply:{sender_id}")).await?
        && let Some(ticket_id) = state.get("ticket_id").and_then(Value::as_i64)
        && is_admin
        && let Some(file_id) = &photo_id
    {
        store::kv_del(&svc.pool, &format!("pending_ticket_reply:{sender_id}")).await?;
        let owner_id = bound.as_ref().map(|u| u.id).unwrap_or(0);
        let (body, images) = resolve_ticket_photo(svc, file_id, &caption, owner_id).await;
        reply_as_admin(
            svc,
            chat_id,
            sender_id,
            bound.as_ref(),
            ticket_id,
            &body,
            images,
            Some((file_id.clone(), chat_id, message_id.unwrap_or(0))),
            message_id.unwrap_or(0),
        )
        .await?;
        return Ok(true);
    }

    // 2. Reply-to-message ticket flow (markers in the quoted text).
    if let Some(reply) = message.get("reply_to_message") {
        let quoted = reply
            .get("text")
            .or_else(|| reply.get("caption"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let from_bot = reply
            .pointer("/from/is_bot")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sender_matches = sender_id == chat_id;
        if from_bot
            && sender_matches
            && let Some((admin_marker, ticket_id)) = ticket_marker(quoted)
        {
            let (body, images) = if has_photo {
                match &photo_id {
                    Some(file_id) => {
                        let owner_id = bound.as_ref().map(|u| u.id).unwrap_or(0);
                        resolve_ticket_photo(svc, file_id, &caption, owner_id).await
                    }
                    None => (text.clone(), Vec::new()),
                }
            } else {
                (text.clone(), Vec::new())
            };
            if body.is_empty() && !has_photo {
                return Ok(false);
            }
            if admin_marker {
                if is_admin && !cfg.admin_enabled {
                    svc.reply(chat_id, "管理员功能当前未开启，工单回复未发送。")
                        .await?;
                    return Ok(true);
                }
                if is_admin {
                    let photo_ctx = photo_id
                        .as_ref()
                        .map(|f| (f.clone(), chat_id, message_id.unwrap_or(0)));
                    reply_as_admin(
                        svc,
                        chat_id,
                        sender_id,
                        bound.as_ref(),
                        ticket_id,
                        &body,
                        images,
                        photo_ctx,
                        message_id.unwrap_or(0),
                    )
                    .await?;
                    return Ok(true);
                }
                svc.reply(chat_id, "只有已绑定的管理员能回复工单通知。")
                    .await?;
                return Ok(true);
            }
            // User replying to their own ticket message.
            if !cfg.self_service {
                svc.reply(chat_id, "自助服务当前未开启，工单回复未发送。")
                    .await?;
                return Ok(true);
            }
            if let Some(user) = &bound {
                self_service::reply_to_ticket_as_user(svc, chat_id, user, ticket_id, &body, images)
                    .await?;
                if let Some(file_id) = &photo_id {
                    preview_user_photo_to_admins(svc, ticket_id, file_id, message_id.unwrap_or(0))
                        .await;
                }
                return Ok(true);
            }
            return Ok(false);
        }
    }

    // 3. Commands.
    if has_text && text.starts_with('/') {
        let mut parts = text.split_whitespace();
        let raw_cmd = parts.next().unwrap_or("");
        let args: Vec<String> = parts.map(str::to_string).collect();
        // Strip `@botname` (group mentions and explicit addressing).
        // Round-5 U7: a command addressed to ANOTHER bot is not ours.
        let (cmd, addressed_to) = match raw_cmd.split_once('@') {
            Some((c, name)) => (c, Some(name.trim().to_ascii_lowercase())),
            None => (raw_cmd, None),
        };
        if let Some(name) = addressed_to
            && !name.is_empty()
            && let Some(own) = svc.bot.bot_username().await
            && name != own
        {
            return Ok(false);
        }
        // Delete password-bearing messages best-effort after handling.
        // Round-9 E9-P2-1: dispatcher lowercases subcommands, so the
        // delete check must too (Unlock/ChangePass left passwords).
        let is_password_cmd = matches!(cmd, "/admin")
            && args.first().is_some_and(|a| {
                matches!(
                    a.to_ascii_lowercase().as_str(),
                    "setpass" | "changepass" | "unlock"
                )
            });
        let handled = dispatch_command(
            svc,
            chat_id,
            sender_id,
            bound.as_ref(),
            is_admin,
            cmd,
            &args,
            message_id,
        )
        .await?;
        if handled
            && is_password_cmd
            && let Some(mid) = message_id
        {
            svc.bot.delete_message(chat_id, mid).await;
        }
        return Ok(handled);
    }

    // 3b. Plain-text check-in alias: `签到` works like `/checkin`.
    // Ticket-reply states (steps 1–2) already had their chance to
    // consume the text, so this runs only for ordinary messages.
    if has_text && is_checkin_alias(&text) {
        let handled = engagement::handle_engagement_command(
            svc,
            chat_id,
            bound.as_ref(),
            "checkin",
            &[],
            false,
            message_id,
        )
        .await?;
        return Ok(handled);
    }

    // 4. Non-command private text with no pending state: not ours.
    Ok(false)
}

/// Plain-text alias for the check-in command: a user typing `签到`
/// (no slash) invokes the same handler as `/checkin`. Surrounding
/// whitespace is ignored; anything else (`签到啦`, `我要签到`,
/// `/checkin`) is not this alias.
fn is_checkin_alias(text: &str) -> bool {
    text.trim() == "签到"
}

/// True when a group message is directed at the bot: a command, the
/// plain-text check-in alias `签到`, or a reply to a bot message. This
/// is the auto-cleanup registration rule for groups (R-M2) — ordinary
/// chatter between members is never registered for deletion, so the
/// bot, once a group admin, cannot delete strangers' messages.
/// (`reply_to_message.from.is_bot` is the same check the ticket-reply
/// flow uses; the service does not know its own bot id, so a reply to
/// any bot counts — in practice the only bot whose messages the suite
/// sends in these groups is this one.)
fn group_message_is_bot_directed(message: &Value) -> bool {
    if let Some(t) = msg_str(message, "/text")
        && (t.starts_with('/') || is_checkin_alias(t))
    {
        return true;
    }
    message
        .get("reply_to_message")
        .and_then(|r| r.pointer("/from/is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

async fn dispatch_group_message(
    svc: &TelegramSuiteService,
    message: &Value,
    chat_id: i64,
    sender_id: i64,
    message_id: Option<i64>,
) -> AppResult<bool> {
    let cfg = svc.config().await;
    if !cfg.engagement_enabled {
        return Ok(false);
    }
    // Whitelist: empty = all groups.
    let whitelist = cfg.group_whitelist();
    if !whitelist.is_empty() && !whitelist.contains(&chat_id) {
        return Ok(false);
    }
    // R-M2: register for auto-cleanup ONLY after the engagement switch
    // and the whitelist pass, and ONLY for messages directed at the bot
    // (commands, or replies to a bot message). Previously the message was
    // registered first and filtered later, so with the switch off, outside
    // the whitelist, or just ordinary chatter, it was still registered —
    // and deleted once due by a bot that is a group admin.
    let text = msg_str(message, "/text").unwrap_or("");
    // E7-P2-3: commands addressed to another bot / replies to
    // another bot are not registered for cleanup (reuse the
    // @botname determination below, before registering).
    let addressed_other = {
        let raw = text.split_whitespace().next().unwrap_or("");
        match raw.split_once('@') {
            Some((_, name)) if !name.is_empty() => {
                let name = name.trim().to_ascii_lowercase();
                svc.bot.bot_username().await.is_some_and(|own| name != own)
            }
            _ => false,
        }
    };
    let reply_other_bot = match message.get("reply_to_message").and_then(|r| r.get("from")) {
        Some(from) if from.get("is_bot").and_then(Value::as_bool) == Some(true) => {
            match from.get("username").and_then(Value::as_str) {
                Some(name) => svc.bot.bot_username().await.is_some_and(|own| {
                    name.trim().trim_start_matches('@').to_ascii_lowercase() != own
                }),
                None => false,
            }
        }
        _ => false,
    };
    if group_message_is_bot_directed(message)
        && !addressed_other
        && !reply_other_bot
        && let Some(mid) = message_id
    {
        let sent_at = msg_i64(message, "/date").unwrap_or_else(store::now_unix);
        svc.cleanup_registrar()
            .register_with_config(&cfg, chat_id, Some(mid), sent_at)
            .await;
    }
    // Plain-text check-in alias: `签到` works like `/checkin`
    // (same gates above: engagement switch + group whitelist).
    if is_checkin_alias(text) {
        let bound = svc.bound_user(sender_id).await?;
        return engagement::handle_engagement_command(
            svc,
            chat_id,
            bound.as_ref(),
            "checkin",
            &[],
            true,
            message_id,
        )
        .await;
    }
    if !text.starts_with('/') {
        return Ok(false);
    }
    let mut parts = text.split_whitespace();
    let raw_cmd = parts.next().unwrap_or("");
    let args: Vec<String> = parts.map(str::to_string).collect();
    // Round-6 V7 (E6-L2): group commands addressed to another
    // bot are not ours (same check as private chat).
    let (cmd, addressed_to) = match raw_cmd.split_once('@') {
        Some((c, name)) => (c, Some(name.trim().to_ascii_lowercase())),
        None => (raw_cmd, None),
    };
    if let Some(name) = addressed_to
        && !name.is_empty()
        && let Some(own) = svc.bot.bot_username().await
        && name != own
    {
        return Ok(false);
    }
    let bound = svc.bound_user(sender_id).await?;
    match cmd {
        "/checkin" | "/qiandao" | "/dayrank" | "/weekrank" | "/monthrank" => {
            engagement::handle_engagement_command(
                svc,
                chat_id,
                bound.as_ref(),
                &cmd[1..],
                &args,
                true,
                message_id,
            )
            .await
        }
        _ => Ok(false),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_command(
    svc: &TelegramSuiteService,
    chat_id: i64,
    sender_id: i64,
    bound: Option<&User>,
    is_admin: bool,
    cmd: &str,
    args: &[String],
    message_id: Option<i64>,
) -> AppResult<bool> {
    let _ = message_id;
    let _ = sender_id;
    match cmd {
        "/admin" => {
            if !is_admin {
                svc.reply(chat_id, &templates::no_permission()).await?;
                return Ok(true);
            }
            let cfg = svc.config().await;
            if !cfg.admin_enabled {
                svc.reply(chat_id, &templates::feature_disabled("管理员功能"))
                    .await?;
                return Ok(true);
            }
            let admin = bound.unwrap();
            admin::handle_admin_command(svc, chat_id, admin, args).await
        }
        "/start" | "/account" | "/nodes" | "/invite" | "/group" | "/tickets" | "/ticket"
        | "/ticketnew" | "/reminders" | "/digest" | "/resetsub" | "/topup" | "/renew" => {
            self_service::handle_self_command(svc, chat_id, bound, &cmd[1..], args).await
        }
        "/checkin" | "/qiandao" | "/traffic" | "/myrewards" | "/lottery" | "/dayrank"
        | "/weekrank" | "/monthrank" => {
            engagement::handle_engagement_command(svc, chat_id, bound, &cmd[1..], args, false, None)
                .await
        }
        // Legacy commands the suite does not own.
        "/bind" | "/getlatesturl" | "/unbind" => Ok(false),
        _ => Ok(false),
    }
}

/// Admin reply to a ticket (via marker reply or the pending state):
/// records the reply, notifies the ticket owner, and — for a photo
/// reply — copies the photo to the owner.
#[allow(clippy::too_many_arguments)]
async fn reply_as_admin(
    svc: &TelegramSuiteService,
    chat_id: i64,
    sender_id: i64,
    bound: Option<&User>,
    ticket_id: i64,
    body: &str,
    images: Vec<String>,
    photo: Option<(String, i64, i64)>,
    incoming_message_id: i64,
) -> AppResult<()> {
    let Some(admin) = bound else {
        svc.reply(chat_id, &templates::no_permission()).await?;
        return Ok(());
    };
    let Some(ticket) = store::find_ticket(&svc.pool, ticket_id).await? else {
        svc.reply(chat_id, &templates::ticket_not_found()).await?;
        return Ok(());
    };
    if ticket.status == 1 {
        svc.reply(chat_id, &templates::ticket_reply_failed_closed())
            .await?;
        return Ok(());
    }
    let Some(replier) = &svc.ticket_replier else {
        svc.reply(chat_id, &templates::generic_failure()).await?;
        return Ok(());
    };
    match replier
        .reply_ticket_with_images(ticket_id, body, images, admin.id)
        .await
    {
        Ok(()) => {
            svc.reply(chat_id, &templates::ticket_reply_ok(ticket_id))
                .await?;
            // Notify the owner (and copy the photo when there is one).
            if let Some(owner) = store::find_user_by_id(&svc.pool, ticket.user_id).await?
                && let Some(owner_tg) = owner.telegram_id.filter(|&tg| tg > 0)
            {
                let dedupe =
                    format!("ticket:admin_reply:{ticket_id}:{sender_id}:{incoming_message_id}");
                let text = templates::ticket_admin_reply_to_user(ticket_id, body);
                crate::services::telegram_suite::delivery::queue_telegram_text(
                    &svc.pool, owner_tg, &text, &dedupe, None,
                )
                .await?;
                if let Some((file_id, from_chat, message_id)) = photo
                    && self_service::valid_photo_file_id(&file_id)
                {
                    let photo_key = format!("telegram_suite:ticket_photo:{message_id}");
                    if store::kv_get(&svc.pool, &photo_key).await?.is_none() {
                        store::kv_set_expiring(
                            &svc.pool,
                            &photo_key,
                            serde_json::json!("1"),
                            86400,
                        )
                        .await?;
                        // Proactive ticket notification: exempt from
                        // chat auto-cleanup like the text above.
                        let _ = svc.bot.copy_message(owner_tg, from_chat, message_id).await;
                    }
                }
            }
        }
        Err(e) => {
            tracing::warn!("suite admin ticket reply failed: {e}");
            svc.reply(chat_id, &templates::generic_failure()).await?;
        }
    }
    Ok(())
}

/// Photo preview to bound admins when a user replies to their ticket
/// with a photo (dedupe `telegram_suite:ticket_photo:<message_id>`, 24h).
async fn preview_user_photo_to_admins(
    svc: &TelegramSuiteService,
    ticket_id: i64,
    file_id: &str,
    message_id: i64,
) {
    if !self_service::valid_photo_file_id(file_id) {
        return;
    }
    let photo_key = format!("telegram_suite:ticket_photo:{message_id}");
    let already = store::kv_get(&svc.pool, &photo_key)
        .await
        .ok()
        .flatten()
        .is_some();
    if already {
        return;
    }
    let _ = store::kv_set_expiring(&svc.pool, &photo_key, serde_json::json!("1"), 86400).await;
    let caption = format!("工单 #{ticket_id} 图片");
    // Proactive admin notification: exempt from chat auto-cleanup.
    for admin_chat in svc.admin_chat_ids().await.unwrap_or_default() {
        let _ = svc.bot.send_photo(admin_chat, file_id, &caption).await;
    }
}

// ---------------------------------------------------------------------------
// callbacks
// ---------------------------------------------------------------------------

/// Handles one `callback_query` update. Returns `true` when the suite
/// handled it.
pub async fn dispatch_suite_callback(
    svc: &TelegramSuiteService,
    callback_query: &Value,
) -> AppResult<bool> {
    maybe_sync_commands(svc).await;
    let Some(data) = callback_query.get("data").and_then(Value::as_str) else {
        return Ok(false);
    };
    let Some(callback_id) = callback_query.get("id").and_then(Value::as_str) else {
        return Ok(false);
    };
    let Some(sender_id) = callback_query.pointer("/from/id").and_then(Value::as_i64) else {
        return Ok(false);
    };
    let chat_id = callback_query
        .pointer("/message/chat/id")
        .and_then(Value::as_i64)
        .unwrap_or(sender_id);
    let bound = svc.bound_user(sender_id).await?;
    let is_admin = bound.as_ref().map(|u| u.is_admin).unwrap_or(false);
    // Round-7 E7-P1-2: admin callbacks re-check the master switch
    // (old buttons stayed live after admin_enabled was turned off).
    if (data.starts_with("ts:r:") || data.starts_with("ts:m:") || data.starts_with("ts:a:"))
        && !svc.config().await.admin_enabled
    {
        svc.answer_callback(callback_id, "功能未开启").await?;
        return Ok(true);
    }
    let private = callback_query
        .pointer("/message/chat/type")
        .and_then(Value::as_str)
        == Some("private");
    if data.starts_with("ts:r:") {
        if !is_admin {
            svc.answer_callback(callback_id, "无管理权限").await?;
            return Ok(true);
        }
        reports::handle_report_callback(svc, chat_id, bound.as_ref().unwrap(), callback_id, data)
            .await?;
        return Ok(true);
    }
    if data.starts_with("ts:m:") {
        if !is_admin {
            svc.answer_callback(callback_id, "无管理权限").await?;
            return Ok(true);
        }
        marketing::handle_marketing_callback(
            svc,
            chat_id,
            bound.as_ref().unwrap(),
            callback_id,
            data,
        )
        .await?;
        return Ok(true);
    }
    if data.starts_with("ts:a:") {
        if !is_admin {
            svc.answer_callback(callback_id, "无管理权限").await?;
            return Ok(true);
        }
        admin::handle_admin_callback(svc, chat_id, bound.as_ref().unwrap(), callback_id, data)
            .await?;
        return Ok(true);
    }
    if data.starts_with("ts:self:") {
        self_service::handle_self_callback(
            svc,
            chat_id,
            sender_id,
            private,
            bound.as_ref(),
            callback_id,
            data,
        )
        .await?;
        return Ok(true);
    }
    if data.starts_with("eng:") {
        engagement::handle_engagement_callback(svc, chat_id, bound.as_ref(), callback_id, data)
            .await?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ticket_marker_forgery_round9() {
        // Real marker alone on a line, before user content.
        assert_eq!(
            ticket_marker("工单 #7\nTS-TICKET#7\n主题： TS-TICKET#99"),
            Some((true, 7))
        );
        // Forged inline marker only: no route.
        assert_eq!(ticket_marker("主题： TS-TICKET#99\n正文"), None);
        assert_eq!(
            ticket_marker("TS-YOUR-TICKET#3\nTS-TICKET#99"),
            Some((false, 3))
        );
    }

    #[test]
    fn checkin_alias_rule() {
        assert!(is_checkin_alias("签到"));
        assert!(is_checkin_alias("  签到  "));
        assert!(is_checkin_alias("签到\n"));
        // Not the alias: extra characters, a slash command, or empty.
        assert!(!is_checkin_alias("签到啦"));
        assert!(!is_checkin_alias("我要签到"));
        assert!(!is_checkin_alias("签到！"));
        assert!(!is_checkin_alias("/checkin"));
        assert!(!is_checkin_alias(""));
        assert!(!is_checkin_alias("   "));
    }

    #[test]
    fn group_message_bot_directed_rule() {
        // Commands are directed at the bot (with or without @botname).
        assert!(group_message_is_bot_directed(&json!({"text": "/checkin"})));
        assert!(group_message_is_bot_directed(
            &json!({"text": "/dayrank@somebot"})
        ));
        // The plain-text check-in alias is directed at the bot too.
        assert!(group_message_is_bot_directed(&json!({"text": "签到"})));
        assert!(group_message_is_bot_directed(&json!({"text": "  签到 "})));
        // Near-misses are ordinary chatter.
        assert!(!group_message_is_bot_directed(&json!({"text": "签到啦"})));
        assert!(!group_message_is_bot_directed(&json!({"text": "我要签到"})));
        // Ordinary chatter is not — even when the bot is a group admin.
        assert!(!group_message_is_bot_directed(
            &json!({"text": "hello everyone"})
        ));
        assert!(!group_message_is_bot_directed(&json!({})));
        // A bare @mention without a command is chatter, not a message to
        // the bot under this rule.
        assert!(!group_message_is_bot_directed(
            &json!({"text": "@somebot hello"})
        ));
        // Replies to a bot message are directed at the bot, with or
        // without text (e.g. a photo reply).
        assert!(group_message_is_bot_directed(&json!({
            "text": "thanks",
            "reply_to_message": {"from": {"id": 123, "is_bot": true}}
        })));
        assert!(group_message_is_bot_directed(&json!({
            "photo": [{"file_id": "x"}],
            "reply_to_message": {"from": {"id": 123, "is_bot": true}}
        })));
        // Replies to another human are not.
        assert!(!group_message_is_bot_directed(&json!({
            "text": "agreed",
            "reply_to_message": {"from": {"id": 456, "is_bot": false}}
        })));
        assert!(!group_message_is_bot_directed(&json!({
            "text": "agreed",
            "reply_to_message": {"from": {"id": 456}}
        })));
    }
}
