//! Conversation auto-cleanup for the Telegram Suite.
//!
//! When `chat_cleanup_enabled` is on, messages in a conversation with
//! the bot are registered in `v2_plugin_telegram_suite_chat_cleanup`
//! (chat id, message id, send time, delete time; **no message
//! content**) and deleted by the every-minute
//! `telegram-suite:chat-cleanup` job once `chat_cleanup_delay_seconds`
//! (default 300 s) has passed. Registration scope: passive
//! conversation only — bot replies to user interaction, all
//! private-chat messages, and — in groups — ONLY
//! messages directed at the bot (commands, or replies to a bot
//! message; R-M2). Proactive pushes (delivery outbox: ticket / node
//! alert / payment / security notifications) are never registered.
//! Ordinary group chatter between members is never
//! registered, so the bot cannot delete strangers' messages.
//!
//! Hard limits, all honoured here rather than at the call sites:
//! * Bot API can only delete messages sent within the last 48 hours
//!   (`TELEGRAM_DELETE_WINDOW_SECS`). The delay setting is capped at
//!   47 hours (`MAX_CHAT_CLEANUP_DELAY_SECS`) at save time, so a
//!   normally-due row is always inside the window; rows that outlive
//!   the window anyway (job downtime) are pruned, never retried.
//! * Group messages need the bot to be a group admin with delete
//!   permission. A failed delete is logged and retried (max 3
//!   attempts), never fatal: one bad row never stops the batch.
//! * At most `CLEANUP_BATCH` deletes per run, sequential awaits —
//!   far below the Bot API rate limit.
//! * Claiming is atomic (R-L6): `cleanup_claim_due` marks rows with
//!   `claimed_at` in one `UPDATE ... RETURNING`, so two overlapping
//!   runs never delete the same message twice. A claim older than
//!   600 s is stale (crashed run) and re-claimable; a failed delete
//!   clears the claim immediately via `cleanup_bump_attempts`.
//!
//! Registration is best-effort everywhere: a missing table (migration
//! not run yet) or a DB error is logged and the conversation continues.
//! The runner itself is generic over [`CleanupStore`] /
//! [`MessageDeleter`] so the whole loop is unit-testable with fakes
//! and a mock transport — no real Bot, no live database.

use std::future::Future;
use std::pin::Pin;

use sqlx::PgPool;
use tracing::{info, warn};

use crate::error::AppResult;
use crate::services::telegram_suite::bot::SuiteBot;
use crate::services::telegram_suite::config::{
    MAX_CHAT_CLEANUP_DELAY_SECS, TELEGRAM_DELETE_WINDOW_SECS, TelegramSuiteConfig, load_config,
};
use crate::services::telegram_suite::service::TelegramSuiteService;
use crate::services::telegram_suite::store::{self, CleanupRow};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Deletes per cleanup run (one minute's worth, sequential).
pub const CLEANUP_BATCH: i64 = 100;

/// Failed deletes per row before it is dropped (same budget as the
/// delivery outbox's 3 attempts).
pub const CLEANUP_MAX_ATTEMPTS: i64 = 3;

/// `sent_at + delay`, clamped so the expiry never leaves the 48-hour
/// delete window (delay is already capped at save time; the clamp only
/// guards hand-written settings rows).
pub fn compute_delete_at(sent_at: i64, delay_secs: i64) -> i64 {
    let delay = delay_secs.clamp(0, MAX_CHAT_CLEANUP_DELAY_SECS);
    sent_at.saturating_add(delay)
}

/// True when the message is already past the 48-hour delete window
/// and can never be deleted.
pub fn is_too_old(now: i64, sent_at: i64) -> bool {
    now - sent_at > TELEGRAM_DELETE_WINDOW_SECS
}

// ---------------------------------------------------------------------------
// registration
// ---------------------------------------------------------------------------

/// Registers messages for cleanup. Holds the pool + settings so the
/// delivery drain (which has no service handle) can register the
/// messages it actually sends.
#[derive(Clone)]
pub struct CleanupRegistrar {
    pool: PgPool,
    settings: SettingService,
}

impl CleanupRegistrar {
    pub fn new(pool: PgPool, settings: SettingService) -> Self {
        Self { pool, settings }
    }

    /// Registers one message with an already-loaded config (the
    /// webhook path, which loaded it for dispatch anyway). No-op when
    /// cleanup is off, the delay is 0, or there is no message id.
    /// Best-effort: a DB error is logged, never returned.
    pub async fn register_with_config(
        &self,
        cfg: &TelegramSuiteConfig,
        chat_id: i64,
        message_id: Option<i64>,
        sent_at: i64,
    ) {
        let Some(mid) = message_id.filter(|m| *m != 0) else {
            return;
        };
        let Some(delay) = cfg.chat_cleanup_delay() else {
            return;
        };
        let delete_at = compute_delete_at(sent_at, delay);
        if let Err(e) = store::cleanup_register(&self.pool, chat_id, mid, sent_at, delete_at).await
        {
            warn!(chat_id, message_id = mid, error = %e, detail = %e.log_detail(), "chat cleanup: failed to register message");
        }
    }

    /// Registers a bot-sent message (sent just now) after loading the
    /// config. Used by the direct-reply helpers and the delivery drain.
    pub async fn register_bot_message(&self, chat_id: i64, message_id: Option<i64>) {
        let cfg = load_config(&self.settings).await;
        self.register_with_config(&cfg, chat_id, message_id, store::now_unix())
            .await;
    }
}

// ---------------------------------------------------------------------------
// runner
// ---------------------------------------------------------------------------

/// Outcome of one cleanup run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatCleanupSummary {
    /// Rows deleted via `deleteMessage`.
    pub deleted: i64,
    /// Delete calls that returned false this run (already deleted, too
    /// old, or no permission — each logged with its chat/message id).
    pub failed: i64,
    /// Rows dropped because their message is past the 48-hour window.
    pub dropped_stale: i64,
    /// Failed rows kept for another attempt (below the 3-attempt cap).
    pub pending_retry: i64,
}

