use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::{FromRow, PgPool};
use tracing::{error, info, warn};
use uuid::Uuid;
use xboard_core::db::{
    pg_kv_cleanup_expired, pg_kv_del, pg_kv_set, pg_kv_set_nx, pg_kv_set_nx_batch,
};
use xboard_core::error::AppResult;
use xboard_core::redis_pool::RuntimeRedisCache;
use xboard_core::services::admin_ops::{
    AdminOpsService, CommissionSettlementReport, OrderCheckReport,
};
use xboard_core::services::cache_keys;
use xboard_core::services::mail::{MailService, SendMailRequest};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::statistical::StatisticalService;
use xboard_core::services::telegram::TelegramService;
use xboard_core::services::telegram_suite::service::{CST, cst_now};
use xboard_core::services::telegram_suite::store::is_loopback_host;
use xboard_core::services::traffic_reset_admin::{
    BatchResetReport, TrafficResetService as AdminTrafficResetService, format_traffic_bytes,
};
use xboard_core::settings::SettingService;

use crate::lock::{DistributedLock, run_with_lock};
use crate::metrics::JobMetricsRegistry;
use crate::queue::{AsyncJob, JobDispatcher};
use crate::run_log::{JobRunRecord, delete_job_run_logs_older_than};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Best-effort `heartbeat:schedule` write for the Telegram Suite: the
/// suite's `/admin alerts` overview renders this as "N 分钟前" (or
/// "未记录" when no suite run has happened yet). A failed write must
/// never fail the job that just ran.
async fn touch_suite_schedule_heartbeat(
    suite: &xboard_core::services::telegram_suite::service::TelegramSuiteService,
) {
    let now = xboard_core::services::telegram_suite::store::now_unix().to_string();
    let _ = xboard_core::services::telegram_suite::store::kv_set(
        &suite.pool,
        "heartbeat:schedule",
        &now,
    )
    .await;
}

/// User whose traffic exceeded quota and must be removed from active proxy nodes.
#[derive(Debug, Clone, FromRow)]
pub struct TrafficExceededUser {
    pub id: i64,
    pub uuid: Uuid,
    pub group_id: Option<i64>,
}

/// User eligible for expiring or high-traffic reminder notification.
#[derive(Debug, Clone, FromRow)]
pub struct RemindUser {
    pub id: i64,
    pub email: String,
    pub telegram_id: Option<i64>,
    pub u: i64,
    pub d: i64,
    pub transfer_enable: i64,
    pub expired_at: Option<DateTime<Utc>>,
}

/// Summary of deleted historical rows & expired gift cards from `run_reset_log`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogCleanupSummary {
    pub stat_user_deleted: u64,
    pub stat_server_deleted: u64,
    pub audit_log_deleted: u64,
    pub machine_load_deleted: u64,
    /// `v2_job_run_log` rows older than 30 days.
    pub job_run_log_deleted: u64,
    pub expired_gift_cards_marked: u64,
    /// R6 E-M5: subscription risk events older than 90 days.
    pub risk_events_deleted: u64,
}

/// Summary of expiring & high-traffic notifications dispatched in `run_send_remind`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemindDispatchSummary {
    pub expire_emails_sent: u64,
    pub expire_telegram_sent: u64,
    pub traffic_emails_sent: u64,
    pub traffic_telegram_sent: u64,
    /// R6 P1-27: enqueue/send failures. Non-zero fails the daily
    /// run so catch-up retries (dedup keys prevent duplicates).
    pub enqueue_failures: u64,
}

/// Offline node candidate detected during `run_check_server`.
#[derive(Debug, Clone, FromRow)]
pub struct OfflineServerInfo {
    pub id: i64,
    pub server_type: String,
    pub name: String,
    pub host: String,
}

