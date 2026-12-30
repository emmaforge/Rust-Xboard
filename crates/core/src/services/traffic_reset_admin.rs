use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder};
use tracing::{error, info};
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Plan, TrafficResetLog, User, normalize_email};
use crate::redis_pool::RuntimeRedisCache;
use crate::services::admin::dto::{LogCleanupRequest, LogCleanupResultDto};
use crate::services::statistical::start_of_day_cst;
use crate::services::telegram_suite::service::CST;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// Plan reset_traffic_method constants (matching App\Models\Plan)
pub const RESET_METHOD_FIRST_DAY_MONTH: i16 = 0;
pub const RESET_METHOD_MONTHLY: i16 = 1;
pub const RESET_METHOD_NEVER: i16 = 2;
pub const RESET_METHOD_FIRST_DAY_YEAR: i16 = 3;
pub const RESET_METHOD_YEARLY: i16 = 4;
/// Extended daily traffic reset strategy (resets at next CST 00:00:00).
pub const RESET_METHOD_DAILY: i16 = 5;

pub const RESET_TYPE_FIRST_DAY_MONTH: &str = "first_day_month";
pub const RESET_TYPE_MONTHLY: &str = "monthly";
pub const RESET_TYPE_FIRST_DAY_YEAR: &str = "first_day_year";
pub const RESET_TYPE_YEARLY: &str = "yearly";
pub const RESET_TYPE_DAILY: &str = "daily";
pub const RESET_TYPE_MANUAL: &str = "manual";
pub const RESET_TYPE_PURCHASE: &str = "purchase";

pub const SOURCE_AUTO: &str = "auto";
pub const SOURCE_MANUAL: &str = "manual";
pub const SOURCE_API: &str = "api";
pub const SOURCE_CRON: &str = "cron";
pub const SOURCE_USER_ACCESS: &str = "user_access";
pub const SOURCE_ORDER: &str = "order";
pub const SOURCE_GIFT_CARD: &str = "gift_card";

/// Number of due users processed per atomic `FOR UPDATE` batch transaction during scheduled resets.
pub const TRAFFIC_RESET_TX_CHUNK_SIZE: usize = 100;

/// Formats raw byte count into human-readable string (`B`, `KB`, `MB`, `GB`, `TB`).
pub fn format_traffic_bytes(bytes: i64) -> String {
    let clamped = bytes.max(0) as u64;
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut unit_idx = 0usize;
    let mut divisor = 1u64;
    while unit_idx < UNITS.len() - 1 && clamped / divisor >= 1024 {
        divisor *= 1024;
        unit_idx += 1;
    }
    if unit_idx == 0 {
        format!("{clamped} B")
    } else {
        let hundredths =
            (u128::from(clamped) * 100 + u128::from(divisor) / 2) / u128::from(divisor);
        let whole = hundredths / 100;
        let frac = hundredths % 100;
        if frac == 0 {
            format!("{whole} {}", UNITS[unit_idx])
        } else if frac % 10 == 0 {
            format!("{whole}.{} {}", frac / 10, UNITS[unit_idx])
        } else {
            format!("{whole}.{frac:02} {}", UNITS[unit_idx])
        }
    }
}

pub fn reset_type_display_name(reset_type: &str) -> &'static str {
    match reset_type {
        RESET_TYPE_MONTHLY => "按月重置",
        RESET_TYPE_FIRST_DAY_MONTH => "每月1日重置",
        RESET_TYPE_YEARLY => "按年重置",
        RESET_TYPE_FIRST_DAY_YEAR => "每年1月1日重置",
        RESET_TYPE_DAILY => "按日重置",
        RESET_TYPE_MANUAL => "手动重置",
        RESET_TYPE_PURCHASE => "购买重置",
        _ => "未知类型",
    }
}

pub fn trigger_source_display_name(source: &str) -> &'static str {
    match source {
        SOURCE_AUTO => "自动触发",
        SOURCE_MANUAL => "管理员手动",
        SOURCE_API => "API调用",
        SOURCE_CRON => "定时任务",
        SOURCE_USER_ACCESS => "用户访问",
        SOURCE_ORDER => "订单开通",
        SOURCE_GIFT_CARD => "礼品卡兑换",
        _ => "未知来源",
    }
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next_first = NaiveDate::from_ymd_opt(next_year, next_month, 1).unwrap_or(NaiveDate::MIN);
    let this_first = NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(NaiveDate::MIN);
    u32::try_from((next_first - this_first).num_days()).unwrap_or(28)
}

