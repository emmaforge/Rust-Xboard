use std::collections::{BTreeMap, VecDeque};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use chrono::Utc;
use serde_json::{Map, Value, json};
use uuid::Uuid;
use xboard_core::services::admin::dto::{
    FailedJobDto, FailedJobsPageDto, FailedJobsQuery, QueueStatsDto, QueueWorkloadItemDto,
    SystemStatusDto,
};
use xboard_core::services::admin::store::{BoxFuture, SystemMetricsProvider};

const MAX_FAILED_JOBS: usize = 500;
const RECENT_WINDOW_SECS: i64 = 3600;

#[derive(Debug, Default)]
struct QueueTracker {
    depth: usize,
    processes: usize,
    processed_total: u64,
    total_runtime_ms: u64,
    last_runtime_ms: u64,
    recent_completions: VecDeque<i64>,
}

/// Thread-safe runtime telemetry for `JobRunner` exposed to V2 Admin `/system/*` endpoints.
#[derive(Default)]
pub struct JobMetricsRegistry {
    scheduler_running: AtomicBool,
    workers_running: AtomicBool,
    schedule_last_runtime: AtomicI64,
    queues: RwLock<BTreeMap<String, QueueTracker>>,
    failed_jobs: RwLock<VecDeque<FailedJobDto>>,
}

impl JobMetricsRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_scheduler_started(&self) {
        self.scheduler_running.store(true, Ordering::SeqCst);
        self.touch_schedule_heartbeat(Utc::now().timestamp());
    }

    pub fn mark_workers_started(&self) {
        self.workers_running.store(true, Ordering::SeqCst);
    }

    pub fn mark_shutdown(&self) {
        self.scheduler_running.store(false, Ordering::SeqCst);
        self.workers_running.store(false, Ordering::SeqCst);
    }

    pub fn touch_schedule_heartbeat(&self, unix_ts: i64) {
        self.schedule_last_runtime.store(unix_ts, Ordering::SeqCst);
    }

    pub fn register_queue(&self, name: &str, processes: usize) {
        let mut map = self
            .queues
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(name.to_string()).or_default();
        entry.processes = processes;
    }

    pub fn record_enqueued(&self, queue: &str) {
        let mut map = self
            .queues
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(queue.to_string()).or_default();
        entry.depth = entry.depth.saturating_add(1);
    }

    pub fn record_completed(&self, queue: &str, elapsed_ms: u64) {
        let now = Utc::now().timestamp();
        let mut map = self
            .queues
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(queue.to_string()).or_default();
        entry.depth = entry.depth.saturating_sub(1);
        entry.processed_total = entry.processed_total.saturating_add(1);
        entry.total_runtime_ms = entry.total_runtime_ms.saturating_add(elapsed_ms);
        entry.last_runtime_ms = elapsed_ms;
        entry.recent_completions.push_back(now);
        while entry
            .recent_completions
            .front()
            .is_some_and(|&ts| now - ts > RECENT_WINDOW_SECS)
        {
            entry.recent_completions.pop_front();
        }
    }

    pub fn record_scheduled_run(&self, queue: &str, elapsed_ms: u64) {
        let now = Utc::now().timestamp();
        let mut map = self
            .queues
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(queue.to_string()).or_default();
        entry.processed_total = entry.processed_total.saturating_add(1);
        entry.total_runtime_ms = entry.total_runtime_ms.saturating_add(elapsed_ms);
        entry.last_runtime_ms = elapsed_ms;
        entry.recent_completions.push_back(now);
        while entry
            .recent_completions
            .front()
            .is_some_and(|&ts| now - ts > RECENT_WINDOW_SECS)
        {
            entry.recent_completions.pop_front();
        }
    }

    pub fn record_failed(
        &self,
        queue: &str,
        job_name: &str,
        exception: &str,
        decrement_depth: bool,
    ) {
        if decrement_depth {
            let mut map = self
                .queues
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = map.get_mut(queue) {
                entry.depth = entry.depth.saturating_sub(1);
            }
        }
        let mut failed = self
            .failed_jobs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        failed.push_front(FailedJobDto {
            id: Uuid::new_v4().to_string(),
            queue: queue.to_string(),
            name: job_name.to_string(),
            exception: exception.to_string(),
            failed_at: Utc::now().timestamp(),
        });
        while failed.len() > MAX_FAILED_JOBS {
            failed.pop_back();
        }
    }
}