/// Storage seam for the cleanup loop (production: [`PgPool`]).
pub trait CleanupStore: Send + Sync {
    fn claim_due<'a>(&'a self, now: i64, limit: i64) -> BoxFuture<'a, AppResult<Vec<CleanupRow>>>;
    fn delete_row<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<()>>;
    fn bump_attempts<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<i32>>;
    fn prune_stale<'a>(&'a self, sent_before: i64) -> BoxFuture<'a, AppResult<u64>>;
}

impl CleanupStore for PgPool {
    fn claim_due<'a>(&'a self, now: i64, limit: i64) -> BoxFuture<'a, AppResult<Vec<CleanupRow>>> {
        Box::pin(async move { store::cleanup_claim_due(self, now, limit).await })
    }

    fn delete_row<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move { store::cleanup_delete_row(self, id).await })
    }

    fn bump_attempts<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<i32>> {
        Box::pin(async move { store::cleanup_bump_attempts(self, id).await })
    }

    fn prune_stale<'a>(&'a self, sent_before: i64) -> BoxFuture<'a, AppResult<u64>> {
        Box::pin(async move { store::cleanup_prune_stale(self, sent_before).await })
    }
}

/// Delete seam (production: [`SuiteBot`]; `delete_message` already
/// returns false instead of failing, so the loop never aborts).
pub trait MessageDeleter: Send + Sync {
    fn delete_message<'a>(&'a self, chat_id: i64, message_id: i64) -> BoxFuture<'a, bool>;
}

impl MessageDeleter for SuiteBot {
    fn delete_message<'a>(&'a self, chat_id: i64, message_id: i64) -> BoxFuture<'a, bool> {
        Box::pin(async move { SuiteBot::delete_message(self, chat_id, message_id).await })
    }
}