/// Pure calendar calculation matching `TrafficResetService::calculateNextResetTime` (+ daily option).
/// Calendar math is in Shanghai time (the original: `Carbon::now(config('app.timezone'))`
/// and the anchor taken from `expired_at` in Shanghai); the returned instant is
/// a UTC timestamp, so storage stays UTC.
pub fn calculate_next_reset_at(
    plan_reset_method: Option<i16>,
    system_reset_method: i16,
    user_expired_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let method = plan_reset_method.unwrap_or(system_reset_method);
    if method == RESET_METHOD_NEVER {
        return None;
    }
    let expired_at = user_expired_at?;
    // Shanghai wall-clock views of both instants (original ground truth).
    let now_cst = now.with_timezone(&CST);
    let exp_cst = expired_at.with_timezone(&CST);

    match method {
        RESET_METHOD_FIRST_DAY_MONTH => {
            let (next_y, next_m) = if now_cst.month() == 12 {
                (now_cst.year() + 1, 1)
            } else {
                (now_cst.year(), now_cst.month() + 1)
            };
            CST.with_ymd_and_hms(next_y, next_m, 1, 0, 0, 0)
                .single()
                .map(|d| d.with_timezone(&Utc))
        }
        RESET_METHOD_MONTHLY => {
            let anchor_day = exp_cst.day();
            let (h, m, s) = (exp_cst.hour(), exp_cst.minute(), exp_cst.second());

            let cur_max_day = days_in_month(now_cst.year(), now_cst.month());
            let cur_day = anchor_day.min(cur_max_day);
            if let Some(cur_target) = CST
                .with_ymd_and_hms(now_cst.year(), now_cst.month(), cur_day, h, m, s)
                .single()
                .map(|d| d.with_timezone(&Utc))
                && cur_target > now
            {
                return Some(cur_target);
            }

            let (next_y, next_m) = if now_cst.month() == 12 {
                (now_cst.year() + 1, 1)
            } else {
                (now_cst.year(), now_cst.month() + 1)
            };
            let next_max_day = days_in_month(next_y, next_m);
            let target_day = anchor_day.min(next_max_day);
            CST.with_ymd_and_hms(next_y, next_m, target_day, h, m, s)
                .single()
                .map(|d| d.with_timezone(&Utc))
        }
        RESET_METHOD_FIRST_DAY_YEAR => CST
            .with_ymd_and_hms(now_cst.year() + 1, 1, 1, 0, 0, 0)
            .single()
            .map(|d| d.with_timezone(&Utc)),
        RESET_METHOD_YEARLY => {
            let anchor_month = exp_cst.month();
            let anchor_day = exp_cst.day();
            let (h, m, s) = (exp_cst.hour(), exp_cst.minute(), exp_cst.second());

            let cur_max_day = days_in_month(now_cst.year(), anchor_month);
            let cur_day = anchor_day.min(cur_max_day);
            if let Some(cur_target) = CST
                .with_ymd_and_hms(now_cst.year(), anchor_month, cur_day, h, m, s)
                .single()
                .map(|d| d.with_timezone(&Utc))
                && cur_target > now
            {
                return Some(cur_target);
            }

            let next_y = now_cst.year() + 1;
            let next_max_day = days_in_month(next_y, anchor_month);
            let target_day = anchor_day.min(next_max_day);
            CST.with_ymd_and_hms(next_y, anchor_month, target_day, h, m, s)
                .single()
                .map(|d| d.with_timezone(&Utc))
        }
        RESET_METHOD_DAILY => Some(start_of_day_cst(now) + Duration::days(1)),
        _ => None,
    }
}

