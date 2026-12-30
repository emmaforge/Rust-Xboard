//! Group verification: when a new member joins a whitelisted group
//! (`chat_member` update), check that their Telegram id is bound to a
//! panel account, that the account is not banned, and that the
//! subscription has not expired. Unqualified members are kicked
//! (ban + immediate unban, so they can rejoin after fixing it) and
//! DM'd the reason with a bind/register link.
//!
//! The switch is `group_verify_enabled` (default **false** — never
//! kick by default) and the groups come from the existing
//! `engagement_group_whitelist`; an empty whitelist verifies nothing
//! (the opposite of engagement's empty-means-all).
//!
//! Prerequisites (not code): BotFather must deliver `chat_member`
//! updates for the bot, and the bot must be a group admin, or the
//! kick call fails and is logged.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::error::AppResult;
use crate::models::User;
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::{store, templates};

/// Outcome of verifying one joining member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyVerdict {
    Allow,
    Kick(KickReason),
}

/// Why a member was kicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KickReason {
    NotBound,
    Banned,
    Expired,
}

impl KickReason {
    /// Stable string for audit logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NotBound => "not_bound",
            Self::Banned => "banned",
            Self::Expired => "expired",
        }
    }

    /// Reason text sent to the kicked user (DM).
    pub fn text(&self) -> &'static str {
        match self {
            Self::NotBound => "您的 Telegram 账号尚未绑定本站账号",
            Self::Banned => "您的账号已被封禁",
            Self::Expired => "您的订阅已过期或未购买套餐",
        }
    }
}

/// Pure verdict: bound + not banned + subscription active passes.
/// Traffic exhaustion is NOT a kick reason (only the subscription
/// itself matters here, unlike the join-request gate which also
/// requires remaining traffic).
pub fn verify_member(user: Option<&User>, now: DateTime<Utc>) -> VerifyVerdict {
    let Some(u) = user else {
        return VerifyVerdict::Kick(KickReason::NotBound);
    };
    if u.banned {
        return VerifyVerdict::Kick(KickReason::Banned);
    }
    // Round-8 E8-P2-5: admin/staff exempt from the subscription
    // requirement (same calibre as /bind -- admins have no plan).
    if u.is_admin || u.is_staff {
        return VerifyVerdict::Allow;
    }
    if !u.is_active(now) {
        return VerifyVerdict::Kick(KickReason::Expired);
    }
    VerifyVerdict::Allow
}

/// Pure gate: the switch must be on and the group must be whitelisted.
/// An empty whitelist verifies no group at all.
pub fn verify_applies_to_group(enabled: bool, whitelist: &[i64], chat_id: i64) -> bool {
    enabled && !whitelist.is_empty() && whitelist.contains(&chat_id)
}

/// A genuine join extracted from a `chat_member` update: the member's
/// old status was `left`/`kicked` and the new status is
/// `member`/`restricted`, in a group/supergroup, and the member is not
/// a bot (bots — including this bot itself — are never verified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JoinEvent {
    pub chat_id: i64,
    pub user_id: i64,
}