/// One cleanup pass: prune over-48h rows, then delete due rows one by
/// one. A single failure is logged and the row is retried next run
/// (up to [`CLEANUP_MAX_ATTEMPTS`]); it never stops the batch.
pub async fn run_cleanup_with(
    store: &dyn CleanupStore,
    deleter: &dyn MessageDeleter,
    now: i64,
) -> AppResult<ChatCleanupSummary> {
    let mut summary = ChatCleanupSummary::default();
    let pruned = store.prune_stale(now - TELEGRAM_DELETE_WINDOW_SECS).await?;
    summary.dropped_stale = i64::try_from(pruned).unwrap_or(i64::MAX);
    if pruned > 0 {
        info!(
            pruned,
            "chat cleanup: dropped rows past the 48h delete window"
        );
    }
    let rows = store.claim_due(now, CLEANUP_BATCH).await?;
    for row in rows {
        // Belt and braces: prune already removed these, but a row
        // claimed in the same second could still be over the window.
        if is_too_old(now, row.sent_at) {
            let _ = store.delete_row(row.id).await;
            summary.dropped_stale += 1;
            continue;
        }
        if deleter.delete_message(row.chat_id, row.message_id).await {
            let _ = store.delete_row(row.id).await;
            summary.deleted += 1;
        } else {
            // Group chats (negative chat id) fail most often because
            // the bot is not an admin or lacks delete permission;
            // private chats fail when the message is already gone.
            warn!(
                chat_id = row.chat_id,
                message_id = row.message_id,
                is_group = row.chat_id < 0,
                "chat cleanup: deleteMessage failed (already deleted, too old, or no permission in group)"
            );
            summary.failed += 1;
            match store.bump_attempts(row.id).await {
                Ok(attempts) if i64::from(attempts) >= CLEANUP_MAX_ATTEMPTS => {
                    let _ = store.delete_row(row.id).await;
                }
                Ok(_) => summary.pending_retry += 1,
                Err(e) => {
                    // The row stays queued; next run retries it.
                    warn!(row_id = row.id, error = %e, detail = %e.log_detail(), "chat cleanup: failed to record attempt");
                    summary.pending_retry += 1;
                }
            }
        }
    }
    Ok(summary)
}

