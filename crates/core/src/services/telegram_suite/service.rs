//! Shared state for the Telegram Suite: the service struct every
//! feature module hangs off, plus the small helpers all of them need
//! (admin/bound-user lookup, secondary-password unlock, one-time
//! confirm nonces, admin broadcast, security notices).

use std::sync::Arc;

use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use chrono_tz::{Asia, Tz};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::crypto::password::{hash_password_argon2, verify_password};
use crate::error::{AppError, AppResult};
use crate::models::User;
use crate::services::admin::dto::{LogCleanupRequest, LogCleanupResultDto};
use crate::services::mail::MailService;
use crate::services::order::OrderService;
use crate::services::telegram::{TelegramTicketReplier, TelegramTransport};
use crate::services::telegram_suite::bot::SuiteBot;
use crate::services::telegram_suite::cleanup::CleanupRegistrar;
use crate::services::telegram_suite::config::{TelegramSuiteConfig, load_config};
use crate::services::telegram_suite::delivery;
use crate::services::telegram_suite::store;
use crate::services::telegram_suite::templates::{self, inline_keyboard};
use crate::settings::SettingService;

/// Display timezone, synced with the original (`config/app.php`:
/// `'timezone' => 'Asia/Shanghai'`). China has no DST, so this behaves
/// identically to a fixed +08:00 offset, but the named zone is faithful
/// to the original.
pub const CST: Tz = Asia::Shanghai;

pub const UNLOCK_TTL_SECS: i64 = 600; // 10 minutes (original)
pub const CONFIRM_TTL_SECS: i64 = 300; // 5 minutes (original)
pub const PASSWORD_MIN_LEN: usize = 12; // original `setpass` rule

#[derive(Clone)]
pub struct TelegramSuiteService {
    pub pool: PgPool,
    pub settings: Arc<SettingService>,
    pub bot: Arc<SuiteBot>,
    pub mail: Option<Arc<MailService>>,
    pub ticket_replier: Option<Arc<dyn TelegramTicketReplier>>,
    /// Order service for the Bot payment flow (`/topup` / `/renew`).
    /// `None` in contexts without orders (e.g. the jobs binary) — the
    /// Bot commands then reply that payments are unavailable.
    pub orders: Option<Arc<OrderService>>,
}

impl TelegramSuiteService {
    pub fn new(
        pool: PgPool,
        settings: Arc<SettingService>,
        transport: Arc<dyn TelegramTransport>,
        mail: Option<Arc<MailService>>,
        ticket_replier: Option<Arc<dyn TelegramTicketReplier>>,
    ) -> Self {
        let bot = Arc::new(SuiteBot::new(transport, (*settings).clone()));
        Self {
            pool,
            settings,
            bot,
            mail,
            ticket_replier,
            orders: None,
        }
    }

    /// Attaches the order service for the Bot payment flow.
    pub fn with_orders(mut self, orders: Arc<OrderService>) -> Self {
        self.orders = Some(orders);
        self
    }

    pub fn with_bot(
        pool: PgPool,
        settings: Arc<SettingService>,
        bot: Arc<SuiteBot>,
        mail: Option<Arc<MailService>>,
        ticket_replier: Option<Arc<dyn TelegramTicketReplier>>,
    ) -> Self {
        Self {
            pool,
            settings,
            bot,
            mail,
            ticket_replier,
            orders: None,
        }
    }

    pub async fn config(&self) -> TelegramSuiteConfig {
        load_config(&self.settings).await
    }

    /// Registrar for conversation auto-cleanup (bot-sent messages are
    /// registered by the reply helpers and the delivery drain;
    /// incoming user messages by the webhook dispatcher).
    pub fn cleanup_registrar(&self) -> CleanupRegistrar {
        CleanupRegistrar::new(self.pool.clone(), (*self.settings).clone())
    }

    pub async fn site_name(&self) -> String {
        // Explicit suite override wins; otherwise follow the panel's
        // site name (`app_name`) so templates brand themselves
        // automatically instead of showing the XBoard default.
        if let Ok(Some(name)) = self.settings.get_opt_string("site_name").await
            && !name.trim().is_empty()
        {
            return name;
        }
        self.settings
            .get_string("app_name", "XBoard")
            .await
            .unwrap_or_else(|_| "XBoard".to_string())
    }

