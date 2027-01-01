pub mod lock;
pub mod metrics;
pub mod queue;
pub mod run_log;
pub mod tasks;

use std::sync::Arc;

use chrono::Utc;
use tokio_cron_scheduler::{Job, JobScheduler};
use tracing::{error, info};
use xboard_core::CoreContext;

use crate::lock::{DistributedLock, PgDistributedLock, run_once_per_slot};
use crate::metrics::JobMetricsRegistry;
use crate::queue::{JobDispatcher, JobExecutorDeps, JobWorkerPool};
use crate::tasks::{PgRedisJobMaintenanceStore, ScheduledTasks};

/// Production cron scheduler + async worker runtime backed by `tokio-cron-scheduler`
/// and PostgreSQL distributed locks (`onOneServer` + `withoutOverlapping`), ensuring
/// consistent locking across all replicas regardless of optional Redis cache toggles.
pub struct JobRunner {
    ctx: CoreContext,
    metrics: Arc<JobMetricsRegistry>,
    tasks: Arc<ScheduledTasks>,
    scheduler: Option<JobScheduler>,
    dispatcher: Option<JobDispatcher>,
    worker_pool: Option<JobWorkerPool>,
}

impl JobRunner {
    pub fn new(ctx: CoreContext) -> Self {
        let metrics = Arc::new(JobMetricsRegistry::new());
        let lock: Arc<dyn DistributedLock> = Arc::new(PgDistributedLock::new(ctx.db.clone()));
        let store = Arc::new(
            PgRedisJobMaintenanceStore::new(ctx.db.clone(), ctx.redis.clone())
                .with_traffic_dedup_retention_hours(ctx.config.traffic_dedup_retention_hours),
        );
        let tasks = Arc::new(ScheduledTasks::new(
            lock,
            store,
            ctx.settings.clone(),
            std::path::PathBuf::from(ctx.config.ticket_uploads_dir.clone()),
            ctx.mail.clone(),
            ctx.telegram.clone(),
            ctx.admin_ops.clone(),
            ctx.stats.clone(),
            ctx.traffic_reset_admin.clone(),
            ctx.node_registry.clone(),
            Arc::clone(&metrics),
        ));

        Self {
            ctx,
            metrics,
            tasks,
            scheduler: None,
            dispatcher: None,
            worker_pool: None,
        }
    }

    pub fn context(&self) -> &CoreContext {
        &self.ctx
    }

    pub fn metrics(&self) -> Arc<JobMetricsRegistry> {
        Arc::clone(&self.metrics)
    }

    pub fn tasks(&self) -> Arc<ScheduledTasks> {
        Arc::clone(&self.tasks)
    }

    pub fn dispatcher(&self) -> Option<JobDispatcher> {
        self.dispatcher.clone()
    }

    pub fn log_ready(&self) {
        info!("xboard-jobs runtime initialized and ready for scheduled tasks");
    }

    /// Starts the async worker pool and registers + launches all 10 periodic cron jobs.
    pub async fn start(&mut self) -> anyhow::Result<()> {
        if self.scheduler.is_some() {
            return Ok(());
        }

        let deps = JobExecutorDeps {
            admin_ops: self.ctx.admin_ops.clone(),
            orders: Some(self.ctx.orders.clone()),
            mail: self.ctx.mail.clone(),
            telegram: self.ctx.telegram.clone(),
            node_registry: self.ctx.node_registry.clone(),
            server_node: Some(self.ctx.server_node.clone()),
            stats: self.ctx.stats.clone(),
        };
        let (dispatcher, pool) = JobDispatcher::spawn_with_pg(
            deps,
            self.ctx.db.clone(),
            Arc::clone(&self.metrics),
            4,
            3,
        )
        .await;
        self.tasks.set_dispatcher(dispatcher.clone());

        // L16: if scheduler construction/start fails, drain the
        // already-spawned worker pool instead of leaking it (a retry
        // of start() would otherwise double the workers).
        let sched = match build_cron_scheduler(Arc::clone(&self.tasks)).await {
            Ok(sched) => sched,
            Err(err) => {
                drop(dispatcher);
                pool.drain(std::time::Duration::from_secs(15)).await;
                return Err(err);
            }
        };
        if let Err(err) = sched.start().await {
            drop(dispatcher);
            pool.drain(std::time::Duration::from_secs(15)).await;
            return Err(err.into());
        }
        self.dispatcher = Some(dispatcher);
        self.worker_pool = Some(pool);
        self.metrics.mark_scheduler_started();
        self.tasks.touch_heartbeat(Utc::now()).await;
        self.scheduler = Some(sched);

        info!("xboard-jobs cron scheduler and PostgreSQL-backed durable async worker pool started");
        Ok(())
    }

    /// Gracefully stops the cron scheduler and drains in-flight async workers (up to 15s timeout).
    pub async fn shutdown(&mut self) -> anyhow::Result<()> {
        self.shutdown_within(std::time::Duration::from_secs(20))
            .await
    }

    /// Round-5 U3: shutdown inside a caller-owned total budget.
    /// Scheduler stop is itself time-bounded (it used to be
    /// unbounded, then workers drained up to 15s more, blowing
    /// systemd TimeoutStopSec=30 after a 25s serve drain).
    pub async fn shutdown_within(&mut self, budget: std::time::Duration) -> anyhow::Result<()> {
        let started = tokio::time::Instant::now();
        let remaining = |seconds| {
            budget
                .saturating_sub(started.elapsed())
                .min(std::time::Duration::from_secs(seconds))
        };
        let mut result = Ok(());
        if let Some(mut sched) = self.scheduler.take() {
            match tokio::time::timeout(remaining(5), sched.shutdown()).await {
                Ok(res) => result = res.map_err(Into::into),
                Err(_) => {
                    tracing::warn!("cron scheduler shutdown exceeded its budget; continuing");
                }
            }
        }
        self.dispatcher.take();
        if let Some(pool) = self.worker_pool.take() {
            pool.drain(remaining(15)).await;
        }
        self.metrics.mark_shutdown();
        info!("xboard-jobs scheduler and worker pool stopped");
        result
    }
}

/// Slot lock TTL for every-minute (`timestamp / 60`) cron jobs: strictly exceeds the 60s slot
/// window so a delayed sibling replica firing in the final seconds of the same minute cannot re-acquire.
pub const MINUTE_SLOT_LOCK_TTL_SECS: u64 = 120;
/// Slot lock TTL for every-5-minute (`timestamp / 300`) cron jobs: strictly exceeds the 300s slot window.
pub const FIVE_MINUTE_SLOT_LOCK_TTL_SECS: u64 = 360;
/// Slot lock TTL for daily (`%Y-%m-%d`) cron jobs: covers the entire 24-hour UTC date slot.
///
/// L40 slot-key confirmation: daily slot keys use the UTC calendar
/// date of the firing instant. That is intentional and safe -- each
/// daily job fires once per UTC date at its fixed cron time (the
/// Beijing wall-clock times in the comments below), so the key is
/// unique per scheduled run and identical across replicas. It is a
/// lock key, not a business date: business-day accounting (daily
/// statistics window, `v2_cron_daily_run` catch-up) uses Beijing
/// dates separately. Do not "fix" these keys to Beijing dates
/// without a deploy-day plan: a key change mid-day would let the
/// job run twice that day.
pub const DAILY_SLOT_LOCK_TTL_SECS: u64 = 86_400;

