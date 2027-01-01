use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Plan, TrafficResetLog, User};
use crate::redis_pool::RuntimeRedisCache;
use crate::services::statistical::start_of_day_cst;
use crate::services::telegram_suite::service::CST;
use crate::settings::SettingService;

pub const RESET_METHOD_FIRST_DAY_MONTH: i16 = 0;
pub const RESET_METHOD_MONTHLY: i16 = 1;
pub const RESET_METHOD_NEVER: i16 = 2;
pub const RESET_METHOD_FIRST_DAY_YEAR: i16 = 3;
pub const RESET_METHOD_YEARLY: i16 = 4;
/// Daily reset (resets at next CST 00:00:00, same rule as the admin
/// calculator `traffic_reset_admin::calculate_next_reset_at`).
pub const RESET_METHOD_DAILY: i16 = 5;

pub const SOURCE_ORDER: &str = "order";
pub const SOURCE_GIFT_CARD: &str = "gift_card";
pub const SOURCE_AUTO: &str = "auto";
pub const SOURCE_MANUAL: &str = "manual";
pub const SOURCE_CRON: &str = "cron";

/// Formats byte count into a human-readable traffic string (`Helper::trafficConvert`), using pure integer arithmetic.
pub fn format_traffic_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    const KB: i64 = 1_024;
    const MB: i64 = 1_048_576;
    const GB: i64 = 1_073_741_824;
    const TB: i64 = 1_099_511_627_776;

    let (unit, div) = if bytes >= TB {
        ("TB", TB)
    } else if bytes >= GB {
        ("GB", GB)
    } else if bytes >= MB {
        ("MB", MB)
    } else if bytes >= KB {
        ("KB", KB)
    } else {
        return format!("{bytes} B");
    };

    let scaled = ((i128::from(bytes) * 100 + i128::from(div / 2)) / i128::from(div)) as i64;
    format!("{}.{:02} {unit}", scaled / 100, scaled % 100)
}

pub fn reset_type_display_name(reset_type: &str) -> &'static str {
    match reset_type {
        "first_day_month" => "每月1号重置",
        "monthly" => "按月重置",
        "first_day_year" => "每年1月1日重置",
        "yearly" => "按年重置",
        "daily" => "按日重置",
        "manual" => "手动重置",
        _ => "其他重置",
    }
}

pub fn trigger_source_display_name(source: &str) -> &'static str {
    match source {
        "auto" => "自动重置",
        "manual" => "手动重置",
        "cron" => "定时任务",
        "order" => "订单购买",
        "gift_card" => "礼品卡兑换",
        "user_access" => "用户访问",
        _ => "系统触发",
    }
}

/// Returns the number of days in `(year, month)` (`1..=12`) without `.expect()` panics (`M12`).
pub fn days_in_month(year: i32, month: u32) -> u32 {
    let clamped_month = month.clamp(1, 12);
    let (next_y, next_m) = if clamped_month == 12 {
        (year.saturating_add(1), 1)
    } else {
        (year, clamped_month + 1)
    };
    match (
        NaiveDate::from_ymd_opt(next_y, next_m, 1),
        NaiveDate::from_ymd_opt(year, clamped_month, 1),
    ) {
        (Some(first_of_next), Some(first_of_curr)) => {
            (first_of_next - first_of_curr).num_days().max(28) as u32
        }
        _ => match clamped_month {
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            _ => 31,
        },
    }
}

/// Adds `months` calendar months to `dt`, clamping the day to the target month's last day
/// (e.g. Jan 31 + 1 month -> Feb 28/29). Month arithmetic is done on the
/// Asia/Shanghai wall clock, matching the original PHP
/// `Carbon::createFromTimestamp($ts)->addMonths($months)` (app timezone
/// Asia/Shanghai, Carbon 3 default clamp); the result is stored in UTC.
pub fn add_months_clamped(dt: DateTime<Utc>, months: u32) -> DateTime<Utc> {
    let local = dt.with_timezone(&CST);
    let capped_months = months.min(1200);
    let total_months =
        (local.year() as i64) * 12 + (local.month0() as i64) + i64::from(capped_months);
    let target_year = i32::try_from(total_months.div_euclid(12)).unwrap_or(9999);
    let target_month = (total_months.rem_euclid(12) as u32) + 1;
    let max_day = days_in_month(target_year, target_month);
    let target_day = local.day().min(max_day);

    CST.with_ymd_and_hms(
        target_year,
        target_month,
        target_day,
        local.hour(),
        local.minute(),
        local.second(),
    )
    .single()
    .map(|d| d.with_timezone(&Utc))
    .unwrap_or(dt)
}