    pub async fn app_url(&self) -> Option<String> {
        let url = self
            .settings
            .get_string("app_url", "")
            .await
            .unwrap_or_default();
        let url = url.trim().trim_end_matches('/').to_string();
        if url.is_empty() { None } else { Some(url) }
    }

    // -- identity ---------------------------------------------------------

    pub async fn bound_user(&self, telegram_id: i64) -> AppResult<Option<User>> {
        store::find_user_by_telegram_id(&self.pool, telegram_id).await
    }

    pub async fn admin_user(&self, telegram_id: i64) -> AppResult<Option<User>> {
        store::find_admin_by_telegram_id(&self.pool, telegram_id).await
    }

    pub async fn admin_chat_ids(&self) -> AppResult<Vec<i64>> {
        let cfg = self.config().await;
        store::list_admin_telegram_ids(&self.pool, cfg.notify_staff).await
    }

    /// Sends a message to every bound admin's private chat via the
    /// delivery outbox (dedupe key makes repeats harmless).
    pub async fn notify_admins(
        &self,
        text: &str,
        dedupe_key: &str,
        keyboard: Option<Value>,
    ) -> AppResult<()> {
        for chat_id in self.admin_chat_ids().await? {
            delivery::queue_telegram_text(
                &self.pool,
                chat_id,
                text,
                &format!("{dedupe_key}:{chat_id}"),
                keyboard.clone(),
            )
            .await?;
        }
        Ok(())
    }

    /// Sends a message to one bound admin (first admin) — used for
    /// completion notices that go to the acting admin only.
    pub async fn notify_actor(
        &self,
        actor_telegram_id: i64,
        text: &str,
        dedupe_key: &str,
    ) -> AppResult<()> {
        delivery::queue_telegram_text(&self.pool, actor_telegram_id, text, dedupe_key, None)
            .await?;
        Ok(())
    }

    // -- secondary password ------------------------------------------------

    pub async fn password_hash(&self) -> AppResult<Option<String>> {
        let raw = store::kv_get(&self.pool, "admin_password_hash").await?;
        Ok(raw)
    }