/// Builds a `tokio_cron_scheduler::JobScheduler` containing all 10 Xboard periodic jobs
/// plus the 1-minute scheduler heartbeat.
pub async fn build_cron_scheduler(tasks: Arc<ScheduledTasks>) -> anyhow::Result<JobScheduler> {
    let sched = JobScheduler::new().await?;

    // Heartbeat every minute (`SCHEDULE_LAST_CHECK_AT`)
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    t.touch_heartbeat(Utc::now()).await;
                })
            })?)
            .await?;
    }

    // 1. check:order — every minute (strict `onOneServer()` per minute slot)
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:check_order:{}", now.timestamp() / 60);
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_check_order(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "check:order failed");
                    }
                })
            })?)
            .await?;
    }

    // 2. check:commission — every minute
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:check_commission:{}", now.timestamp() / 60);
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_check_commission(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "check:commission failed");
                    }
                })
            })?)
            .await?;
    }

    // 3. check:ticket — every minute
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:check_ticket:{}", now.timestamp() / 60);
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_check_ticket(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "check:ticket failed");
                    }
                })
            })?)
            .await?;
    }

    // 4. check:traffic-exceeded — every minute
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:check_traffic_exceeded:{}", now.timestamp() / 60);
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_check_traffic_exceeded().await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "check:traffic-exceeded failed");
                    }
                })
            })?)
            .await?;
    }

    // 5. reset:traffic — every minute
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:reset_traffic:{}", now.timestamp() / 60);
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_reset_traffic(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "reset:traffic failed");
                    }
                })
            })?)
            .await?;
    }

    // 6. cleanup:online-status — every 5 minutes
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 */5 * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:cleanup_online_status:{}", now.timestamp() / 300);
                    if let Err(err) = run_once_per_slot(
                        t.lock(),
                        &slot,
                        FIVE_MINUTE_SLOT_LOCK_TTL_SECS,
                        || async { t.run_cleanup_online_status(now).await },
                    )
                    .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "cleanup:online-status failed");
                    }
                })
            })?)
            .await?;
    }

    // 7. xboard:statistics — daily 00:10 Beijing (16:10 UTC). The aggregation
    // window is the CST calendar day (see `generate_and_upsert_daily_stat`).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 10 16 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:daily_statistics:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_daily_statistics(now).await;
                            t.run_daily_tracked("daily_statistics", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "xboard:statistics failed");
                    }
                })
            })?)
            .await?;
    }

    // 8. send:remindMail — daily 11:30 Beijing (03:30 UTC; original
    // Kernel.php `dailyAt('11:30')` in the app timezone).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 30 3 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:send_remind:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_send_remind(now).await;
                            t.run_daily_tracked("send_remind", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "send:remindMail failed");
                    }
                })
            })?)
            .await?;
    }

    // 9. reset:log — daily 00:00 Beijing (16:00 UTC; original Kernel.php
    // `daily()` in the app timezone).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 0 16 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:reset_log:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_reset_log(now).await;
                            t.run_daily_tracked("reset_log", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "reset:log failed");
                    }
                })
            })?)
            .await?;
    }

    // 10. check:server — every 5 minutes
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 */5 * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:check_server:{}", now.timestamp() / 300);
                    if let Err(err) = run_once_per_slot(
                        t.lock(),
                        &slot,
                        FIVE_MINUTE_SLOT_LOCK_TTL_SECS,
                        || async { t.run_check_server(now).await },
                    )
                    .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "check:server failed");
                    }
                })
            })?)
            .await?;
    }

    // 11. subscribe-guard:cleanup — daily 03:00 Beijing (19:00 UTC;
    // original plugin `->daily()->at('03:00')` in the app timezone;
    // retention from `subscribe_guard_log_retention_days`).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 0 19 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:subscribe_guard_cleanup:{}",
                        now.format("%Y-%m-%d")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_subscribe_guard_cleanup(now).await;
                            t.run_daily_tracked("subscribe_guard_cleanup", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "subscribe-guard:cleanup failed");
                    }
                })
            })?)
            .await?;
    }

    // 12. subscribe-risk:burn — every minute (burn-after-reading token
    // resets; a one-minute cadence keeps the reset delay accurate to
    // within a minute of the configured delay).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:subscribe_risk_burn:{}",
                        now.format("%Y-%m-%dT%H:%M")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_subscribe_risk_burn(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "subscribe-risk:burn failed");
                    }
                })
            })?)
            .await?;
    }

    // 13. telegram-suite:reminders — daily 01:00 UTC (= 09:00 CST, the
    // original plugin's local reminder time).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 0 1 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:telegram_suite_reminders:{}",
                        now.format("%Y-%m-%d")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_telegram_suite_reminders(now).await;
                            t.run_daily_tracked("telegram_reminders", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:reminders failed");
                    }
                })
            })?)
            .await?;
    }

    // 14. telegram-suite:alerts — every 5 minutes (original cadence).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 */5 * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:telegram_suite_alerts:{}", now.timestamp() / 300);
                    if let Err(err) = run_once_per_slot(
                        t.lock(),
                        &slot,
                        FIVE_MINUTE_SLOT_LOCK_TTL_SECS,
                        || async { t.run_telegram_suite_alerts(now).await },
                    )
                    .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:alerts failed");
                    }
                })
            })?)
            .await?;
    }

    // 15. telegram-suite:broadcast — every minute (original cadence).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:telegram_suite_broadcast:{}",
                        now.format("%Y-%m-%dT%H:%M")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_telegram_suite_broadcast(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:broadcast failed");
                    }
                })
            })?)
            .await?;
    }

    // 16. telegram-suite:delivery — every minute (outbox drain +
    // group-message cleanup).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:telegram_suite_delivery:{}",
                        now.format("%Y-%m-%dT%H:%M")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_telegram_suite_delivery(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:delivery failed");
                    }
                })
            })?)
            .await?;
    }

    // 17. telegram-suite:ranks — daily 16:05 UTC (= 00:05 CST next day,
    // the original's local rank-push time).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 5 16 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:telegram_suite_ranks:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_telegram_suite_ranks(now).await;
                            t.run_daily_tracked("telegram_ranks", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:ranks failed");
                    }
                })
            })?)
            .await?;
    }

    // 18. telegram-suite:reports — daily 16:08 UTC (= 00:08 CST, the
    // original's local report time).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 8 16 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot =
                        format!("slot:job:telegram_suite_reports:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_telegram_suite_reports(now).await;
                            t.run_daily_tracked("telegram_reports", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:reports failed");
                    }
                })
            })?)
            .await?;
    }

    // 19. ticket-image:cleanup — daily 04:00 Beijing time (20:00 UTC).
    // Deletes image files attached to tickets closed longer than
    // `ticket_image_retention_days` (default 180; `0` disables it).
    // Only files are deleted.
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 0 20 * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!("slot:job:cleanup_ticket_images:{}", now.format("%Y-%m-%d"));
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, DAILY_SLOT_LOCK_TTL_SECS, || async {
                            let outcome = t.run_cleanup_ticket_images().await;
                            t.run_daily_tracked("cleanup_ticket_images", now, outcome).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "ticket-image:cleanup failed");
                    }
                })
            })?)
            .await?;
    }

    // 20. telegram-suite:chat-cleanup — every minute (conversation
    // auto-cleanup: registered bot + user messages past their delay).
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 * * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let now = Utc::now();
                    let slot = format!(
                        "slot:job:telegram_suite_chat_cleanup:{}",
                        now.format("%Y-%m-%dT%H:%M")
                    );
                    if let Err(err) =
                        run_once_per_slot(t.lock(), &slot, MINUTE_SLOT_LOCK_TTL_SECS, || async {
                            t.run_telegram_suite_chat_cleanup(now).await
                        })
                        .await
                    {
                        error!(error = %err, detail = %err.log_detail(), "telegram-suite:chat-cleanup failed");
                    }
                })
            })?)
            .await?;
    }

    // M17: daily catch-up sweep every 10 minutes — runs any daily
    // job whose Beijing time passed today without a recorded
    // success (downtime or earlier failure). Also runs shortly after
    // startup via the first tick.
    {
        let t = Arc::clone(&tasks);
        sched
            .add(Job::new_async("0 */10 * * * *", move |_id, _l| {
                let t = Arc::clone(&t);
                Box::pin(async move {
                    let ran = t.run_daily_catchup(Utc::now()).await;
                    if !ran.is_empty() {
                        info!(jobs = ?ran, "daily catch-up completed");
                    }
                })
            })?)
            .await?;
    }

    Ok(sched)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, Duration, Utc};
    use serde_json::{Value, json};
    use sqlx::PgPool;
    use tokio::sync::mpsc;
    use uuid::Uuid;
    use xboard_core::error::{AppError, AppResult};
    use xboard_core::models::{
        Order, Plan, Stat, StatUser, Ticket, TicketMessage, TrafficResetLog, User,
    };
    use xboard_core::services::admin::dto::FailedJobsQuery;
    use xboard_core::services::admin::store::SystemMetricsProvider;
    use xboard_core::services::admin_ops::{
        AdminOpsService, AdminOpsStore, CommissionPayoutEntry, NewAssignedOrder,
    };
    use xboard_core::services::mail::{CustomMailTemplate, MailService, MailStore, MailTransport};
    use xboard_core::services::node_registry::NodeRegistry;
    use xboard_core::services::statistical::{
        DailyStatAggregate, DashboardAggregateSnapshot, ServerRankItemDto, StatisticalService,
        StatisticalStore,
    };
    use xboard_core::services::telegram::{
        TelegramBotCommand, TelegramBotInfo, TelegramService, TelegramStore, TelegramTransport,
    };
    use xboard_core::services::traffic_reset_admin::{
        NewTrafficResetLog, TrafficResetLogFilter, TrafficResetLogRowWithEmail,
        TrafficResetService as AdminTrafficResetService, TrafficResetStatsDto, TrafficResetStore,
    };
    use xboard_core::settings::{SettingService, SettingStore};

    use crate::build_cron_scheduler;
    use crate::lock::{DistributedLock, InMemoryDistributedLock};
    use crate::metrics::JobMetricsRegistry;
    use crate::queue::{AsyncJob, JobDispatcher, JobExecutorDeps};
    use crate::run_log::JobRunRecord;
    use crate::tasks::{
        BoxFuture, JobMaintenanceStore, LogCleanupSummary, OfflineServerInfo, RemindUser,
        ScheduledTasks, TrafficExceededUser,
    };

    #[derive(Default)]
    struct MockMailTransport {
        sent: Mutex<Vec<(String, String)>>,
        reject: Mutex<bool>,
    }

    impl MailTransport for MockMailTransport {
        fn send_html<'a>(
            &'a self,
            to_email: &'a str,
            subject: &'a str,
            _html_body: &'a str,
        ) -> BoxFuture<'a, Result<(), String>> {
            let to = to_email.to_string();
            let subj = subject.to_string();
            Box::pin(async move {
                if *self.reject.lock().unwrap() {
                    return Err("451 temporary SMTP failure".into());
                }
                self.sent.lock().unwrap().push((to, subj));
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct MockMailStore;

    impl MailStore for MockMailStore {
        fn get_custom_template(
            &self,
            _template_name: &str,
        ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
            Box::pin(async { Ok(None) })
        }

        fn record_mail_log<'a>(
            &'a self,
            _email: &'a str,
            _subject: &'a str,
            _template_name: &'a str,
            _error: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct MockSettingStore {
        entries: Mutex<HashMap<String, Option<String>>>,
    }

    impl MockSettingStore {
        fn new(entries: HashMap<String, String>) -> Self {
            let map = entries
                .into_iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), Some(v)))
                .collect();
            Self {
                entries: Mutex::new(map),
            }
        }
    }

    impl SettingStore for MockSettingStore {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            Box::pin(async { Ok(None) })
        }

        fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            let map = self.entries.lock().unwrap().clone();
            Box::pin(async move { Ok(map) })
        }

        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            let mut map = self.entries.lock().unwrap();
            for (k, v) in entries {
                map.insert(k.to_ascii_lowercase(), v.clone());
            }
            Box::pin(async { Ok(()) })
        }

        fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
            self.entries
                .lock()
                .unwrap()
                .remove(&name.to_ascii_lowercase());
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct MockTelegramTransport {
        messages: Mutex<Vec<(i64, String)>>,
    }

    impl TelegramTransport for MockTelegramTransport {
        fn get_me<'a>(&'a self, _bot_token: &'a str) -> BoxFuture<'a, AppResult<TelegramBotInfo>> {
            Box::pin(async {
                Ok(TelegramBotInfo {
                    id: 12345,
                    username: "xboard_test_bot".into(),
                    first_name: Some("XBoard".into()),
                })
            })
        }

        fn set_webhook<'a>(
            &'a self,
            _bot_token: &'a str,
            _webhook_url: &'a str,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn set_my_commands<'a>(
            &'a self,
            _bot_token: &'a str,
            _commands: &'a [TelegramBotCommand],
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn send_message<'a>(
            &'a self,
            _bot_token: &'a str,
            chat_id: i64,
            text: &'a str,
            _parse_mode: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<()>> {
            let txt = text.to_string();
            Box::pin(async move {
                self.messages.lock().unwrap().push((chat_id, txt));
                Ok(())
            })
        }

        fn approve_chat_join_request<'a>(
            &'a self,
            _bot_token: &'a str,
            _chat_id: i64,
            _user_id: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn decline_chat_join_request<'a>(
            &'a self,
            _bot_token: &'a str,
            _chat_id: i64,
            _user_id: i64,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct MockTelegramStore {
        admin_tg_ids: Mutex<Vec<i64>>,
        /// When set, the Telegram Suite is "installed" in the harness
        /// (`suite_pool()` returns this lazy pool; it never connects —
        /// the suite config is read from settings, never from the DB).
        suite_pool: Mutex<Option<PgPool>>,
    }

    impl TelegramStore for MockTelegramStore {
        // R-M8 follow-up: the trait default returns Ok(None) and the plugin
        // gate is fail-closed for a missing row, so without this override the
        // WS reminder job would never send. Production seeds all 8 builtin
        // rows (Phase 0 migration), so an enabled row is the faithful model.
        fn is_plugin_enabled(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<bool>>> {
            Box::pin(async { Ok(Some(true)) })
        }

        fn find_user_by_telegram_id(&self, _tg_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_user_by_token(&self, _token: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
            Box::pin(async { Ok(None) })
        }

        fn set_user_telegram_id(
            &self,
            _user_id: i64,
            _tg_id: Option<i64>,
        ) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn list_admin_telegram_ids(
            &self,
            _include_staff: bool,
        ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
            let ids = self.admin_tg_ids.lock().unwrap().clone();
            Box::pin(async move { Ok(ids) })
        }

        fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
            Box::pin(async { Ok(None) })
        }

        fn load_plugin_config(&self, _code: &str) -> BoxFuture<'_, AppResult<Option<Value>>> {
            Box::pin(async { Ok(None) })
        }

        fn suite_pool(&self) -> Option<PgPool> {
            self.suite_pool.lock().unwrap().clone()
        }
    }

    #[derive(Default)]
    struct MockAdminOpsStore {
        stale_tickets_closed: Mutex<u64>,
    }

    impl AdminOpsStore for MockAdminOpsStore {
        fn find_order_by_trade_no(
            &self,
            _trade_no: &str,
        ) -> BoxFuture<'_, AppResult<Option<Order>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_user_by_email(
            &self,
            _normalized_email: &str,
        ) -> BoxFuture<'_, AppResult<Option<User>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_user_by_id(&self, _user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
            Box::pin(async { Ok(None) })
        }

        fn find_plan_by_id(&self, _plan_id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
            Box::pin(async { Ok(None) })
        }

        fn has_incomplete_order(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn has_valid_paid_order(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }

        fn insert_assigned_order(
            &self,
            _spec: &NewAssignedOrder,
        ) -> BoxFuture<'_, AppResult<Order>> {
            Box::pin(async { Err(AppError::NotFound("mock".into())) })
        }

        fn mark_order_processing_tx(
            &self,
            _trade_no: &str,
            _callback_no: Option<&str>,
            _manual_paid: bool,
            _paid_at: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<Option<Order>>> {
            Box::pin(async { Ok(None) })
        }

        fn open_order_tx(
            &self,
            _trade_no: &str,
            _now: DateTime<Utc>,
            _policy: xboard_core::services::admin_ops::AdminOrderOpenPolicy,
        ) -> BoxFuture<'_, AppResult<Option<(Order, User, Option<Plan>)>>> {
            Box::pin(async { Ok(None) })
        }

        fn cancel_order_tx(&self, _trade_no: &str) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(true) })
        }

        fn list_open_or_pending_orders(&self, _limit: i64) -> BoxFuture<'_, AppResult<Vec<Order>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn promote_due_commissions(&self, _cutoff: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
            Box::pin(async { Ok(1) })
        }

        fn list_issuing_commission_orders(
            &self,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<Order>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn settle_single_order_commission_tx(
            &self,
            _order_id: i64,
            _payouts: &[CommissionPayoutEntry],
            _credit_to_balance: bool,
        ) -> BoxFuture<'_, AppResult<i64>> {
            Box::pin(async { Ok(0) })
        }

        fn find_ticket(&self, _ticket_id: i64) -> BoxFuture<'_, AppResult<Option<Ticket>>> {
            Box::pin(async { Ok(None) })
        }

        fn add_ticket_reply_tx(
            &self,
            _ticket_id: i64,
            _replier_user_id: i64,
            _message: &str,
            _images: Vec<String>,
            _is_admin_reply: bool,
        ) -> BoxFuture<'_, AppResult<(Ticket, TicketMessage)>> {
            Box::pin(async { Err(AppError::NotFound("mock".into())) })
        }

        fn close_ticket_admin(&self, _ticket_id: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(true) })
        }

        fn close_stale_replied_tickets(
            &self,
            _cutoff: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<u64>> {
            *self.stale_tickets_closed.lock().unwrap() += 2;
            Box::pin(async { Ok(2) })
        }

        fn acquire_ticket_email_throttle(&self, _user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
            Box::pin(async { Ok(false) })
        }
    }

    #[derive(Default)]
    struct MockStatStore {
        daily_upserts: Mutex<Vec<DateTime<Utc>>>,
    }

    impl StatisticalStore for MockStatStore {
        fn load_dashboard_snapshot(
            &self,
            _now: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<DashboardAggregateSnapshot>> {
            Box::pin(async { Ok(DashboardAggregateSnapshot::default()) })
        }

        fn list_daily_stats(
            &self,
            _start_at: Option<DateTime<Utc>>,
            _end_at: Option<DateTime<Utc>>,
        ) -> BoxFuture<'_, AppResult<Vec<Stat>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn list_server_rank(
            &self,
            _start_at: DateTime<Utc>,
            _end_at: DateTime<Utc>,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<ServerRankItemDto>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn paginate_stat_user(
            &self,
            _user_id: i64,
            _page: i64,
            _page_size: i64,
        ) -> BoxFuture<'_, AppResult<(Vec<StatUser>, i64)>> {
            Box::pin(async { Ok((Vec::new(), 0)) })
        }

        fn list_user_consumption_rank(
            &self,
            _start_at: DateTime<Utc>,
            _end_at: DateTime<Utc>,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn list_invite_rank(
            &self,
            _start_at: DateTime<Utc>,
            _end_at: DateTime<Utc>,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn load_traffic_rank(
            &self,
            _is_node: bool,
            _start_at: DateTime<Utc>,
            _end_at: DateTime<Utc>,
            _prev_start_at: DateTime<Utc>,
            _prev_end_at: DateTime<Utc>,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<(i64, String, i64, i64)>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn aggregate_daily_stat(
            &self,
            start_at: DateTime<Utc>,
            _end_at: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<DailyStatAggregate>> {
            Box::pin(async move {
                Ok(DailyStatAggregate {
                    record_at: start_at,
                    ..DailyStatAggregate::default()
                })
            })
        }

        fn upsert_daily_stat(&self, stat: &DailyStatAggregate) -> BoxFuture<'_, AppResult<()>> {
            self.daily_upserts.lock().unwrap().push(stat.record_at);
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Default)]
    struct MockTrafficResetStore;

    impl TrafficResetStore for MockTrafficResetStore {
        fn find_user_and_plan(
            &self,
            _user_id: i64,
        ) -> BoxFuture<'_, AppResult<Option<(User, Option<Plan>)>>> {
            Box::pin(async { Ok(None) })
        }

        fn list_due_users(
            &self,
            _now: DateTime<Utc>,
            _after_user_id: i64,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<(User, Option<Plan>)>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn apply_reset_tx(
            &self,
            _user_id: i64,
            _now: DateTime<Utc>,
            _next_reset_at: Option<DateTime<Utc>>,
            _log: NewTrafficResetLog,
        ) -> BoxFuture<'_, AppResult<User>> {
            Box::pin(async { Err(AppError::NotFound("mock".into())) })
        }

        fn clear_user_cache(&self, _user_id: i64, _token: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }

        fn query_logs(
            &self,
            _filter: &TrafficResetLogFilter,
        ) -> BoxFuture<'_, AppResult<(Vec<TrafficResetLogRowWithEmail>, i64)>> {
            Box::pin(async { Ok((Vec::new(), 0)) })
        }

        fn count_logs_before(
            &self,
            _before: Option<DateTime<Utc>>,
        ) -> BoxFuture<'_, AppResult<u64>> {
            Box::pin(async { Ok(0) })
        }

        fn delete_logs_before(
            &self,
            _before: Option<DateTime<Utc>>,
        ) -> BoxFuture<'_, AppResult<u64>> {
            Box::pin(async { Ok(0) })
        }

        fn count_stats_since(
            &self,
            _since: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<TrafficResetStatsDto>> {
            Box::pin(async {
                Ok(TrafficResetStatsDto {
                    total_resets: 0,
                    auto_resets: 0,
                    manual_resets: 0,
                    cron_resets: 0,
                })
            })
        }

        fn list_user_history(
            &self,
            _user_id: i64,
            _limit: i64,
        ) -> BoxFuture<'_, AppResult<Vec<TrafficResetLog>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[derive(Default)]
    struct MockMaintenanceStore {
        pending_exceeded: Mutex<Vec<i64>>,
        claimed_batches: Mutex<Vec<usize>>,
        acked_batches: Mutex<Vec<usize>>,
        exceeded_users: Mutex<Vec<TrafficExceededUser>>,
        /// User IDs the job acked via `ack_pending_traffic_exceeded_users`
        /// (AJ-L2: asserts the job only acks after a real send).
        acked_exceeded: Mutex<Vec<i64>>,
        group_servers: Mutex<HashMap<i64, Vec<i64>>>,
        expiring_users: Mutex<Vec<RemindUser>>,
        traffic_users: Mutex<Vec<RemindUser>>,
        reminded_set: Mutex<HashSet<i64>>,
        reminded_expire_set: Mutex<HashSet<i64>>,
        fail_mark: Mutex<bool>,
        fail_clear: Mutex<bool>,
        offline_servers: Mutex<Vec<OfflineServerInfo>>,
        heartbeat_ts: Mutex<Option<i64>>,
        ticket_image_cleanup_calls: Mutex<u64>,
        job_runs: Mutex<Vec<JobRunRecord>>,
    }

    impl JobMaintenanceStore for MockMaintenanceStore {
        fn record_job_run(&self, run: &JobRunRecord) -> BoxFuture<'_, ()> {
            self.job_runs.lock().unwrap().push(run.clone());
            Box::pin(async {})
        }

        fn pop_pending_traffic_exceeded_users(
            &self,
            limit: usize,
        ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
            let mut guard = self.pending_exceeded.lock().unwrap();
            let count = guard.len().min(limit);
            let ids: Vec<_> = guard.drain(..count).collect();
            self.claimed_batches.lock().unwrap().push(ids.len());
            Box::pin(async move { Ok(ids) })
        }

        fn ack_pending_traffic_exceeded_users(
            &self,
            user_ids: &[i64],
            _lease_token: Uuid,
        ) -> BoxFuture<'_, AppResult<u64>> {
            let n = user_ids.len() as u64;
            self.acked_batches.lock().unwrap().push(user_ids.len());
            self.acked_exceeded
                .lock()
                .unwrap()
                .extend(user_ids.iter().copied());
            Box::pin(async move { Ok(n) })
        }

        fn find_traffic_exceeded_users(
            &self,
            user_ids: &[i64],
        ) -> BoxFuture<'_, AppResult<Vec<TrafficExceededUser>>> {
            let set: HashSet<i64> = user_ids.iter().copied().collect();
            let found: Vec<_> = self
                .exceeded_users
                .lock()
                .unwrap()
                .iter()
                .filter(|u| set.contains(&u.id))
                .cloned()
                .collect();
            Box::pin(async move { Ok(found) })
        }

        fn find_servers_for_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<i64>>> {
            let servers = self
                .group_servers
                .lock()
                .unwrap()
                .get(&group_id)
                .cloned()
                .unwrap_or_default();
            Box::pin(async move { Ok(servers) })
        }

        fn cleanup_stale_online_status(
            &self,
            _stale_before: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<u64>> {
            Box::pin(async { Ok(3) })
        }

        fn list_expiring_remind_users(
            &self,
            _now: DateTime<Utc>,
            _within_hours: i64,
        ) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
            let users = self.expiring_users.lock().unwrap().clone();
            Box::pin(async move { Ok(users) })
        }

        fn list_traffic_remind_users(&self) -> BoxFuture<'_, AppResult<Vec<RemindUser>>> {
            let users = self.traffic_users.lock().unwrap().clone();
            Box::pin(async move { Ok(users) })
        }

        fn check_and_mark_traffic_reminded(
            &self,
            user_id: i64,
            _ttl_secs: u64,
        ) -> BoxFuture<'_, AppResult<bool>> {
            if *self.fail_mark.lock().unwrap() {
                return Box::pin(async { Err(AppError::validation("mark traffic")) });
            }
            let inserted = self.reminded_set.lock().unwrap().insert(user_id);
            Box::pin(async move { Ok(inserted) })
        }

        fn clear_traffic_reminded(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            if *self.fail_clear.lock().unwrap() {
                return Box::pin(async { Err(AppError::validation("clear traffic")) });
            }
            self.reminded_set.lock().unwrap().remove(&user_id);
            Box::pin(async { Ok(()) })
        }

        fn check_and_mark_expire_reminded(
            &self,
            user_id: i64,
            _ttl_secs: u64,
        ) -> BoxFuture<'_, AppResult<bool>> {
            if *self.fail_mark.lock().unwrap() {
                return Box::pin(async { Err(AppError::validation("mark expire")) });
            }
            let inserted = self.reminded_expire_set.lock().unwrap().insert(user_id);
            Box::pin(async move { Ok(inserted) })
        }

        fn clear_expire_reminded(&self, user_id: i64) -> BoxFuture<'_, AppResult<()>> {
            if *self.fail_clear.lock().unwrap() {
                return Box::pin(async { Err(AppError::validation("clear expire")) });
            }
            self.reminded_expire_set.lock().unwrap().remove(&user_id);
            Box::pin(async { Ok(()) })
        }

        fn cleanup_historical_logs(
            &self,
            _now: DateTime<Utc>,
        ) -> BoxFuture<'_, AppResult<LogCleanupSummary>> {
            Box::pin(async {
                Ok(LogCleanupSummary {
                    stat_user_deleted: 10,
                    stat_server_deleted: 5,
                    audit_log_deleted: 4,
                    machine_load_deleted: 20,
                    job_run_log_deleted: 0,
                    expired_gift_cards_marked: 3,
                    risk_events_deleted: 0,
                })
            })
        }

        fn cleanup_subscribe_logs(&self, _before: DateTime<Utc>) -> BoxFuture<'_, AppResult<u64>> {
            Box::pin(async { Ok(0) })
        }

        fn cleanup_ticket_images(
            &self,
            _uploads_dir: &std::path::Path,
            _settings: &SettingService,
        ) -> BoxFuture<'_, AppResult<u64>> {
            *self.ticket_image_cleanup_calls.lock().unwrap() += 1;
            Box::pin(async { Ok(7) })
        }

        fn list_offline_servers(
            &self,
            _offline_before_ts: i64,
        ) -> BoxFuture<'_, AppResult<Vec<OfflineServerInfo>>> {
            let list = self.offline_servers.lock().unwrap().clone();
            Box::pin(async move { Ok(list) })
        }

        fn set_schedule_heartbeat(&self, unix_ts: i64) -> BoxFuture<'_, AppResult<()>> {
            *self.heartbeat_ts.lock().unwrap() = Some(unix_ts);
            Box::pin(async { Ok(()) })
        }
    }

    #[allow(clippy::type_complexity)]
    fn build_harness() -> (
        Arc<ScheduledTasks>,
        Arc<InMemoryDistributedLock>,
        Arc<MockMaintenanceStore>,
        Arc<MockMailTransport>,
        Arc<MockTelegramTransport>,
        Arc<MockStatStore>,
        NodeRegistry,
        Arc<JobMetricsRegistry>,
        JobExecutorDeps,
    ) {
        build_harness_inner(SuiteHarness::default())
    }

    pub(super) fn worker_deps() -> JobExecutorDeps {
        build_harness().8
    }

    /// Suite install/switches for the test harness. Any `Some` field
    /// installs the suite (a lazy mock pool) and sets that switch;
    /// `None` fields are left unset (suite defaults apply).
    #[derive(Default)]
    struct SuiteHarness {
        alerts: Option<bool>,
        reminder_enabled: Option<bool>,
        reminder_email: Option<bool>,
        /// Extra `v2_settings` entries (key, value) for the harness.
        extra_settings: Vec<(String, String)>,
    }

    /// Same harness as `build_harness`, but with the Telegram Suite
    /// "installed" when any `SuiteHarness` field is `Some`: the mock
    /// telegram store returns a (lazy, never-connecting) suite pool
    /// and the set switches are written to settings.
    #[allow(clippy::type_complexity)]
    fn build_harness_inner(
        suite: SuiteHarness,
    ) -> (
        Arc<ScheduledTasks>,
        Arc<InMemoryDistributedLock>,
        Arc<MockMaintenanceStore>,
        Arc<MockMailTransport>,
        Arc<MockTelegramTransport>,
        Arc<MockStatStore>,
        NodeRegistry,
        Arc<JobMetricsRegistry>,
        JobExecutorDeps,
    ) {
        let mut settings_map = HashMap::new();
        settings_map.insert("app_name".into(), "XBoardTest".into());
        settings_map.insert("app_url".into(), "https://panel.example.com".into());
        settings_map.insert("remind_mail_enable".into(), "1".into());
        settings_map.insert("telegram_bot_enable".into(), "1".into());
        settings_map.insert("telegram_bot_token".into(), "12345:TEST_TOKEN".into());
        if let Some(on) = suite.alerts {
            settings_map.insert(
                "telegram_suite_alert_enabled".into(),
                if on { "1".into() } else { "0".into() },
            );
        }
        if let Some(on) = suite.reminder_enabled {
            settings_map.insert(
                "telegram_suite_reminder_enabled".into(),
                if on { "1".into() } else { "0".into() },
            );
        }
        if let Some(on) = suite.reminder_email {
            settings_map.insert(
                "telegram_suite_reminder_email".into(),
                if on { "1".into() } else { "0".into() },
            );
        }
        for (k, v) in &suite.extra_settings {
            settings_map.insert(k.clone(), v.clone());
        }
        let settings = SettingService::with_store(
            Arc::new(MockSettingStore::new(settings_map)),
            std::time::Duration::from_secs(60),
        );

        let mail_transport = Arc::new(MockMailTransport::default());
        let mail = MailService::new(Arc::new(MockMailStore), mail_transport.clone());

        let tg_transport = Arc::new(MockTelegramTransport::default());
        let tg_store = Arc::new(MockTelegramStore::default());
        let suite_installed = suite.alerts.is_some()
            || suite.reminder_enabled.is_some()
            || suite.reminder_email.is_some();
        if suite_installed {
            // Lazy pool: created, never connected to (the suite config
            // comes from settings, so no query ever runs against it).
            *tg_store.suite_pool.lock().unwrap() = Some(
                PgPool::connect_lazy("postgres://127.0.0.1:1/xboard_test")
                    .expect("lazy PgPool creation never fails"),
            );
        }
        tg_store.admin_tg_ids.lock().unwrap().push(999001);
        let telegram = TelegramService::new(tg_store, tg_transport.clone(), settings.clone(), None);

        let traffic_store = Arc::new(MockTrafficResetStore);
        let traffic_reset = AdminTrafficResetService::new(traffic_store, settings.clone());

        let ops_store = Arc::new(MockAdminOpsStore::default());
        let admin_ops = AdminOpsService::new(
            ops_store,
            settings.clone(),
            mail.clone(),
            traffic_reset.clone(),
        );

        let node_registry = NodeRegistry::new();
        let stat_store = Arc::new(MockStatStore::default());
        let stats = StatisticalService::new(stat_store.clone(), node_registry.clone());

        let lock = Arc::new(InMemoryDistributedLock::new());
        let maint_store = Arc::new(MockMaintenanceStore::default());
        let metrics = Arc::new(JobMetricsRegistry::new());

        let tasks = Arc::new(ScheduledTasks::new(
            lock.clone(),
            maint_store.clone(),
            settings,
            std::path::PathBuf::from("/tmp/xboard-test-ticket-images"),
            mail.clone(),
            telegram.clone(),
            admin_ops.clone(),
            stats.clone(),
            traffic_reset,
            node_registry.clone(),
            Arc::clone(&metrics),
        ));

        let deps = JobExecutorDeps {
            admin_ops,
            orders: None,
            mail,
            telegram,
            node_registry: node_registry.clone(),
            server_node: None,
            stats,
        };

        (
            tasks,
            lock,
            maint_store,
            mail_transport,
            tg_transport,
            stat_store,
            node_registry,
            metrics,
            deps,
        )
    }

    #[tokio::test]
    async fn distributed_lock_prevents_overlap_and_checks_token_on_release() {
        let lock = InMemoryDistributedLock::new();
        let token1 = lock
            .acquire("lock:test", 60)
            .await
            .unwrap()
            .expect("first lock");
        assert!(lock.acquire("lock:test", 60).await.unwrap().is_none());

        lock.release("lock:test", "wrong-token").await.unwrap();
        assert!(lock.acquire("lock:test", 60).await.unwrap().is_none());

        lock.release("lock:test", &token1).await.unwrap();
        let token2 = lock
            .acquire("lock:test", 60)
            .await
            .unwrap()
            .expect("re-acquire");
        assert_ne!(token1, token2);
    }

    /// Captures formatted tracing output into a byte buffer for log assertions.
    #[derive(Clone)]
    struct TestWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestWriter {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// A failed scheduled job must log the underlying cause server-side
    /// (e.g. the sqlx message) while the stored run record — what the
    /// admin UI shows — keeps only the sanitized display string.
    /// Regression test for the 2026-12-09 chat-cleanup failures, where
    /// every run recorded just "数据库服务异常" and the real cause
    /// (a missing `claimed_at` column) was invisible.
    #[tokio::test(flavor = "current_thread")]
    async fn record_outcome_logs_db_cause_but_stores_sanitized_error() {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(TestWriter(Arc::clone(&buf)))
            .with_max_level(tracing::Level::ERROR)
            .finish();
        // `set_default` is thread-local; the current-thread runtime
        // keeps this future on the same thread for the whole await.
        let _guard = tracing::subscriber::set_default(subscriber);

        let (tasks, _lock, maint_store, ..) = build_harness();
        let result: AppResult<Option<()>> = Err(AppError::Database(sqlx::Error::RowNotFound));
        tasks
            .record_outcome(
                "schedule:test",
                "test:job",
                std::time::Instant::now(),
                &result,
            )
            .await;

        // The stored run record (what the admin UI shows) stays sanitized.
        let runs = maint_store.job_runs.lock().unwrap();
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].success);
        assert_eq!(runs[0].error.as_deref(), Some("数据库服务异常"));
        drop(runs);

        // The server log line carries the underlying sqlx cause.
        let logs = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logs.contains("Scheduled task failed") && logs.contains("test:job"),
            "expected a failure log line for test:job, got: {logs}"
        );
        assert!(
            logs.contains("no rows returned by a query that expected to return at least one row"),
            "expected the underlying sqlx cause in the log, got: {logs}"
        );
    }

    /// Drives one failed `record_outcome` (missing-column style DB
    /// error) and returns the captured log text. The stored run record
    /// stays sanitized regardless of the backtrace env.
    async fn drive_failed_record_outcome() -> String {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(TestWriter(Arc::clone(&buf)))
            .with_max_level(tracing::Level::ERROR)
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let (tasks, _lock, maint_store, ..) = build_harness();
        let result: AppResult<Option<()>> = Err(AppError::Database(sqlx::Error::RowNotFound));
        tasks
            .record_outcome(
                "schedule:test",
                "test:job",
                std::time::Instant::now(),
                &result,
            )
            .await;

        let runs = maint_store.job_runs.lock().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].error.as_deref(), Some("数据库服务异常"));
        drop(runs);

        String::from_utf8(buf.lock().unwrap().clone()).unwrap()
    }

    /// Whether the operator enabled backtraces for this test process
    /// (`RUST_BACKTRACE=1` / `RUST_LIB_BACKTRACE=1`). The test adapts
    /// to the environment it runs in: run the suite once normally and
    /// once with `RUST_BACKTRACE=1` to cover both branches. Env vars
    /// are NOT mutated here — this crate forbids `unsafe`, and Rust
    /// 2024 marks `set_var`/`remove_var` unsafe.
    fn backtrace_env_enabled() -> bool {
        let on = |key: &str| std::env::var_os(key).is_some_and(|v| v == "1" || v == "full");
        on("RUST_BACKTRACE") || on("RUST_LIB_BACKTRACE")
    }

    /// The failure log follows the backtrace env: with `RUST_BACKTRACE=1`
    /// it gains a second line with the captured backtrace — the Rust
    /// equivalent of the original's `getTraceAsString()` — while the
    /// stored record stays sanitized; by default there is no backtrace
    /// line (no extra journal noise, no capture cost).
    #[tokio::test(flavor = "current_thread")]
    async fn record_outcome_backtrace_follows_env() {
        let enabled = backtrace_env_enabled();
        let logs = drive_failed_record_outcome().await;
        assert!(
            logs.contains("Scheduled task failed"),
            "expected a failure log line, got: {logs}"
        );
        assert!(
            logs.contains("no rows returned by a query that expected to return at least one row"),
            "expected the underlying sqlx cause in the log, got: {logs}"
        );
        if enabled {
            assert!(
                logs.contains("Scheduled task failed (backtrace)"),
                "expected a backtrace line with backtraces enabled, got: {logs}"
            );
        } else {
            assert!(
                !logs.contains("backtrace"),
                "expected no backtrace line without RUST_BACKTRACE, got: {logs}"
            );
        }
    }

    #[tokio::test]
    async fn telegram_suite_jobs_noop_when_suite_not_installed() {
        // The harness TelegramStore has no suite tables, so
        // `suite_service()` is None and every suite job must return
        // Ok(Some(0)) (R6 P1-27 checked no-op) without touching the database or the Bot API.
        let (tasks, _lock, _maint, _mail_tx, _tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness();
        let now = Utc::now();
        assert!(
            tasks
                .run_telegram_suite_reminders(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_alerts(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_broadcast(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_delivery(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_ranks(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_reports(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
        assert!(
            tasks
                .run_telegram_suite_chat_cleanup(now)
                .await
                .unwrap()
                .is_some_and(|n| n == 0)
        );
    }

    #[tokio::test]
    async fn ticket_image_cleanup_runs_and_skips_when_disabled() {
        // Enabled (retention unset -> default 180): the store runs and
        // its deleted-file count passes through.
        let (tasks, _lock, maint, _mail_tx, _tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness();
        assert_eq!(tasks.run_cleanup_ticket_images().await.unwrap(), Some(7));
        assert_eq!(*maint.ticket_image_cleanup_calls.lock().unwrap(), 1);

        // Disabled (retention 0): checked no-op Ok(Some(0)) (R6 P1-27) and the store
        // is never called.
        let (tasks, _lock, maint, _mail_tx, _tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                extra_settings: vec![("ticket_image_retention_days".to_string(), "0".to_string())],
                ..Default::default()
            });
        assert_eq!(tasks.run_cleanup_ticket_images().await.unwrap(), Some(0));
        assert_eq!(*maint.ticket_image_cleanup_calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn check_server_skips_legacy_node_alert_when_suite_alerts_on() {
        // Suite installed + alerts on: the suite's hourly summary owns
        // node-offline alerts, so the legacy per-node message must not
        // be sent.
        let (tasks, _lock, maint_store, _mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                alerts: Some(true),
                ..Default::default()
            });
        let now = Utc::now();
        maint_store
            .offline_servers
            .lock()
            .unwrap()
            .push(OfflineServerInfo {
                id: 202,
                server_type: "trojan".into(),
                name: "JP-Offline".into(),
                host: "jp1.example.com".into(),
            });

        assert_eq!(tasks.run_check_server(now).await.unwrap(), Some(0));
        assert!(
            tg_tx.messages.lock().unwrap().is_empty(),
            "suite alerts on: legacy per-node offline message must not be sent"
        );
    }

    #[tokio::test]
    async fn check_server_still_sends_legacy_node_alert_when_suite_alerts_off() {
        // Suite installed but alerts off: the suite sends nothing, so
        // the legacy per-node message must still go out.
        let (tasks, _lock, maint_store, _mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                alerts: Some(false),
                ..Default::default()
            });
        let now = Utc::now();
        maint_store
            .offline_servers
            .lock()
            .unwrap()
            .push(OfflineServerInfo {
                id: 202,
                server_type: "trojan".into(),
                name: "JP-Offline".into(),
                host: "jp1.example.com".into(),
            });

        assert_eq!(tasks.run_check_server(now).await.unwrap(), Some(1));
        assert_eq!(
            tg_tx.messages.lock().unwrap().len(),
            1,
            "suite alerts off: legacy per-node offline message must still be sent"
        );
    }

    #[tokio::test]
    async fn check_server_skips_loopback_nodes_when_suite_alerts_off() {
        // AL-L1 / AN-L2: a loopback host can never be a real node — it
        // is an announcement/fake node holding a stale runtime row.
        // The legacy per-node alert must skip it, just like the two
        // Suite alert paths do, while still alerting a real node.
        let (tasks, _lock, maint_store, _mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                alerts: Some(false),
                ..Default::default()
            });
        let now = Utc::now();
        maint_store.offline_servers.lock().unwrap().extend([
            OfflineServerInfo {
                id: 301,
                server_type: "vmess".into(),
                name: "公告节点".into(),
                host: "127.0.0.1".into(),
            },
            OfflineServerInfo {
                id: 302,
                server_type: "trojan".into(),
                name: "JP-Offline".into(),
                host: "jp1.example.com".into(),
            },
        ]);

        assert_eq!(tasks.run_check_server(now).await.unwrap(), Some(1));
        assert_eq!(
            tg_tx.messages.lock().unwrap().len(),
            1,
            "only the real offline node must be alerted, not the loopback one"
        );
    }

    /// Seeds one expiring user (Telegram-bound) and one high-traffic
    /// user (Telegram-bound) for the `run_send_remind` either-or
    /// tests below.
    fn seed_remind_users(maint_store: &MockMaintenanceStore, now: DateTime<Utc>) {
        maint_store.expiring_users.lock().unwrap().push(RemindUser {
            id: 10,
            email: "exp@example.com".into(),
            telegram_id: Some(55501),
            u: 100,
            d: 100,
            transfer_enable: 10_000,
            expired_at: Some(now + Duration::hours(12)),
        });
        maint_store.traffic_users.lock().unwrap().push(RemindUser {
            id: 11,
            email: "trf@example.com".into(),
            telegram_id: Some(55502),
            u: 4_500_000_000,
            d: 4_000_000_000,
            transfer_enable: 10_000_000_000,
            expired_at: Some(now + Duration::days(15)),
        });
    }

    #[tokio::test]
    async fn send_remind_direct_mark_failure_is_retryable() {
        let (tasks, _, store, mail, tg, ..) = build_harness();
        let now = Utc::now();
        seed_remind_users(&store, now);
        *store.fail_mark.lock().unwrap() = true;
        assert!(tasks.run_send_remind(now).await.is_err());
        assert!(mail.sent.lock().unwrap().is_empty());
        assert!(tg.messages.lock().unwrap().is_empty());
        *store.fail_mark.lock().unwrap() = false;
        let summary = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(
            (summary.expire_emails_sent, summary.traffic_emails_sent),
            (1, 1)
        );
    }

    #[tokio::test]
    async fn send_remind_direct_smtp_error_releases_marks_unless_other_channel_sent() {
        for telegram in [false, true] {
            let (tasks, _, store, mail, tg, ..) = build_harness();
            let now = Utc::now();
            seed_remind_users(&store, now);
            if !telegram {
                store.expiring_users.lock().unwrap()[0].telegram_id = None;
                store.traffic_users.lock().unwrap()[0].telegram_id = Some(0);
            }
            *mail.reject.lock().unwrap() = true;
            assert!(tasks.run_send_remind(now).await.is_err());
            assert_eq!(store.reminded_set.lock().unwrap().contains(&11), telegram);
            assert_eq!(
                store.reminded_expire_set.lock().unwrap().contains(&10),
                telegram
            );
            *mail.reject.lock().unwrap() = false;
            tasks.run_send_remind(now).await.unwrap();
            assert_eq!(
                tg.messages.lock().unwrap().len(),
                if telegram { 2 } else { 0 }
            );
            assert_eq!(
                mail.sent.lock().unwrap().len(),
                if telegram { 0 } else { 2 }
            );
        }
    }

    #[tokio::test]
    async fn send_remind_direct_clear_errors_are_counted() {
        let (tasks, _, store, mail, ..) = build_harness();
        let now = Utc::now();
        seed_remind_users(&store, now);
        store.expiring_users.lock().unwrap()[0].telegram_id = None;
        store.traffic_users.lock().unwrap()[0].telegram_id = None;
        *mail.reject.lock().unwrap() = true;
        *store.fail_clear.lock().unwrap() = true;
        let error = tasks.run_send_remind(now).await.unwrap_err();
        assert!(error.log_detail().contains("4 enqueue/send failures"));
    }

    #[tokio::test]
    async fn send_remind_queue_keeps_beijing_day_templates_and_channels() {
        let (tasks, _, store, mail, tg, _, _, metrics, deps) = build_harness();
        let now = "2026-12-31T15:59:00Z".parse::<DateTime<Utc>>().unwrap();
        seed_remind_users(&store, now);
        let (dispatcher, pool) = JobDispatcher::spawn(deps, metrics, 16, 1, 1);
        tasks.set_dispatcher(dispatcher);
        for (minutes, count) in [(0, 1), (1, 1), (481, 0)] {
            let s = tasks
                .run_send_remind(now + Duration::minutes(minutes))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                [
                    s.expire_emails_sent,
                    s.expire_telegram_sent,
                    s.traffic_emails_sent,
                    s.traffic_telegram_sent
                ],
                [count; 4]
            );
        }
        pool.join_all().await;
        let sent = mail.sent.lock().unwrap();
        assert_eq!(sent.len(), 4);
        assert_eq!(
            sent[0],
            ("exp@example.com".into(), "XBoardTest - 服务即将到期".into())
        );
        assert_eq!(
            sent[1],
            ("trf@example.com".into(), "XBoardTest - 流量使用提醒".into())
        );
        assert_eq!(sent[..2], sent[2..]);
        let messages = tg.messages.lock().unwrap();
        assert_eq!(messages.len(), 4);
        assert!(messages[0].1.contains("24 小时内到期"));
        assert!(messages[1].1.contains("超过 80%"));
        assert_eq!(messages[..2], messages[2..]);
    }

    #[tokio::test]
    async fn send_remind_legacy_sends_all_when_suite_reminders_off() {
        // Suite installed, reminders + reminder mail both off: the
        // suite sends nothing, so the legacy mail + TG reminders must
        // all still go out.
        let (tasks, _lock, maint_store, mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                reminder_enabled: Some(false),
                reminder_email: Some(false),
                ..Default::default()
            });
        let now = Utc::now();
        seed_remind_users(&maint_store, now);

        let s = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(s.expire_emails_sent, 1);
        assert_eq!(s.expire_telegram_sent, 1);
        assert_eq!(s.traffic_emails_sent, 1);
        assert_eq!(s.traffic_telegram_sent, 1);
        assert_eq!(mail_tx.sent.lock().unwrap().len(), 2);
        assert_eq!(tg_tx.messages.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn send_remind_skips_legacy_tg_when_suite_reminders_on() {
        // Suite reminders on, reminder mail off: the suite owns the TG
        // channel (legacy TG skipped) while legacy mail still sends.
        let (tasks, _lock, maint_store, mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                reminder_enabled: Some(true),
                reminder_email: Some(false),
                ..Default::default()
            });
        let now = Utc::now();
        seed_remind_users(&maint_store, now);

        let s = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(s.expire_emails_sent, 1);
        assert_eq!(s.expire_telegram_sent, 0);
        assert_eq!(s.traffic_emails_sent, 1);
        assert_eq!(s.traffic_telegram_sent, 0);
        assert_eq!(mail_tx.sent.lock().unwrap().len(), 2);
        assert!(tg_tx.messages.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn send_remind_legacy_mail_kept_when_only_suite_mail_on() {
        // Suite reminder mail on but reminders off: the suite sends no
        // mail at all (its mail only fires while its reminders are on),
        // so the legacy mail must keep running — otherwise nobody
        // would remind by mail. Legacy TG also still sends.
        let (tasks, _lock, maint_store, mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                reminder_enabled: Some(false),
                reminder_email: Some(true),
                ..Default::default()
            });
        let now = Utc::now();
        seed_remind_users(&maint_store, now);

        let s = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(s.expire_emails_sent, 1);
        assert_eq!(s.expire_telegram_sent, 1);
        assert_eq!(s.traffic_emails_sent, 1);
        assert_eq!(s.traffic_telegram_sent, 1);
        assert_eq!(mail_tx.sent.lock().unwrap().len(), 2);
        assert_eq!(tg_tx.messages.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn send_remind_skips_all_legacy_when_suite_reminders_and_mail_on() {
        // Suite reminders + reminder mail both on: the suite owns both
        // channels, so the legacy job must send nothing on either.
        let (tasks, _lock, maint_store, mail_tx, tg_tx, _stat, _nodes, _metrics, _deps) =
            build_harness_inner(SuiteHarness {
                reminder_enabled: Some(true),
                reminder_email: Some(true),
                ..Default::default()
            });
        let now = Utc::now();
        seed_remind_users(&maint_store, now);

        let s = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(s.expire_emails_sent, 0);
        assert_eq!(s.expire_telegram_sent, 0);
        assert_eq!(s.traffic_emails_sent, 0);
        assert_eq!(s.traffic_telegram_sent, 0);
        assert!(mail_tx.sent.lock().unwrap().is_empty());
        assert!(tg_tx.messages.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn scheduled_tasks_execute_all_10_jobs_with_ws_reminders_and_dedup() {
        let (tasks, lock, maint_store, mail_tx, tg_tx, stat_store, node_registry, metrics, _deps) =
            build_harness();
        let now = Utc::now();

        let (ws_tx, mut ws_rx) = mpsc::channel(32);
        node_registry.register_node(101, 1, ws_tx);

        let exceeded_uuid = Uuid::new_v4();
        maint_store.pending_exceeded.lock().unwrap().push(42);
        maint_store
            .exceeded_users
            .lock()
            .unwrap()
            .push(TrafficExceededUser {
                id: 42,
                uuid: exceeded_uuid,
                group_id: Some(7),
            });
        maint_store
            .group_servers
            .lock()
            .unwrap()
            .insert(7, vec![101]);

        maint_store.expiring_users.lock().unwrap().push(RemindUser {
            id: 10,
            email: "exp@example.com".into(),
            telegram_id: Some(55501),
            u: 100,
            d: 100,
            transfer_enable: 10_000,
            expired_at: Some(now + Duration::hours(12)),
        });
        maint_store.traffic_users.lock().unwrap().push(RemindUser {
            id: 11,
            email: "trf@example.com".into(),
            telegram_id: Some(55502),
            u: 4_500_000_000,
            d: 4_000_000_000,
            transfer_enable: 10_000_000_000,
            expired_at: Some(now + Duration::days(15)),
        });

        maint_store.offline_servers.lock().unwrap().extend([
            OfflineServerInfo {
                id: 101,
                server_type: "vless".into(),
                name: "HK-Online".into(),
                host: "hk1.example.com".into(),
            },
            OfflineServerInfo {
                id: 202,
                server_type: "trojan".into(),
                name: "JP-Offline".into(),
                host: "jp1.example.com".into(),
            },
        ]);

        assert!(tasks.run_check_order(now).await.unwrap().is_some());
        let comm_report = tasks.run_check_commission(now).await.unwrap().unwrap();
        assert_eq!(comm_report.auto_checked_orders, 1);
        assert_eq!(tasks.run_check_ticket(now).await.unwrap(), Some(2));
        assert_eq!(tasks.run_check_traffic_exceeded().await.unwrap(), Some(1));
        assert!(tasks.run_reset_traffic(now).await.unwrap().is_some());
        assert_eq!(tasks.run_cleanup_online_status(now).await.unwrap(), Some(3));
        assert_eq!(tasks.run_daily_statistics(now).await.unwrap(), Some(true));
        assert_eq!(stat_store.daily_upserts.lock().unwrap().len(), 1);

        let remind_first = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(remind_first.expire_emails_sent, 1);
        assert_eq!(remind_first.expire_telegram_sent, 1);
        assert_eq!(remind_first.traffic_emails_sent, 1);
        assert_eq!(remind_first.traffic_telegram_sent, 1);

        let remind_second = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(remind_second.expire_emails_sent, 0);
        assert_eq!(remind_second.expire_telegram_sent, 0);
        assert_eq!(remind_second.traffic_emails_sent, 0);
        assert_eq!(remind_second.traffic_telegram_sent, 0);

        let cleanup = tasks.run_reset_log(now).await.unwrap().unwrap();
        assert_eq!(cleanup.stat_user_deleted, 10);
        assert_eq!(cleanup.expired_gift_cards_marked, 3);

        assert_eq!(tasks.run_check_server(now).await.unwrap(), Some(1));

        let frame_raw = ws_rx.try_recv().expect("expected WS delta frame");
        let frame: Value = serde_json::from_str(&frame_raw).unwrap();
        assert_eq!(frame["event"], "sync.user.delta");
        assert_eq!(frame["data"]["action"], "remove");
        assert_eq!(frame["data"]["users"][0]["id"], 42);
        assert_eq!(frame["data"]["users"][0]["uuid"], exceeded_uuid.to_string());

        assert_eq!(mail_tx.sent.lock().unwrap().len(), 2);
        assert!(
            tg_tx
                .messages
                .lock()
                .unwrap()
                .iter()
                .any(|(chat, txt)| *chat == 999001 && txt.contains("JP-Offline"))
        );

        let held = lock
            .acquire("lock:job:check_ticket", 60)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tasks.run_check_ticket(now).await.unwrap(), None);
        lock.release("lock:job:check_ticket", &held).await.unwrap();

        tasks.touch_heartbeat(now).await;
        metrics.mark_scheduler_started();
        let status = metrics.system_status().await;
        assert!(status.schedule);
        assert!(status.schedule_last_runtime.is_some());
        assert_eq!(
            metrics.failed_jobs(&FailedJobsQuery::default()).await.total,
            0
        );
    }

    #[tokio::test]
    async fn async_job_dispatcher_and_cron_scheduler_lifecycle() {
        let (tasks, _lock, _maint, _mail_tx, tg_tx, _stat, node_registry, metrics, deps) =
            build_harness();

        let (ws_tx, mut ws_rx) = mpsc::channel(32);
        node_registry.register_node(500, 1, ws_tx);

        let (dispatcher, pool) = JobDispatcher::spawn(deps, Arc::clone(&metrics), 32, 2, 2);
        dispatcher
            .dispatch(AsyncJob::SendTelegram {
                chat_id: 777,
                text: "async hello".into(),
                parse_mode: None,
            })
            .await
            .unwrap();
        dispatcher
            .dispatch(AsyncJob::NodeUserSync {
                node_ids: vec![500],
                action: "add".into(),
                users: vec![json!({ "id": 9 })],
            })
            .await
            .unwrap();

        drop(dispatcher);
        pool.join_all().await;

        assert!(
            tg_tx
                .messages
                .lock()
                .unwrap()
                .iter()
                .any(|(c, t)| *c == 777 && t == "async hello")
        );
        let ws_msg = ws_rx.try_recv().expect("expected sync.user.delta");
        assert!(ws_msg.contains("sync.user.delta"));

        let qstats = metrics.queue_stats().await;
        assert!(qstats.status);
        assert!(qstats.recent_jobs >= 2);

        let mut sched = build_cron_scheduler(tasks).await.unwrap();
        sched.start().await.unwrap();
        sched.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn async_job_redis_serialization_and_graceful_drain() {
        // 1. All AsyncJob variants must survive lossless JSON serialization for Redis queue durability
        let samples = vec![
            AsyncJob::OrderHandle {
                trade_no: "2026120100001".into(),
            },
            AsyncJob::SendEmail(xboard_core::services::mail::SendMailRequest {
                email: "user@example.com".into(),
                subject: "Welcome".into(),
                template_name: "notify".into(),
                template_vars: HashMap::from([("name".into(), "XBoard".into())]),
            }),
            AsyncJob::SendTelegram {
                chat_id: 123456,
                text: "hello".into(),
                parse_mode: Some("HTML".into()),
            },
            AsyncJob::SendTelegramAdmin {
                text: "paid".into(),
                include_staff: true,
            },
            AsyncJob::NodeUserSync {
                node_ids: vec![1, 2],
                action: "add".into(),
                users: vec![json!({"id": 7})],
            },
            AsyncJob::TrafficFetch {
                server_id: 5,
                traffic: HashMap::from([("101".into(), json!([1024, 2048]))]),
                batch_id: Some("test-batch-1".into()),
            },
            AsyncJob::StatDaily {
                target_date: Utc::now(),
            },
        ];
        for job in &samples {
            let serialized = serde_json::to_string(job).expect("AsyncJob must serialize");
            let decoded: AsyncJob =
                serde_json::from_str(&serialized).expect("AsyncJob must deserialize");
            assert_eq!(decoded.queue_name(), job.queue_name());
            assert_eq!(decoded.job_name(), job.job_name());
        }

        // 2. JobWorkerPool::drain completes cleanly even while a JobDispatcher clone is still alive
        let (_tasks, _lock, _maint, _mail_tx, tg_tx, _stat, _registry, metrics, deps) =
            build_harness();
        let (dispatcher, pool) = JobDispatcher::spawn(deps, Arc::clone(&metrics), 32, 2, 1);
        dispatcher
            .dispatch(AsyncJob::SendTelegram {
                chat_id: 888,
                text: "drain-me".into(),
                parse_mode: None,
            })
            .await
            .unwrap();

        // Keep `dispatcher` alive during `drain()` (mirrors AppState holding dispatcher at shutdown)
        let started = std::time::Instant::now();
        pool.drain(std::time::Duration::from_secs(3)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "drain() must exit immediately after draining instead of hitting timeout"
        );
        drop(dispatcher);

        assert!(
            tg_tx
                .messages
                .lock()
                .unwrap()
                .iter()
                .any(|(c, t)| *c == 888 && t == "drain-me")
        );
    }

    #[tokio::test]
    async fn reminder_cursor_pagination_and_traffic_exceeded_claim_ack_work() {
        let (tasks, _lock, maint, mail_tx, _tg_tx, _stat, registry, _metrics, _deps) =
            build_harness();
        let now = Utc::now();

        // 1. Seed 650 traffic-remind users (> PAGE_SIZE=500) and verify ALL 650 receive reminders
        //    without starving IDs above the page boundary.
        {
            let mut traffic_users = maint.traffic_users.lock().unwrap();
            traffic_users.clear();
            for id in 1..=650_i64 {
                traffic_users.push(RemindUser {
                    id,
                    email: format!("u{id}@example.com"),
                    telegram_id: None,
                    u: 850,
                    d: 0,
                    transfer_enable: 1000,
                    expired_at: None,
                });
            }
            maint.expiring_users.lock().unwrap().clear();
        }
        let summary = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(
            summary.traffic_emails_sent, 650,
            "cursor pagination must reach users past single-page boundary"
        );
        assert_eq!(mail_tx.sent.lock().unwrap().len(), 650);

        // 2. Traffic-exceeded claim-then-ack delivers WS remove delta cleanly.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        registry.register_node(77, 1, tx);
        maint.group_servers.lock().unwrap().insert(5, vec![77]);
        let target_uuid = Uuid::new_v4();
        maint
            .exceeded_users
            .lock()
            .unwrap()
            .push(TrafficExceededUser {
                id: 909,
                uuid: target_uuid,
                group_id: Some(5),
            });
        maint.pending_exceeded.lock().unwrap().push(909);

        let removed = tasks.run_check_traffic_exceeded().await.unwrap().unwrap();
        assert_eq!(removed, 1);
        let frame: Value = serde_json::from_str(&rx.try_recv().expect("ws delta")).unwrap();
        assert_eq!(frame["event"], "sync.user.delta");
        assert_eq!(frame["data"]["action"], "remove");
        assert_eq!(frame["data"]["node_id"], 77);
        assert_eq!(frame["data"]["users"][0]["id"], 909);
    }

    #[test]
    fn pg_job_idle_backoff_and_retry_curves_are_bounded() {
        use crate::queue::{
            PG_POLL_INITIAL_MS, PG_POLL_MAX_MS, compute_pg_retry_backoff_secs,
            next_idle_poll_backoff_ms,
        };

        let mut poll = PG_POLL_INITIAL_MS;
        let mut seq = vec![poll];
        for _ in 0..5 {
            poll = next_idle_poll_backoff_ms(poll);
            seq.push(poll);
        }
        assert_eq!(
            seq,
            vec![500, 1000, 2000, 4000, PG_POLL_MAX_MS, PG_POLL_MAX_MS]
        );

        assert_eq!(compute_pg_retry_backoff_secs(1), 2.0);
        assert_eq!(compute_pg_retry_backoff_secs(2), 8.0);
        assert_eq!(compute_pg_retry_backoff_secs(3), 32.0);
        assert_eq!(compute_pg_retry_backoff_secs(4), 128.0);
        assert_eq!(compute_pg_retry_backoff_secs(5), 300.0);
    }

    #[tokio::test]
    async fn run_check_traffic_exceeded_drains_multiple_500_user_batches_in_one_tick() {
        let (tasks, _lock, maint, _mail_tx, _tg_tx, _stat, registry, _metrics, _deps) =
            build_harness();

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        registry.register_node(88, 1, tx);
        maint.group_servers.lock().unwrap().insert(9, vec![88]);

        {
            let mut pending = maint.pending_exceeded.lock().unwrap();
            let mut exceeded = maint.exceeded_users.lock().unwrap();
            pending.clear();
            exceeded.clear();
            // Seed 1,250 pending users (3 batches: 500 + 500 + 250) with 3 exceeded across batches.
            for id in 1..=1_250_i64 {
                pending.push(id);
                if matches!(id, 10 | 600 | 1_249) {
                    exceeded.push(TrafficExceededUser {
                        id,
                        uuid: Uuid::new_v4(),
                        group_id: Some(9),
                    });
                }
            }
        }

        let removed = tasks.run_check_traffic_exceeded().await.unwrap().unwrap();
        assert_eq!(
            removed, 3,
            "all 3 exceeded users spanning 3 consecutive 500-user batches must be drained in one tick"
        );
        assert!(
            maint.pending_exceeded.lock().unwrap().is_empty(),
            "pending queue must be fully emptied"
        );
        assert_eq!(*maint.claimed_batches.lock().unwrap(), [500, 500, 250]);
        assert_eq!(*maint.acked_batches.lock().unwrap(), [500, 500, 250]);
        let mut acked = maint.acked_exceeded.lock().unwrap().clone();
        acked.sort_unstable();
        assert_eq!(acked, (1..=1_250).collect::<Vec<_>>());

        let mut received_ids = Vec::new();
        while let Ok(raw) = rx.try_recv() {
            let frame: Value = serde_json::from_str(&raw).unwrap();
            assert_eq!(frame["event"], "sync.user.delta");
            assert_eq!(frame["data"]["node_id"], 88);
            assert_eq!(frame["data"]["action"], "remove");
            assert_eq!(frame["data"]["users"].as_array().unwrap().len(), 1);
            for u in frame["data"]["users"].as_array().unwrap() {
                received_ids.push(u["id"].as_i64().unwrap());
            }
        }
        assert_eq!(received_ids, vec![10, 600, 1_249]);
    }

    #[tokio::test]
    async fn aj_l2_traffic_exceeded_only_acks_after_a_real_send() {
        // AJ-L2: acking after a total send failure silently drops the
        // users' traffic-exceeded state, so the next run never retries
        // them. The lease rows must survive until a node actually gets
        // the remove delta (or there is no node to notify at all).
        let (tasks, _lock, maint, _mail_tx, _tg_tx, _stat, registry, _metrics, _deps) =
            build_harness();

        // Group 5 has a node that never connected: every send fails.
        maint.group_servers.lock().unwrap().insert(5, vec![77]);
        maint
            .exceeded_users
            .lock()
            .unwrap()
            .push(TrafficExceededUser {
                id: 909,
                uuid: Uuid::new_v4(),
                group_id: Some(5),
            });
        maint.pending_exceeded.lock().unwrap().push(909);

        let removed = tasks.run_check_traffic_exceeded().await.unwrap().unwrap();
        assert_eq!(
            removed, 0,
            "nothing was delivered, nothing counts as removed"
        );
        assert!(
            maint.acked_exceeded.lock().unwrap().is_empty(),
            "no ack when no node received the notice — the lease must survive for retry"
        );

        // A partial send must not acknowledge the group either.
        maint.group_servers.lock().unwrap().insert(5, vec![77, 78]);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        registry.register_node(77, 1, tx);
        maint.pending_exceeded.lock().unwrap().push(909);
        assert_eq!(tasks.run_check_traffic_exceeded().await.unwrap(), Some(0));
        assert!(maint.acked_exceeded.lock().unwrap().is_empty());
        let first: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(first["data"]["users"][0]["id"], 909);

        // Once both nodes connect, the same user is delivered AND acked.
        let (tx, mut second) = tokio::sync::mpsc::channel(8);
        registry.register_node(78, 2, tx);
        maint.pending_exceeded.lock().unwrap().push(909);
        let removed = tasks.run_check_traffic_exceeded().await.unwrap().unwrap();
        assert_eq!(removed, 1);
        assert_eq!(*maint.acked_exceeded.lock().unwrap(), vec![909]);
        for (node, channel) in [(77, &mut rx), (78, &mut second)] {
            let frame: Value = serde_json::from_str(&channel.try_recv().unwrap()).unwrap();
            assert_eq!(frame["data"]["node_id"], node);
            assert_eq!(frame["data"]["action"], "remove");
            assert_eq!(frame["data"]["users"], first["data"]["users"]);
        }

        // Group 6 has no servers at all: nothing to notify, so the user
        // is acked (nothing would ever deliver it later).
        maint.acked_exceeded.lock().unwrap().clear();
        maint
            .exceeded_users
            .lock()
            .unwrap()
            .push(TrafficExceededUser {
                id: 910,
                uuid: Uuid::new_v4(),
                group_id: Some(6),
            });
        maint.pending_exceeded.lock().unwrap().push(910);
        let removed = tasks.run_check_traffic_exceeded().await.unwrap().unwrap();
        assert_eq!(removed, 0);
        assert_eq!(*maint.acked_exceeded.lock().unwrap(), vec![910]);
    }

    #[tokio::test]
    async fn send_email_job_propagates_smtp_failure_for_retry_and_dead_letter() {
        struct FailingMailTransport;
        impl MailTransport for FailingMailTransport {
            fn send_html<'a>(
                &'a self,
                _to_email: &'a str,
                _subject: &'a str,
                _html_body: &'a str,
            ) -> BoxFuture<'a, Result<(), String>> {
                Box::pin(async { Err("451 temporary SMTP failure".to_string()) })
            }
        }

        let (_tasks, _lock, _maint, _mail_tx, _tg_tx, _stat, _registry, metrics, mut deps) =
            build_harness();
        deps.mail = MailService::new(Arc::new(MockMailStore), Arc::new(FailingMailTransport));

        let mail_job = AsyncJob::SendEmail(xboard_core::services::mail::SendMailRequest {
            email: "fail@example.com".into(),
            subject: "Retry Check".into(),
            template_name: "notify".into(),
            template_vars: HashMap::from([("content".into(), "hello".into())]),
        });

        let err = deps
            .execute(&mail_job)
            .await
            .expect_err("SMTP delivery errors MUST bubble up as Err so async queue retries");
        assert!(format!("{err:?}").contains("451 temporary SMTP failure"));

        // Running through JobDispatcher must record a failed job after retries exhaust
        let (dispatcher, pool) = JobDispatcher::spawn(deps, Arc::clone(&metrics), 8, 1, 1);
        dispatcher.dispatch(mail_job).await.unwrap();
        drop(dispatcher);
        pool.join_all().await;

        assert_eq!(
            metrics.failed_jobs(&FailedJobsQuery::default()).await.total,
            1,
            "exhausted SendEmail job must be recorded as failed"
        );
    }

    #[tokio::test]
    async fn run_once_per_slot_skips_sibling_replicas_on_ok_and_releases_on_err() {
        use crate::lock::run_once_per_slot;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lock: Arc<dyn DistributedLock> = Arc::new(InMemoryDistributedLock::default());
        let runs = Arc::new(AtomicUsize::new(0));

        // 1. Replica A runs slot -> succeeds and retains lease for remainder of slot
        let r1 = {
            let runs = Arc::clone(&runs);
            run_once_per_slot(&lock, "slot:job:test:100", 55, move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, AppError>(42)
            })
            .await
            .unwrap()
        };
        assert_eq!(r1, Some(42));

        // 2. Replica B fires in the exact same slot -> skips cleanly without running work
        let r2 = {
            let runs = Arc::clone(&runs);
            run_once_per_slot(&lock, "slot:job:test:100", 55, move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok::<u32, AppError>(43)
            })
            .await
            .unwrap()
        };
        assert_eq!(r2, None);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // 3. On Err, the slot lease is released immediately so a sibling replica can recover
        let err_res = run_once_per_slot(&lock, "slot:job:test:101", 55, || async {
            Err::<u32, AppError>(AppError::Internal(anyhow::anyhow!("transient failure")))
        })
        .await;
        assert!(err_res.is_err());

        let recovered = run_once_per_slot(&lock, "slot:job:test:101", 55, || async {
            Ok::<u32, AppError>(99)
        })
        .await
        .unwrap();
        assert_eq!(recovered, Some(99));

        // 4. Verify scheduler slot lock TTLs strictly cover their entire slot windows so a delayed
        //    sibling replica firing near the end of a slot cannot re-acquire the expired lock.
        const {
            assert!(
                crate::MINUTE_SLOT_LOCK_TTL_SECS > 60,
                "minute slot lock TTL must exceed the 60s minute window"
            );
            assert!(
                crate::FIVE_MINUTE_SLOT_LOCK_TTL_SECS > 300,
                "5-minute slot lock TTL must exceed the 300s 5-minute window"
            );
            assert!(
                crate::DAILY_SLOT_LOCK_TTL_SECS >= 86_400,
                "daily slot lock TTL must cover the full 24h day window"
            );
        }
    }

    #[tokio::test]
    async fn scheduled_reminders_enqueue_with_business_dedup_and_retry_transient_smtp_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use xboard_core::services::mail::{MailService, MailTransport};

        struct FlakyMailTransport {
            attempts_per_recipient: Mutex<HashMap<String, usize>>,
            delivered: Mutex<Vec<String>>,
            total_attempts: AtomicUsize,
        }

        impl MailTransport for FlakyMailTransport {
            fn send_html<'a>(
                &'a self,
                to_email: &'a str,
                _subject: &'a str,
                _html_body: &'a str,
            ) -> BoxFuture<'a, Result<(), String>> {
                self.total_attempts.fetch_add(1, Ordering::SeqCst);
                let mut counts = self.attempts_per_recipient.lock().unwrap();
                let n = counts.entry(to_email.to_string()).or_insert(0);
                *n += 1;
                let attempt = *n;
                if attempt == 1 {
                    return Box::pin(async { Err("451 transient SMTP failure".to_string()) });
                }
                self.delivered.lock().unwrap().push(to_email.to_string());
                Box::pin(async { Ok(()) })
            }
        }

        let (tasks, _lock, maint, _mail_tx, _tg_tx, _stat, _registry, metrics, mut deps) =
            build_harness();
        let flaky = Arc::new(FlakyMailTransport {
            attempts_per_recipient: Mutex::new(HashMap::new()),
            delivered: Mutex::new(Vec::new()),
            total_attempts: AtomicUsize::new(0),
        });
        deps.mail = MailService::new(Arc::new(MockMailStore), flaky.clone());

        let now = Utc::now();
        maint.expiring_users.lock().unwrap().push(RemindUser {
            id: 701,
            email: "expiring@example.com".into(),
            telegram_id: None,
            u: 10,
            d: 10,
            transfer_enable: 1000,
            expired_at: Some(now + chrono::Duration::hours(6)),
        });
        maint.traffic_users.lock().unwrap().push(RemindUser {
            id: 702,
            email: "traffic@example.com".into(),
            telegram_id: None,
            u: 900,
            d: 0,
            transfer_enable: 1000,
            expired_at: Some(now + chrono::Duration::days(10)),
        });

        let (dispatcher, pool) = JobDispatcher::spawn(deps, Arc::clone(&metrics), 32, 2, 3);
        tasks.set_dispatcher(dispatcher.clone());

        // First run enqueues both reminders via business dedup keys
        let first = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(first.expire_emails_sent, 1);
        assert_eq!(first.traffic_emails_sent, 1);

        // Second run on the same day is deduplicated by business key without duplicate enqueues
        let second = tasks.run_send_remind(now).await.unwrap().unwrap();
        assert_eq!(second.expire_emails_sent, 0);
        assert_eq!(second.traffic_emails_sent, 0);

        drop(dispatcher);
        // Drop tasks' dispatcher reference by draining pool cleanly
        pool.drain(std::time::Duration::from_secs(5)).await;

        let delivered = flaky.delivered.lock().unwrap().clone();
        assert_eq!(
            delivered.len(),
            2,
            "both reminders must succeed after worker retries transient SMTP 451 failure"
        );
        assert!(delivered.contains(&"expiring@example.com".to_string()));
        assert!(delivered.contains(&"traffic@example.com".to_string()));
        assert_eq!(
            flaky.total_attempts.load(Ordering::SeqCst),
            4,
            "each recipient should fail attempt #1 and succeed on retry attempt #2"
        );
    }
}