/// Resolves effective reset method (`plan.reset_traffic_method` falling back to system default).
pub fn resolve_reset_method(plan_method: Option<i16>, system_default: i16) -> i16 {
    plan_method.unwrap_or(system_default)
}

/// Maps reset method code to `v2_traffic_reset_logs.reset_type` string.
pub fn reset_type_from_plan(plan: Option<&Plan>, system_default: i16) -> &'static str {
    let Some(plan) = plan else {
        return "manual";
    };
    match resolve_reset_method(plan.reset_traffic_method, system_default) {
        RESET_METHOD_FIRST_DAY_MONTH => "first_day_month",
        RESET_METHOD_MONTHLY => "monthly",
        RESET_METHOD_FIRST_DAY_YEAR => "first_day_year",
        RESET_METHOD_YEARLY => "yearly",
        RESET_METHOD_DAILY => "daily",
        _ => "manual",
    }
}

/// Calculates the next scheduled traffic reset timestamp (`TrafficResetService::calculateNextResetTime`).
/// Calendar math is in Shanghai time (the original: `Carbon::now(config('app.timezone'))`
/// and the anchor taken from `expired_at` in Shanghai); the returned instant is
/// a UTC timestamp, so storage stays UTC.
pub fn calculate_next_reset_time(
    user: &User,
    plan: Option<&Plan>,
    system_default: i16,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let method = resolve_reset_method(plan?.reset_traffic_method, system_default);
    next_reset_at(method, user.expired_at?, now, false)
}

/// Shanghai had historical clock changes. The admin calculator advances to
/// the next period on an ambiguous or missing anchor, the user one returns None.
pub(super) fn next_reset_at(
    method: i16,
    expired_at: DateTime<Utc>,
    now: DateTime<Utc>,
    skip_missing_anchor: bool,
) -> Option<DateTime<Utc>> {
    let local = now.with_timezone(&CST);
    let year = local.year();
    let month = local.month();
    let next_month = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    match method {
        RESET_METHOD_FIRST_DAY_MONTH | RESET_METHOD_FIRST_DAY_YEAR => {
            let (y, m) = if method == RESET_METHOD_FIRST_DAY_MONTH {
                next_month
            } else {
                (year + 1, 1)
            };
            CST.with_ymd_and_hms(y, m, 1, 0, 0, 0)
                .single()
                .map(|d| d.with_timezone(&Utc))
        }
        RESET_METHOD_MONTHLY | RESET_METHOD_YEARLY => {
            let anchor = expired_at.with_timezone(&CST);
            let at = |y, m| {
                let day = anchor.day().min(days_in_month(y, m));
                CST.with_ymd_and_hms(y, m, day, anchor.hour(), anchor.minute(), anchor.second())
                    .single()
                    .map(|d| d.with_timezone(&Utc))
            };
            let (this_month, (y, m)) = if method == RESET_METHOD_MONTHLY {
                (month, next_month)
            } else {
                (anchor.month(), (year + 1, anchor.month()))
            };
            match at(year, this_month) {
                Some(target) if target > now => Some(target),
                None if !skip_missing_anchor => None,
                _ => at(y, m),
            }
        }
        RESET_METHOD_DAILY => start_of_day_cst(now).checked_add_signed(Duration::days(1)),
        _ => None,
    }
}

/// Calculates remaining days until the next traffic reset (`UserService::getResetDay`), rounded up.
pub fn calculate_reset_day(
    user: &User,
    plan: Option<&Plan>,
    system_default: i16,
    now: DateTime<Utc>,
) -> Option<i64> {
    let next = calculate_next_reset_time(user, plan, system_default, now)?;
    let diff = next.timestamp() - now.timestamp();
    if diff <= 0 {
        Some(0)
    } else {
        Some((diff + 86_399) / 86_400)
    }
}