pub fn reset_type_from_method(
    plan_reset_method: Option<i16>,
    system_reset_method: i16,
) -> &'static str {
    let method = plan_reset_method.unwrap_or(system_reset_method);
    match method {
        RESET_METHOD_FIRST_DAY_MONTH => RESET_TYPE_FIRST_DAY_MONTH,
        RESET_METHOD_MONTHLY => RESET_TYPE_MONTHLY,
        RESET_METHOD_FIRST_DAY_YEAR => RESET_TYPE_FIRST_DAY_YEAR,
        RESET_METHOD_YEARLY => RESET_TYPE_YEARLY,
        RESET_METHOD_DAILY => RESET_TYPE_DAILY,
        _ => RESET_TYPE_MANUAL,
    }
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct TrafficResetLogFilter {
    pub user_id: Option<i64>,
    pub user_email: Option<String>,
    pub reset_type: Option<String>,
    pub trigger_source: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub per_page: Option<i64>,
    pub page: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficSnapshotDto {
    pub upload: i64,
    pub download: i64,
    pub total: i64,
    pub formatted: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficResetLogItemDto {
    pub id: i64,
    pub user_id: i64,
    pub user_email: String,
    pub reset_type: String,
    pub reset_type_name: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub reset_time: DateTime<Utc>,
    pub old_traffic: TrafficSnapshotDto,
    pub new_traffic: TrafficSnapshotDto,
    pub trigger_source: String,
    pub trigger_source_name: String,
    pub metadata: Option<Value>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficResetPaginationDto {
    pub current_page: i64,
    pub last_page: i64,
    pub per_page: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficResetLogsResponse {
    pub data: Vec<TrafficResetLogItemDto>,
    pub pagination: TrafficResetPaginationDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficResetStatsDto {
    pub total_resets: i64,
    pub auto_resets: i64,
    pub manual_resets: i64,
    pub cron_resets: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ManualTrafficResetRequest {
    pub user_id: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManualTrafficResetResult {
    pub user_id: i64,
    pub email: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub reset_time: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub next_reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserTrafficResetSummary {
    pub id: i64,
    pub email: String,
    pub reset_count: i32,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub last_reset_at: Option<DateTime<Utc>>,
    #[serde(with = "chrono::serde::ts_seconds_option")]
    pub next_reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserTrafficResetHistoryItem {
    pub id: i64,
    pub reset_type: String,
    pub reset_type_name: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub reset_time: DateTime<Utc>,
    pub old_traffic: TrafficSnapshotDto,
    pub trigger_source: String,
    pub trigger_source_name: String,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserTrafficResetHistoryResponse {
    pub user: UserTrafficResetSummary,
    pub history: Vec<UserTrafficResetHistoryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchResetReport {
    pub total_processed: usize,
    pub total_reset: usize,
    pub error_count: usize,
    pub reset_user_ids: Vec<i64>,
}

#[derive(Debug, Clone)]
pub struct NewTrafficResetLog {
    pub user_id: i64,
    pub reset_type: String,
    pub reset_time: DateTime<Utc>,
    pub old_upload: i64,
    pub old_download: i64,
    pub old_total: i64,
    pub new_upload: i64,
    pub new_download: i64,
    pub new_total: i64,
    pub trigger_source: String,
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct ResetUserRequest {
    pub user_id: i64,
    pub now: DateTime<Utc>,
    pub system_reset_method: i16,
    pub trigger_source: String,
    pub metadata: Option<Value>,
    /// When `true` (scheduled/cron resets), re-verifies inside the `FOR UPDATE` row lock
    /// that the user is still active, holds a valid plan, and `next_reset_at <= now`.
    pub require_due: bool,
}

#[derive(Debug, Clone)]
pub struct TrafficResetLogRowWithEmail {
    pub log: TrafficResetLog,
    pub user_email: String,
}

pub trait TrafficResetStore: Send + Sync {
    #[allow(clippy::type_complexity)]
    fn find_user_and_plan(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<(User, Option<Plan>)>>>;

    #[allow(clippy::type_complexity)]
    fn list_due_users(
        &self,
        now: DateTime<Utc>,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(User, Option<Plan>)>>>;

    fn apply_reset_tx(
        &self,
        user_id: i64,
        now: DateTime<Utc>,
        next_reset_at: Option<DateTime<Utc>>,
        log: NewTrafficResetLog,
    ) -> BoxFuture<'_, AppResult<User>>;

    /// Atomically locks the user row (`FOR UPDATE`), re-validates eligibility/due state,
    /// computes `old_upload`/`old_download`/`next_reset_at` from the locked snapshot,
    /// zeroes `u`/`d`, and records `v2_traffic_reset_logs` inside one transaction.
    /// Returns `Ok(None)` when `req.require_due` is true and the user is no longer due.
    fn perform_locked_reset_tx(
        &self,
        req: ResetUserRequest,
    ) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let Some((user, plan)) = self.find_user_and_plan(req.user_id).await? else {
                return if req.require_due {
                    Ok(None)
                } else {
                    Err(AppError::NotFound("用户不存在".to_string()))
                };
            };
            if !user.is_active(req.now) || plan.is_none() {
                return if req.require_due {
                    Ok(None)
                } else {
                    Err(AppError::business(
                        400,
                        400,
                        "该用户当前不可重置流量（账号未激活、已封禁或无有效套餐）",
                    ))
                };
            }
            if req.require_due && !user.next_reset_at.is_some_and(|nr| nr <= req.now) {
                return Ok(None);
            }
            let next_reset_at = plan.as_ref().and_then(|p| {
                calculate_next_reset_at(
                    p.reset_traffic_method,
                    req.system_reset_method,
                    user.expired_at,
                    req.now,
                )
            });
            let reset_type = plan
                .as_ref()
                .map(|p| reset_type_from_method(p.reset_traffic_method, req.system_reset_method))
                .unwrap_or(RESET_TYPE_MANUAL);
            let old_total = user.u.saturating_add(user.d);
            let log = NewTrafficResetLog {
                user_id: user.id,
                reset_type: reset_type.to_string(),
                reset_time: req.now,
                old_upload: user.u,
                old_download: user.d,
                old_total,
                new_upload: 0,
                new_download: 0,
                new_total: 0,
                trigger_source: req.trigger_source,
                metadata: req.metadata,
            };
            let updated = self
                .apply_reset_tx(user.id, req.now, next_reset_at, log)
                .await?;
            Ok(Some(updated))
        })
    }

    /// Atomically locks a small batch of due users (`ORDER BY id ASC FOR UPDATE`), re-validates
    /// due eligibility under lock, zeroes `u`/`d` in bulk via `UNNEST`, and bulk-inserts
    /// `v2_traffic_reset_logs` inside a single transaction.
    fn perform_locked_reset_batch_tx(
        &self,
        user_ids: &[i64],
        now: DateTime<Utc>,
        system_reset_method: i16,
        trigger_source: &str,
    ) -> BoxFuture<'_, AppResult<Vec<User>>> {
        let ids = user_ids.to_vec();
        let src = trigger_source.to_string();
        Box::pin(async move {
            let mut updated_users = Vec::with_capacity(ids.len());
            for uid in ids {
                if let Some(updated) = self
                    .perform_locked_reset_tx(ResetUserRequest {
                        user_id: uid,
                        now,
                        system_reset_method,
                        trigger_source: src.clone(),
                        metadata: None,
                        require_due: true,
                    })
                    .await?
                {
                    updated_users.push(updated);
                }
            }
            Ok(updated_users)
        })
    }

    fn clear_user_cache(&self, user_id: i64, token: &str) -> BoxFuture<'_, AppResult<()>>;

    fn clear_users_cache_batch(&self, items: &[(i64, String)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = items.to_vec();
        Box::pin(async move {
            for (uid, token) in &owned {
                let _ = self.clear_user_cache(*uid, token).await;
            }
            Ok(())
        })
    }

    fn query_logs(
        &self,
        filter: &TrafficResetLogFilter,
    ) -> BoxFuture<'_, AppResult<(Vec<TrafficResetLogRowWithEmail>, i64)>>;

    /// Manual log cleanup (admin "清理日志" button on the system-monitor
    /// page): how many `v2_traffic_reset_logs` rows fall inside the chosen
    /// range (`before = None` = every row). Only the flow records are ever
    /// counted/deleted — user traffic data itself is never touched.
    fn count_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>>;

    /// Manual log cleanup: delete the rows counted above, in chunks (same
    /// `ctid … LIMIT 5000` pattern as the daily `reset:log` pruning).
    /// Returns the deleted count.
    fn delete_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>>;

    fn count_stats_since(
        &self,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<TrafficResetStatsDto>>;

    fn list_user_history(
        &self,
        user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<TrafficResetLog>>>;
}

pub struct PgRedisTrafficResetStore {
    db: PgPool,
    redis: RuntimeRedisCache,
}

impl PgRedisTrafficResetStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self { db, redis }
    }
}

impl TrafficResetStore for PgRedisTrafficResetStore {
    fn find_user_and_plan(
        &self,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<(User, Option<Plan>)>>> {
        Box::pin(async move {
            let Some(user): Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?
            else {
                return Ok(None);
            };
            let plan = if let Some(plan_id) = user.plan_id {
                sqlx::query_as::<_, Plan>("SELECT * FROM v2_plan WHERE id = $1")
                    .bind(plan_id)
                    .fetch_optional(&self.db)
                    .await?
            } else {
                None
            };
            Ok(Some((user, plan)))
        })
    }

    fn list_due_users(
        &self,
        now: DateTime<Utc>,
        after_user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(User, Option<Plan>)>>> {
        Box::pin(async move {
            let users: Vec<User> = sqlx::query_as(
                r#"
                SELECT * FROM v2_user
                WHERE next_reset_at IS NOT NULL
                  AND next_reset_at <= $1
                  AND id > $2
                  AND banned = FALSE
                  AND plan_id IS NOT NULL
                  AND (expired_at IS NULL OR expired_at > $1)
                ORDER BY id ASC
                LIMIT $3
                "#,
            )
            .bind(now)
            .bind(after_user_id)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;

            let mut plan_ids: Vec<i64> = users.iter().filter_map(|u| u.plan_id).collect();
            plan_ids.sort_unstable();
            plan_ids.dedup();
            let plans_map: std::collections::HashMap<i64, Plan> = if plan_ids.is_empty() {
                std::collections::HashMap::new()
            } else {
                let plans: Vec<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = ANY($1)")
                    .bind(&plan_ids)
                    .fetch_all(&self.db)
                    .await?;
                plans.into_iter().map(|p| (p.id, p)).collect()
            };

            let mut out = Vec::with_capacity(users.len());
            for user in users {
                let plan = user.plan_id.and_then(|pid| plans_map.get(&pid).cloned());
                out.push((user, plan));
            }
            Ok(out)
        })
    }

    fn perform_locked_reset_tx(
        &self,
        req: ResetUserRequest,
    ) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let Some(locked_user): Option<User> =
                sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                    .bind(req.user_id)
                    .fetch_optional(&mut *tx)
                    .await?
            else {
                tx.rollback().await?;
                return if req.require_due {
                    Ok(None)
                } else {
                    Err(AppError::NotFound("用户不存在".to_string()))
                };
            };

            let plan: Option<Plan> = if let Some(pid) = locked_user.plan_id {
                sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                    .bind(pid)
                    .fetch_optional(&mut *tx)
                    .await?
            } else {
                None
            };

            if !locked_user.is_active(req.now) || plan.is_none() {
                tx.rollback().await?;
                return if req.require_due {
                    Ok(None)
                } else {
                    Err(AppError::business(
                        400,
                        400,
                        "该用户当前不可重置流量（账号未激活、已封禁或无有效套餐）",
                    ))
                };
            }

            if req.require_due && !locked_user.next_reset_at.is_some_and(|nr| nr <= req.now) {
                tx.rollback().await?;
                return Ok(None);
            }

            let next_reset_at = plan.as_ref().and_then(|p| {
                calculate_next_reset_at(
                    p.reset_traffic_method,
                    req.system_reset_method,
                    locked_user.expired_at,
                    req.now,
                )
            });
            let reset_type = plan
                .as_ref()
                .map(|p| reset_type_from_method(p.reset_traffic_method, req.system_reset_method))
                .unwrap_or(RESET_TYPE_MANUAL);

            let old_upload = locked_user.u;
            let old_download = locked_user.d;
            let old_total = old_upload.saturating_add(old_download);

            let updated: User = sqlx::query_as(
                r#"
                UPDATE v2_user
                SET u = 0,
                    d = 0,
                    last_reset_at = $1,
                    reset_count = reset_count + 1,
                    next_reset_at = $2,
                    updated_at = NOW()
                WHERE id = $3
                RETURNING *
                "#,
            )
            .bind(req.now)
            .bind(next_reset_at)
            .bind(locked_user.id)
            .fetch_one(&mut *tx)
            .await?;

            sqlx::query(
                r#"
                INSERT INTO v2_traffic_reset_logs (
                    user_id, reset_type, reset_time,
                    old_upload, old_download, old_total,
                    new_upload, new_download, new_total,
                    trigger_source, metadata, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, 0, 0, 0, $7, $8, NOW(), NOW())
                "#,
            )
            .bind(locked_user.id)
            .bind(reset_type)
            .bind(req.now)
            .bind(old_upload)
            .bind(old_download)
            .bind(old_total)
            .bind(&req.trigger_source)
            .bind(req.metadata.map(sqlx::types::Json))
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(Some(updated))
        })
    }

    fn perform_locked_reset_batch_tx(
        &self,
        user_ids: &[i64],
        now: DateTime<Utc>,
        system_reset_method: i16,
        trigger_source: &str,
    ) -> BoxFuture<'_, AppResult<Vec<User>>> {
        let mut sorted_ids = user_ids.to_vec();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();
        let src = trigger_source.to_string();
        Box::pin(async move {
            if sorted_ids.is_empty() {
                return Ok(Vec::new());
            }

            let mut tx = self.db.begin().await?;

            // 1. Lock all candidate rows in deterministic ascending ID order to prevent deadlocks.
            let locked_users: Vec<User> = sqlx::query_as(
                "SELECT * FROM v2_user WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE",
            )
            .bind(&sorted_ids)
            .fetch_all(&mut *tx)
            .await?;

            if locked_users.is_empty() {
                tx.rollback().await?;
                return Ok(Vec::new());
            }

            // 2. Batch-load referenced plans in one query.
            let mut plan_ids: Vec<i64> = locked_users.iter().filter_map(|u| u.plan_id).collect();
            plan_ids.sort_unstable();
            plan_ids.dedup();
            let plans_map: std::collections::HashMap<i64, Plan> = if plan_ids.is_empty() {
                std::collections::HashMap::new()
            } else {
                let plans: Vec<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = ANY($1)")
                    .bind(&plan_ids)
                    .fetch_all(&mut *tx)
                    .await?;
                plans.into_iter().map(|p| (p.id, p)).collect()
            };

            // 3. Re-validate active + plan + due status under the row locks and compute next schedules.
            let mut reset_uids = Vec::with_capacity(locked_users.len());
            let mut next_resets: Vec<Option<DateTime<Utc>>> =
                Vec::with_capacity(locked_users.len());
            let mut reset_types: Vec<String> = Vec::with_capacity(locked_users.len());
            let mut old_uploads = Vec::with_capacity(locked_users.len());
            let mut old_downloads = Vec::with_capacity(locked_users.len());
            let mut old_totals = Vec::with_capacity(locked_users.len());

            for locked in &locked_users {
                let Some(plan) = locked.plan_id.and_then(|pid| plans_map.get(&pid)) else {
                    continue;
                };
                if !locked.is_active(now) || !locked.next_reset_at.is_some_and(|nr| nr <= now) {
                    continue;
                }
                let next_reset = calculate_next_reset_at(
                    plan.reset_traffic_method,
                    system_reset_method,
                    locked.expired_at,
                    now,
                );
                let reset_type =
                    reset_type_from_method(plan.reset_traffic_method, system_reset_method);
                reset_uids.push(locked.id);
                next_resets.push(next_reset);
                reset_types.push(reset_type.to_string());
                old_uploads.push(locked.u);
                old_downloads.push(locked.d);
                old_totals.push(locked.u.saturating_add(locked.d));
            }

            if reset_uids.is_empty() {
                tx.rollback().await?;
                return Ok(Vec::new());
            }

            // 4. Bulk zero traffic & advance schedule via UNNEST in one UPDATE statement.
            let updated_users: Vec<User> = sqlx::query_as(
                r#"
                UPDATE v2_user AS u
                SET u = 0,
                    d = 0,
                    last_reset_at = $1,
                    reset_count = u.reset_count + 1,
                    next_reset_at = batch.next_reset_at,
                    updated_at = NOW()
                FROM UNNEST($2::bigint[], $3::timestamptz[]) AS batch(uid, next_reset_at)
                WHERE u.id = batch.uid
                RETURNING u.*
                "#,
            )
            .bind(now)
            .bind(&reset_uids)
            .bind(&next_resets)
            .fetch_all(&mut *tx)
            .await?;

            // 5. Bulk insert traffic reset audit logs in one INSERT statement.
            sqlx::query(
                r#"
                INSERT INTO v2_traffic_reset_logs (
                    user_id, reset_type, reset_time,
                    old_upload, old_download, old_total,
                    new_upload, new_download, new_total,
                    trigger_source, metadata, created_at, updated_at
                )
                SELECT
                    batch.uid, batch.rt, $1,
                    batch.ou, batch.od, batch.ot,
                    0, 0, 0,
                    $2, NULL, NOW(), NOW()
                FROM UNNEST(
                    $3::bigint[],
                    $4::text[],
                    $5::bigint[],
                    $6::bigint[],
                    $7::bigint[]
                ) AS batch(uid, rt, ou, od, ot)
                "#,
            )
            .bind(now)
            .bind(&src)
            .bind(&reset_uids)
            .bind(&reset_types)
            .bind(&old_uploads)
            .bind(&old_downloads)
            .bind(&old_totals)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(updated_users)
        })
    }

    fn apply_reset_tx(
        &self,
        user_id: i64,
        now: DateTime<Utc>,
        next_reset_at: Option<DateTime<Utc>>,
        log: NewTrafficResetLog,
    ) -> BoxFuture<'_, AppResult<User>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let updated: User = sqlx::query_as(
                r#"
                UPDATE v2_user
                SET u = 0,
                    d = 0,
                    last_reset_at = $1,
                    reset_count = reset_count + 1,
                    next_reset_at = $2,
                    updated_at = NOW()
                WHERE id = $3
                RETURNING *
                "#,
            )
            .bind(now)
            .bind(next_reset_at)
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;

            sqlx::query(
                r#"
                INSERT INTO v2_traffic_reset_logs (
                    user_id, reset_type, reset_time,
                    old_upload, old_download, old_total,
                    new_upload, new_download, new_total,
                    trigger_source, metadata, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
                "#,
            )
            .bind(log.user_id)
            .bind(&log.reset_type)
            .bind(log.reset_time)
            .bind(log.old_upload)
            .bind(log.old_download)
            .bind(log.old_total)
            .bind(log.new_upload)
            .bind(log.new_download)
            .bind(log.new_total)
            .bind(&log.trigger_source)
            .bind(log.metadata.map(sqlx::types::Json))
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(updated)
        })
    }

    fn clear_user_cache(&self, user_id: i64, token: &str) -> BoxFuture<'_, AppResult<()>> {
        let keys = vec![
            format!("user_traffic_{user_id}"),
            format!("user_reset_status_{user_id}"),
            format!("user_subscription_{token}"),
        ];
        Box::pin(async move {
            self.redis.del_many(&keys).await;
            Ok(())
        })
    }

    fn clear_users_cache_batch(&self, items: &[(i64, String)]) -> BoxFuture<'_, AppResult<()>> {
        let mut keys = Vec::with_capacity(items.len().saturating_mul(3));
        for (uid, token) in items {
            keys.push(format!("user_traffic_{uid}"));
            keys.push(format!("user_reset_status_{uid}"));
            keys.push(format!("user_subscription_{token}"));
        }
        Box::pin(async move {
            if !keys.is_empty() {
                self.redis.del_many(&keys).await;
            }
            Ok(())
        })
    }

    fn query_logs(
        &self,
        filter: &TrafficResetLogFilter,
    ) -> BoxFuture<'_, AppResult<(Vec<TrafficResetLogRowWithEmail>, i64)>> {
        let f = filter.clone();
        Box::pin(async move {
            let per_page = f.per_page.unwrap_or(20).clamp(1, 200);
            let page = f.page.unwrap_or(1).clamp(1, 100_000);
            let offset = page.saturating_sub(1).saturating_mul(per_page);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_traffic_reset_logs l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT l.id, l.user_id, l.reset_type, l.reset_time, l.old_upload, l.old_download, l.old_total, \
                 l.new_upload, l.new_download, l.new_total, l.trigger_source, l.metadata, l.created_at, l.updated_at, \
                 COALESCE(u.email, 'N/A') AS user_email \
                 FROM v2_traffic_reset_logs l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
            );

            macro_rules! push_filters {
                ($qb:expr) => {
                    if let Some(uid) = f.user_id {
                        $qb.push(" AND l.user_id = ");
                        $qb.push_bind(uid);
                    }
                    if let Some(ref email) = f.user_email {
                        let norm = crate::security::escape_like_pattern(&normalize_email(email));
                        if !norm.is_empty() {
                            $qb.push(" AND u.email LIKE ");
                            $qb.push_bind(format!("%{norm}%"));
                            $qb.push(" ESCAPE '\\'");
                        }
                    }
                    if let Some(ref rt) = f.reset_type {
                        if !rt.is_empty() {
                            $qb.push(" AND l.reset_type = ");
                            $qb.push_bind(rt.clone());
                        }
                    }
                    if let Some(ref src) = f.trigger_source {
                        if !src.is_empty() {
                            $qb.push(" AND l.trigger_source = ");
                            $qb.push_bind(src.clone());
                        }
                    }
                    if let Some(ref sd) = f.start_date {
                        if let Ok(d) = NaiveDate::parse_from_str(sd.trim(), "%Y-%m-%d") {
                            // Date args are Shanghai calendar days.
                            if let Some(ts) = d
                                .and_hms_opt(0, 0, 0)
                                .and_then(|dt| dt.and_local_timezone(CST).single())
                                .map(|d| d.with_timezone(&Utc))
                            {
                                $qb.push(" AND l.reset_time >= ");
                                $qb.push_bind(ts);
                            }
                        }
                    }
                    if let Some(ref ed) = f.end_date {
                        if let Ok(d) = NaiveDate::parse_from_str(ed.trim(), "%Y-%m-%d") {
                            if let Some(ts) = d
                                .and_hms_opt(23, 59, 59)
                                .and_then(|dt| dt.and_local_timezone(CST).single())
                                .map(|d| d.with_timezone(&Utc))
                            {
                                $qb.push(" AND l.reset_time <= ");
                                $qb.push_bind(ts);
                            }
                        }
                    }
                };
            }

            push_filters!(count_qb);
            push_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;

            data_qb.push(" ORDER BY l.reset_time DESC, l.id DESC LIMIT ");
            data_qb.push_bind(per_page);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct JoinedRow {
                id: i64,
                user_id: i64,
                reset_type: String,
                reset_time: DateTime<Utc>,
                old_upload: i64,
                old_download: i64,
                old_total: i64,
                new_upload: i64,
                new_download: i64,
                new_total: i64,
                trigger_source: String,
                metadata: Option<sqlx::types::Json<Value>>,
                created_at: DateTime<Utc>,
                updated_at: DateTime<Utc>,
                user_email: String,
            }

            let rows: Vec<JoinedRow> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| TrafficResetLogRowWithEmail {
                    log: TrafficResetLog {
                        id: r.id,
                        user_id: r.user_id,
                        reset_type: r.reset_type,
                        reset_time: r.reset_time,
                        old_upload: r.old_upload,
                        old_download: r.old_download,
                        old_total: r.old_total,
                        new_upload: r.new_upload,
                        new_download: r.new_download,
                        new_total: r.new_total,
                        trigger_source: r.trigger_source,
                        metadata: r.metadata,
                        created_at: r.created_at,
                        updated_at: r.updated_at,
                    },
                    user_email: r.user_email,
                })
                .collect();

            Ok((items, total))
        })
    }

    fn count_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            let count: i64 =
                match before {
                    Some(cutoff) => sqlx::query_scalar(
                        "SELECT COUNT(*)::BIGINT FROM v2_traffic_reset_logs WHERE reset_time < $1",
                    )
                    .bind(cutoff)
                    .fetch_one(&db)
                    .await?,
                    None => {
                        sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_traffic_reset_logs")
                            .fetch_one(&db)
                            .await?
                    }
                };
            Ok(count.max(0) as u64)
        })
    }

    fn delete_logs_before(&self, before: Option<DateTime<Utc>>) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            // Chunked delete, same `ctid … LIMIT 5000` pattern as the daily
            // `reset:log` pruning, so a big table never trips
            // `statement_timeout = 25s`. Only the flow records are deleted;
            // user traffic data itself is never touched.
            let mut total = 0_u64;
            for _ in 0..200 {
                let deleted = match before {
                    Some(cutoff) => {
                        sqlx::query(
                            "DELETE FROM v2_traffic_reset_logs WHERE ctid IN (SELECT ctid FROM v2_traffic_reset_logs WHERE reset_time < $1 LIMIT 5000)",
                        )
                        .bind(cutoff)
                        .execute(&db)
                        .await?
                        .rows_affected()
                    }
                    None => {
                        sqlx::query(
                            "DELETE FROM v2_traffic_reset_logs WHERE ctid IN (SELECT ctid FROM v2_traffic_reset_logs LIMIT 5000)",
                        )
                        .execute(&db)
                        .await?
                        .rows_affected()
                    }
                };
                total = total.saturating_add(deleted);
                if deleted < 5000 {
                    break;
                }
            }
            Ok(total)
        })
    }

    fn count_stats_since(
        &self,
        since: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<TrafficResetStatsDto>> {
        Box::pin(async move {
            let (total_resets, auto_resets, manual_resets, cron_resets): (i64, i64, i64, i64) =
                sqlx::query_as(
                    r#"
                    SELECT
                        COUNT(*)::BIGINT,
                        COUNT(*) FILTER (WHERE trigger_source = 'auto')::BIGINT,
                        COUNT(*) FILTER (WHERE trigger_source = 'manual')::BIGINT,
                        COUNT(*) FILTER (WHERE trigger_source = 'cron')::BIGINT
                    FROM v2_traffic_reset_logs
                    WHERE reset_time >= $1
                    "#,
                )
                .bind(since)
                .fetch_one(&self.db)
                .await?;
            Ok(TrafficResetStatsDto {
                total_resets,
                auto_resets,
                manual_resets,
                cron_resets,
            })
        })
    }

    fn list_user_history(
        &self,
        user_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<TrafficResetLog>>> {
        Box::pin(async move {
            let rows: Vec<TrafficResetLog> = sqlx::query_as(
                "SELECT * FROM v2_traffic_reset_logs WHERE user_id = $1 ORDER BY reset_time DESC, id DESC LIMIT $2",
            )
            .bind(user_id)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }
}

#[derive(Clone)]
pub struct TrafficResetService {
    store: Arc<dyn TrafficResetStore>,
    settings: SettingService,
}

impl TrafficResetService {
    pub fn new(store: Arc<dyn TrafficResetStore>, settings: SettingService) -> Self {
        Self { store, settings }
    }

    pub fn from_pg_redis(db: PgPool, redis: RuntimeRedisCache, settings: SettingService) -> Self {
        Self::new(Arc::new(PgRedisTrafficResetStore::new(db, redis)), settings)
    }

    async fn system_reset_method(&self) -> AppResult<i16> {
        let raw = self
            .settings
            .get_i64("reset_traffic_method", i64::from(RESET_METHOD_MONTHLY))
            .await?;
        Ok(i16::try_from(raw).unwrap_or(RESET_METHOD_MONTHLY))
    }

    pub fn should_reset(user: &User, plan: Option<&Plan>, now: DateTime<Utc>) -> bool {
        if !user.is_active(now) || plan.is_none() {
            return false;
        }
        user.next_reset_at.is_some_and(|next| next <= now)
    }

    pub async fn perform_reset(
        &self,
        user: &User,
        _plan: Option<&Plan>,
        trigger_source: &str,
        metadata: Option<Value>,
        now: DateTime<Utc>,
    ) -> AppResult<User> {
        let sys_method = self.system_reset_method().await?;
        let updated = self
            .store
            .perform_locked_reset_tx(ResetUserRequest {
                user_id: user.id,
                now,
                system_reset_method: sys_method,
                trigger_source: trigger_source.to_string(),
                metadata,
                require_due: false,
            })
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;
        let _ = self
            .store
            .clear_user_cache(updated.id, &updated.token)
            .await;
        Ok(updated)
    }

    pub async fn perform_due_reset(
        &self,
        user_id: i64,
        trigger_source: &str,
        metadata: Option<Value>,
        now: DateTime<Utc>,
    ) -> AppResult<Option<User>> {
        let sys_method = self.system_reset_method().await?;
        let Some(updated) = self
            .store
            .perform_locked_reset_tx(ResetUserRequest {
                user_id,
                now,
                system_reset_method: sys_method,
                trigger_source: trigger_source.to_string(),
                metadata,
                require_due: true,
            })
            .await?
        else {
            return Ok(None);
        };
        let _ = self
            .store
            .clear_user_cache(updated.id, &updated.token)
            .await;
        Ok(Some(updated))
    }

    pub async fn manual_reset(
        &self,
        req: &ManualTrafficResetRequest,
        admin_id: i64,
    ) -> AppResult<ManualTrafficResetResult> {
        let now = Utc::now();
        let sys_method = self.system_reset_method().await?;
        let metadata = req.reason.as_ref().map(|reason| {
            serde_json::json!({
                "reason": reason,
                "admin_id": admin_id,
            })
        });

        let updated = self
            .store
            .perform_locked_reset_tx(ResetUserRequest {
                user_id: req.user_id,
                now,
                system_reset_method: sys_method,
                trigger_source: SOURCE_MANUAL.to_string(),
                metadata,
                require_due: false,
            })
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;
        let _ = self
            .store
            .clear_user_cache(updated.id, &updated.token)
            .await;
        Ok(ManualTrafficResetResult {
            user_id: updated.id,
            email: updated.email,
            reset_time: now,
            next_reset_at: updated.next_reset_at,
        })
    }

    pub async fn batch_check_reset(
        &self,
        batch_size: i64,
        now: DateTime<Utc>,
    ) -> AppResult<BatchResetReport> {
        let limit = batch_size.clamp(1, 1000);
        let sys_method = self.system_reset_method().await?;
        let mut after_id = 0i64;
        let mut total_processed = 0usize;
        let mut total_reset = 0usize;
        let mut error_count = 0usize;
        let mut reset_user_ids = Vec::new();

        loop {
            let batch = self.store.list_due_users(now, after_id, limit).await?;
            if batch.is_empty() {
                break;
            }
            let mut due_ids = Vec::with_capacity(batch.len());
            for (user, plan) in batch {
                after_id = user.id;
                total_processed += 1;
                if Self::should_reset(&user, plan.as_ref(), now) {
                    due_ids.push(user.id);
                }
            }

            // Commit resets in small 100-user transactions to cut round-trips/WAL syncs while
            // keeping lock scopes short; fall back to single-user isolation on chunk errors.
            for chunk in due_ids.chunks(TRAFFIC_RESET_TX_CHUNK_SIZE) {
                match self
                    .store
                    .perform_locked_reset_batch_tx(chunk, now, sys_method, SOURCE_CRON)
                    .await
                {
                    Ok(updated_users) => {
                        if !updated_users.is_empty() {
                            let cache_items: Vec<(i64, String)> = updated_users
                                .iter()
                                .map(|u| (u.id, u.token.clone()))
                                .collect();
                            let _ = self.store.clear_users_cache_batch(&cache_items).await;
                            total_reset += updated_users.len();
                            reset_user_ids.extend(updated_users.into_iter().map(|u| u.id));
                        }
                    }
                    Err(batch_err) => {
                        error!(chunk_size = chunk.len(), error = %batch_err, detail = %batch_err.log_detail(), "Batch traffic reset chunk failed; falling back to per-user isolation");
                        for &uid in chunk {
                            match self.perform_due_reset(uid, SOURCE_CRON, None, now).await {
                                Ok(Some(_)) => {
                                    total_reset += 1;
                                    reset_user_ids.push(uid);
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    error_count += 1;
                                    error!(user_id = uid, error = %err, detail = %err.log_detail(), "Failed to reset user traffic in cron batch");
                                }
                            }
                        }
                    }
                }
            }
        }

        // Always logged, including the all-failed path (total_reset == 0):
        // a batch that resets nothing must still leave a summary line, or
        // a run where every item failed looks like a run that did nothing.
        info!(
            total_processed,
            total_reset, error_count, "Batch traffic reset completed"
        );
        Ok(BatchResetReport {
            total_processed,
            total_reset,
            error_count,
            reset_user_ids,
        })
    }

    pub async fn list_logs(
        &self,
        filter: &TrafficResetLogFilter,
    ) -> AppResult<TrafficResetLogsResponse> {
        let per_page = filter.per_page.unwrap_or(20).clamp(1, 200);
        let current_page = filter.page.unwrap_or(1).clamp(1, 100_000);
        let (rows, total) = self.store.query_logs(filter).await?;
        let last_page = (total.max(0).saturating_add(per_page - 1) / per_page).max(1);

        let data = rows
            .into_iter()
            .map(|r| TrafficResetLogItemDto {
                id: r.log.id,
                user_id: r.log.user_id,
                user_email: r.user_email,
                reset_type_name: reset_type_display_name(&r.log.reset_type).to_string(),
                reset_type: r.log.reset_type,
                reset_time: r.log.reset_time,
                old_traffic: TrafficSnapshotDto {
                    upload: r.log.old_upload,
                    download: r.log.old_download,
                    total: r.log.old_total,
                    formatted: format_traffic_bytes(r.log.old_total),
                },
                new_traffic: TrafficSnapshotDto {
                    upload: r.log.new_upload,
                    download: r.log.new_download,
                    total: r.log.new_total,
                    formatted: format_traffic_bytes(r.log.new_total),
                },
                trigger_source_name: trigger_source_display_name(&r.log.trigger_source).to_string(),
                trigger_source: r.log.trigger_source,
                metadata: r.log.metadata.map(|j| j.0),
                created_at: r.log.created_at,
            })
            .collect();

        Ok(TrafficResetLogsResponse {
            data,
            pagination: TrafficResetPaginationDto {
                current_page,
                last_page,
                per_page,
                total,
            },
        })
    }

    /// Manual log cleanup (admin "清理日志" button on the system-monitor
    /// page). `dry_run` only counts the matching rows (preview); otherwise
    /// the rows are deleted in chunks. Only the `v2_traffic_reset_logs`
    /// flow records are ever deleted — user traffic data itself is never
    /// touched.
    pub async fn cleanup_logs(&self, req: &LogCleanupRequest) -> AppResult<LogCleanupResultDto> {
        let cutoff = req.range.cutoff(Utc::now());
        let matched = self.store.count_logs_before(cutoff).await?;
        let deleted = if req.dry_run {
            0
        } else {
            self.store.delete_logs_before(cutoff).await?
        };
        Ok(LogCleanupResultDto { matched, deleted })
    }

    pub async fn get_stats(&self, days: i64) -> AppResult<TrafficResetStatsDto> {
        let clamped_days = days.clamp(1, 365);
        let now = Utc::now();
        // Stats window starts at Shanghai midnight `days` ago.
        let since = start_of_day_cst(now - Duration::days(clamped_days));
        self.store.count_stats_since(since).await
    }

    pub async fn get_user_history(
        &self,
        user_id: i64,
        limit: i64,
    ) -> AppResult<UserTrafficResetHistoryResponse> {
        let Some((user, _)) = self.store.find_user_and_plan(user_id).await? else {
            return Err(AppError::NotFound("用户不存在".to_string()));
        };
        let clamped = limit.clamp(1, 50);
        let logs = self.store.list_user_history(user_id, clamped).await?;
        let history = logs
            .into_iter()
            .map(|log| UserTrafficResetHistoryItem {
                id: log.id,
                reset_type_name: reset_type_display_name(&log.reset_type).to_string(),
                reset_type: log.reset_type,
                reset_time: log.reset_time,
                old_traffic: TrafficSnapshotDto {
                    upload: log.old_upload,
                    download: log.old_download,
                    total: log.old_total,
                    formatted: format_traffic_bytes(log.old_total),
                },
                trigger_source_name: trigger_source_display_name(&log.trigger_source).to_string(),
                trigger_source: log.trigger_source,
                metadata: log.metadata.map(|j| j.0),
            })
            .collect();

        Ok(UserTrafficResetHistoryResponse {
            user: UserTrafficResetSummary {
                id: user.id,
                email: user.email,
                reset_count: user.reset_count,
                last_reset_at: user.last_reset_at,
                next_reset_at: user.next_reset_at,
            },
            history,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monthly_yearly_daily_and_never_reset_calculations_are_exact() {
        let expired = Utc.with_ymd_and_hms(2027, 1, 31, 15, 30, 0).unwrap();
        let now_jan = Utc.with_ymd_and_hms(2026, 1, 31, 16, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_MONTHLY), 0, Some(expired), now_jan),
            Some(Utc.with_ymd_and_hms(2026, 2, 28, 15, 30, 0).unwrap())
        );

        let now_dec = Utc.with_ymd_and_hms(2026, 12, 31, 16, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_MONTHLY), 0, Some(expired), now_dec),
            Some(Utc.with_ymd_and_hms(2027, 1, 31, 15, 30, 0).unwrap())
        );

        let leap_exp = Utc.with_ymd_and_hms(2028, 2, 29, 8, 0, 0).unwrap();
        let now_leap = Utc.with_ymd_and_hms(2028, 2, 29, 9, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_YEARLY), 1, Some(leap_exp), now_leap),
            Some(Utc.with_ymd_and_hms(2029, 2, 28, 8, 0, 0).unwrap())
        );
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_DAILY), 1, Some(leap_exp), now_leap),
            // CST 2028-02-29 17:00 → next Shanghai midnight = UTC 2028-02-29 16:00
            // (UTC math would give UTC 2028-03-01 00:00).
            Some(Utc.with_ymd_and_hms(2028, 2, 29, 16, 0, 0).unwrap())
        );
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_NEVER), 1, Some(leap_exp), now_leap),
            None
        );
        assert_eq!(format_traffic_bytes(1_610_612_736), "1.5 GB");
    }

    #[test]
    fn reset_dates_use_shanghai_calendar_not_utc() {
        // UTC 2026-12-09 18:00 = CST 2026-12-10 02:00: the next month's 1st
        // 00:00 Shanghai is UTC 2026-12-31 16:00 (UTC math: 2027-01-01 00:00Z).
        let now = Utc.with_ymd_and_hms(2026, 12, 9, 18, 0, 0).unwrap();
        let expired = Utc.with_ymd_and_hms(2027, 6, 15, 12, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_FIRST_DAY_MONTH), 0, Some(expired), now),
            Some(Utc.with_ymd_and_hms(2026, 12, 31, 16, 0, 0).unwrap())
        );
        // Anchor day differs between frames: expired UTC 2026-02-28 20:00 is
        // CST 2026-03-01 04:00, so the Shanghai anchor day is 1, not 28.
        // now = UTC 2026-03-10 00:00 (CST 03-10 08:00): current-month target
        // CST 03-01 04:00 has passed → next is CST 04-01 04:00 = UTC 03-31 20:00
        // (UTC math would give 2026-03-28 20:00Z).
        let expired2 = Utc.with_ymd_and_hms(2026, 2, 28, 20, 0, 0).unwrap();
        let now2 = Utc.with_ymd_and_hms(2026, 3, 10, 0, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_at(Some(RESET_METHOD_MONTHLY), 0, Some(expired2), now2),
            Some(Utc.with_ymd_and_hms(2026, 3, 31, 20, 0, 0).unwrap())
        );
    }
}