impl SystemMetricsProvider for JobMetricsRegistry {
    fn system_status(&self) -> BoxFuture<'_, SystemStatusDto> {
        let last_ts = self.schedule_last_runtime.load(Ordering::SeqCst);
        let now = Utc::now().timestamp();
        let schedule_ok =
            self.scheduler_running.load(Ordering::SeqCst) && last_ts > 0 && (now - last_ts) < 120;
        let workers_ok = self.workers_running.load(Ordering::SeqCst);
        Box::pin(async move {
            SystemStatusDto {
                schedule: schedule_ok,
                horizon: workers_ok,
                schedule_last_runtime: if last_ts > 0 { Some(last_ts) } else { None },
            }
        })
    }

    fn queue_stats(&self) -> BoxFuture<'_, QueueStatsDto> {
        let now = Utc::now().timestamp();
        let workers_ok = self.workers_running.load(Ordering::SeqCst);
        let failed_count = self
            .failed_jobs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len() as u64;

        let map = self
            .queues
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut total_processes: usize = 0;
        let mut recent_jobs: u64 = 0;
        let mut jobs_last_min: u64 = 0;
        let mut max_runtime: Option<(String, u64)> = None;
        let mut max_throughput: Option<(String, u64)> = None;
        let mut wait_map = Map::new();

        for (name, tracker) in map.iter() {
            total_processes = total_processes.saturating_add(tracker.processes);
            let recent_in_q = tracker
                .recent_completions
                .iter()
                .filter(|&&ts| now - ts <= RECENT_WINDOW_SECS)
                .count() as u64;
            let last_min_in_q = tracker
                .recent_completions
                .iter()
                .filter(|&&ts| now - ts <= 60)
                .count() as u64;
            recent_jobs = recent_jobs.saturating_add(recent_in_q);
            jobs_last_min = jobs_last_min.saturating_add(last_min_in_q);

            if max_runtime
                .as_ref()
                .is_none_or(|(_, ms)| tracker.last_runtime_ms > *ms)
            {
                max_runtime = Some((name.clone(), tracker.last_runtime_ms));
            }
            if max_throughput
                .as_ref()
                .is_none_or(|(_, cnt)| recent_in_q > *cnt)
            {
                max_throughput = Some((name.clone(), recent_in_q));
            }

            let avg_ms = if tracker.processed_total > 0 {
                tracker.total_runtime_ms as f64 / tracker.processed_total as f64
            } else {
                0.0
            };
            let wait_secs = ((tracker.depth as f64) * avg_ms) / 1000.0;
            wait_map.insert(format!("tokio:{name}"), json!(wait_secs));
        }

        let dto = QueueStatsDto {
            failed_jobs: failed_count,
            jobs_per_minute: jobs_last_min as f64,
            paused_masters: 0,
            periods: json!({ "failedJobs": 10080, "recentJobs": 60 }),
            processes: total_processes,
            queue_with_max_runtime: max_runtime.map(|(n, _)| n),
            queue_with_max_throughput: max_throughput.map(|(n, _)| n),
            recent_jobs,
            status: workers_ok,
            wait: Value::Object(wait_map),
        };
        Box::pin(async move { dto })
    }

    fn queue_workload(&self) -> BoxFuture<'_, Vec<QueueWorkloadItemDto>> {
        let map = self
            .queues
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let items: Vec<QueueWorkloadItemDto> = map
            .iter()
            .map(|(name, tracker)| {
                let avg_ms = if tracker.processed_total > 0 {
                    tracker.total_runtime_ms as f64 / tracker.processed_total as f64
                } else {
                    0.0
                };
                QueueWorkloadItemDto {
                    name: name.clone(),
                    length: tracker.depth,
                    wait: ((tracker.depth as f64) * avg_ms) / 1000.0,
                    processes: tracker.processes,
                }
            })
            .collect();
        Box::pin(async move { items })
    }

    fn queue_masters(&self) -> BoxFuture<'_, Value> {
        let running = self.workers_running.load(Ordering::SeqCst);
        let map = self
            .queues
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let queues: Vec<String> = map.keys().cloned().collect();
        let total_processes: usize = map.values().map(|t| t.processes).sum();
        let payload = json!([
            {
                "name": "xboard-jobs-tokio-runtime",
                "status": if running { "running" } else { "paused" },
                "processes": total_processes,
                "queues": queues,
                "pid": std::process::id(),
            }
        ]);
        Box::pin(async move { payload })
    }

    fn failed_jobs(&self, query: &FailedJobsQuery) -> BoxFuture<'_, FailedJobsPageDto> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(20).clamp(1, 100);
        let failed = self
            .failed_jobs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = failed.len() as i64;
        // F-22: saturating offset — plain `(current - 1) * page_size` panics in debug
        // (and wraps in release) for absurd `current` values.
        let offset = (current - 1).saturating_mul(page_size) as usize;
        let data = failed
            .iter()
            .skip(offset)
            .take(page_size as usize)
            .cloned()
            .collect();
        Box::pin(async move {
            FailedJobsPageDto {
                data,
                total,
                current,
                page_size,
            }
        })
    }
}