    pub async fn set_password(&self, plain: &str) -> AppResult<()> {
        let hash = hash_password_argon2(plain)?;
        store::kv_set(&self.pool, "admin_password_hash", &hash).await?;
        // R1/P0-9 (E-H4): changing the password clears every unlock.
        // Unlock rows are keyed `unlock:{telegram_id}` (grant_unlock /
        // has_active_unlock below) — the old code deleted a literal
        // "unlocks" key that never exists, so old unlocks lived out
        // their full 10-minute TTL after a password change. Delete by
        // prefix; also drop the legacy literal key and the global
        // password-attempt counter so the new password starts clean.
        sqlx::query(
            "DELETE FROM v2_plugin_telegram_suite_kv \
             WHERE key LIKE 'unlock:%' OR key = 'unlocks' \
                OR key = 'pass_attempts:global'",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Verifies the secondary password. Round-8 E8-P1-1: this no
    /// longer counts attempts -- callers claim first via
    /// `store::claim_password_attempt` (per=5 / global=10, one
    /// counting place) and clear on success. Counting here too
    /// double-charged the global budget and locked every admin
    /// after ~3 mistakes.
    pub async fn verify_password(&self, plain: &str) -> AppResult<bool> {
        let Some(hash) = self.password_hash().await? else {
            return Ok(false);
        };
        Ok(verify_password(plain, &hash, None, None)?.valid)
    }

    pub async fn has_active_unlock(&self, telegram_id: i64) -> AppResult<bool> {
        let key = format!("unlock:{telegram_id}");
        Ok(store::kv_get_expiring(&self.pool, &key).await?.is_some())
    }

    pub async fn grant_unlock(&self, telegram_id: i64) -> AppResult<()> {
        store::kv_set_expiring(
            &self.pool,
            &format!("unlock:{telegram_id}"),
            json!({"unlocked_at": store::now_unix()}),
            UNLOCK_TTL_SECS,
        )
        .await
    }

    pub async fn revoke_unlock(&self, telegram_id: i64) -> AppResult<()> {
        store::kv_del(&self.pool, &format!("unlock:{telegram_id}")).await
    }

    /// One-time confirm nonce for high-risk actions. The payload is the
    /// action to execute (`action`, `args`); claiming deletes the row,
    /// so a Telegram retry cannot double-execute (original atomic claim).
    pub async fn create_confirm(
        &self,
        telegram_id: i64,
        action: &str,
        args: Value,
    ) -> AppResult<String> {
        // R1/P0-8 (E-H3): CSPRNG nonce (rand::rng is ChaCha-based, same
        // source as random_hex_32) — the old time+pid derivation was
        // predictable. 24 hex chars keeps the existing callback format.
        let nonce = crate::services::random_hex_32()[..24].to_string();
        let key = format!("confirm:{nonce}");
        store::kv_set_expiring(
            &self.pool,
            &key,
            json!({"telegram_id": telegram_id, "action": action, "args": args}),
            CONFIRM_TTL_SECS,
        )
        .await?;
        Ok(nonce)
    }

    /// Claims a confirm nonce; returns the stored payload or `None`
    /// when the nonce is unknown/expired/already claimed/wrong owner.
    pub async fn claim_confirm(&self, nonce: &str, telegram_id: i64) -> AppResult<Option<Value>> {
        let key = format!("confirm:{nonce}");
        // Read the raw row so the claim below can compare-and-delete on
        // the exact stored value.
        let Some(raw) = store::kv_get(&self.pool, &key).await? else {
            return Ok(None);
        };
        let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        // Round-8 E8-P2-8: missing expires_at is dirty state --
        // fail closed and delete, never a live confirm.
        let expired = value
            .get("expires_at")
            .and_then(Value::as_i64)
            .is_none_or(|exp| exp <= store::now_unix());
        if expired {
            let _ = store::kv_del(&self.pool, &key).await;
            return Ok(None);
        }
        if value.get("telegram_id").and_then(Value::as_i64) != Some(telegram_id) {
            return Ok(None);
        }
        // R1/P0-8 (E-H3): atomic claim. The old get-then-delete let two
        // concurrent claims (double-tap / Telegram redelivery) both read
        // the payload and both execute. Deleting only the exact row we
        // read means exactly one claimant's DELETE matches; the loser
        // affects 0 rows and gets None.
        let res =
            sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1 AND value = $2")
                .bind(&key)
                .bind(&raw)
                .execute(&self.pool)
                .await?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        Ok(Some(value))
    }

    /// Cancels a confirm nonce, but only for its owner (R1/P0-8: the
    /// cancel callbacks previously deleted any nonce without checking
    /// who created it). Returns whether a row was removed. Callers in
    /// admin.rs / marketing.rs still delete directly — those files are
    /// in the R7 partition; they should switch to this method there.
    pub async fn cancel_confirm(&self, nonce: &str, telegram_id: i64) -> AppResult<bool> {
        let key = format!("confirm:{nonce}");
        let Some(raw) = store::kv_get(&self.pool, &key).await? else {
            return Ok(false);
        };
        let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if value
            .get("expires_at")
            .and_then(Value::as_i64)
            .is_none_or(|exp| exp <= store::now_unix())
        {
            let _ = store::kv_del(&self.pool, &key).await;
            return Ok(false);
        }
        if value.get("telegram_id").and_then(Value::as_i64) != Some(telegram_id) {
            return Ok(false);
        }
        let res =
            sqlx::query("DELETE FROM v2_plugin_telegram_suite_kv WHERE key = $1 AND value = $2")
                .bind(&key)
                .bind(&raw)
                .execute(&self.pool)
                .await?;
        Ok(res.rows_affected() > 0)
    }

    // -- security notices --------------------------------------------------

    /// Original `Notifications::security`: TG to the user + every bound
    /// admin, plus email when `security_email` is on.
    pub async fn security_notice(&self, user: &User, event: &str, detail: &str) -> AppResult<()> {
        let cfg = self.config().await;
        if !cfg.security_tg && !cfg.security_email {
            return Ok(());
        }
        let site = self.site_name().await;
        let when = templates::fmt_datetime(store::now_unix());
        let text = templates::security_notice(&user.email, event, detail);
        // Detail carries old→new values, and the CST date scopes dedupe
        // to one day: retries of the same event dedupe, a later repeat
        // of the same change notifies again.
        let dedupe = format!(
            "security:{}:{}:{}",
            user.id,
            cst_today_string(),
            event_hash(event, detail)
        );
        if cfg.security_tg {
            if let Some(tg) = user.telegram_id.filter(|&tg| tg > 0) {
                delivery::queue_telegram_text(
                    &self.pool,
                    tg,
                    &text,
                    &format!("{dedupe}:user"),
                    None,
                )
                .await?;
            }
            let admin_text = templates::security_notice_admin(&user.email, event, detail, user.id);
            self.notify_admins(&admin_text, &format!("{dedupe}:admin"), None)
                .await?;
        }
        if cfg.security_email {
            // R7/E-M29: substituted values are HTML-escaped (the
            // template itself is admin-authored HTML); subject strips
            // CR as well as LF (header injection).
            let subject = cfg
                .security_mail_subject
                .replace("{{site}}", &site)
                .replace("{{event}}", event)
                .replace("{{email}}", &user.email)
                .replace("{{detail}}", detail)
                .replace("{{time}}", &when)
                .replace(['\n', '\r'], " ");
            let html = cfg
                .security_mail_html
                .replace("{{site}}", &templates::esc(&site))
                .replace("{{event}}", &templates::esc(event))
                .replace("{{email}}", &templates::esc(&user.email))
                .replace("{{detail}}", &templates::esc(detail))
                .replace("{{time}}", &templates::esc(&when));
            delivery::queue_email(
                &self.pool,
                &user.email,
                &subject,
                &html,
                &format!("{dedupe}:mail"),
            )
            .await?;
        }
        Ok(())
    }

    /// Original `securityOnce`: same event, same user, same day → send
    /// at most once.
    pub async fn security_once(
        &self,
        user: &User,
        reason: &str,
        event: &str,
        detail: &str,
    ) -> AppResult<()> {
        let date = cst_today_string();
        let key = format!("security_once:{}:{}:{}", user.id, date, reason);
        // R7/E-M29: atomic claim (insert-or-nothing) so concurrent
        // callers cannot both send; on notice failure the claim is
        // released so a later trigger can still notify today.
        let claimed = sqlx::query(
            "INSERT INTO v2_plugin_telegram_suite_kv (key, value, updated_at)
             VALUES ($1, '1', $2) ON CONFLICT (key) DO NOTHING",
        )
        .bind(&key)
        .bind(store::now_unix())
        .execute(&self.pool)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(());
        }
        match self.security_notice(user, event, detail).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = store::kv_del(&self.pool, &key).await;
                Err(e)
            }
        }
    }

    pub async fn audit(
        &self,
        actor_telegram_id: Option<i64>,
        action: &str,
        target_user_id: Option<i64>,
        meta: Value,
    ) {
        let _ =
            store::audit_insert(&self.pool, actor_telegram_id, action, target_user_id, &meta).await;
    }

    // -- interactive replies ------------------------------------------------

    /// Direct reply for interactive commands (no outbox: the user is
    /// waiting for the answer right now). The sent message is
    /// registered for auto-cleanup (best-effort; no-op when off).
    pub async fn reply(&self, chat_id: i64, text: &str) -> AppResult<()> {
        self.send_interactive(chat_id, text, None).await
    }

    /// Interactive send (command/callback reply, incl. confirm
    /// keyboards): every chunk is registered for chat auto-cleanup
    /// (R7/E-M28 — direct bot.send_text callers bypassed cleanup and
    /// confirm keyboards stayed in chat forever).
    pub async fn send_interactive(
        &self,
        chat_id: i64,
        text: &str,
        reply_markup: Option<Value>,
    ) -> AppResult<()> {
        let ids = self.bot.send_text_ids(chat_id, text, reply_markup).await?;
        for id in ids {
            self.cleanup_registrar()
                .register_bot_message(chat_id, Some(id))
                .await;
        }
        Ok(())
    }

    pub async fn reply_with_keyboard(
        &self,
        chat_id: i64,
        text: &str,
        rows: Vec<Vec<(String, String)>>,
    ) -> AppResult<()> {
        let keyboard = inline_keyboard(rows);
        self.send_interactive(chat_id, text, Some(keyboard)).await
    }

    pub async fn answer_callback(&self, callback_query_id: &str, text: &str) -> AppResult<()> {
        self.bot.answer_callback(callback_query_id, text).await?;
        Ok(())
    }

    // -- best-effort event hooks for the API routes ---------------------
    // Each loads what it needs and never fails the request. The routes
    // call these after the underlying operation succeeded.

    /// Payment callback `Opened`: payment success + order opened
    /// notifications (each flag-gated, each deduped).
    pub async fn hook_payment_opened(&self, trade_no: &str) {
        let Ok(Some(order)) = store::find_order_by_trade_no(&self.pool, trade_no).await else {
            return;
        };
        let _ =
            crate::services::telegram_suite::notifications::notify_payment_succeeded(self, &order)
                .await;
        let _ =
            crate::services::telegram_suite::notifications::notify_order_opened(self, &order).await;
    }

    /// User ticket created via the web/API route: notify bound admins.
    pub async fn hook_ticket_created(&self, ticket_id: i64) {
        let Ok(Some(ticket)) = store::find_ticket(&self.pool, ticket_id).await else {
            return;
        };
        let Ok(Some(user)) = store::find_user_by_id(&self.pool, ticket.user_id).await else {
            return;
        };
        let Ok(Some(last)) = store::latest_ticket_message(&self.pool, ticket.id).await else {
            return;
        };
        let _ = crate::services::telegram_suite::self_service::notify_ticket_to_admins(
            self,
            ticket.id,
            &user,
            &ticket.subject,
            &last.message,
            true,
        )
        .await;
    }

    /// User replied to their own ticket via the web/API route.
    pub async fn hook_ticket_user_replied(&self, ticket_id: i64) {
        let Ok(Some(ticket)) = store::find_ticket(&self.pool, ticket_id).await else {
            return;
        };
        let Ok(Some(user)) = store::find_user_by_id(&self.pool, ticket.user_id).await else {
            return;
        };
        let Ok(Some(last)) = store::latest_ticket_message(&self.pool, ticket_id).await else {
            return;
        };
        let _ = crate::services::telegram_suite::self_service::notify_ticket_to_admins(
            self,
            ticket_id,
            &user,
            &ticket.subject,
            &last.message,
            false,
        )
        .await;
    }

    /// Generic per-user security notice (password change, token/secret
    /// reset, admin mutations) by user id.
    pub async fn hook_user_security(&self, user_id: i64, event: &str, detail: &str) {
        let Ok(Some(user)) = store::find_user_by_id(&self.pool, user_id).await else {
            return;
        };
        let _ = self.security_notice(&user, event, detail).await;
    }

    /// Admin user update via the panel: notifies the user about the
    /// changed fields, and the old email when the email changed.
    pub async fn hook_admin_user_updated(
        &self,
        user_id: i64,
        old_email: Option<String>,
        changes: Vec<String>,
    ) {
        if changes.is_empty() {
            return;
        }
        let Ok(Some(new)) = store::find_user_by_id(&self.pool, user_id).await else {
            return;
        };
        let detail = format!("管理员修改了账号信息：{}", changes.join("、"));
        let _ = self.security_notice(&new, "账号信息变更", &detail).await;
        if changes.iter().any(|c| c.starts_with("邮箱"))
            && let Some(old_email) = old_email
            && old_email != new.email
        {
            let _ = delivery::queue_email(
                &self.pool,
                &old_email,
                "账号安全提醒：邮箱已变更",
                "账号邮箱已被管理员修改；如非本人操作，请立即联系管理员。",
                &format!(
                    "security:{user_id}:{}:email-change:mail",
                    cst_today_string()
                ),
            )
            .await;
        }
    }

    /// The public bot command menu, in display order. `/bind` and
    /// `/unbind` are legacy commands (handled by `TelegramService`),
    /// but they must be listed here too: this sync runs on the first
    /// incoming message after every API restart and overwrites the
    /// menu, so anything missing here disappears from the menu.
    fn public_commands() -> Vec<(String, String)> {
        vec![
            ("start".into(), "打开服务菜单".into()),
            ("account".into(), "我的账号".into()),
            ("bind".into(), "绑定账号".into()),
            ("unbind".into(), "解绑账号".into()),
            ("traffic".into(), "流量与套餐".into()),
            ("nodes".into(), "节点状态".into()),
            ("invite".into(), "邀请收益".into()),
            ("tickets".into(), "我的工单".into()),
            ("ticketnew".into(), "新建工单".into()),
            ("reminders".into(), "提醒设置".into()),
            ("digest".into(), "用量简报".into()),
            ("resetsub".into(), "重置订阅链接".into()),
            ("topup".into(), "充值余额".into()),
            ("renew".into(), "续费套餐".into()),
            ("checkin".into(), "每日签到".into()),
            ("dayrank".into(), "今日排行".into()),
            ("weekrank".into(), "本周排行".into()),
            ("monthrank".into(), "本月排行".into()),
            ("myrewards".into(), "我的奖励".into()),
            ("lottery".into(), "签到奖池".into()),
            ("group".into(), "入群链接".into()),
        ]
    }

    /// Sets the public bot command menu. `/admin` is deliberately
    /// never listed (original: the public menu hides the admin entry).
    pub async fn sync_public_commands(&self) -> AppResult<()> {
        self.bot.set_my_commands(&Self::public_commands()).await
    }

    /// Manual log cleanup (admin "清理日志" button, one per tab).
    /// `req.before`, when set (custom date in the dialog), overrides the
    /// range preset; otherwise the range preset decides the cutoff, same
    /// as the mail-log cleanup. `dry_run` only counts (the preview shown
    /// in the confirm dialog) and deletes nothing.
    ///
    /// Guard: a `before` in the future is rejected — a future cutoff
    /// would silently match every row, which is what the "delete all"
    /// preset is for. Only the six log tables are reachable (see
    /// [`store::TelegramSuiteLogKind`]); the kv payload table and the
    /// chat-cleanup queue are never touched by this path.
    ///
    /// Audit trail: the admin POST middleware records the cleanup call
    /// itself AFTER the handler returns, so no explicit audit insert is
    /// needed here.
    pub async fn cleanup_logs(
        &self,
        kind: store::TelegramSuiteLogKind,
        req: &LogCleanupRequest,
    ) -> AppResult<LogCleanupResultDto> {
        let now = Utc::now();
        if let Some(before) = req.before
            && before > now + chrono::Duration::minutes(5)
        {
            return Err(AppError::validation(
                "清理时间不能是未来时间：请选过去的时间，或用“全部删除”清空整张表",
            ));
        }
        let cutoff = req
            .before
            .or_else(|| req.range.cutoff(now))
            .map(|dt| dt.timestamp());
        let matched = store::count_suite_logs_before(&self.pool, kind, cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            store::delete_suite_logs_before(&self.pool, kind, cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }
}

fn event_hash(event: &str, detail: &str) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(event.as_bytes());
    hasher.update(b"|");
    hasher.update(detail.as_bytes());
    hex::encode(&hasher.finalize()[..8])
}