/// Storage abstraction used by periodic background jobs (allows in-memory unit testing).
pub trait JobMaintenanceStore: Send + Sync {
    fn pop_pending_traffic_exceeded_users(
        &self,
        limit: usize,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>>;
    /// Leases pending quota-exceeded check user IDs without deleting them upfront,
    /// allowing automatic retry after lease expiry if querying or notification fails.
    fn claim_pending_traffic_exceeded_users(
        &self,
        _lease_token: Uuid,
        limit: usize,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        self.pop_pending_traffic_exceeded_users(limit)
    }
    /// Confirms processed pending traffic-check rows matching `lease_token`.
    fn ack_pending_traffic_exceeded_users(
        &self,
        _user_ids: &[i64],
        _lease_token: Uuid,
    ) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async { Ok(0) })
    }
    /// Returns age in seconds of the oldest pending row in `v2_traffic_pending_check` (if any).
    fn oldest_pending_traffic_check_age_secs(&self) -> BoxFuture<'_, AppResult<Option<i64>>> {
        Box::pin(async { Ok(None) })
    }
    fn find_traffic_exceeded_users(
        &self,
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<TrafficExceededUser>>>;
    fn find_servers_for_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>>;
    fn cleanup_stale_online_status(
        &self,
        stale_before: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn list_expiring_remind_users(
        &self,
        now: DateTime<Utc>,
        within_hours: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>>;
    /// Keyset cursor-paginated slice of expiring users (`id > after_user_id ORDER BY id ASC LIMIT limit`).
    fn list_expiring_remind_users_page(
        &self,
        now: DateTime<Utc>,
        within_hours: i64,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        Box::pin(async move {
            let mut all = self.list_expiring_remind_users(now, within_hours).await?;
            all.sort_by_key(|u| u.id);
            Ok(all
                .into_iter()
                .filter(|u| u.id > after_user_id)
                .take(usize::try_from(limit.max(0)).unwrap_or(0))
                .collect())
        })
    }
    fn list_traffic_remind_users(&self) -> BoxFuture<'_, AppResult<Vec<RemindUser>>>;
    /// Keyset cursor-paginated slice of >=80% traffic users (`id > after_user_id ORDER BY id ASC LIMIT limit`).
    fn list_traffic_remind_users_page(
        &self,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        Box::pin(async move {
            let mut all = self.list_traffic_remind_users().await?;
            all.sort_by_key(|u| u.id);
            Ok(all
                .into_iter()
                .filter(|u| u.id > after_user_id)
                .take(usize::try_from(limit.max(0)).unwrap_or(0))
                .collect())
        })
    }
    fn check_and_mark_traffic_reminded(
        &self,
        user_id: i64,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn clear_traffic_reminded(&self, _user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn check_and_mark_expire_reminded(
        &self,
        _user_id: i64,
        _ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }
    fn clear_expire_reminded(&self, _user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn cleanup_historical_logs(
        &self,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<LogCleanupSummary>>;
    /// Deletes SubscriptionGuard log rows older than `before`
    /// (`v2_subscribe_log`); returns the deleted row count.
    fn cleanup_subscribe_logs(&self, before: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>>;
    /// Deletes ticket-image files attached to tickets closed longer
    /// than the configured retention (`ticket_image_retention_days`,
    /// default 180; `0` disables it). Only files are deleted — ticket
    /// records and messages are untouched. Returns the number of files
    /// removed.
    fn cleanup_ticket_images(
        &self,
        uploads_dir: &Path,
        settings: &SettingService,
    ) -> BoxFuture<'_, AppResult<u64>>;
    /// Original `BurnService::rotateDue`: rotates every due burn-after-reading
    /// countdown (at most 500 per run). Only `v2_user.token` changes — the
    /// node UUID is never touched. Returns the number of tokens reset.
    /// Default no-op keeps test fakes working; production overrides it.
    fn rotate_due_subscribe_risk_burns(
        &self,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async { Ok(0) })
    }
    /// Persists one finished job execution to `v2_job_run_log`
    /// (best-effort: implementations swallow DB errors and always
    /// succeed, so recording can never fail the job). The default
    /// no-op keeps test fakes working; the production store overrides it.
    fn record_job_run(&self, _run: &JobRunRecord) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn list_offline_servers(
        &self,
        offline_before_ts: i64,
    ) -> BoxFuture<'_, AppResult<Vec<OfflineServerInfo>>>;
    fn set_schedule_heartbeat(&self, unix_ts: i64) -> BoxFuture<'_, AppResult<()>>;

    /// M17: has `job_name` already succeeded for Beijing `run_date`
    /// (YYYY-MM-DD)? Default true keeps test fakes out of catch-up.
    fn daily_run_succeeded(
        &self,
        _job_name: &str,
        _run_date: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async { Ok(true) })
    }

    /// M17: record a daily job attempt outcome for catch-up.
    fn record_daily_run(
        &self,
        _job_name: &str,
        _run_date: &str,
        _success: bool,
        _error: Option<&str>,
    ) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// Production PostgreSQL-first + optional Redis mirror store for periodic maintenance tasks.
#[derive(Clone)]
pub struct PgRedisJobMaintenanceStore {
    db: PgPool,
    redis: RuntimeRedisCache,
    traffic_dedup_retention_hours: i64,
}

impl PgRedisJobMaintenanceStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self {
            db,
            redis,
            traffic_dedup_retention_hours: 24,
        }
    }

    pub fn with_traffic_dedup_retention_hours(mut self, hours: i64) -> Self {
        self.traffic_dedup_retention_hours = hours.clamp(1, 168);
        self
    }
}

impl JobMaintenanceStore for PgRedisJobMaintenanceStore {
    fn pop_pending_traffic_exceeded_users(
        &self,
        limit: usize,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        self.claim_pending_traffic_exceeded_users(Uuid::new_v4(), limit)
    }

    fn claim_pending_traffic_exceeded_users(
        &self,
        lease_token: Uuid,
        limit: usize,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let lim = i64::try_from(limit.max(1)).unwrap_or(500);
        Box::pin(async move {
            let ids: Vec<i64> = sqlx::query_scalar(
                r#"
                UPDATE v2_traffic_pending_check
                SET locked_at = NOW(),
                    lease_token = $1
                WHERE user_id IN (
                    SELECT user_id
                    FROM v2_traffic_pending_check
                    WHERE locked_at IS NULL
                       OR locked_at < NOW() - INTERVAL '2 minutes'
                    ORDER BY enqueued_at ASC
                    LIMIT $2
                    FOR UPDATE SKIP LOCKED
                )
                RETURNING user_id
                "#,
            )
            .bind(lease_token)
            .bind(lim)
            .fetch_all(&self.db)
            .await?;
            Ok(ids)
        })
    }

    fn ack_pending_traffic_exceeded_users(
        &self,
        user_ids: &[i64],
        lease_token: Uuid,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let ids = user_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(0);
            }
            let res = sqlx::query(
                r#"
                DELETE FROM v2_traffic_pending_check
                WHERE user_id = ANY($1)
                  AND lease_token = $2
                "#,
            )
            .bind(&ids)
            .bind(lease_token)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }

    fn oldest_pending_traffic_check_age_secs(&self) -> BoxFuture<'_, AppResult<Option<i64>>> {
        Box::pin(async move {
            let age: Option<i64> = sqlx::query_scalar(
                "SELECT EXTRACT(EPOCH FROM (NOW() - MIN(enqueued_at)))::bigint FROM v2_traffic_pending_check",
            )
            .fetch_one(&self.db)
            .await?;
            Ok(age.map(|v| v.max(0)))
        })
    }

    fn find_traffic_exceeded_users(
        &self,
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<TrafficExceededUser>>> {
        let ids = user_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let rows: Vec<TrafficExceededUser> = sqlx::query_as(
                "SELECT id, uuid, group_id \
                 FROM v2_user \
                 WHERE id = ANY($1) \
                   AND transfer_enable > 0 \
                   AND (u::numeric + d::numeric) >= transfer_enable::numeric",
            )
            .bind(&ids)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn find_servers_for_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        Box::pin(async move {
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM v2_server \
                 WHERE COALESCE(enabled, TRUE) = TRUE \
                   AND (group_ids @> to_jsonb($1::bigint) OR group_ids @> to_jsonb($1::text))",
            )
            .bind(group_id)
            .fetch_all(&self.db)
            .await?;
            Ok(ids)
        })
    }

    fn cleanup_stale_online_status(
        &self,
        stale_before: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_user \
                 SET online_count = 0, last_online_at = NULL, updated_at = NOW() \
                 WHERE online_count > 0 \
                   AND (last_online_at IS NULL OR last_online_at < $1)",
            )
            .bind(stale_before)
            .execute(&self.db)
            .await?;

            // Reclaim stale device heartbeats (> 10 min), expired ephemeral KV rows, expired locks,
            // and old finished async jobs in bounded chunks so PG runtime tables stay compact.
            let _ = sqlx::query(
                "DELETE FROM v2_user_node_device \
                 WHERE ctid IN (SELECT ctid FROM v2_user_node_device WHERE last_seen_at < NOW() - INTERVAL '10 minutes' LIMIT 5000)",
            )
            .execute(&self.db)
            .await;
            let _ = pg_kv_cleanup_expired(&self.db).await;
            let _ = sqlx::query("DELETE FROM v2_distributed_lock WHERE expires_at <= NOW()")
                .execute(&self.db)
                .await;
            let _ = sqlx::query(
                "DELETE FROM v2_async_job \
                 WHERE ctid IN (SELECT ctid FROM v2_async_job WHERE status IN (2, 3) AND updated_at < NOW() - INTERVAL '7 days' LIMIT 5000)",
            )
            .execute(&self.db)
            .await;
            let dedup_retention_hours =
                i32::try_from(self.traffic_dedup_retention_hours.clamp(1, 168)).unwrap_or(24);
            let _ = sqlx::query(
                "DELETE FROM v2_traffic_report_dedup \
                 WHERE ctid IN (SELECT ctid FROM v2_traffic_report_dedup WHERE created_at < NOW() - make_interval(hours => $1) LIMIT 5000)",
            )
            .bind(dedup_retention_hours)
            .execute(&self.db)
            .await;
            // M16: never silently delete undelivered outbox rows on
            // the hourly janitor — an expired delta means the node
            // needs a full sync, and deleting the row erases the
            // evidence. Delivered rows go after 1h; undelivered rows
            // are kept 7 days (a node offline that long full-syncs on
            // reconnect anyway) and their deletion is logged.
            let _ = sqlx::query(
                "DELETE FROM v2_ws_node_outbox \
                 WHERE ctid IN (SELECT ctid FROM v2_ws_node_outbox WHERE delivered_at IS NOT NULL AND delivered_at < NOW() - INTERVAL '1 hour' LIMIT 5000)",
            )
            .execute(&self.db)
            .await;
            if let Ok(stale) = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM v2_ws_node_outbox WHERE delivered_at IS NULL AND created_at < NOW() - INTERVAL '7 days'",
            )
            .fetch_one(&self.db)
            .await
                && stale > 0
            {
                error!(stale, "deleting WS outbox rows undelivered for >7 days (nodes full-sync on reconnect)");
                let _ = sqlx::query(
                    "DELETE FROM v2_ws_node_outbox \
                     WHERE ctid IN (SELECT ctid FROM v2_ws_node_outbox WHERE delivered_at IS NULL AND created_at < NOW() - INTERVAL '7 days' LIMIT 5000)",
                )
                .execute(&self.db)
                .await;
            }

            Ok(res.rows_affected())
        })
    }

    fn list_expiring_remind_users(
        &self,
        now: DateTime<Utc>,
        within_hours: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        self.list_expiring_remind_users_page(now, within_hours, 0, 2000)
    }

    fn list_expiring_remind_users_page(
        &self,
        now: DateTime<Utc>,
        within_hours: i64,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        let horizon = now + Duration::hours(within_hours.max(1));
        let page_limit = limit.clamp(1, 2000);
        Box::pin(async move {
            let rows: Vec<RemindUser> = sqlx::query_as(
                "SELECT id, email, telegram_id, u, d, transfer_enable, expired_at \
                 FROM v2_user \
                 WHERE id > $3 \
                   AND remind_expire = TRUE \
                   AND banned = FALSE \
                   AND expired_at IS NOT NULL \
                   AND expired_at > $1 \
                   AND expired_at <= $2 \
                 ORDER BY id ASC \
                 LIMIT $4",
            )
            .bind(now)
            .bind(horizon)
            .bind(after_user_id)
            .bind(page_limit)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn list_traffic_remind_users(&self) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        self.list_traffic_remind_users_page(0, 2000)
    }

    fn list_traffic_remind_users_page(
        &self,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
        let page_limit = limit.clamp(1, 2000);
        Box::pin(async move {
            let rows: Vec<RemindUser> = sqlx::query_as(
                "SELECT id, email, telegram_id, u, d, transfer_enable, expired_at \
                 FROM v2_user \
                 WHERE id > $1 \
                   AND remind_traffic = TRUE \
                   AND banned = FALSE \
                   AND transfer_enable > 0 \
                   AND (u::numeric + d::numeric) < transfer_enable::numeric \
                   AND (u::numeric + d::numeric) * 100 >= transfer_enable::numeric * 80 \
                 ORDER BY id ASC \
                 LIMIT $2",
            )
            .bind(after_user_id)
            .bind(page_limit)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn check_and_mark_traffic_reminded(
        &self,
        user_id: i64,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let key = cache_keys::last_send_email_remind_traffic(user_id);
        let ttl = ttl_secs.max(60);
        Box::pin(async move { pg_kv_set_nx(&self.db, &key, "1", ttl).await })
    }

    fn clear_traffic_reminded(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let key = cache_keys::last_send_email_remind_traffic(user_id);
        Box::pin(async move { pg_kv_del(&self.db, &key).await })
    }

    fn check_and_mark_expire_reminded(
        &self,
        user_id: i64,
        ttl_secs: u64,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let key = format!("LAST_SEND_EMAIL_REMIND_EXPIRE_{user_id}");
        let ttl = ttl_secs.max(60);
        Box::pin(async move { pg_kv_set_nx(&self.db, &key, "1", ttl).await })
    }

    fn clear_expire_reminded(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
        let key = format!("LAST_SEND_EMAIL_REMIND_EXPIRE_{user_id}");
        Box::pin(async move { pg_kv_del(&self.db, &key).await })
    }

    fn cleanup_historical_logs(
        &self,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<LogCleanupSummary>> {
        let two_months_ago = now - Duration::days(60);
        let three_months_ago = now - Duration::days(90);
        let thirty_days_ago = now - Duration::days(30);
        // Load history keeps 24h (original `MachineController` pruning).
        let one_day_ago = now - Duration::days(1);
        Box::pin(async move {
            // Chunked deletes (`LIMIT 5000` per batch) prevent large tables from tripping `statement_timeout = 25s`.
            async fn delete_in_chunks(
                db: &PgPool,
                sql: &'static str,
                cutoff: DateTime<Utc>,
            ) -> AppResult<u64> {
                let mut total = 0_u64;
                for _ in 0..200 {
                    let deleted = sqlx::query(sql)
                        .bind(cutoff)
                        .execute(db)
                        .await?
                        .rows_affected();
                    total = total.saturating_add(deleted);
                    if deleted < 5000 {
                        break;
                    }
                }
                Ok(total)
            }

            let stat_user_deleted = delete_in_chunks(
                &self.db,
                "DELETE FROM v2_stat_user WHERE ctid IN (SELECT ctid FROM v2_stat_user WHERE record_at < $1 LIMIT 5000)",
                two_months_ago,
            )
            .await?;
            let stat_server_deleted = delete_in_chunks(
                &self.db,
                "DELETE FROM v2_stat_server WHERE ctid IN (SELECT ctid FROM v2_stat_server WHERE record_at < $1 LIMIT 5000)",
                two_months_ago,
            )
            .await?;
            let audit_log_deleted = delete_in_chunks(
                &self.db,
                "DELETE FROM v2_admin_audit_log WHERE ctid IN (SELECT ctid FROM v2_admin_audit_log WHERE created_at < $1 LIMIT 5000)",
                three_months_ago,
            )
            .await?;
            // Mail logs are NEVER auto-deleted (the original never deletes
            // them); the admin deletes them manually from the mail-log page.
            let machine_load_deleted = delete_in_chunks(
                &self.db,
                "DELETE FROM v2_server_machine_load_history WHERE ctid IN (SELECT ctid FROM v2_server_machine_load_history WHERE recorded_at < $1 LIMIT 5000)",
                one_day_ago,
            )
            .await?;
            // Job run log: 30-day retention, same chunked pattern as the
            // audit-log cleanup above (shared helper in `run_log`).
            let job_run_log_deleted =
                delete_job_run_logs_older_than(&self.db, thirty_days_ago).await?;
            // R6 E-M5: risk events had NO retention (unbounded
            // growth, IPs/emails kept forever). 90 days, matching
            // the audit log. created_at is epoch seconds (bigint).
            let risk_cutoff_epoch = three_months_ago.timestamp();
            let mut risk_events_deleted = 0_u64;
            for _ in 0..200 {
                let deleted = sqlx::query(
                    "DELETE FROM v2_subscription_risk_events \
                     WHERE ctid IN (SELECT ctid FROM v2_subscription_risk_events \
                                    WHERE created_at < $1 LIMIT 5000)",
                )
                .bind(risk_cutoff_epoch)
                .execute(&self.db)
                .await?
                .rows_affected();
                risk_events_deleted = risk_events_deleted.saturating_add(deleted);
                if deleted < 5000 {
                    break;
                }
            }
            let expired_gift_cards_marked = sqlx::query(
                "UPDATE v2_gift_card_code \
                 SET status = 2, updated_at = NOW() \
                 WHERE status = 0 AND expires_at IS NOT NULL AND expires_at < $1",
            )
            .bind(now)
            .execute(&self.db)
            .await?
            .rows_affected();

            Ok(LogCleanupSummary {
                stat_user_deleted,
                stat_server_deleted,
                audit_log_deleted,
                machine_load_deleted,
                job_run_log_deleted,
                expired_gift_cards_marked,
                risk_events_deleted,
            })
        })
    }

    fn cleanup_subscribe_logs(&self, before: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            // Chunked deletes (`LIMIT 5000` per batch), same pattern as
            // `cleanup_historical_logs` — keeps each statement under the
            // 25s `statement_timeout`.
            let mut total = 0_u64;
            for _ in 0..200 {
                let deleted = sqlx::query(
                    "DELETE FROM v2_subscribe_log \
                     WHERE ctid IN (SELECT ctid FROM v2_subscribe_log WHERE created_at < $1 LIMIT 5000)",
                )
                .bind(before)
                .execute(&self.db)
                .await?
                .rows_affected();
                total = total.saturating_add(deleted);
                if deleted < 5000 {
                    break;
                }
            }
            Ok(total)
        })
    }

    fn cleanup_ticket_images(
        &self,
        uploads_dir: &Path,
        settings: &SettingService,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        let uploads_dir = uploads_dir.to_path_buf();
        let settings = settings.clone();
        Box::pin(async move {
            xboard_core::services::ticket_image::cleanup_old_closed_ticket_images_with_settings(
                &db,
                &uploads_dir,
                &settings,
            )
            .await
        })
    }

    fn rotate_due_subscribe_risk_burns(&self, now: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move { xboard_core::services::risk::burn_rotate_due(&self.db, now).await })
    }

    fn record_job_run(&self, run: &JobRunRecord) -> BoxFuture<'_, ()> {
        let db = self.db.clone();
        let run = run.clone();
        Box::pin(async move {
            // Best-effort: `insert_job_run` already swallows DB errors.
            let _ = crate::run_log::insert_job_run(&db, &run).await;
        })
    }

    fn list_offline_servers(
        &self,
        offline_before_ts: i64,
    ) -> BoxFuture<'_, AppResult<Vec<OfflineServerInfo>>> {
        Box::pin(async move {
            // Single SQL join against PostgreSQL `v2_server_runtime_state` — works identically
            // whether optional Redis caching is enabled or disabled.
            let candidates: Vec<OfflineServerInfo> = sqlx::query_as(
                r#"
                SELECT s.id, s.type AS server_type, s.name, s.host
                FROM v2_server s
                INNER JOIN v2_server_runtime_state st ON st.server_id = s.id
                WHERE s.show = TRUE
                  AND COALESCE(s.enabled, TRUE) = TRUE
                  AND st.last_check_at IS NOT NULL
                  AND st.last_check_at < $1
                ORDER BY s.id ASC
                "#,
            )
            .bind(offline_before_ts)
            .fetch_all(&self.db)
            .await?;

            if candidates.is_empty() {
                return Ok(Vec::new());
            }

            let alert_keys: Vec<String> = candidates
                .iter()
                .map(|srv| format!("SERVER_OFFLINE_ALERTED_{}", srv.id))
                .collect();
            let newly_acquired = pg_kv_set_nx_batch(&self.db, &alert_keys, "1", 1800)
                .await
                .unwrap_or_else(|_| vec![false; candidates.len()]);

            let offline = candidates
                .into_iter()
                .zip(newly_acquired)
                .filter_map(|(srv, acquired)| acquired.then_some(srv))
                .collect();
            Ok(offline)
        })
    }

    fn daily_run_succeeded(
        &self,
        job_name: &str,
        run_date: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let job_name = job_name.to_string();
        let run_date = run_date.to_string();
        Box::pin(async move {
            let row: Option<bool> = sqlx::query_scalar(
                "SELECT success FROM v2_cron_daily_run WHERE job_name = $1 AND run_date = $2::date",
            )
            .bind(&job_name)
            .bind(&run_date)
            .fetch_optional(&self.db)
            .await?;
            Ok(row.unwrap_or(false))
        })
    }

    fn record_daily_run(
        &self,
        job_name: &str,
        run_date: &str,
        success: bool,
        error: Option<&str>,
    ) -> BoxFuture<'_, AppResult<()>> {
        let job_name = job_name.to_string();
        let run_date = run_date.to_string();
        let error = error.map(|e| e.chars().take(1000).collect::<String>());
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_cron_daily_run (job_name, run_date, success, attempts, last_error, updated_at)
                VALUES ($1, $2::date, $3, 1, $4, NOW())
                ON CONFLICT (job_name, run_date) DO UPDATE SET
                    success = v2_cron_daily_run.success OR EXCLUDED.success,
                    attempts = v2_cron_daily_run.attempts + 1,
                    last_error = EXCLUDED.last_error,
                    updated_at = NOW()
                "#,
            )
            .bind(&job_name)
            .bind(&run_date)
            .bind(success)
            .bind(error)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn set_schedule_heartbeat(&self, unix_ts: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            let key = cache_keys::schedule_last_check_at();
            let val = unix_ts.to_string();
            pg_kv_set(&self.db, key, &val, 300).await?;
            self.redis.set_string(key, &val, 300).await;
            Ok(())
        })
    }
}

