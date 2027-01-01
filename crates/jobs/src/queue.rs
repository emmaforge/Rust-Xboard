use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};
use xboard_core::error::{AppError, AppResult};
use xboard_core::redis_pool::RedisPool;
use xboard_core::services::admin_ops::AdminOpsService;
use xboard_core::services::mail::{MailService, SendMailRequest};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::order::OrderService;
use xboard_core::services::server::ServerNodeService;
use xboard_core::services::statistical::StatisticalService;
use xboard_core::services::telegram::TelegramService;

use crate::metrics::JobMetricsRegistry;
use crate::run_log::{JobRunRecord, insert_job_run};

pub const REDIS_QUEUE_PENDING_KEY: &str = "xboard:{jobs}:pending";
pub const REDIS_QUEUE_PROCESSING_KEY: &str = "xboard:{jobs}:processing";

/// Asynchronous background jobs replacing Laravel Horizon queues (`app/Jobs/*`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AsyncJob {
    OrderHandle {
        trade_no: String,
    },
    SendEmail(SendMailRequest),
    SendTelegram {
        chat_id: i64,
        text: String,
        parse_mode: Option<String>,
    },
    SendTelegramAdmin {
        text: String,
        include_staff: bool,
    },
    NodeUserSync {
        node_ids: Vec<i64>,
        action: String,
        users: Vec<Value>,
    },
    TrafficFetch {
        server_id: i64,
        traffic: HashMap<String, Value>,
        /// M14: mandatory idempotency key. A retried TrafficFetch
        /// without a batch_id would double-count traffic; dispatch
        /// rejects missing/empty/over-long values, and execution
        /// passes it to the transactional dedup in commit_traffic_batch.
        #[serde(default)]
        batch_id: Option<String>,
    },
    StatDaily {
        target_date: DateTime<Utc>,
    },
}

impl AsyncJob {
    pub fn queue_name(&self) -> &'static str {
        match self {
            Self::OrderHandle { .. } => "order_handle",
            Self::SendEmail(_) => "send_email",
            Self::SendTelegram { .. } | Self::SendTelegramAdmin { .. } => "send_telegram",
            Self::NodeUserSync { .. } => "node_sync",
            Self::TrafficFetch { .. } => "traffic_fetch",
            Self::StatDaily { .. } => "stat",
        }
    }

    pub fn job_name(&self) -> &'static str {
        match self {
            Self::OrderHandle { .. } => "OrderHandleJob",
            Self::SendEmail(_) => "SendEmailJob",
            Self::SendTelegram { .. } => "SendTelegramJob",
            Self::SendTelegramAdmin { .. } => "SendTelegramAdminJob",
            Self::NodeUserSync { .. } => "NodeUserSyncJob",
            Self::TrafficFetch { .. } => "TrafficFetchJob",
            Self::StatDaily { .. } => "StatDailyJob",
        }
    }
}

/// Dependencies needed to execute queued `AsyncJob` items.
#[derive(Clone)]
pub struct JobExecutorDeps {
    pub admin_ops: AdminOpsService,
    pub orders: Option<OrderService>,
    pub mail: MailService,
    pub telegram: TelegramService,
    pub node_registry: NodeRegistry,
    pub server_node: Option<ServerNodeService>,
    pub stats: StatisticalService,
}