// ---------------------------------------------------------------------------
// CST (UTC+8, no DST) date helpers — the original's schedule is in local
// time; the fork's cron runs in UTC, so jobs convert at the boundary.
// ---------------------------------------------------------------------------

pub fn cst_now() -> chrono::DateTime<Tz> {
    Utc::now().with_timezone(&CST)
}

pub fn cst_today_string() -> String {
    cst_now().format("%Y-%m-%d").to_string()
}

pub fn cst_date(unix: i64) -> NaiveDate {
    CST.timestamp_opt(unix, 0)
        .single()
        .map(|dt| dt.date_naive())
        .unwrap_or_else(|| Utc::now().date_naive())
}

/// ISO-week key, e.g. `2026-W49` (original `periodKey('week')`).
pub fn period_key(period: &str, date: NaiveDate) -> String {
    match period {
        "week" => {
            let iso = date.iso_week();
            format!("{}-W{:02}", iso.year(), iso.week())
        }
        "month" => date.format("%Y-%m").to_string(),
        _ => date.format("%Y-%m-%d").to_string(),
    }
}

/// Inclusive start / exclusive end dates for a period key's range.
/// `day`: that day; `week`: Monday..next Monday; `month`: the month.
pub fn period_range(period: &str, date: NaiveDate) -> (NaiveDate, NaiveDate) {
    match period {
        "week" => {
            let monday =
                date - chrono::Duration::days(i64::from(date.weekday().num_days_from_monday()));
            (monday, monday + chrono::Duration::days(7))
        }
        "month" => {
            let start = NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date);
            let end = if date.month() == 12 {
                NaiveDate::from_ymd_opt(date.year() + 1, 1, 1).unwrap_or(date)
            } else {
                NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1).unwrap_or(date)
            };
            (start, end)
        }
        _ => (date, date + chrono::Duration::days(1)),
    }
}