/// Orchestrator for all 10 scheduled jobs mirroring `app/Console/Kernel.php` + `CheckServer.php`.
#[derive(Clone)]
pub struct ScheduledTasks {
    lock: Arc<dyn DistributedLock>,
    store: Arc<dyn JobMaintenanceStore>,
    settings: SettingService,
    ticket_uploads_dir: PathBuf,
    mail: MailService,
    telegram: TelegramService,
    admin_ops: AdminOpsService,
    stats: StatisticalService,
    traffic_reset: AdminTrafficResetService,
    node_registry: NodeRegistry,
    metrics: Arc<JobMetricsRegistry>,
    dispatcher: Arc<std::sync::RwLock<Option<JobDispatcher>>>,
}

impl ScheduledTasks {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        lock: Arc<dyn DistributedLock>,
        store: Arc<dyn JobMaintenanceStore>,
        settings: SettingService,
        ticket_uploads_dir: PathBuf,
        mail: MailService,
        telegram: TelegramService,
        admin_ops: AdminOpsService,
        stats: StatisticalService,
        traffic_reset: AdminTrafficResetService,
        node_registry: NodeRegistry,
        metrics: Arc<JobMetricsRegistry>,
    ) -> Self {
        Self {
            lock,
            store,
            settings,
            ticket_uploads_dir,
            mail,
            telegram,
            admin_ops,
            stats,
            traffic_reset,
            node_registry,
            metrics,
            dispatcher: Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// Attaches a durable `JobDispatcher` so scheduled reminders enqueue into `v2_async_job`
    /// with business-key deduplication and automatic worker retry on transient SMTP/Telegram errors.
    pub fn set_dispatcher(&self, dispatcher: JobDispatcher) {
        if let Ok(mut guard) = self.dispatcher.write() {
            *guard = Some(dispatcher);
        }
    }

    fn current_dispatcher(&self) -> Option<JobDispatcher> {
        self.dispatcher.read().ok().and_then(|g| g.clone())
    }

    pub fn lock(&self) -> &Arc<dyn DistributedLock> {
        &self.lock
    }

    pub async fn touch_heartbeat(&self, now: DateTime<Utc>) {
        let ts = now.timestamp();
        self.metrics.touch_schedule_heartbeat(ts);
        if let Err(err) = self.store.set_schedule_heartbeat(ts).await {
            warn!(error = %err, detail = %err.log_detail(), "Failed to persist SCHEDULE_LAST_CHECK_AT heartbeat");
        }
    }

    /// Beijing calendar date (YYYY-MM-DD) for daily-run bookkeeping.
    pub fn beijing_run_date(now: DateTime<Utc>) -> String {
        now.with_timezone(&CST).format("%Y-%m-%d").to_string()
    }

    /// M17: run a daily job and record the outcome so the catch-up
    /// sweep knows whether today is done. `Ok(None)` (another replica
    /// held the lock) is not recorded as success — that replica
    /// records its own outcome.
    pub async fn run_daily_tracked<T>(
        &self,
        job_name: &str,
        now: DateTime<Utc>,
        outcome: AppResult<Option<T>>,
    ) -> AppResult<Option<T>> {
        let run_date = Self::beijing_run_date(now);
        match &outcome {
            Ok(Some(_)) => {
                if let Err(err) = self
                    .store
                    .record_daily_run(job_name, &run_date, true, None)
                    .await
                {
                    warn!(job = job_name, error = %err, "failed to record daily run success");
                }
            }
            Ok(None) => {}
            Err(err) => {
                let _ = self
                    .store
                    .record_daily_run(job_name, &run_date, false, Some(&err.to_string()))
                    .await;
            }
        }
        outcome
    }

    /// M17 catch-up: daily jobs whose Beijing scheduled time has
    /// passed today but which have no recorded success (process was
    /// down, or the run failed) are executed now. Runs through the
    /// same per-slot lock as the cron entry so a catch-up can never
    /// double-run against the scheduled invocation; the sweep itself
    /// is scheduled every 10 minutes, which also bounds retry rate.
    pub async fn run_daily_catchup(&self, now: DateTime<Utc>) -> Vec<String> {
        use chrono::Timelike;
        // (job_name, Beijing hour, minute)
        const DAILY: &[(&str, u32, u32)] = &[
            ("reset_log", 0, 0),
            ("telegram_ranks", 0, 5),
            ("telegram_reports", 0, 8),
            ("daily_statistics", 0, 10),
            ("subscribe_guard_cleanup", 3, 0),
            ("cleanup_ticket_images", 4, 0),
            ("telegram_reminders", 9, 0),
            ("send_remind", 11, 30),
        ];
        let bj = now.with_timezone(&CST);
        let run_date = bj.format("%Y-%m-%d").to_string();
        let mut ran = Vec::new();
        // R6 P1-27: daily_statistics is a pure aggregation of
        // yesterday, so missed days CAN be backfilled (unlike
        // send-type jobs, where backfilling would spam stale
        // reminders/ranks — those only catch up today). Check the
        // past 7 Beijing dates oldest-first; each missing date runs
        // with a synthetic 00:10 Beijing `now` for that date so it
        // aggregates the correct previous day, and records against
        // that run_date.
        {
            use chrono::TimeZone;
            for offset in (1..=7i64).rev() {
                let date = bj.date_naive() - Duration::days(offset);
                let date_str = date.format("%Y-%m-%d").to_string();
                match self
                    .store
                    .daily_run_succeeded("daily_statistics", &date_str)
                    .await
                {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(err) => {
                        warn!(job = "daily_statistics", run_date = %date_str, error = %err, "daily statistics backfill status check failed");
                        continue;
                    }
                }
                let Some(synthetic) = date
                    .and_hms_opt(0, 10, 0)
                    .and_then(|naive| CST.from_local_datetime(&naive).single())
                    .map(|dt| dt.with_timezone(&Utc))
                else {
                    continue;
                };
                warn!(job = "daily_statistics", run_date = %date_str, "daily statistics backfill running for missed date");
                let slot = format!("slot:job:catchup:daily_statistics:{date_str}");
                let outcome: AppResult<Option<()>> =
                    crate::lock::run_once_per_slot(&self.lock, &slot, 600, || async {
                        self.run_daily_statistics(synthetic)
                            .await
                            .map(|o| o.map(|_| ()))
                    })
                    .await
                    .map(|outer| outer.flatten());
                match self
                    .run_daily_tracked("daily_statistics", synthetic, outcome)
                    .await
                {
                    Ok(Some(())) => ran.push(format!("daily_statistics@{date_str}")),
                    Ok(None) => {}
                    Err(err) => {
                        error!(job = "daily_statistics", run_date = %date_str, error = %err, "daily statistics backfill failed; will retry on next sweep");
                    }
                }
            }
        }
        for &(name, hour, minute) in DAILY {
            if (bj.hour(), bj.minute()) < (hour, minute) {
                continue;
            }
            match self.store.daily_run_succeeded(name, &run_date).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => {
                    warn!(job = name, error = %err, "daily catch-up status check failed");
                    continue;
                }
            }
            warn!(job = name, run_date = %run_date, "daily job catch-up running (missed or failed earlier)");
            let slot = format!("slot:job:catchup:{name}:{run_date}");
            let outcome: AppResult<Option<()>> =
                crate::lock::run_once_per_slot(&self.lock, &slot, 600, || async {
                    // Inner Ok(None) = job lock held elsewhere: not a success.
                    match name {
                        "reset_log" => self.run_reset_log(now).await.map(|o| o.map(|_| ())),
                        "telegram_ranks" => self
                            .run_telegram_suite_ranks(now)
                            .await
                            .map(|o| o.map(|_| ())),
                        "telegram_reports" => self
                            .run_telegram_suite_reports(now)
                            .await
                            .map(|o| o.map(|_| ())),
                        "daily_statistics" => {
                            self.run_daily_statistics(now).await.map(|o| o.map(|_| ()))
                        }
                        "subscribe_guard_cleanup" => self
                            .run_subscribe_guard_cleanup(now)
                            .await
                            .map(|o| o.map(|_| ())),
                        "cleanup_ticket_images" => self
                            .run_cleanup_ticket_images()
                            .await
                            .map(|o| o.map(|_| ())),
                        "telegram_reminders" => self
                            .run_telegram_suite_reminders(now)
                            .await
                            .map(|o| o.map(|_| ())),
                        "send_remind" => self.run_send_remind(now).await.map(|o| o.map(|_| ())),
                        _ => Ok(None),
                    }
                })
                .await
                .map(|outer| outer.flatten());
            let tracked = self.run_daily_tracked(name, now, outcome).await;
            match tracked {
                Ok(Some(())) => ran.push(name.to_string()),
                Ok(None) => {}
                Err(err) => {
                    error!(job = name, error = %err, detail = %err.log_detail(), "daily job catch-up failed; will retry on next sweep");
                }
            }
        }
        ran
    }

    /// 1. `check:order` (every minute) — cancel pending >2h orders & open processing orders.
    pub async fn run_check_order(&self, now: DateTime<Utc>) -> AppResult<Option<OrderCheckReport>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:check_order", 55, || async {
            self.admin_ops
                .process_pending_and_processing_orders(now)
                .await
        })
        .await;
        self.record_outcome("schedule:check_order", "check:order", started, &res)
            .await;
        // Audit pass 2 M-1 / pass 3 P-3: dead-lettered PROCESSING orders are
        // paid money with no subscription — alert admins so the refund in
        // `v2_payment_reconciliation` is actually handled.
        if let Ok(Some(report)) = &res
            && report.dead_lettered_processing > 0
            && let Some(dispatcher) = self.current_dispatcher()
        {
            let _ = dispatcher.try_dispatch(AsyncJob::SendTelegramAdmin {
                text: format!(
                    "⚠️{} 个已付款订单开通失败超 30 分钟，已写入对账表待退款处理，请及时处理",
                    report.dead_lettered_processing
                ),
                include_staff: true,
            });
        }
        res
    }

    /// 2. `check:commission` (every minute) — auto-check (>3d) & settle 1/3-level commissions.
    pub async fn run_check_commission(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<Option<CommissionSettlementReport>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:check_commission", 55, || async {
            self.admin_ops.settle_commissions(now).await
        })
        .await;
        self.record_outcome(
            "schedule:check_commission",
            "check:commission",
            started,
            &res,
        )
        .await;
        res
    }

    /// 3. `check:ticket` (every minute) — auto-close replied tickets idle >24h.
    pub async fn run_check_ticket(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:check_ticket", 55, || async {
            self.admin_ops.close_stale_tickets(now).await
        })
        .await;
        self.record_outcome("schedule:check_ticket", "check:ticket", started, &res)
            .await;
        res
    }

    /// 4. `check:traffic-exceeded` (every minute) — drain pending users in consecutive 500-row
    ///    batches within a bounded time budget, notify live/remote WS nodes, and report backlog age.
    pub async fn run_check_traffic_exceeded(&self) -> AppResult<Option<u64>> {
        const BATCH_LIMIT: usize = 500;
        const MAX_BATCHES_PER_TICK: usize = 40;
        const DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(40);

        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:check_traffic_exceeded", 55, || async {
            let mut total_removed: u64 = 0;
            let mut total_checked: usize = 0;
            let mut batches_processed: usize = 0;

            while batches_processed < MAX_BATCHES_PER_TICK && started.elapsed() < DRAIN_BUDGET {
                let lease_token = Uuid::new_v4();
                let pending_ids = self
                    .store
                    .claim_pending_traffic_exceeded_users(lease_token, BATCH_LIMIT)
                    .await?;
                if pending_ids.is_empty() {
                    break;
                }
                let batch_len = pending_ids.len();
                total_checked = total_checked.saturating_add(batch_len);
                batches_processed += 1;

                let exceeded = self.store.find_traffic_exceeded_users(&pending_ids).await?;
                let exceeded_set: std::collections::HashSet<i64> =
                    exceeded.iter().map(|u| u.id).collect();

                // Users who are not exceeded (or have no group) can be safely confirmed right away.
                let mut acked_ids: Vec<i64> = pending_ids
                    .iter()
                    .copied()
                    .filter(|uid| !exceeded_set.contains(uid))
                    .collect();

                let mut by_group: HashMap<i64, Vec<TrafficExceededUser>> = HashMap::new();
                for u in exceeded {
                    if let Some(gid) = u.group_id {
                        by_group.entry(gid).or_default().push(u);
                    } else {
                        acked_ids.push(u.id);
                    }
                }

                let mut first_err: Option<xboard_core::error::AppError> = None;
                for (group_id, users) in by_group {
                    let server_ids = match self.store.find_servers_for_group(group_id).await {
                        Ok(ids) => ids,
                        Err(err) => {
                            warn!(group_id, error = %err, detail = %err.log_detail(), "Failed to query servers for quota-exceeded group; leaving lease unacked for retry");
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                            continue;
                        }
                    };
                    let payload_users: Vec<_> = users
                        .iter()
                        .map(|u| json!({ "id": u.id, "uuid": u.uuid.to_string() }))
                        .collect();
                    // R6 P1-28 (B-L5): ack requires EVERY server to
                    // accept (live or outbox). The old any-server ack
                    // dropped the lease while some nodes never got
                    // the removal and were never retried; unacked
                    // leases retry the whole group (duplicate remove
                    // deltas are idempotent).
                    let mut sent_all = true;
                    let no_servers = server_ids.is_empty();
                    for server_id in server_ids {
                        // `node_id` tagged per target: the registry
                        // only injects it for machine-multiplexed
                        // sockets, and some nodes ignore delta
                        // frames without it (see
                        // `push_user_delta` in xboard-core).
                        let delta = json!({
                            "action": "remove",
                            "node_id": server_id,
                            "users": payload_users,
                        });
                        if !self
                            .node_registry
                            .send_or_enqueue_node_event(
                                server_id,
                                "sync.user.delta",
                                delta,
                            )
                            .await
                        {
                            sent_all = false;
                        }
                    }
                    if sent_all && !no_servers {
                        total_removed = total_removed.saturating_add(users.len() as u64);
                    }
                    self.node_registry.bump_users_cache_epoch();
                    if sent_all || no_servers {
                        acked_ids.extend(users.into_iter().map(|u| u.id));
                    }
                }

                if !acked_ids.is_empty() {
                    let _ = self
                        .store
                        .ack_pending_traffic_exceeded_users(&acked_ids, lease_token)
                        .await?;
                }
                if let Some(err) = first_err {
                    return Err(err);
                }

                // Queue is drained when fewer than `BATCH_LIMIT` rows were claimed.
                if batch_len < BATCH_LIMIT {
                    break;
                }
            }

            if let Ok(Some(oldest_age_secs)) =
                self.store.oldest_pending_traffic_check_age_secs().await
            {
                if oldest_age_secs >= 60 {
                    warn!(
                        batches_processed,
                        total_checked,
                        total_removed,
                        oldest_pending_age_secs = oldest_age_secs,
                        "Pending traffic-exceeded check backlog remains after drain window"
                    );
                } else if total_checked > 0 {
                    info!(
                        batches_processed,
                        total_checked,
                        total_removed,
                        oldest_pending_age_secs = oldest_age_secs,
                        "Drained pending traffic-exceeded checks"
                    );
                }
            }

            Ok(total_removed)
        })
        .await;
        self.record_outcome(
            "schedule:check_traffic_exceeded",
            "check:traffic-exceeded",
            started,
            &res,
        )
        .await;
        res
    }

    /// 5. `reset:traffic` (every minute) — batch traffic reset across monthly/daily/plan-cycle rules.
    pub async fn run_reset_traffic(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<Option<BatchResetReport>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:reset_traffic", 55, || async {
            let report = self.traffic_reset.batch_check_reset(200, now).await?;
            if report.total_reset > 0 {
                self.node_registry.bump_users_cache_epoch();
            }
            Ok(report)
        })
        .await;
        self.record_outcome("schedule:reset_traffic", "reset:traffic", started, &res)
            .await;
        res
    }

    /// 6. `cleanup:online-status` (every 5 minutes) — clear stale `online_count` >10m old.
    pub async fn run_cleanup_online_status(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let res = run_with_lock(
            &self.lock,
            "lock:job:cleanup_online_status",
            240,
            || async {
                self.store
                    .cleanup_stale_online_status(now - Duration::minutes(10))
                    .await
            },
        )
        .await;
        self.record_outcome(
            "schedule:cleanup_online_status",
            "cleanup:online-status",
            started,
            &res,
        )
        .await;
        res
    }

    /// 7. `xboard:statistics` (daily 00:10 Beijing) — aggregate yesterday's (CST) metrics into `v2_stat`.
    pub async fn run_daily_statistics(&self, now: DateTime<Utc>) -> AppResult<Option<bool>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:daily_statistics", 600, || async {
            let yesterday = now - Duration::days(1);
            self.stats.generate_and_upsert_daily_stat(yesterday).await?;
            Ok(true)
        })
        .await;
        self.record_outcome(
            "schedule:daily_statistics",
            "xboard:statistics",
            started,
            &res,
        )
        .await;
        res
    }

    /// 8. `send:remindMail` (daily 11:30) — expiring (<24h) & traffic (>=80%) email + Telegram alerts.
    pub async fn run_send_remind(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<Option<RemindDispatchSummary>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:send_remind", 600, || async {
            let mail_enabled = self.settings.get_bool("remind_mail_enable", true).await?;
            let tg_enabled = self.settings.get_bool("telegram_bot_enable", false).await?;
            // Telegram Suite owns a reminder channel when installed and
            // its matching switch is on: skip the legacy send on that
            // channel so users are not reminded twice. Mail and TG are
            // judged separately; with suite defaults (both off) the
            // legacy behaviour is unchanged.
            let (suite_reminder_tg, suite_reminder_mail) =
                self.suite_owned_reminder_channels().await;
            let mail_enabled = mail_enabled && !suite_reminder_mail;
            let tg_enabled = tg_enabled && !suite_reminder_tg;
            let app_name = self.settings.get_string("app_name", "XBoard").await?;
            let app_url = xboard_core::security::frontend_url(
                &self.settings.get_string("app_url", "").await?,
            );

            let mut summary = RemindDispatchSummary::default();
            if !mail_enabled && !tg_enabled {
                return Ok(summary);
            }

            use futures_util::stream::{self, StreamExt};
            const PAGE_SIZE: i64 = 500;

            let dispatcher = self.current_dispatcher();
            // Dedup day is the Beijing calendar day (the remind job runs at
            // 11:30 Beijing); a UTC date would split one Beijing day's
            // dedup window at 08:00.
            let day_key = now.with_timezone(&CST).format("%Y-%m-%d").to_string();

            let mut expire_after_id: i64 = 0;
            loop {
                let expiring = self
                    .store
                    .list_expiring_remind_users_page(now, 24, expire_after_id, PAGE_SIZE)
                    .await?;
                let page_len = expiring.len() as i64;
                if let Some(last) = expiring.last() {
                    if last.id <= expire_after_id {
                        break;
                    }
                    expire_after_id = last.id;
                }
                if expiring.is_empty() {
                    break;
                }
                let expire_outcomes: Vec<(u64, u64, u64)> = stream::iter(expiring)
                    .map(|user| {
                        let store = Arc::clone(&self.store);
                        let mail = self.mail.clone();
                        let telegram = self.telegram.clone();
                        let dispatcher = dispatcher.clone();
                        let day_key = day_key.clone();
                        let app_name = app_name.clone();
                        let app_url = app_url.clone();
                        async move {
                            let mut mail_sent = 0_u64;
                            let mut tg_sent = 0_u64;
                            let mut failures = 0_u64;
                            if let Some(ref disp) = dispatcher {
                                // Production durable path: enqueue per-channel with business-key dedup
                                // so transient SMTP/Telegram errors automatically retry in `v2_async_job`.
                                if mail_enabled {
                                    let mut vars = HashMap::new();
                                    vars.insert("name".to_string(), app_name.clone());
                                    vars.insert("url".to_string(), app_url.clone());
                                    let req = SendMailRequest {
                                        email: user.email.clone(),
                                        subject: format!("{app_name} - 服务即将到期"),
                                        template_name: "remindExpire".to_string(),
                                        template_vars: vars,
                                    };
                                    let dedup = format!("remind:expire:mail:{}:{day_key}", user.id);
                                    match disp.dispatch_unique(AsyncJob::SendEmail(req), &dedup).await {
                                        Ok(true) => mail_sent = 1,
                                        Ok(false) => {}
                                        Err(err) => {
                                            warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to enqueue expire reminder email");
                                            failures += 1;
                                        }
                                    }
                                }
                                if tg_enabled
                                    && let Some(tg_id) = user.telegram_id.filter(|&tg| tg > 0)
                                {
                                    let msg = format!(
                                        "⏰ *到期提醒*\n您的 {app_name} 订阅将在 24 小时内到期，如需继续使用请及时续费。"
                                    );
                                    let dedup = format!("remind:expire:tg:{}:{day_key}", user.id);
                                    match disp
                                        .dispatch_unique(
                                            AsyncJob::SendTelegram {
                                                chat_id: tg_id,
                                                text: msg,
                                                parse_mode: Some("markdown".to_string()),
                                            },
                                            &dedup,
                                        )
                                        .await
                                    {
                                        Ok(true) => tg_sent = 1,
                                        Ok(false) => {}
                                        Err(err) => {
                                            warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to enqueue expire Telegram reminder");
                                            failures += 1;
                                        }
                                    }
                                }
                                return (mail_sent, tg_sent, failures);
                            }

                            // Direct fallback when no durable dispatcher is attached: release the
                            // 24h dedup mark if all attempted channels fail so retries aren't suppressed.
                            if !store
                                .check_and_mark_expire_reminded(user.id, 86_400)
                                .await
                                .unwrap_or(false)
                            {
                                return (0_u64, 0_u64, 0_u64);
                            }
                            let mut attempted_any = false;
                            if mail_enabled {
                                attempted_any = true;
                                let mut vars = HashMap::new();
                                vars.insert("name".to_string(), app_name.clone());
                                vars.insert("url".to_string(), app_url.clone());
                                let req = SendMailRequest {
                                    email: user.email.clone(),
                                    subject: format!("{app_name} - 服务即将到期"),
                                    template_name: "remindExpire".to_string(),
                                    template_vars: vars,
                                };
                                match mail.send_email(req).await {
                                    Ok(None) => mail_sent = 1,
                                    Ok(Some(smtp_err)) => {
                                        warn!(user_id = user.id, error = %smtp_err, "Expire reminder SMTP delivery failed");
                                    }
                                    Err(err) => {
                                        warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to send expire reminder email");
                                        failures += 1;
                                    }
                                }
                            }
                            if tg_enabled
                                && let Some(tg_id) = user.telegram_id.filter(|&tg| tg > 0)
                            {
                                attempted_any = true;
                                let msg = format!(
                                    "⏰ *到期提醒*\n您的 {app_name} 订阅将在 24 小时内到期，如需继续使用请及时续费。"
                                );
                                match telegram.send_message(tg_id, &msg, Some("markdown")).await {
                                    Ok(_) => tg_sent = 1,
                                    Err(err) => {
                                        warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to send expire Telegram reminder");
                                        failures += 1;
                                    }
                                }
                            }
                            if attempted_any && mail_sent == 0 && tg_sent == 0 {
                                let _ = store.clear_expire_reminded(user.id).await;
                            }
                            (mail_sent, tg_sent, failures)
                        }
                    })
                    .buffer_unordered(8)
                    .collect()
                    .await;
                for (m, t, f) in expire_outcomes {
                    summary.expire_emails_sent += m;
                    summary.expire_telegram_sent += t;
                    summary.enqueue_failures += f;
                }
                if page_len < PAGE_SIZE {
                    break;
                }
            }

            let mut traffic_after_id: i64 = 0;
            loop {
                let high_traffic = self
                    .store
                    .list_traffic_remind_users_page(traffic_after_id, PAGE_SIZE)
                    .await?;
                let page_len = high_traffic.len() as i64;
                if let Some(last) = high_traffic.last() {
                    if last.id <= traffic_after_id {
                        break;
                    }
                    traffic_after_id = last.id;
                }
                if high_traffic.is_empty() {
                    break;
                }
                let traffic_outcomes: Vec<(u64, u64, u64)> = stream::iter(high_traffic)
                    .map(|user| {
                        let store = Arc::clone(&self.store);
                        let mail = self.mail.clone();
                        let telegram = self.telegram.clone();
                        let dispatcher = dispatcher.clone();
                        let day_key = day_key.clone();
                        let app_name = app_name.clone();
                        let app_url = app_url.clone();
                        async move {
                            let mut mail_sent = 0_u64;
                            let mut tg_sent = 0_u64;
                            let mut failures = 0_u64;
                            if let Some(ref disp) = dispatcher {
                                if mail_enabled {
                                    let mut vars = HashMap::new();
                                    vars.insert("name".to_string(), app_name.clone());
                                    vars.insert("url".to_string(), app_url.clone());
                                    let req = SendMailRequest {
                                        email: user.email.clone(),
                                        subject: format!("{app_name} - 流量使用提醒"),
                                        template_name: "remindTraffic".to_string(),
                                        template_vars: vars,
                                    };
                                    let dedup = format!("remind:traffic:mail:{}:{day_key}", user.id);
                                    match disp.dispatch_unique(AsyncJob::SendEmail(req), &dedup).await {
                                        Ok(true) => mail_sent = 1,
                                        Ok(false) => {}
                                        Err(err) => {
                                            warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to enqueue traffic reminder email");
                                            failures += 1;
                                        }
                                    }
                                }
                                if tg_enabled
                                    && let Some(tg_id) = user.telegram_id.filter(|&tg| tg > 0)
                                {
                                    let used = format_traffic_bytes(user.u.saturating_add(user.d));
                                    let total = format_traffic_bytes(user.transfer_enable);
                                    let msg = format!(
                                        "📊 *流量预警*\n您的 {app_name} 订阅流量使用已超过 80%（已用 {used} / 总计 {total}），请注意流量余量。"
                                    );
                                    let dedup = format!("remind:traffic:tg:{}:{day_key}", user.id);
                                    match disp
                                        .dispatch_unique(
                                            AsyncJob::SendTelegram {
                                                chat_id: tg_id,
                                                text: msg,
                                                parse_mode: Some("markdown".to_string()),
                                            },
                                            &dedup,
                                        )
                                        .await
                                    {
                                        Ok(true) => tg_sent = 1,
                                        Ok(false) => {}
                                        Err(err) => {
                                            warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to enqueue traffic Telegram reminder");
                                            failures += 1;
                                        }
                                    }
                                }
                                return (mail_sent, tg_sent, failures);
                            }

                            if !store
                                .check_and_mark_traffic_reminded(user.id, 86_400)
                                .await
                                .unwrap_or(false)
                            {
                                return (0_u64, 0_u64, 0_u64);
                            }
                            let mut attempted_any = false;
                            if mail_enabled {
                                attempted_any = true;
                                let mut vars = HashMap::new();
                                vars.insert("name".to_string(), app_name.clone());
                                vars.insert("url".to_string(), app_url.clone());
                                let req = SendMailRequest {
                                    email: user.email.clone(),
                                    subject: format!("{app_name} - 流量使用提醒"),
                                    template_name: "remindTraffic".to_string(),
                                    template_vars: vars,
                                };
                                match mail.send_email(req).await {
                                    Ok(None) => mail_sent = 1,
                                    Ok(Some(smtp_err)) => {
                                        warn!(user_id = user.id, error = %smtp_err, "Traffic reminder SMTP delivery failed");
                                    }
                                    Err(err) => {
                                        warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to send traffic reminder email");
                                        failures += 1;
                                    }
                                }
                            }
                            if tg_enabled
                                && let Some(tg_id) = user.telegram_id.filter(|&tg| tg > 0)
                            {
                                attempted_any = true;
                                let used = format_traffic_bytes(user.u.saturating_add(user.d));
                                let total = format_traffic_bytes(user.transfer_enable);
                                let msg = format!(
                                    "📊 *流量预警*\n您的 {app_name} 订阅流量使用已超过 80%（已用 {used} / 总计 {total}），请注意流量余量。"
                                );
                                match telegram.send_message(tg_id, &msg, Some("markdown")).await {
                                    Ok(_) => tg_sent = 1,
                                    Err(err) => {
                                        warn!(user_id = user.id, error = %err, detail = %err.log_detail(), "Failed to send traffic Telegram reminder");
                                        failures += 1;
                                    }
                                }
                            }
                            if attempted_any && mail_sent == 0 && tg_sent == 0 {
                                let _ = store.clear_traffic_reminded(user.id).await;
                            }
                            (mail_sent, tg_sent, failures)
                        }
                    })
                    .buffer_unordered(8)
                    .collect()
                    .await;
                for (m, t, f) in traffic_outcomes {
                    summary.traffic_emails_sent += m;
                    summary.traffic_telegram_sent += t;
                    summary.enqueue_failures += f;
                }
                if page_len < PAGE_SIZE {
                    break;
                }
            }

            // R6 P1-27: partial failure fails the run so the daily
            // catch-up retries; per-user dedup keys make the retry
            // skip everyone already enqueued.
            if summary.enqueue_failures > 0 {
                return Err(xboard_core::error::AppError::Internal(anyhow::anyhow!(
                    "send_remind had {} enqueue/send failures; will retry",
                    summary.enqueue_failures
                )));
            }
            Ok(summary)
        })
        .await;
        self.record_outcome("schedule:send_remind", "send:remindMail", started, &res)
            .await;
        res
    }

    /// 9. `reset:log` (daily 00:00) — prune old stats/audit/mail/machine-load logs & expire gift cards.
    pub async fn run_reset_log(&self, now: DateTime<Utc>) -> AppResult<Option<LogCleanupSummary>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:reset_log", 600, || async {
            self.store.cleanup_historical_logs(now).await
        })
        .await;
        self.record_outcome("schedule:reset_log", "reset:log", started, &res)
            .await;
        res
    }

    /// 11. `subscribe-guard:cleanup` (daily 03:00 UTC) — deletes
    ///     SubscriptionGuard log rows older than `subscribe_guard_log_retention_days`
    ///     (default 30; `<= 0` disables the cleanup). Abuse records are never
    ///     deleted by this job — only an admin unban clears them.
    ///     Subscription Risk Control events are NOT pruned here: the original
    ///     plugin has no automatic event cleanup (manual time-range clean
    ///     only, via the admin page).
    pub async fn run_subscribe_guard_cleanup(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let retention = self
            .settings
            .get_i64("subscribe_guard_log_retention_days", 30)
            .await
            .unwrap_or(30)
            .max(0);
        if retention == 0 {
            // R6 P1-27 (B-L4): checked-and-disabled is a completed
            // run (recorded), not "did not run" — otherwise catch-up
            // re-ran it every sweep all day.
            return Ok(Some(0));
        }
        let before = now - Duration::days(retention);
        let res = run_with_lock(
            &self.lock,
            "lock:job:subscribe_guard_cleanup",
            600,
            || async { self.store.cleanup_subscribe_logs(before).await },
        )
        .await;
        self.record_outcome(
            "schedule:subscribe_guard_cleanup",
            "subscribe-guard:cleanup",
            started,
            &res,
        )
        .await;
        res
    }

    /// 19. `ticket-image:cleanup` (daily 04:00 Beijing, i.e. 20:00 UTC)
    ///     files attached to tickets closed longer than
    ///     `ticket_image_retention_days` (default 180 days). `0`
    ///     disables the cleanup: the run records a checked no-op
    ///     (`Ok(Some(0))`, R6 P1-27) instead of deleting. Only files are deleted
    ///     — ticket records and messages are untouched. A failure is
    ///     recorded in the job-run log via `record_outcome` (never
    ///     swallowed).
    pub async fn run_cleanup_ticket_images(&self) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let retention =
            xboard_core::services::ticket_image::ticket_image_retention_days(&self.settings)
                .await
                .unwrap_or(
                    xboard_core::services::ticket_image::DEFAULT_TICKET_IMAGE_RETENTION_DAYS,
                );
        if retention == 0 {
            // R6 P1-27 (B-L4): checked-and-disabled is a completed
            // run (recorded), not "did not run" — otherwise catch-up
            // re-ran it every sweep all day.
            return Ok(Some(0));
        }
        let res = run_with_lock(
            &self.lock,
            "lock:job:cleanup_ticket_images",
            600,
            || async {
                self.store
                    .cleanup_ticket_images(&self.ticket_uploads_dir, &self.settings)
                    .await
            },
        )
        .await;
        self.record_outcome(
            "schedule:cleanup_ticket_images",
            "ticket-image:cleanup",
            started,
            &res,
        )
        .await;
        res
    }

    /// 12. `subscribe-risk:burn` (every minute) — original
    ///     `BurnService::rotateDue`: rotates every due burn-after-reading
    ///     countdown (`v2_subscription_risk_burns`, at most 500 per run).
    ///     Only `v2_user.token` is reset; the node UUID is untouched.
    ///     Skips entirely while `subscribe_risk_burn_enabled` is off
    ///     (original `schedule()` gating — paused burns never execute).
    ///     Returns the number of tokens reset.
    pub async fn run_subscribe_risk_burn(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let enabled = self
            .settings
            .get_bool("subscribe_risk_burn_enabled", false)
            .await
            .unwrap_or(false);
        if !enabled {
            return Ok(Some(0));
        }
        let res = run_with_lock(&self.lock, "lock:job:subscribe_risk_burn", 120, || async {
            self.store.rotate_due_subscribe_risk_burns(now).await
        })
        .await;
        self.record_outcome(
            "schedule:subscribe_risk_burn",
            "subscribe-risk:burn",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:reminders` — daily 01:00 UTC (= 09:00 CST,
    /// the original plugin's local reminder time): expiry 7/3/1 days +
    /// traffic 80%/95%, per-user prefs. The suite function no-ops when
    /// `reminder_enabled` is off.
    pub async fn run_telegram_suite_reminders(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_reminders",
            600,
            || async {
                xboard_core::services::telegram_suite::notifications::run_reminders(&suite).await?;
                touch_suite_schedule_heartbeat(&suite).await;
                Ok(0u64)
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_reminders",
            "telegram-suite:reminders",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:alerts` — every 5 minutes (original cadence):
    /// nodes offline/no-push, failed jobs, risk denies, traffic spikes,
    /// delivery failures, queue backlog. The suite function no-ops when
    /// `alert_enabled` is off.
    pub async fn run_telegram_suite_alerts(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_alerts",
            240,
            || async {
                xboard_core::services::telegram_suite::notifications::run_alerts(&suite).await?;
                touch_suite_schedule_heartbeat(&suite).await;
                Ok(0u64)
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_alerts",
            "telegram-suite:alerts",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:broadcast` — every minute (original cadence):
    /// advances the next queued broadcast by `broadcast_batch_size`
    /// bound users. No-ops when `broadcast_enabled` is off or no
    /// broadcast is queued.
    pub async fn run_telegram_suite_broadcast(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_broadcast",
            120,
            || async {
                let out =
                    xboard_core::services::telegram_suite::marketing::run_broadcast(&suite).await?;
                Ok(out
                    .map(|(id, _done)| u64::try_from(id).unwrap_or(0))
                    .unwrap_or(0))
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_broadcast",
            "telegram-suite:broadcast",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:delivery` — every minute: drains the delivery
    /// outbox (TG + email, max 3 attempts) and the group-message
    /// cleanup due-list. The drain sets `heartbeat:queue` itself.
    pub async fn run_telegram_suite_delivery(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_delivery",
            120,
            || async {
                let (sent, _failed, _skipped) =
                    xboard_core::services::telegram_suite::notifications::run_delivery(&suite)
                        .await?;
                touch_suite_schedule_heartbeat(&suite).await;
                Ok(u64::try_from(sent).unwrap_or(0))
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_delivery",
            "telegram-suite:delivery",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:ranks` — daily 16:05 UTC (= 00:05 CST next
    /// day, the original's local rank-push time): day ranks always,
    /// week ranks on Monday, month ranks on the 1st, plus personal
    /// week/month summaries. The suite functions decide day/week/month
    /// from the CST date.
    pub async fn run_telegram_suite_ranks(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(&self.lock, "lock:job:telegram_suite_ranks", 600, || async {
            // O-M4 + R-L3/S-L2: one settled-ranks run for today's 00:05
            // slot — draw the jackpot for the just-ended period BEFORE
            // pushing the boards, then push boards + personal summaries
            // (see `run_settled_ranks_for_date`). A send failure now
            // returns Err with the dedup key left unset, so
            // `record_outcome` below records a FAILED run instead of a
            // silent success, and the admin re-push endpoint can replay
            // the missed date. The draw itself is idempotent
            // (`ON CONFLICT DO NOTHING`).
            xboard_core::services::telegram_suite::engagement::run_settled_ranks_for_date(
                &suite,
                cst_now().date_naive(),
            )
            .await?;
            touch_suite_schedule_heartbeat(&suite).await;
            Ok(0u64)
        })
        .await;
        self.record_outcome(
            "schedule:telegram_suite_ranks",
            "telegram-suite:ranks",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:reports` — daily 16:08 UTC (= 00:08 CST, the
    /// original's local report time): yesterday's day report, last
    /// week's on Monday, last month's on the 1st. The suite function
    /// no-ops when `report_enabled` is off.
    pub async fn run_telegram_suite_reports(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_reports",
            600,
            || async {
                xboard_core::services::telegram_suite::notifications::run_reports(&suite).await?;
                touch_suite_schedule_heartbeat(&suite).await;
                Ok(0u64)
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_reports",
            "telegram-suite:reports",
            started,
            &res,
        )
        .await;
        res
    }

    /// `telegram-suite:chat-cleanup` — every minute: deletes
    /// registered conversation messages (bot + user, private + group)
    /// whose delay has expired. The suite function no-ops when
    /// `chat_cleanup_enabled` is off or the delay is 0.
    pub async fn run_telegram_suite_chat_cleanup(
        &self,
        now: DateTime<Utc>,
    ) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let _ = now;
        let Some(suite) = self.telegram.suite_service() else {
            // R6 P1-27: suite absent = checked, nothing to do.
            return Ok(Some(0));
        };
        let res = run_with_lock(
            &self.lock,
            "lock:job:telegram_suite_chat_cleanup",
            120,
            || async {
                let summary =
                    xboard_core::services::telegram_suite::cleanup::run_chat_cleanup(&suite)
                        .await?;
                touch_suite_schedule_heartbeat(&suite).await;
                Ok(u64::try_from(summary.deleted).unwrap_or(0))
            },
        )
        .await;
        self.record_outcome(
            "schedule:telegram_suite_chat_cleanup",
            "telegram-suite:chat-cleanup",
            started,
            &res,
        )
        .await;
        res
    }

    /// Whether the Telegram Suite has taken over node-offline alerts:
    /// suite installed and its `alert_enabled` config is on. The legacy
    /// per-node message in `run_check_server` is then skipped; the
    /// suite's hourly summary covers it.
    async fn suite_owns_node_alerts(&self) -> bool {
        let Some(suite) = self.telegram.suite_service() else {
            return false;
        };
        suite.config().await.alert_enabled
    }

    /// Which legacy reminder channels the Telegram Suite has taken over:
    /// (Telegram, email). Telegram is owned when the suite is installed
    /// and `reminder_enabled` is on; email is owned only when the suite
    /// also has `reminder_email` on — the suite only sends mail while
    /// its reminders are on, so `reminder_email` alone must not silence
    /// the legacy mail (otherwise nobody would remind by mail at all).
    /// `run_send_remind` skips the legacy send on owned channels.
    async fn suite_owned_reminder_channels(&self) -> (bool, bool) {
        let Some(suite) = self.telegram.suite_service() else {
            return (false, false);
        };
        let cfg = suite.config().await;
        (
            cfg.reminder_enabled,
            cfg.reminder_enabled && cfg.reminder_email,
        )
    }

    /// 10. `check:server` (every 5 minutes) — detect nodes offline >30m & notify Telegram admins.
    pub async fn run_check_server(&self, now: DateTime<Utc>) -> AppResult<Option<u64>> {
        let started = Instant::now();
        let res = run_with_lock(&self.lock, "lock:job:check_server", 240, || async {
            // Telegram Suite owns node-offline alerts when its alerts are
            // on (one hourly summary, deduped per hour): skip the legacy
            // per-node message so admins are not notified twice.
            if self.suite_owns_node_alerts().await {
                return Ok(0);
            }
            let offline_before_ts = (now - Duration::minutes(30)).timestamp();
            let candidates = self.store.list_offline_servers(offline_before_ts).await?;
            let mut alerted: u64 = 0;
            for srv in candidates {
                // AL-L1 / AN-L2: a loopback host can never be a real
                // node — it is an announcement/fake node that never
                // reports heartbeats. Skip it here, just like the two
                // Suite alert paths do, instead of alerting on a
                // stale runtime row (e.g. a node re-pointed to
                // loopback after it reported once).
                if is_loopback_host(&srv.host) {
                    continue;
                }
                if self.node_registry.is_node_online(srv.id) {
                    continue;
                }
                match self
                    .telegram
                    .send_node_offline_notify(&srv.name, &srv.host)
                    .await
                {
                    Ok(_) => alerted += 1,
                    Err(err) => {
                        warn!(server_id = srv.id, error = %err, detail = %err.log_detail(), "Failed to send node offline Telegram alert");
                    }
                }
            }
            Ok(alerted)
        })
        .await;
        self.record_outcome("schedule:check_server", "check:server", started, &res)
            .await;
        res
    }

    pub(crate) async fn record_outcome<T>(
        &self,
        queue_name: &str,
        job_name: &str,
        started: Instant,
        result: &AppResult<Option<T>>,
    ) {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let started_at =
            Utc::now() - Duration::milliseconds(i64::try_from(elapsed_ms).unwrap_or(i64::MAX));
        match result {
            Ok(Some(_)) => {
                self.metrics.record_scheduled_run(queue_name, elapsed_ms);
                self.store
                    .record_job_run(&JobRunRecord::succeeded(
                        queue_name,
                        job_name,
                        1,
                        i64::try_from(elapsed_ms).unwrap_or(i64::MAX),
                        started_at,
                    ))
                    .await;
                info!(job = job_name, elapsed_ms, "Scheduled task completed");
            }
            Ok(None) => {}
            Err(err) => {
                self.metrics
                    .record_failed(queue_name, job_name, &err.to_string(), false);
                self.store
                    .record_job_run(&JobRunRecord::failed(
                        queue_name,
                        job_name,
                        err.to_string(),
                        1,
                        i64::try_from(elapsed_ms).unwrap_or(i64::MAX),
                        started_at,
                    ))
                    .await;
                // The stored run record and the metrics keep the sanitized
                // display string only (never raw DB internals); the server
                // log additionally carries the underlying cause via
                // `log_detail()` so the next failure is diagnosable.
                error!(job = job_name, queue = queue_name, error = %err, detail = %err.log_detail(), "Scheduled task failed");
                // Backtrace, env-gated: `Backtrace::capture()` returns a
                // disabled placeholder unless RUST_BACKTRACE=1 /
                // RUST_LIB_BACKTRACE=1 is set, so by default this costs
                // ~nothing and logs nothing extra. When an operator
                // enables it for diagnosis, the failing call site is
                // recorded on its own line (server journal only — never
                // stored in the run record or sent to clients).
                let backtrace = std::backtrace::Backtrace::capture();
                if backtrace.status() == std::backtrace::BacktraceStatus::Captured {
                    error!(job = job_name, queue = queue_name, backtrace = %backtrace, "Scheduled task failed (backtrace)");
                }
            }
        }
    }
}