/// Service entry point: no-op when the switch is off or the delay is
/// 0; otherwise one [`run_cleanup_with`] pass over the suite pool/bot.
pub async fn run_chat_cleanup(svc: &TelegramSuiteService) -> AppResult<ChatCleanupSummary> {
    if svc.config().await.chat_cleanup_delay().is_none() {
        // R7/E-M28: switch off must not let rows accumulate forever
        // and then batch-delete on re-enable. Prune rows already past
        // the 48h window (no message deletion while off).
        let pruned = store::cleanup_clear_all(&svc.pool).await.unwrap_or(0);
        return Ok(ChatCleanupSummary {
            dropped_stale: i64::try_from(pruned).unwrap_or(i64::MAX),
            ..Default::default()
        });
    }
    let summary = run_cleanup_with(&svc.pool, &*svc.bot, store::now_unix()).await?;
    if summary.deleted > 0 || summary.failed > 0 || summary.dropped_stale > 0 {
        info!(
            deleted = summary.deleted,
            failed = summary.failed,
            dropped_stale = summary.dropped_stale,
            pending_retry = summary.pending_retry,
            "telegram-suite:chat-cleanup finished"
        );
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};

    use crate::services::telegram::{TelegramBotCommand, TelegramBotInfo, TelegramTransport};

    /// In-memory store fake: rows keyed by id.
    struct MemCleanupStore {
        rows: Mutex<HashMap<i64, CleanupRow>>,
    }

    impl MemCleanupStore {
        fn new(rows: Vec<CleanupRow>) -> Self {
            let map: HashMap<i64, CleanupRow> = rows.into_iter().map(|r| (r.id, r)).collect();
            Self {
                rows: Mutex::new(map),
            }
        }

        fn row(id: i64, chat_id: i64, message_id: i64, sent_at: i64, delete_at: i64) -> CleanupRow {
            CleanupRow {
                id,
                chat_id,
                message_id,
                sent_at,
                delete_at,
                attempts: 0,
                created_at: sent_at,
            }
        }

        fn remaining_ids(&self) -> Vec<i64> {
            let mut ids: Vec<i64> = self.rows.lock().unwrap().keys().copied().collect();
            ids.sort_unstable();
            ids
        }

        fn attempts_of(&self, id: i64) -> Option<i32> {
            self.rows.lock().unwrap().get(&id).map(|r| r.attempts)
        }
    }

    impl CleanupStore for MemCleanupStore {
        fn claim_due<'a>(
            &'a self,
            now: i64,
            limit: i64,
        ) -> BoxFuture<'a, AppResult<Vec<CleanupRow>>> {
            Box::pin(async move {
                let mut rows: Vec<CleanupRow> = self
                    .rows
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|r| r.delete_at <= now)
                    .cloned()
                    .collect();
                rows.sort_by_key(|r| r.delete_at);
                rows.truncate(usize::try_from(limit.max(0)).unwrap_or(0));
                Ok(rows)
            })
        }

        fn delete_row<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async move {
                self.rows.lock().unwrap().remove(&id);
                Ok(())
            })
        }

        fn bump_attempts<'a>(&'a self, id: i64) -> BoxFuture<'a, AppResult<i32>> {
            Box::pin(async move {
                let mut rows = self.rows.lock().unwrap();
                let row = rows
                    .get_mut(&id)
                    .ok_or_else(|| crate::error::AppError::validation("cleanup row gone"))?;
                row.attempts += 1;
                Ok(row.attempts)
            })
        }

        fn prune_stale<'a>(&'a self, sent_before: i64) -> BoxFuture<'a, AppResult<u64>> {
            Box::pin(async move {
                let mut rows = self.rows.lock().unwrap();
                let before = rows.len();
                rows.retain(|_, r| r.sent_at >= sent_before);
                Ok((before - rows.len()) as u64)
            })
        }
    }

    /// Mock transport: `deleteMessage` succeeds except for the
    /// configured failing message ids; every call is recorded.
    /// `sendMessage` returns a fixed message id so `SuiteBot` replies
    /// can be exercised too.
    struct MockCleanupTransport {
        calls: Mutex<Vec<(i64, i64)>>,
        fail_ids: Vec<i64>,
    }

    impl MockCleanupTransport {
        fn new(fail_ids: Vec<i64>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                fail_ids,
            }
        }
    }

    impl TelegramTransport for MockCleanupTransport {
        fn get_me<'a>(&'a self, _bot_token: &str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
            Box::pin(async {
                Ok(TelegramBotInfo {
                    id: 1,
                    username: "test_bot".into(),
                    first_name: None,
                })
            })
        }

        fn set_webhook<'a>(
            &'a self,
            _bot_token: &str,
            _webhook_url: &'a str,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn set_my_commands<'a>(
            &'a self,
            _bot_token: &str,
            _commands: &'a [TelegramBotCommand],
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn send_message<'a>(
            &'a self,
            _bot_token: &str,
            _chat_id: i64,
            _text: &'a str,
            _parse_mode: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn bot_api<'a>(
            &'a self,
            _bot_token: &str,
            method: &'a str,
            params: serde_json::Value,
        ) -> BoxFuture<'a, AppResult<serde_json::Value>> {
            let method = method.to_string();
            Box::pin(async move {
                if method == "deleteMessage" {
                    let chat_id = params.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
                    let message_id = params
                        .get("message_id")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    self.calls.lock().unwrap().push((chat_id, message_id));
                    if self.fail_ids.contains(&message_id) {
                        return Err(crate::error::AppError::validation(
                            "Bad Request: message to delete not found",
                        ));
                    }
                    return Ok(json!({"ok": true, "result": true}));
                }
                if method == "sendMessage" {
                    return Ok(json!({"ok": true, "result": {"message_id": 777}}));
                }
                Err(crate::error::AppError::validation("unknown method"))
            })
        }

        fn approve_chat_join_request<'a>(
            &'a self,
            _bot_token: &str,
            _chat_id: i64,
            _user_id: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn decline_chat_join_request<'a>(
            &'a self,
            _bot_token: &str,
            _chat_id: i64,
            _user_id: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn suite_bot(transport: Arc<MockCleanupTransport>, token: &str) -> SuiteBot {
        use std::collections::HashMap as Map;
        use std::sync::{Arc, Mutex as StdMutex};
        use std::time::Duration;

        use crate::settings::{SettingService, SettingStore};

        struct MemStore {
            rows: StdMutex<Map<String, Option<String>>>,
        }

        impl SettingStore for MemStore {
            fn load_from_cache(
                &self,
            ) -> Pin<Box<dyn Future<Output = AppResult<Option<Map<String, String>>>> + Send + '_>>
            {
                Box::pin(async { Ok(None) })
            }
            fn save_to_cache(
                &self,
                _raw: &Map<String, String>,
            ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn invalidate_cache(&self) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn load_all_from_db(
                &self,
            ) -> Pin<Box<dyn Future<Output = AppResult<Map<String, Option<String>>>> + Send + '_>>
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

        let settings = SettingService::with_store(
            Arc::new(MemStore {
                rows: StdMutex::new(Map::from([(
                    "telegram_bot_token".to_string(),
                    Some(token.to_string()),
                )])),
            }),
            Duration::from_secs(60),
        );
        SuiteBot::new(transport, settings)
    }

    fn mock_bot(fail_ids: Vec<i64>) -> (SuiteBot, Arc<MockCleanupTransport>) {
        let transport = Arc::new(MockCleanupTransport::new(fail_ids));
        let bot = suite_bot(Arc::clone(&transport), "test-token");
        (bot, transport)
    }

    #[test]
    fn delete_at_and_window_helpers() {
        assert_eq!(compute_delete_at(1_000_000, 300), 1_000_300);
        // Delay over the cap clamps to 47h (save-time validation
        // rejects it, this only guards hand-written rows).
        assert_eq!(
            compute_delete_at(1_000_000, 999_999),
            1_000_000 + MAX_CHAT_CLEANUP_DELAY_SECS
        );
        assert!(!is_too_old(1_000_000, 1_000_000 - 100));
        assert!(is_too_old(
            1_000_000,
            1_000_000 - TELEGRAM_DELETE_WINDOW_SECS - 1
        ));
    }

    /// Due rows are deleted; not-yet-due rows stay; the batch is
    /// sequential and bounded.
    #[tokio::test]
    async fn due_rows_deleted_not_yet_due_kept() {
        let now = 1_800_000_000i64;
        let store = MemCleanupStore::new(vec![
            MemCleanupStore::row(1, 111, 10, now - 400, now - 100),
            MemCleanupStore::row(2, 111, 11, now - 400, now + 600),
            MemCleanupStore::row(3, -100222, 20, now - 400, now - 1),
        ]);
        let (bot, _transport) = mock_bot(vec![]);
        let summary = run_cleanup_with(&store, &bot, now).await.unwrap();
        assert_eq!(summary.deleted, 2);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.dropped_stale, 0);
        assert_eq!(summary.pending_retry, 0);
        // Only the not-yet-due row (id 2) remains.
        assert_eq!(store.remaining_ids(), vec![2]);
    }

    /// One failing delete (no permission / already deleted) is logged
    /// and retried, the rest of the batch still runs, and the row is
    /// dropped after 3 failed attempts.
    #[tokio::test]
    async fn failing_row_retried_then_dropped_rest_continues() {
        let now = 1_800_000_000i64;
        let store = MemCleanupStore::new(vec![
            MemCleanupStore::row(1, -100222, 10, now - 400, now - 100),
            MemCleanupStore::row(2, 111, 11, now - 400, now - 100),
        ]);
        let (bot, _transport) = mock_bot(vec![10]);
        // Attempt 1: row 2 deleted, row 1 fails and stays (attempts 1).
        let s1 = run_cleanup_with(&store, &bot, now).await.unwrap();
        assert_eq!((s1.deleted, s1.failed, s1.pending_retry), (1, 1, 1));
        assert_eq!(store.attempts_of(1), Some(1));
        assert_eq!(store.remaining_ids(), vec![1]);
        // Attempt 2: still failing, attempts 2.
        let s2 = run_cleanup_with(&store, &bot, now).await.unwrap();
        assert_eq!((s2.deleted, s2.failed, s2.pending_retry), (0, 1, 1));
        assert_eq!(store.attempts_of(1), Some(2));
        // Attempt 3: cap reached, row dropped.
        let s3 = run_cleanup_with(&store, &bot, now).await.unwrap();
        assert_eq!((s3.deleted, s3.failed, s3.pending_retry), (0, 1, 0));
        assert!(store.remaining_ids().is_empty());
    }

    /// Rows past the 48-hour window are pruned without any Bot API
    /// call (they can never be deleted).
    #[tokio::test]
    async fn over_48h_rows_pruned_without_api_call() {
        let now = 1_800_000_000i64;
        let old = now - TELEGRAM_DELETE_WINDOW_SECS - 60;
        let store = MemCleanupStore::new(vec![
            MemCleanupStore::row(1, 111, 10, old, old + 300),
            MemCleanupStore::row(2, 111, 11, now - 400, now - 100),
        ]);
        let (bot, transport) = mock_bot(vec![]);
        let summary = run_cleanup_with(&store, &bot, now).await.unwrap();
        assert_eq!(summary.deleted, 1);
        assert_eq!(summary.dropped_stale, 1);
        assert!(store.remaining_ids().is_empty());
        // Only the live row's delete was attempted.
        assert_eq!(transport.calls.lock().unwrap().clone(), vec![(111, 11)]);
    }

    /// The mock transport records deleteMessage calls; `SuiteBot`'s
    /// bool return (false on Telegram refusal) is what the runner
    /// keys its retry/drop decision on.
    #[tokio::test]
    async fn suite_bot_delete_message_bool_via_mock_transport() {
        let (bot, transport) = mock_bot(vec![99]);
        assert!(bot.delete_message(111, 10).await);
        assert!(!bot.delete_message(111, 99).await);
        assert_eq!(
            transport.calls.lock().unwrap().clone(),
            vec![(111, 10), (111, 99)]
        );
    }
}