/// Resets `user.u`/`user.d` inside an existing PostgreSQL transaction and records a `v2_traffic_reset_logs` row.
pub async fn reset_user_traffic_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    user: &mut User,
    plan: Option<&Plan>,
    system_default: i16,
    trigger_source: &str,
    now: DateTime<Utc>,
) -> AppResult<()> {
    let old_upload = user.u;
    let old_download = user.d;
    let old_total = old_upload.saturating_add(old_download);
    let next_reset = calculate_next_reset_time(user, plan, system_default, now);
    let reset_type = reset_type_from_plan(plan, system_default);

    user.u = 0;
    user.d = 0;
    user.last_reset_at = Some(now);
    user.reset_count = user.reset_count.saturating_add(1);
    user.next_reset_at = next_reset;

    sqlx::query(
        r#"
        INSERT INTO v2_traffic_reset_logs (
            user_id, reset_type, reset_time,
            old_upload, old_download, old_total,
            new_upload, new_download, new_total,
            trigger_source, metadata, created_at, updated_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, 0, 0, 0, $7, NULL, $3, $3)
        "#,
    )
    .bind(user.id)
    .bind(reset_type)
    .bind(now)
    .bind(old_upload)
    .bind(old_download)
    .bind(old_total)
    .bind(trigger_source)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

// =============================================================================
// Admin & Scheduled TrafficResetService DTOs & Service Implementation
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TrafficResetLogFilter {
    pub user_id: Option<i64>,
    pub user_email: Option<String>,
    pub reset_type: Option<String>,
    pub trigger_source: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub page: Option<i64>,
    pub per_page: Option<i64>,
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
    pub reset_time: i64,
    pub old_traffic: TrafficSnapshotDto,
    pub new_traffic: TrafficSnapshotDto,
    pub trigger_source: String,
    pub trigger_source_name: String,
    pub metadata: Option<Value>,
    pub created_at: i64,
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

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserTrafficResetBriefDto {
    pub id: i64,
    pub email: String,
    pub reset_count: i32,
    pub last_reset_at: Option<i64>,
    pub next_reset_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UserTrafficResetHistoryResponse {
    pub user: UserTrafficResetBriefDto,
    pub history: Vec<TrafficResetLogItemDto>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct ManualTrafficResetRequest {
    pub user_id: i64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ManualTrafficResetResult {
    pub user_id: i64,
    pub email: String,
    pub reset_time: i64,
    pub next_reset_at: Option<i64>,
}

#[derive(Clone)]
pub struct TrafficResetService {
    db: PgPool,
    redis: RuntimeRedisCache,
    settings: SettingService,
}

impl TrafficResetService {
    pub fn from_pg_redis(db: PgPool, redis: RuntimeRedisCache, settings: SettingService) -> Self {
        Self {
            db,
            redis,
            settings,
        }
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        Self {
            db,
            redis: RuntimeRedisCache::disabled(),
            settings,
        }
    }

    pub async fn list_logs(
        &self,
        filter: &TrafficResetLogFilter,
    ) -> AppResult<TrafficResetLogsResponse> {
        let page = filter.page.unwrap_or(1).clamp(1, 100_000);
        let per_page = filter.per_page.unwrap_or(20).clamp(1, 200);
        let offset = page.saturating_sub(1).saturating_mul(per_page);

        let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT COUNT(*)::bigint FROM v2_traffic_reset_logs l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
        );
        let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT l.*, COALESCE(u.email, 'N/A') AS user_email \
             FROM v2_traffic_reset_logs l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
        );

        if let Some(uid) = filter.user_id {
            count_qb.push(" AND l.user_id = ").push_bind(uid);
            data_qb.push(" AND l.user_id = ").push_bind(uid);
        }
        if let Some(ref email) = filter.user_email
            && !email.trim().is_empty()
        {
            let pat = format!(
                "%{}%",
                crate::security::escape_like_pattern(&email.trim().to_lowercase())
            );
            count_qb
                .push(" AND u.email ILIKE ")
                .push_bind(pat.clone())
                .push(" ESCAPE '\\'");
            data_qb
                .push(" AND u.email ILIKE ")
                .push_bind(pat)
                .push(" ESCAPE '\\'");
        }
        if let Some(ref rtype) = filter.reset_type
            && !rtype.trim().is_empty()
        {
            count_qb
                .push(" AND l.reset_type = ")
                .push_bind(rtype.trim().to_string());
            data_qb
                .push(" AND l.reset_type = ")
                .push_bind(rtype.trim().to_string());
        }
        if let Some(ref src) = filter.trigger_source
            && !src.trim().is_empty()
        {
            count_qb
                .push(" AND l.trigger_source = ")
                .push_bind(src.trim().to_string());
            data_qb
                .push(" AND l.trigger_source = ")
                .push_bind(src.trim().to_string());
        }

        let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
        data_qb
            .push(" ORDER BY l.reset_time DESC, l.id DESC LIMIT ")
            .push_bind(per_page)
            .push(" OFFSET ")
            .push_bind(offset);

        #[derive(sqlx::FromRow)]
        struct JoinedResetLog {
            #[sqlx(flatten)]
            log: TrafficResetLog,
            user_email: String,
        }
        let rows: Vec<JoinedResetLog> = data_qb.build_query_as().fetch_all(&self.db).await?;
        let data = rows
            .into_iter()
            .map(|r| Self::format_log_item(&r.log, r.user_email))
            .collect();

        Ok(TrafficResetLogsResponse {
            data,
            pagination: TrafficResetPaginationDto {
                current_page: page,
                last_page: crate::services::last_page(total, per_page),
                per_page,
                total,
            },
        })
    }

    pub async fn get_stats(&self, days: i64) -> AppResult<TrafficResetStatsDto> {
        let safe_days = days.clamp(1, 365);
        let start = Utc::now() - Duration::days(safe_days);
        let row: (i64, i64, i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*)::bigint,
                COUNT(*) FILTER (WHERE trigger_source = 'auto')::bigint,
                COUNT(*) FILTER (WHERE trigger_source = 'manual')::bigint,
                COUNT(*) FILTER (WHERE trigger_source = 'cron')::bigint
            FROM v2_traffic_reset_logs
            WHERE reset_time >= $1
            "#,
        )
        .bind(start)
        .fetch_one(&self.db)
        .await?;

        Ok(TrafficResetStatsDto {
            total_resets: row.0,
            auto_resets: row.1,
            manual_resets: row.2,
            cron_resets: row.3,
        })
    }

    pub async fn get_user_history(
        &self,
        user_id: i64,
        limit: i64,
    ) -> AppResult<UserTrafficResetHistoryResponse> {
        let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;

        let logs: Vec<TrafficResetLog> = sqlx::query_as(
            r#"
            SELECT * FROM v2_traffic_reset_logs
            WHERE user_id = $1
            ORDER BY reset_time DESC
            LIMIT $2
            "#,
        )
        .bind(user_id)
        .bind(limit.clamp(1, 50))
        .fetch_all(&self.db)
        .await?;

        let history = logs
            .iter()
            .map(|l| Self::format_log_item(l, user.email.clone()))
            .collect();

        Ok(UserTrafficResetHistoryResponse {
            user: UserTrafficResetBriefDto {
                id: user.id,
                email: user.email,
                reset_count: user.reset_count,
                last_reset_at: user.last_reset_at.map(|t| t.timestamp()),
                next_reset_at: user.next_reset_at.map(|t| t.timestamp()),
            },
            history,
        })
    }

    pub async fn manual_reset(
        &self,
        req: &ManualTrafficResetRequest,
        admin_id: i64,
    ) -> AppResult<ManualTrafficResetResult> {
        let system_default = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        let now = Utc::now();
        let mut tx = self.db.begin().await?;

        let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(req.user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::NotFound("用户不存在".to_string()))?;

        if !user.is_active(now) {
            return Err(AppError::business(400, 400, "该用户当前无法重置流量"));
        }

        let plan: Option<Plan> = if let Some(pid) = user.plan_id {
            sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(pid)
                .fetch_optional(&mut *tx)
                .await?
        } else {
            None
        };

        let old_upload = user.u;
        let old_download = user.d;
        let old_total = old_upload.saturating_add(old_download);
        let next_reset = calculate_next_reset_time(&user, plan.as_ref(), system_default, now);
        let reset_type = reset_type_from_plan(plan.as_ref(), system_default);

        user.u = 0;
        user.d = 0;
        user.last_reset_at = Some(now);
        user.reset_count = user.reset_count.saturating_add(1);
        user.next_reset_at = next_reset;

        sqlx::query(
            r#"
            UPDATE v2_user
            SET u = 0, d = 0, last_reset_at = $1, reset_count = $2, next_reset_at = $3, updated_at = $1
            WHERE id = $4
            "#,
        )
        .bind(now)
        .bind(user.reset_count)
        .bind(user.next_reset_at)
        .bind(user.id)
        .execute(&mut *tx)
        .await?;

        let metadata = req
            .reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|r| sqlx::types::Json(json!({ "reason": r, "admin_id": admin_id })));

        sqlx::query(
            r#"
            INSERT INTO v2_traffic_reset_logs (
                user_id, reset_type, reset_time,
                old_upload, old_download, old_total,
                new_upload, new_download, new_total,
                trigger_source, metadata, created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, 0, 0, 0, $7, $8, $3, $3)
            "#,
        )
        .bind(user.id)
        .bind(reset_type)
        .bind(now)
        .bind(old_upload)
        .bind(old_download)
        .bind(old_total)
        .bind(SOURCE_MANUAL)
        .bind(metadata)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;

        self.redis
            .del_many(&[
                format!("user_traffic_{}", user.id),
                format!("user_reset_status_{}", user.id),
                format!("user_subscription_{}", user.token),
            ])
            .await;

        Ok(ManualTrafficResetResult {
            user_id: user.id,
            email: user.email,
            reset_time: now.timestamp(),
            next_reset_at: user.next_reset_at.map(|t| t.timestamp()),
        })
    }

    fn format_log_item(log: &TrafficResetLog, email: String) -> TrafficResetLogItemDto {
        TrafficResetLogItemDto {
            id: log.id,
            user_id: log.user_id,
            user_email: email,
            reset_type: log.reset_type.clone(),
            reset_type_name: reset_type_display_name(&log.reset_type).to_string(),
            reset_time: log.reset_time.timestamp(),
            old_traffic: TrafficSnapshotDto {
                upload: log.old_upload,
                download: log.old_download,
                total: log.old_total,
                formatted: format_traffic_bytes(log.old_total),
            },
            new_traffic: TrafficSnapshotDto {
                upload: log.new_upload,
                download: log.new_download,
                total: log.new_total,
                formatted: format_traffic_bytes(log.new_total),
            },
            trigger_source: log.trigger_source.clone(),
            trigger_source_name: trigger_source_display_name(&log.trigger_source).to_string(),
            metadata: log.metadata.as_ref().map(|j| j.0.clone()),
            created_at: log.created_at.timestamp(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daily_plan() -> Plan {
        Plan {
            id: 10,
            group_id: None,
            transfer_enable: 100,
            name: "daily".to_string(),
            prices: sqlx::types::Json(std::collections::BTreeMap::new()),
            sell: true,
            speed_limit: None,
            device_limit: None,
            show: true,
            sort: None,
            renew: true,
            content: None,
            tags: sqlx::types::Json(Vec::new()),
            reset_traffic_method: Some(RESET_METHOD_DAILY),
            capacity_limit: None,
            force_update: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn daily_reset_schedules_next_cst_midnight() {
        let user = User {
            expired_at: Some(Utc.with_ymd_and_hms(2027, 1, 15, 12, 0, 0).unwrap()),
            ..Default::default()
        };
        let plan = daily_plan();
        // 2026-12-10 10:00 UTC = 18:00 CST: next reset is 2026-12-11 00:00 CST.
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 10, 0, 0).unwrap();
        assert_eq!(
            calculate_next_reset_time(&user, Some(&plan), 1, now),
            Some(Utc.with_ymd_and_hms(2026, 12, 10, 16, 0, 0).unwrap())
        );
        assert_eq!(reset_type_from_plan(Some(&plan), 1), "daily");
        assert_eq!(reset_type_display_name("daily"), "按日重置");
        // Just past CST midnight the next reset is the following midnight.
        let after_midnight = Utc.with_ymd_and_hms(2026, 12, 10, 16, 0, 1).unwrap();
        assert_eq!(
            calculate_next_reset_time(&user, Some(&plan), 1, after_midnight),
            Some(Utc.with_ymd_and_hms(2026, 12, 11, 16, 0, 0).unwrap())
        );
    }

    #[test]
    fn reset_calendars_keep_user_and_admin_contracts() {
        use crate::services::traffic_reset_admin as admin;
        let mut plan = daily_plan();
        let now = Utc.with_ymd_and_hms(2028, 2, 29, 13, 0, 0).unwrap();
        let mut user = User {
            expired_at: Some(now),
            ..Default::default()
        };
        assert_eq!(calculate_next_reset_time(&user, None, 5, now), None);
        assert_eq!(reset_type_from_plan(None, 5), "manual");
        for method in [-1, 0, 1, 2, 3, 4, 5, 6] {
            for configured in [Some(method), None] {
                plan.reset_traffic_method = configured;
                let default = if configured.is_some() { 6 } else { method };
                assert_eq!(
                    reset_type_from_plan(Some(&plan), default),
                    admin::reset_type_from_method(configured, default)
                );
                for expiry in [Some(now), None] {
                    user.expired_at = expiry;
                    let next = calculate_next_reset_time(&user, Some(&plan), default, now);
                    assert_eq!(
                        next,
                        admin::calculate_next_reset_at(configured, default, expiry, now)
                    );
                    assert_eq!(
                        next.is_some(),
                        expiry.is_some() && matches!(method, 0 | 1 | 3..=5)
                    );
                    assert!(next.is_none_or(|t| t > now));
                }
            }
        }
        assert_eq!(format_traffic_bytes(1024), "1.00 KB");
        assert_eq!(admin::format_traffic_bytes(1024), "1 KB");
        // Shanghai skipped 02:30 on 15 April 1990. The original admin
        // calendar advances to May, the user calendar reports no date.
        let april = Utc.with_ymd_and_hms(1990, 4, 1, 0, 0, 0).unwrap();
        plan.reset_traffic_method = Some(RESET_METHOD_MONTHLY);
        user.expired_at = Some(
            CST.with_ymd_and_hms(1990, 5, 15, 2, 30, 0)
                .unwrap()
                .with_timezone(&Utc),
        );
        assert_eq!(
            calculate_next_reset_time(&user, Some(&plan), 0, april),
            None
        );
        assert_eq!(
            admin::calculate_next_reset_at(Some(1), 0, user.expired_at, april),
            user.expired_at
        );
        assert_eq!(admin::days_in_month(i32::MAX, 12), 31);
        assert_eq!(admin::days_in_month(2028, 2), 29);
        assert_eq!(
            admin::calculate_next_reset_at(Some(5), 0, user.expired_at, DateTime::<Utc>::MAX_UTC),
            None
        );
    }

    #[test]
    fn add_months_clamps_month_end_and_leap_years() {
        let jan31 = Utc.with_ymd_and_hms(2025, 1, 31, 12, 30, 0).unwrap();
        assert_eq!(
            add_months_clamped(jan31, 1),
            Utc.with_ymd_and_hms(2025, 2, 28, 12, 30, 0).unwrap()
        );

        let leap_jan31 = Utc.with_ymd_and_hms(2024, 1, 31, 8, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(leap_jan31, 1),
            Utc.with_ymd_and_hms(2024, 2, 29, 8, 0, 0).unwrap()
        );

        assert_eq!(
            add_months_clamped(jan31, 12),
            Utc.with_ymd_and_hms(2026, 1, 31, 12, 30, 0).unwrap()
        );
    }

    #[test]
    fn add_months_uses_shanghai_wall_clock() {
        // Shanghai 2026-01-31 02:00 (= UTC 2026-01-30 18:00) + 1 month:
        // the original (Shanghai wall clock, clamp) gives Shanghai
        // 2026-02-28 02:00 (= UTC 2026-02-27 18:00); the old UTC-wall-clock
        // code gave UTC 2026-02-28 18:00 (= Shanghai 2026-03-01 02:00),
        // one day off (O-L4).
        let jan31_early = Utc.with_ymd_and_hms(2026, 1, 30, 18, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(jan31_early, 1),
            Utc.with_ymd_and_hms(2026, 2, 27, 18, 0, 0).unwrap()
        );

        // Leap-year clamp on the Shanghai wall clock: Shanghai 2024-01-31
        // 02:00 (= UTC 2024-01-30 18:00) + 1 month -> Shanghai 2024-02-29
        // 02:00 (= UTC 2024-02-28 18:00).
        let leap_early = Utc.with_ymd_and_hms(2024, 1, 30, 18, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(leap_early, 1),
            Utc.with_ymd_and_hms(2024, 2, 28, 18, 0, 0).unwrap()
        );

        // Midday case (same CST/UTC calendar day) is unchanged by the fix:
        // Shanghai 2026-01-31 12:00 (= UTC 2026-01-31 04:00) + 1 month ->
        // Shanghai 2026-02-28 12:00 (= UTC 2026-02-28 04:00).
        let jan31_noon = Utc.with_ymd_and_hms(2026, 1, 31, 4, 0, 0).unwrap();
        assert_eq!(
            add_months_clamped(jan31_noon, 1),
            Utc.with_ymd_and_hms(2026, 2, 28, 4, 0, 0).unwrap()
        );
    }
}