impl JobExecutorDeps {
    pub async fn execute(&self, job: &AsyncJob) -> AppResult<()> {
        match job {
            AsyncJob::OrderHandle { trade_no } => {
                // M16: Route order state transitions through `OrderService` when available,
                // ensuring identical surplus/event/reset semantics across HTTP and async jobs!
                if let Some(ref orders) = self.orders
                    && let Some(ord) = self.admin_ops.find_order(trade_no).await?
                {
                    if ord.status == xboard_core::models::Order::STATUS_PROCESSING {
                        // B-L-2: the order is already PROCESSING, i.e. its payment
                        // was verified by an earlier gateway callback (or an admin
                        // manual settlement); this only completes the opening.
                        let _ = orders
                            .mark_paid_and_open_unverified(
                                trade_no,
                                ord.callback_no.as_deref().unwrap_or(""),
                                "job_complete_processing_order",
                            )
                            .await?;
                    } else if ord.status == xboard_core::models::Order::STATUS_PENDING {
                        let cutoff = Utc::now()
                            - chrono::Duration::seconds(
                                xboard_core::services::order::DEFAULT_ORDER_TIMEOUT_SECS,
                            );
                        if ord.created_at <= cutoff {
                            let _ = orders.cancel(trade_no).await?;
                        }
                    }
                    return Ok(());
                }
                let _ = self.admin_ops.open(trade_no).await?;
                Ok(())
            }
            AsyncJob::SendEmail(req) => {
                if let Some(err_msg) = self.mail.send_email(req.clone()).await? {
                    return Err(AppError::Internal(anyhow::anyhow!(
                        "Email delivery failed: {err_msg}"
                    )));
                }
                Ok(())
            }
            AsyncJob::SendTelegram {
                chat_id,
                text,
                parse_mode,
            } => {
                self.telegram
                    .send_message(*chat_id, text, parse_mode.as_deref())
                    .await?;
                Ok(())
            }
            AsyncJob::SendTelegramAdmin {
                text,
                include_staff,
            } => {
                let _ = self
                    .telegram
                    .send_message_with_admin(text, *include_staff)
                    .await?;
                Ok(())
            }
            AsyncJob::NodeUserSync {
                node_ids,
                action,
                users,
            } => {
                self.node_registry.bump_users_cache_epoch();
                let mut failed_nodes = Vec::new();
                for &node_id in node_ids {
                    let payload = json!({
                        "action": action,
                        "node_id": node_id,
                        "users": users,
                    });
                    if !self
                        .node_registry
                        .send_or_enqueue_node_event(node_id, "sync.user.delta", payload)
                        .await
                    {
                        failed_nodes.push(node_id);
                    }
                }
                // M16: surface failures so the queue retries with
                // backoff and eventually dead-letters + alerts,
                // instead of silently dropping e.g. over-quota
                // removals. Delta frames are idempotent, so resending
                // to already-delivered nodes on retry is safe.
                if failed_nodes.is_empty() {
                    Ok(())
                } else {
                    Err(AppError::Internal(anyhow::anyhow!(
                        "NodeUserSync delivery failed for nodes {failed_nodes:?}"
                    )))
                }
            }
            AsyncJob::TrafficFetch {
                server_id,
                traffic,
                batch_id,
            } => {
                // M14/M16: no batch_id = cannot dedup a retry; fail
                // loudly (dead-letter) instead of double-counting.
                let Some(batch_id) = batch_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|b| !b.is_empty() && b.chars().count() <= 128)
                else {
                    return Err(AppError::validation(
                        "TrafficFetch job missing mandatory batch_id",
                    ));
                };
                let Some(server_node) = &self.server_node else {
                    return Err(AppError::Internal(anyhow::anyhow!(
                        "TrafficFetch executor has no server_node service"
                    )));
                };
                let Some(node) = server_node.store().find_server_by_id(*server_id).await? else {
                    return Err(AppError::Internal(anyhow::anyhow!(
                        "TrafficFetch node {server_id} not found"
                    )));
                };
                server_node
                    .process_traffic_with_batch_id(&node, traffic, Some(batch_id))
                    .await?;
                Ok(())
            }
            AsyncJob::StatDaily { target_date } => {
                let _ = self
                    .stats
                    .generate_and_upsert_daily_stat(*target_date)
                    .await?;
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
enum DispatcherBackend {
    InMemory {
        tx: mpsc::Sender<AsyncJob>,
        dedup_keys: Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>>,
    },
    Postgres {
        db: PgPool,
        notify: Arc<Notify>,
    },
    // L10: the Redis list backend was removed (never enabled in
    // production; its lease model stole other replicas' processing
    // jobs on startup, LREM-by-value could delete a twin job, and
    // exhausted retries were silently dropped). The PG backend is
    // the only durable queue; see spawn_with_redis.
}

/// Async job dispatcher: PostgreSQL durable queue (production) or
/// bounded in-memory Tokio channels (unit tests), with retry & metrics.
#[derive(Clone)]
pub struct JobDispatcher {
    backend: DispatcherBackend,
    metrics: Arc<JobMetricsRegistry>,
    /// M15: bounds fire-and-forget enqueue spawns; excess try_dispatch
    /// calls fail fast instead of spawning unbounded tasks.
    try_semaphore: Arc<tokio::sync::Semaphore>,
}

pub const TRY_DISPATCH_MAX_INFLIGHT: usize = 64;

/// Background worker pool handle created alongside `JobDispatcher`.
pub struct JobWorkerPool {
    shutdown_tx: Option<watch::Sender<bool>>,
    handles: Vec<JoinHandle<()>>,
}

pub const PG_POLL_INITIAL_MS: u64 = 500;
pub const PG_POLL_MAX_MS: u64 = 5_000;

/// Computes the next idle poll interval (exponential backoff `500ms -> 1s -> 2s -> 4s -> 5s`).
pub fn next_idle_poll_backoff_ms(current_ms: u64) -> u64 {
    current_ms
        .max(PG_POLL_INITIAL_MS)
        .saturating_mul(2)
        .min(PG_POLL_MAX_MS)
}

/// Computes non-blocking retry delay in seconds for PostgreSQL `available_at` backoff
/// (attempt 1 -> 2s, attempt 2 -> 8s, attempt 3 -> 32s, capped at 300s).
pub fn compute_pg_retry_backoff_secs(attempt: i32) -> f64 {
    let shift = u32::try_from(attempt.saturating_sub(1).clamp(0, 6)).unwrap_or(0);
    let secs = 2_u64
        .saturating_mul(1_u64 << (shift.saturating_mul(2)))
        .min(300);
    secs as f64
}

fn jittered_poll_duration(base_ms: u64, worker_idx: usize, streak: u64) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0);
    let mix = nanos
        .wrapping_add((worker_idx as u64).wrapping_mul(0x9E37_79B9))
        .wrapping_add(streak.wrapping_mul(0x85EB_CA6B));
    let max_jitter = (base_ms / 4).max(1);
    let jitter = mix % max_jitter;
    Duration::from_millis(base_ms.saturating_add(jitter))
}

/// R6 P1-26 (B-M8): hard per-attempt execution ceiling by queue.
/// A hung SMTP/TG/HTTP call previously held a worker (and its
/// notification permit) forever, starving every other job. On
/// timeout the attempt is cancelled and flows through the normal
/// retry/dead-letter path; side effects already performed (e.g. an
/// email actually sent) rely on the existing dedup/idempotency.
fn job_execution_timeout(queue_name: &str) -> Duration {
    match queue_name {
        "send_email" | "send_telegram" | "send_admin_telegram" => Duration::from_secs(180),
        "stat" => Duration::from_secs(300),
        _ => Duration::from_secs(120),
    }
}

fn retry_delay(attempt: usize) -> Duration {
    Duration::from_millis((100_u64 << attempt.saturating_sub(1).min(5)).min(2000))
}

async fn execute_with_retries(
    deps: &JobExecutorDeps,
    metrics: &JobMetricsRegistry,
    worker_idx: usize,
    attempts: usize,
    job: &AsyncJob,
) -> Option<String> {
    let queue = job.queue_name();
    let name = job.job_name();
    let started = Instant::now();
    let mut last_err: Option<AppError> = None;

    for attempt in 1..=attempts {
        let attempt_result =
            tokio::time::timeout(job_execution_timeout(queue), deps.execute(job)).await;
        let attempt_result = match attempt_result {
            Ok(res) => res,
            Err(_) => Err(AppError::Internal(anyhow::anyhow!(
                "job execution timed out after {}s",
                job_execution_timeout(queue).as_secs()
            ))),
        };
        match attempt_result {
            Ok(()) => {
                last_err = None;
                break;
            }
            Err(err) => {
                warn!(
                    worker = worker_idx,
                    job = name,
                    attempt,
                    max_attempts = attempts,
                    error = %err,
                    detail = %err.log_detail(),
                    "Async job attempt failed"
                );
                last_err = Some(err);
                if attempt < attempts {
                    tokio::time::sleep(retry_delay(attempt)).await;
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    if let Some(err) = last_err {
        let msg = err.to_string();
        metrics.record_failed(queue, name, &msg, true);
        error!(job = name, elapsed_ms, error = %msg, "Async job exhausted retries");
        Some(msg)
    } else {
        metrics.record_completed(queue, elapsed_ms);
        None
    }
}

async fn recover_stale_pg_jobs(db: &PgPool, max_attempts: usize) -> u64 {
    let max_att = i32::try_from(max_attempts.max(1)).unwrap_or(i32::MAX);

    // 1. Mark stale jobs that already exhausted max attempts as permanently failed.
    if let Ok(failed_res) = sqlx::query(
        r#"
        UPDATE v2_async_job
        SET status = 3,
            locked_at = NULL,
            lease_token = NULL,
            last_error = COALESCE(last_error, 'Job lease expired after maximum attempts'),
            updated_at = NOW()
        WHERE status = 1
          AND locked_at < NOW() - CASE
              WHEN queue_name IN ('send_email', 'send_telegram')
              THEN INTERVAL '15 minutes'
              ELSE INTERVAL '5 minutes'
          END
          AND attempts >= $1
        "#,
    )
    .bind(max_att)
    .execute(db)
    .await
        && failed_res.rows_affected() > 0
    {
        warn!(
            dead_lettered = failed_res.rows_affected(),
            "Marked expired PostgreSQL async jobs exceeding max attempts as failed"
        );
    }

    // 2. Requeue remaining expired leases back to pending (`status = 0`).
    match sqlx::query(
        r#"
        UPDATE v2_async_job
        SET status = 0,
            locked_at = NULL,
            lease_token = NULL,
            updated_at = NOW()
        WHERE status = 1
          AND locked_at < NOW() - CASE
              WHEN queue_name IN ('send_email', 'send_telegram')
              THEN INTERVAL '15 minutes'
              ELSE INTERVAL '5 minutes'
          END
          AND attempts < $1
        "#,
    )
    .bind(max_att)
    .execute(db)
    .await
    {
        Ok(res) if res.rows_affected() > 0 => {
            warn!(
                recovered = res.rows_affected(),
                "Recovered stranded PostgreSQL async jobs back to pending queue"
            );
            res.rows_affected()
        }
        Ok(_) => 0,
        Err(err) => {
            // `sqlx::Error` has no `log_detail()` (that is an `AppError`
            // method); Debug carries the underlying database cause.
            warn!(error = %err, detail = ?err, "Failed to sweep stale PostgreSQL async job leases");
            0
        }
    }
}

impl JobDispatcher {
    fn register_default_queues(metrics: &JobMetricsRegistry, workers: usize) {
        for q in [
            "order_handle",
            "send_email",
            "send_telegram",
            "node_sync",
            "traffic_fetch",
            "stat",
        ] {
            metrics.register_queue(q, workers);
        }
    }

    /// Creates a bounded in-memory async queue (`capacity`) and spawns `worker_count` concurrent
    /// worker tasks (used by deterministic tests and standalone runtimes).
    pub fn spawn(
        deps: JobExecutorDeps,
        metrics: Arc<JobMetricsRegistry>,
        capacity: usize,
        worker_count: usize,
        max_attempts: usize,
    ) -> (Self, JobWorkerPool) {
        let cap = capacity.max(16);
        let workers = worker_count.max(1);
        let attempts = max_attempts.max(1);

        Self::register_default_queues(&metrics, workers);

        let (tx, rx) = mpsc::channel::<AsyncJob>(cap);
        let shared_rx = Arc::new(tokio::sync::Mutex::new(rx));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut handles = Vec::with_capacity(workers);

        for worker_idx in 0..workers {
            let rx_clone = Arc::clone(&shared_rx);
            let deps_clone = deps.clone();
            let metrics_clone = Arc::clone(&metrics);
            let mut stop_rx = shutdown_rx.clone();
            let handle = tokio::spawn(async move {
                loop {
                    let next_job = {
                        let mut guard = rx_clone.lock().await;
                        if *stop_rx.borrow() {
                            guard.try_recv().ok()
                        } else {
                            tokio::select! {
                                biased;
                                item = guard.recv() => item,
                                _ = stop_rx.changed() => guard.try_recv().ok(),
                            }
                        }
                    };
                    let Some(job) = next_job else {
                        info!(worker = worker_idx, "Job worker shutting down");
                        break;
                    };
                    execute_with_retries(&deps_clone, &metrics_clone, worker_idx, attempts, &job)
                        .await;
                }
            });
            handles.push(handle);
        }

        metrics.mark_workers_started();
        (
            Self {
                backend: DispatcherBackend::InMemory {
                    tx,
                    dedup_keys: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
                },
                metrics,
                try_semaphore: Arc::new(tokio::sync::Semaphore::new(TRY_DISPATCH_MAX_INFLIGHT)),
            },
            JobWorkerPool {
                shutdown_tx: Some(shutdown_tx),
                handles,
            },
        )
    }

    /// Creates a PostgreSQL-backed durable async queue (`v2_async_job` with `FOR UPDATE SKIP LOCKED`)
    /// so queued jobs survive restarts and scale across multiple replicas without requiring Redis.
    pub async fn spawn_with_pg(
        deps: JobExecutorDeps,
        db: PgPool,
        metrics: Arc<JobMetricsRegistry>,
        worker_count: usize,
        max_attempts: usize,
    ) -> (Self, JobWorkerPool) {
        let workers = worker_count.max(1);
        let attempts = max_attempts.max(1);

        Self::register_default_queues(&metrics, workers);

        // Recover any jobs stranded in `processing` (status=1) from a prior crash immediately,
        // and continue sweeping expired leases every 30s at runtime so mid-flight crashes never strand jobs.
        let _ = recover_stale_pg_jobs(&db, attempts).await;

        let notify = Arc::new(Notify::new());
        // Cap external notification jobs (`send_email`, `send_telegram`) to at most half the workers
        // so slow SMTP/Telegram endpoints can never starve critical `order_handle` / `node_sync` jobs.
        let notification_sem = Arc::new(tokio::sync::Semaphore::new((workers / 2).max(1)));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut handles = Vec::with_capacity(workers + 1);

        {
            let db_reaper = db.clone();
            let notify_reaper = Arc::clone(&notify);
            let mut stop_rx = shutdown_rx.clone();
            let reaper_handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = stop_rx.changed() => {
                            if *stop_rx.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {
                            if *stop_rx.borrow() {
                                break;
                            }
                            if recover_stale_pg_jobs(&db_reaper, attempts).await > 0 {
                                notify_reaper.notify_waiters();
                            }
                        }
                    }
                }
            });
            handles.push(reaper_handle);
        }

        let max_attempts_i32 = i32::try_from(attempts).unwrap_or(i32::MAX);
        for worker_idx in 0..workers {
            let db_clone = db.clone();
            let deps_clone = deps.clone();
            let metrics_clone = Arc::clone(&metrics);
            let notify_clone = Arc::clone(&notify);
            let notif_sem_clone = Arc::clone(&notification_sem);
            let mut stop_rx = shutdown_rx.clone();

            let handle = tokio::spawn(async move {
                let mut idle_poll_ms = PG_POLL_INITIAL_MS;
                let mut idle_streak: u64 = 0;

                loop {
                    if *stop_rx.borrow() {
                        info!(
                            worker = worker_idx,
                            "Durable PostgreSQL job worker draining complete"
                        );
                        break;
                    }

                    let notif_permit = Arc::clone(&notif_sem_clone).try_acquire_owned().ok();
                    let allow_notifications = notif_permit.is_some();

                    let lease_token = uuid::Uuid::new_v4();
                    type ClaimedPgJobRow = (i64, String, sqlx::types::Json<Value>, i32);
                    let claimed: Result<Option<ClaimedPgJobRow>, _> = sqlx::query_as(
                        r#"
                            UPDATE v2_async_job
                            SET status = 1,
                                locked_at = NOW(),
                                lease_token = $1,
                                attempts = attempts + 1,
                                updated_at = NOW()
                            WHERE id = COALESCE(
                                -- R6 P1-25 (B-M7): aged notification
                                -- jobs first, so a steady stream of
                                -- non-notification work cannot starve
                                -- email/telegram forever. Still bounded
                                -- by the notification semaphore ($2).
                                CASE WHEN $2::boolean THEN (
                                    SELECT id
                                    FROM v2_async_job
                                    WHERE status = 0
                                      AND queue_name IN ('send_email', 'send_telegram')
                                      AND available_at <= NOW()
                                      AND created_at <= NOW() - INTERVAL '120 seconds'
                                    ORDER BY available_at ASC, id ASC
                                    LIMIT 1
                                    FOR UPDATE SKIP LOCKED
                                ) END,
                                (
                                    SELECT id
                                    FROM v2_async_job
                                    WHERE status = 0
                                      AND queue_name NOT IN ('send_email', 'send_telegram')
                                      AND available_at <= NOW()
                                    ORDER BY available_at ASC, id ASC
                                    LIMIT 1
                                    FOR UPDATE SKIP LOCKED
                                ),
                                CASE WHEN $2::boolean THEN (
                                    SELECT id
                                    FROM v2_async_job
                                    WHERE status = 0
                                      AND queue_name IN ('send_email', 'send_telegram')
                                      AND available_at <= NOW()
                                    ORDER BY available_at ASC, id ASC
                                    LIMIT 1
                                    FOR UPDATE SKIP LOCKED
                                ) END
                            )
                            RETURNING id, queue_name, payload, attempts
                            "#,
                    )
                    .bind(lease_token)
                    .bind(allow_notifications)
                    .fetch_optional(&db_clone)
                    .await;

                    match claimed {
                        Ok(Some((
                            job_id,
                            queue_name,
                            sqlx::types::Json(raw_val),
                            current_attempt,
                        ))) => {
                            idle_poll_ms = PG_POLL_INITIAL_MS;
                            idle_streak = 0;

                            // Release the notification permit immediately if we claimed a non-notification job.
                            let is_notification_job =
                                matches!(queue_name.as_str(), "send_email" | "send_telegram");
                            let _held_notif_permit = if is_notification_job {
                                notif_permit
                            } else {
                                drop(notif_permit);
                                None
                            };

                            enum PgJobOutcome {
                                Completed,
                                Retry { error: String, backoff_secs: f64 },
                                Failed { error: String },
                            }

                            let outcome = match serde_json::from_value::<AsyncJob>(raw_val) {
                                Ok(job) => {
                                    let q_name = job.queue_name();
                                    let j_name = job.job_name();
                                    let started = Instant::now();
                                    let started_at = Utc::now();
                                    // M14: lease heartbeat — renew
                                    // locked_at every 60s while the job
                                    // runs so a long job (slow SMTP/TG,
                                    // big sync) is never reclaimed and
                                    // executed twice. Notification
                                    // queues also get a longer base
                                    // lease in recover_stale_pg_jobs.
                                    let exec_result = {
                                        let exec_fut = deps_clone.execute(&job);
                                        tokio::pin!(exec_fut);
                                        // R6 P1-26: hard deadline; on
                                        // expiry the future is dropped
                                        // (cancelled) and the attempt
                                        // goes through retry/dead-letter.
                                        let deadline = tokio::time::Instant::now()
                                            + job_execution_timeout(q_name);
                                        loop {
                                            tokio::select! {
                                                biased;
                                                res = &mut exec_fut => break res,
                                                _ = tokio::time::sleep_until(deadline) => {
                                                    break Err(AppError::Internal(
                                                        anyhow::anyhow!(
                                                            "job execution timed out after {}s",
                                                            job_execution_timeout(q_name)
                                                                .as_secs()
                                                        ),
                                                    ));
                                                }
                                                _ = tokio::time::sleep(Duration::from_secs(60)) => {
                                                    let renewed = sqlx::query(
                                                        "UPDATE v2_async_job SET locked_at = NOW() WHERE id = $1 AND status = 1 AND lease_token = $2",
                                                    )
                                                    .bind(job_id)
                                                    .bind(lease_token)
                                                    .execute(&db_clone)
                                                    .await;
                                                    match renewed {
                                                        Ok(r) if r.rows_affected() == 1 => {}
                                                        Ok(_) => warn!(
                                                            worker = worker_idx,
                                                            job_id,
                                                            "job lease lost during execution (heartbeat found no row)"
                                                        ),
                                                        Err(err) => warn!(
                                                            worker = worker_idx,
                                                            job_id,
                                                            error = %err,
                                                            "job lease heartbeat failed"
                                                        ),
                                                    }
                                                }
                                            }
                                        }
                                    };
                                    match exec_result {
                                        Ok(()) => {
                                            let elapsed_ms = started.elapsed().as_millis() as u64;
                                            metrics_clone.record_completed(q_name, elapsed_ms);
                                            // Durable run record (success).
                                            let _ = insert_job_run(
                                                &db_clone,
                                                &JobRunRecord::succeeded(
                                                    q_name,
                                                    j_name,
                                                    current_attempt,
                                                    i64::try_from(elapsed_ms).unwrap_or(i64::MAX),
                                                    started_at,
                                                ),
                                            )
                                            .await;
                                            PgJobOutcome::Completed
                                        }
                                        Err(err) => {
                                            let msg = err.to_string();
                                            warn!(
                                                worker = worker_idx,
                                                job_id,
                                                job = j_name,
                                                attempt = current_attempt,
                                                max_attempts = max_attempts_i32,
                                                error = %msg,
                                                "PostgreSQL async job attempt failed"
                                            );
                                            if current_attempt < max_attempts_i32 {
                                                let backoff_secs =
                                                    compute_pg_retry_backoff_secs(current_attempt);
                                                PgJobOutcome::Retry {
                                                    error: msg,
                                                    backoff_secs,
                                                }
                                            } else {
                                                metrics_clone
                                                    .record_failed(q_name, j_name, &msg, true);
                                                // Durable run record (failure, final attempt).
                                                let _ = insert_job_run(
                                                    &db_clone,
                                                    &JobRunRecord::failed(
                                                        q_name,
                                                        j_name,
                                                        msg.clone(),
                                                        current_attempt,
                                                        i64::try_from(
                                                            started.elapsed().as_millis() as u64,
                                                        )
                                                        .unwrap_or(i64::MAX),
                                                        started_at,
                                                    ),
                                                )
                                                .await;
                                                error!(
                                                    job_id,
                                                    job = j_name,
                                                    error = %msg,
                                                    "PostgreSQL async job exhausted retries"
                                                );
                                                PgJobOutcome::Failed { error: msg }
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    let msg = format!("Corrupted AsyncJob payload: {err}");
                                    error!(worker = worker_idx, job_id, error = %msg);
                                    metrics_clone.record_failed(
                                        &queue_name,
                                        "CorruptedAsyncJob",
                                        &msg,
                                        true,
                                    );
                                    // Durable run record (corrupt payload: never ran).
                                    let _ = insert_job_run(
                                        &db_clone,
                                        &JobRunRecord::failed(
                                            queue_name.as_str(),
                                            "CorruptedAsyncJob",
                                            msg.clone(),
                                            current_attempt,
                                            0,
                                            Utc::now(),
                                        ),
                                    )
                                    .await;
                                    PgJobOutcome::Failed { error: msg }
                                }
                            };

                            let update_res = match outcome {
                                PgJobOutcome::Completed => {
                                    sqlx::query(
                                        r#"
                                        UPDATE v2_async_job
                                        SET status = 2,
                                            last_error = NULL,
                                            locked_at = NULL,
                                            lease_token = NULL,
                                            updated_at = NOW()
                                        WHERE id = $1
                                          AND status = 1
                                          AND lease_token = $2
                                        "#,
                                    )
                                    .bind(job_id)
                                    .bind(lease_token)
                                    .execute(&db_clone)
                                    .await
                                }
                                PgJobOutcome::Retry {
                                    error,
                                    backoff_secs,
                                } => {
                                    // Non-blocking retry: release worker immediately and reschedule via `available_at`.
                                    sqlx::query(
                                        r#"
                                        UPDATE v2_async_job
                                        SET status = 0,
                                            last_error = $1,
                                            available_at = NOW() + make_interval(secs => $2),
                                            locked_at = NULL,
                                            lease_token = NULL,
                                            updated_at = NOW()
                                        WHERE id = $3
                                          AND status = 1
                                          AND lease_token = $4
                                        "#,
                                    )
                                    .bind(error)
                                    .bind(backoff_secs)
                                    .bind(job_id)
                                    .bind(lease_token)
                                    .execute(&db_clone)
                                    .await
                                }
                                PgJobOutcome::Failed { error } => {
                                    sqlx::query(
                                        r#"
                                        UPDATE v2_async_job
                                        SET status = 3,
                                            last_error = $1,
                                            locked_at = NULL,
                                            lease_token = NULL,
                                            updated_at = NOW()
                                        WHERE id = $2
                                          AND status = 1
                                          AND lease_token = $3
                                        "#,
                                    )
                                    .bind(error)
                                    .bind(job_id)
                                    .bind(lease_token)
                                    .execute(&db_clone)
                                    .await
                                }
                            };

                            match update_res {
                                Ok(res) if res.rows_affected() == 1 => {}
                                Ok(_) => {
                                    warn!(
                                        worker = worker_idx,
                                        job_id,
                                        "PostgreSQL async job lease was reclaimed before completion ack"
                                    );
                                }
                                Err(err) => {
                                    error!(
                                        worker = worker_idx,
                                        job_id,
                                        error = %err,
                                        detail = ?err,
                                        "Failed to persist PostgreSQL async job completion status"
                                    );
                                }
                            }
                        }
                        Ok(None) => {
                            drop(notif_permit);
                            let sleep_dur =
                                jittered_poll_duration(idle_poll_ms, worker_idx, idle_streak);
                            idle_streak = idle_streak.saturating_add(1);
                            tokio::select! {
                                _ = stop_rx.changed() => {}
                                _ = notify_clone.notified() => {
                                    idle_poll_ms = PG_POLL_INITIAL_MS;
                                    idle_streak = 0;
                                }
                                _ = tokio::time::sleep(sleep_dur) => {
                                    idle_poll_ms = next_idle_poll_backoff_ms(idle_poll_ms);
                                }
                            }
                        }
                        Err(err) => {
                            drop(notif_permit);
                            warn!(worker = worker_idx, error = %err, detail = ?err, "PostgreSQL job queue poll error");
                            let sleep_dur = jittered_poll_duration(
                                idle_poll_ms.max(1_000),
                                worker_idx,
                                idle_streak,
                            );
                            idle_poll_ms = next_idle_poll_backoff_ms(idle_poll_ms);
                            idle_streak = idle_streak.saturating_add(1);
                            tokio::select! {
                                _ = stop_rx.changed() => {}
                                _ = tokio::time::sleep(sleep_dur) => {}
                            }
                        }
                    }
                }
            });
            handles.push(handle);
        }

        metrics.mark_workers_started();
        (
            Self {
                backend: DispatcherBackend::Postgres { db, notify },
                metrics,
                try_semaphore: Arc::new(tokio::sync::Semaphore::new(TRY_DISPATCH_MAX_INFLIGHT)),
            },
            JobWorkerPool {
                shutdown_tx: Some(shutdown_tx),
                handles,
            },
        )
    }

    /// L10: Redis job queue backend is DISABLED. It was never enabled
    /// in production and its lease model was unsafe (startup recovery
    /// stole other replicas' in-flight jobs, LREM-by-value could
    /// delete an identical twin, exhausted retries vanished without a
    /// dead letter). Use `spawn_with_pg`. This stub exists only so a
    /// mistaken call fails loudly instead of silently misbehaving.
    pub async fn spawn_with_redis(
        _deps: JobExecutorDeps,
        _redis: RedisPool,
        _metrics: Arc<JobMetricsRegistry>,
        _worker_count: usize,
        _max_attempts: usize,
    ) -> anyhow::Result<(Self, JobWorkerPool)> {
        Err(anyhow::anyhow!(
            "Redis job queue backend is disabled (unsafe lease model); use the PostgreSQL queue"
        ))
    }

    /// Enqueues `job` asynchronously (persisting to PostgreSQL `v2_async_job` in production,
    /// Redis list when configured, or bounded channel in tests).
    pub async fn dispatch(&self, job: AsyncJob) -> AppResult<()> {
        let _ = self.dispatch_internal(job, None).await?;
        Ok(())
    }

    /// Idempotently enqueues `job` deduplicated by business `dedup_key` (at-most-once per key).
    /// Returns `Ok(true)` if newly enqueued, or `Ok(false)` if a job with `dedup_key` already exists.
    /// Transient execution errors (e.g. SMTP 4xx/5xx) are automatically retried by the durable worker pool.
    pub async fn dispatch_unique(&self, job: AsyncJob, dedup_key: &str) -> AppResult<bool> {
        let trimmed = dedup_key.trim();
        // R6 B-L11: the column is VARCHAR(160). Truncating a longer
        // key made distinct keys sharing a 160-char prefix collide
        // (second job silently swallowed). Long keys keep a readable
        // prefix + full SHA-256 of the original: 95 + 1 + 64 = 160.
        let norm: Option<String> = if trimmed.is_empty() {
            None
        } else if trimmed.chars().count() <= 160 {
            Some(trimmed.to_string())
        } else {
            Some(format!(
                "{}:{}",
                trimmed.chars().take(95).collect::<String>(),
                xboard_core::crypto::sha256_hex(trimmed)
            ))
        };
        self.dispatch_internal(job, norm.as_deref()).await
    }

    async fn dispatch_internal(&self, job: AsyncJob, dedup_key: Option<&str>) -> AppResult<bool> {
        if let AsyncJob::TrafficFetch { batch_id, .. } = &job
            && batch_id
                .as_deref()
                .is_none_or(|b| b.trim().is_empty() || b.chars().count() > 128)
        {
            return Err(AppError::validation(
                "TrafficFetch job requires a batch_id of 1..=128 chars",
            ));
        }
        let queue = job.queue_name();
        match &self.backend {
            DispatcherBackend::InMemory { tx, dedup_keys } => {
                const TTL: Duration = Duration::from_secs(86_400);
                let keys = || dedup_keys.lock().unwrap_or_else(|e| e.into_inner());
                // A duplicate should still return immediately when the queue is full.
                if let Some(key) = dedup_key
                    && keys().get(key).is_some_and(|seen| seen.elapsed() < TTL)
                {
                    return Ok(false);
                }
                let permit = tx.reserve().await.map_err(|_| {
                    self.metrics.record_failed(
                        queue,
                        "JobDispatcher",
                        "worker channel closed",
                        false,
                    );
                    AppError::Internal(anyhow::anyhow!("Job worker channel is closed"))
                })?;
                // No suspension between claiming the key, counting and publishing.
                if let Some(key) = dedup_key {
                    let mut map = keys();
                    let now = Instant::now();
                    map.retain(|_, seen| now.duration_since(*seen) < TTL);
                    if map.contains_key(key) {
                        return Ok(false);
                    }
                    map.insert(key.to_string(), now);
                }
                self.metrics.record_enqueued(queue);
                permit.send(job);
                Ok(true)
            }
            DispatcherBackend::Postgres { db, notify } => {
                let job_name = job.job_name();
                let payload = serde_json::to_value(&job).map_err(|err| {
                    AppError::Internal(anyhow::anyhow!("Failed to serialize AsyncJob: {err}"))
                })?;
                let res = if let Some(key) = dedup_key {
                    sqlx::query(
                        r#"
                        INSERT INTO v2_async_job (queue_name, job_name, payload, status, dedup_key, created_at, updated_at)
                        VALUES ($1, $2, $3, 0, $4, NOW(), NOW())
                        ON CONFLICT (dedup_key) WHERE dedup_key IS NOT NULL DO NOTHING
                        "#,
                    )
                    .bind(queue)
                    .bind(job_name)
                    .bind(sqlx::types::Json(payload))
                    .bind(key)
                    .execute(db)
                    .await
                } else {
                    sqlx::query(
                        r#"
                        INSERT INTO v2_async_job (queue_name, job_name, payload, status, created_at, updated_at)
                        VALUES ($1, $2, $3, 0, NOW(), NOW())
                        "#,
                    )
                    .bind(queue)
                    .bind(job_name)
                    .bind(sqlx::types::Json(payload))
                    .execute(db)
                    .await
                };
                match res {
                    Ok(done) => {
                        if done.rows_affected() == 0 {
                            return Ok(false);
                        }
                        self.metrics.record_enqueued(queue);
                        notify.notify_one();
                        Ok(true)
                    }
                    Err(err) => {
                        self.metrics
                            .record_failed(queue, job_name, &err.to_string(), false);
                        // Durable run record (enqueue failure: never ran).
                        let _ = insert_job_run(
                            db,
                            &JobRunRecord::failed(
                                queue,
                                job_name,
                                format!("Failed to insert AsyncJob into PostgreSQL queue: {err}"),
                                0,
                                0,
                                Utc::now(),
                            ),
                        )
                        .await;
                        Err(AppError::Internal(anyhow::anyhow!(
                            "Failed to insert AsyncJob into PostgreSQL queue: {err}"
                        )))
                    }
                }
            }
        }
    }

    /// Non-blocking fire-and-forget enqueue (bounded spawns, M15). Best-effort only: callers that must not lose a job await `dispatch`.
    pub fn try_dispatch(&self, job: AsyncJob) -> AppResult<()> {
        let queue = job.queue_name();
        match &self.backend {
            DispatcherBackend::InMemory { tx, .. } => {
                self.metrics.record_enqueued(queue);
                tx.try_send(job).map_err(|err| {
                    self.metrics
                        .record_failed(queue, "JobDispatcher", &err.to_string(), true);
                    AppError::Internal(anyhow::anyhow!("Failed to enqueue async job: {err}"))
                })
            }
            DispatcherBackend::Postgres { .. } => {
                // M15: bounded spawns. Callers that must not lose the
                // job (payment callback) await dispatch() instead;
                // try_dispatch is only for best-effort notifications.
                let permit = Arc::clone(&self.try_semaphore)
                    .try_acquire_owned()
                    .map_err(|_| {
                        self.metrics.record_failed(
                            queue,
                            "JobDispatcher",
                            "try_dispatch inflight limit reached",
                            false,
                        );
                        AppError::Internal(anyhow::anyhow!("try_dispatch inflight limit reached"))
                    })?;
                let this = self.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(err) = this.dispatch(job).await {
                        warn!(error = %err, detail = %err.log_detail(), "Background durable job enqueue failed");
                    }
                });
                Ok(())
            }
        }
    }
}

impl JobWorkerPool {
    /// Signals workers to stop accepting new jobs and drains all in-flight tasks up to `timeout`,
    /// aborting only tasks that remain stuck past the deadline.
    pub async fn drain(self, timeout: Duration) {
        if tokio::time::timeout(timeout, self.join_all())
            .await
            .is_err()
        {
            warn!(
                timeout_secs = timeout.as_secs(),
                "Timed out waiting for background job workers to drain; aborting remaining workers"
            );
        }
    }

    /// Waits for all spawned workers to finish draining once all `JobDispatcher` clones are dropped.
    pub async fn join_all(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        for handle in &mut self.handles {
            let _ = handle.await;
        }
        self.handles.clear();
    }

    /// Aborts worker tasks immediately during forced shutdown.
    pub fn abort_all(&self) {
        if let Some(ref tx) = self.shutdown_tx {
            let _ = tx.send(true);
        }
        for handle in &self.handles {
            handle.abort();
        }
    }
}

impl Drop for JobWorkerPool {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            // Implicit shutdown lets in-flight workers finish, just like join_all.
            let _ = tx.send(true);
        } else {
            // A cancelled or timed-out join still owns its unfinished workers.
            self.abort_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xboard_core::services::admin::store::SystemMetricsProvider;

    fn order() -> AsyncJob {
        AsyncJob::OrderHandle {
            trade_no: "t1".into(),
        }
    }

    #[test]
    fn queue_retry_delay_stays_capped() {
        for (n, ms) in [
            (1, 100),
            (2, 200),
            (5, 1600),
            (6, 2000),
            (65, 2000),
            (usize::MAX, 2000),
        ] {
            assert_eq!(retry_delay(n), Duration::from_millis(ms));
        }
    }

    #[tokio::test]
    async fn queue_cancelled_dispatch_preserves_depth_and_allows_retry() {
        let (dispatcher, mut rx) = memory_queue(1);
        assert!(dispatcher.dispatch_unique(order(), "first").await.unwrap());
        assert!(!dispatcher.dispatch_unique(order(), "first").await.unwrap());
        let mut blocked = Box::pin(dispatcher.dispatch_unique(order(), "second"));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        drop(blocked);
        assert_eq!(dispatcher.metrics.queue_workload().await[0].length, 1);
        rx.try_recv().unwrap();
        assert!(dispatcher.dispatch_unique(order(), "second").await.unwrap());
        rx.try_recv().unwrap();
        drop(rx);
        assert!(dispatcher.dispatch_unique(order(), "third").await.is_err());
        assert_eq!(dispatcher.metrics.queue_workload().await[0].length, 2);
    }

    #[tokio::test]
    async fn queue_concurrent_waiters_recheck_key_after_reservation() {
        let (dispatcher, mut rx) = memory_queue(1);
        dispatcher.dispatch(order()).await.unwrap();
        let mut a = Box::pin(dispatcher.dispatch_unique(order(), "same"));
        let mut b = Box::pin(dispatcher.dispatch_unique(order(), "same"));
        assert!(futures_util::poll!(&mut a).is_pending());
        assert!(futures_util::poll!(&mut b).is_pending());
        rx.try_recv().unwrap();
        assert!(a.await.unwrap());
        rx.try_recv().unwrap();
        assert!(!b.await.unwrap());
        assert!(rx.is_empty());
        assert_eq!(dispatcher.metrics.queue_workload().await[0].length, 2);
    }

    #[tokio::test]
    async fn queue_rejected_pg_dispatch_preserves_existing_depth() {
        let db = PgPool::connect_lazy("postgresql://localhost/postgres").unwrap();
        db.close().await;
        let dispatcher = JobDispatcher {
            backend: DispatcherBackend::Postgres {
                db,
                notify: Arc::new(Notify::new()),
            },
            metrics: Arc::new(JobMetricsRegistry::new()),
            try_semaphore: Arc::new(tokio::sync::Semaphore::new(0)),
        };
        dispatcher.metrics.record_enqueued(order().queue_name());
        assert!(dispatcher.try_dispatch(order()).is_err());
        let after_limit = dispatcher.metrics.queue_workload().await[0].length;
        assert!(dispatcher.dispatch(order()).await.is_err());
        let after_close = dispatcher.metrics.queue_workload().await[0].length;
        assert_eq!((after_limit, after_close), (1, 1));
        assert_eq!(dispatcher.metrics.queue_stats().await.failed_jobs, 2);
    }

    #[tokio::test]
    async fn queue_dropping_pg_pool_stops_reaper_and_workers() {
        let db = PgPool::connect_lazy("postgresql://localhost/postgres").unwrap();
        db.close().await;
        let (_dispatcher, pool) = JobDispatcher::spawn_with_pg(
            crate::tests::worker_deps(),
            db,
            Arc::new(JobMetricsRegistry::new()),
            2,
            1,
        )
        .await;
        let tasks: Vec<_> = pool.handles.iter().map(JoinHandle::abort_handle).collect();
        drop(pool);
        let stopped = tokio::time::timeout(Duration::from_millis(500), async {
            while tasks.iter().any(|task| !task.is_finished()) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        for task in tasks {
            task.abort();
        }
        stopped.unwrap();
    }

    #[tokio::test]
    async fn queue_cancelled_shutdown_aborts_unfinished_workers() {
        for mode in ["drain", "join", "timeout"] {
            let (mut tx, rx) = tokio::sync::oneshot::channel::<()>();
            let pool = JobWorkerPool {
                shutdown_tx: Some(watch::channel(false).0),
                handles: vec![tokio::spawn(async move {
                    let _ = rx.await;
                })],
            };
            if mode == "timeout" {
                pool.drain(Duration::ZERO).await;
            } else {
                let mut shutdown = Box::pin(async move {
                    if mode == "drain" {
                        pool.drain(Duration::from_secs(30)).await
                    } else {
                        pool.join_all().await
                    }
                });
                assert!(futures_util::poll!(&mut shutdown).is_pending());
            }
            tokio::time::timeout(Duration::from_secs(1), tx.closed())
                .await
                .unwrap();
        }
    }

    #[test]
    fn r6_job_execution_timeout_by_queue() {
        assert_eq!(
            job_execution_timeout("send_email"),
            Duration::from_secs(180)
        );
        assert_eq!(
            job_execution_timeout("send_telegram"),
            Duration::from_secs(180)
        );
        // Round-4 T1: timeout key must match StatDaily's queue_name
        // ("stat", not "stat_daily" -- the 300s ceiling never applied).
        let stat_job = AsyncJob::StatDaily {
            target_date: Utc::now(),
        };
        assert_eq!(
            job_execution_timeout(stat_job.queue_name()),
            Duration::from_secs(300)
        );
        assert_eq!(
            job_execution_timeout("order_handle"),
            Duration::from_secs(120)
        );
    }

    fn memory_queue(capacity: usize) -> (JobDispatcher, mpsc::Receiver<AsyncJob>) {
        let (tx, rx) = mpsc::channel(capacity);
        let dispatcher = JobDispatcher {
            backend: DispatcherBackend::InMemory {
                tx,
                dedup_keys: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            },
            metrics: Arc::new(JobMetricsRegistry::new()),
            try_semaphore: Arc::new(tokio::sync::Semaphore::new(TRY_DISPATCH_MAX_INFLIGHT)),
        };
        (dispatcher, rx)
    }

    #[tokio::test]
    async fn r6_long_dedup_keys_do_not_collide_on_prefix() {
        let (dispatcher, _rx) = memory_queue(16);
        let prefix = "k".repeat(200);
        let job = order;
        assert!(
            dispatcher
                .dispatch_unique(job(), &format!("{prefix}:a"))
                .await
                .unwrap()
        );
        // Same 160-char prefix, different tail: must NOT be swallowed.
        assert!(
            dispatcher
                .dispatch_unique(job(), &format!("{prefix}:b"))
                .await
                .unwrap()
        );
        // Exact repeat still dedupes.
        assert!(
            !dispatcher
                .dispatch_unique(job(), &format!("{prefix}:a"))
                .await
                .unwrap()
        );
    }
}