pub fn parse_join(update: &Value) -> Option<JoinEvent> {
    let chat = update.get("chat")?;
    let chat_type = chat.get("type").and_then(Value::as_str).unwrap_or("");
    if chat_type != "group" && chat_type != "supergroup" {
        return None;
    }
    let chat_id = chat.get("id").and_then(Value::as_i64)?;
    let new_member = update.get("new_chat_member")?;
    let new_status = new_member
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if new_status != "member" && new_status != "restricted" {
        return None;
    }
    let old_status = update
        .get("old_chat_member")
        .and_then(|o| o.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if old_status != "left" && old_status != "kicked" {
        return None;
    }
    let user = new_member.get("user")?;
    if user.get("is_bot").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let user_id = user.get("id").and_then(Value::as_i64)?;
    Some(JoinEvent { chat_id, user_id })
}

/// Handles one `chat_member` update: no-op unless the switch is on,
/// the event is a genuine join, and the group is whitelisted.
pub async fn handle_chat_member(svc: &TelegramSuiteService, update: &Value) -> AppResult<()> {
    let cfg = svc.config().await;
    if !cfg.group_verify_enabled {
        return Ok(());
    }
    let Some(ev) = parse_join(update) else {
        return Ok(());
    };
    if !verify_applies_to_group(true, &cfg.group_whitelist(), ev.chat_id) {
        return Ok(());
    }
    let now = Utc::now();
    let user = store::find_user_by_telegram_id(&svc.pool, ev.user_id).await?;
    let verdict = verify_member(user.as_ref(), now);
    let VerifyVerdict::Kick(reason) = verdict else {
        return Ok(());
    };
    // Kick = ban + immediate unban, so the user can rejoin after
    // binding / renewing. If the bot is not a group admin this fails
    // and is logged; the user simply stays in the group.
    if let Err(e) = svc.bot.ban_chat_member(ev.chat_id, ev.user_id).await {
        tracing::warn!(chat_id = ev.chat_id, user_id = ev.user_id, error = %e, "group verify: kick failed (bot may not be a group admin)");
        return Ok(());
    }
    if let Err(e) = svc.bot.unban_chat_member(ev.chat_id, ev.user_id).await {
        // R7/E-M28: a failed unban leaves the user permanently banned
        // from the group (opposite of kick-and-rejoin) — surface it.
        tracing::warn!(chat_id = ev.chat_id, user_id = ev.user_id, error = %e, "group verify: unban after kick failed; user remains banned from group");
        svc.audit(
            Some(ev.user_id),
            "group.verify.unban_failed",
            user.as_ref().map(|u| u.id),
            json!({"chat_id": ev.chat_id}),
        )
        .await;
    }
    svc.audit(
        Some(ev.user_id),
        "group.verify.kick",
        user.as_ref().map(|u| u.id),
        json!({"chat_id": ev.chat_id, "reason": reason.as_str()}),
    )
    .await;
    let app_url = svc.app_url().await.unwrap_or_default();
    let text = templates::group_verify_kick_dm(reason.text(), &app_url);
    let _ = svc.bot.send_text(ev.user_id, &text, None).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn user(banned: bool, plan_id: Option<i64>, expired_at: Option<DateTime<Utc>>) -> User {
        User {
            banned,
            plan_id,
            expired_at,
            ..Default::default()
        }
    }

    fn join_update(chat_id: i64, user_id: i64, old: &str, new: &str) -> Value {
        json!({
            "chat": {"id": chat_id, "type": "supergroup"},
            "old_chat_member": {"user": {"id": user_id, "is_bot": false}, "status": old},
            "new_chat_member": {"user": {"id": user_id, "is_bot": false}, "status": new},
        })
    }

    #[test]
    fn verdict_bound_valid_allows() {
        let now = Utc.with_ymd_and_hms(2026, 12, 8, 0, 0, 0).unwrap();
        let u = user(
            false,
            Some(1),
            Some(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap()),
        );
        assert_eq!(verify_member(Some(&u), now), VerifyVerdict::Allow);
        // No expiry date at all also passes (never expires).
        let u = user(false, Some(1), None);
        assert_eq!(verify_member(Some(&u), now), VerifyVerdict::Allow);
    }

    #[test]
    fn verdict_unbound_kicks() {
        let now = Utc::now();
        assert_eq!(
            verify_member(None, now),
            VerifyVerdict::Kick(KickReason::NotBound)
        );
    }

    #[test]
    fn verdict_expired_kicks() {
        let now = Utc.with_ymd_and_hms(2026, 12, 8, 0, 0, 0).unwrap();
        // Expired subscription.
        let u = user(
            false,
            Some(1),
            Some(Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()),
        );
        assert_eq!(
            verify_member(Some(&u), now),
            VerifyVerdict::Kick(KickReason::Expired)
        );
        // No plan at all.
        let u = user(false, None, None);
        assert_eq!(
            verify_member(Some(&u), now),
            VerifyVerdict::Kick(KickReason::Expired)
        );
    }

    #[test]
    fn verdict_banned_kicks() {
        let now = Utc::now();
        let u = user(true, Some(1), None);
        assert_eq!(
            verify_member(Some(&u), now),
            VerifyVerdict::Kick(KickReason::Banned)
        );
    }

    #[test]
    fn gate_empty_whitelist_verifies_nothing() {
        assert!(!verify_applies_to_group(true, &[], -100123));
        assert!(!verify_applies_to_group(false, &[-100123], -100123));
        assert!(verify_applies_to_group(true, &[-100123], -100123));
        assert!(!verify_applies_to_group(true, &[-100123], -100999));
    }

    #[test]
    fn parse_join_accepts_genuine_joins() {
        let ev = parse_join(&join_update(-100123, 777, "left", "member")).unwrap();
        assert_eq!(
            ev,
            JoinEvent {
                chat_id: -100123,
                user_id: 777
            }
        );
        let ev = parse_join(&join_update(-100123, 777, "kicked", "restricted")).unwrap();
        assert_eq!(
            ev,
            JoinEvent {
                chat_id: -100123,
                user_id: 777
            }
        );
    }

    #[test]
    fn parse_join_rejects_non_joins() {
        // Status change member -> restricted is not a join.
        assert!(parse_join(&join_update(-100123, 777, "member", "restricted")).is_none());
        // Leaving is not a join.
        assert!(parse_join(&join_update(-100123, 777, "member", "left")).is_none());
        // Channel updates are not group joins.
        let mut ch = join_update(-100123, 777, "left", "member");
        ch["chat"]["type"] = json!("channel");
        assert!(parse_join(&ch).is_none());
        // Bots (including this bot itself joining) are skipped.
        let mut bot = join_update(-100123, 777, "left", "member");
        bot["new_chat_member"]["user"]["is_bot"] = json!(true);
        assert!(parse_join(&bot).is_none());
    }
}