/// Unix bounds (CST midnight) for a date range.
pub fn date_range_unix(start: NaiveDate, end: NaiveDate) -> (i64, i64) {
    let start_ts = start
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| dt.and_local_timezone(CST).single().map(|d| d.timestamp()))
        .unwrap_or(0);
    let end_ts = end
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| dt.and_local_timezone(CST).single().map(|d| d.timestamp()))
        .unwrap_or(0);
    (start_ts, end_ts)
}

pub fn parse_date_arg(arg: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(arg.trim(), "%Y-%m-%d").ok()
}

pub fn parse_month_arg(arg: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(&format!("{arg}-01"), "%Y-%m-%d").ok()
}

pub fn parse_week_arg(arg: &str) -> Option<(NaiveDate, NaiveDate)> {
    // `YYYY-Www` (original report arg).
    let (year, week) = arg.trim().split_once("-W")?;
    let year: i32 = year.parse().ok()?;
    let week: u32 = week.parse().ok()?;
    // R7/E-M29: reject W00/W54+ and absurd years instead of letting
    // date arithmetic overflow/panic on admin input.
    if !(1970..=2100).contains(&year) || !(1..=53).contains(&week) {
        return None;
    }
    let jan4 = NaiveDate::from_ymd_opt(year, 1, 4)?;
    let monday = jan4 - chrono::Duration::days(i64::from(jan4.weekday().num_days_from_monday()));
    let start = monday.checked_add_signed(chrono::Duration::weeks(i64::from(week) - 1))?;
    // The computed Monday must belong to the requested ISO year/week.
    if start.iso_week().year() != year || start.iso_week().week() != week {
        return None;
    }
    Some((start, start.checked_add_signed(chrono::Duration::days(7))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_hash_distinguishes_values() {
        let a = event_hash(
            "账号信息变更",
            "管理员修改了账号信息：设备限制（3 台 → 5 台）",
        );
        let b = event_hash(
            "账号信息变更",
            "管理员修改了账号信息：设备限制（5 台 → 3 台）",
        );
        assert_ne!(a, b);
        assert_eq!(
            a,
            event_hash(
                "账号信息变更",
                "管理员修改了账号信息：设备限制（3 台 → 5 台）"
            )
        );
    }

    #[test]
    fn week_key_and_range() {
        // 2026-12-08 is a Tuesday; ISO week 50 of 2026.
        let date = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(period_key("week", date), "2026-W50");
        let (start, end) = period_range("week", date);
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 12, 14).unwrap());
        assert_eq!(period_key("month", date), "2026-12");
        assert_eq!(period_key("day", date), "2026-12-08");
    }

    #[test]
    fn week_arg_parses() {
        let (start, end) = parse_week_arg("2026-W50").unwrap();
        assert_eq!(start, NaiveDate::from_ymd_opt(2026, 12, 7).unwrap());
        assert_eq!(end, NaiveDate::from_ymd_opt(2026, 12, 14).unwrap());
        // R7: out-of-range weeks/years are rejected here, not clamped.
        assert!(parse_week_arg("2026-W99").is_none());
        assert!(parse_week_arg("2026-W00").is_none());
        assert!(parse_week_arg("1969-W01").is_none());
    }

    #[test]
    fn public_commands_include_bind_unbind() {
        let commands = TelegramSuiteService::public_commands();
        let names: Vec<&str> = commands.iter().map(|(n, _)| n.as_str()).collect();
        // Bind/unbind sit right after the account entry so users find
        // them next to their account commands.
        assert_eq!(&names[0..4], ["start", "account", "bind", "unbind"]);
        // Descriptions match the legacy menu wording.
        let desc = |name: &str| {
            commands
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, d)| d.as_str())
        };
        assert_eq!(desc("bind"), Some("绑定账号"));
        assert_eq!(desc("unbind"), Some("解绑账号"));
        // No duplicates, and /admin stays hidden from the public menu.
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(seen.insert(*name), "duplicate command: {name}");
        }
        assert!(!names.contains(&"admin"));
    }

    #[test]
    fn date_range_unix_cst() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let (s, e) = date_range_unix(date, date + chrono::Duration::days(1));
        assert_eq!(e - s, 86400);
        // 2026-12-08 00:00 CST = 2026-12-07 16:00 UTC.
        assert_eq!(s, 1_796_659_200);
    }
}
