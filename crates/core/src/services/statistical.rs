use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Stat, StatUser};
use crate::services::node_registry::NodeRegistry;
use crate::services::telegram_suite::service::CST;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// DTOs for Admin StatController & StatisticalService
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct TrafficSummaryDto {
    pub upload: i64,
    pub download: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct StatOverrideResponse {
    pub month_income: i64,
    pub month_register_total: i64,
    pub ticket_pending_total: i64,
    pub commission_pending_total: i64,
    pub day_income: i64,
    pub last_month_income: i64,
    pub commission_month_payout: i64,
    pub commission_last_month_payout: i64,
    pub online_nodes: i64,
    pub online_devices: i64,
    pub online_users: i64,
    pub today_traffic: TrafficSummaryDto,
    pub month_traffic: TrafficSummaryDto,
    pub total_traffic: TrafficSummaryDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StatDashboardResponse {
    pub today_income: i64,
    pub day_income_growth: f64,
    pub current_month_income: i64,
    pub last_month_income: i64,
    pub month_income_growth: f64,
    pub last_month_income_growth: f64,
    pub current_month_commission_payout: i64,
    pub last_month_commission_payout: i64,
    pub commission_growth: f64,
    pub commission_pending_total: i64,
    pub current_month_new_users: i64,
    pub total_users: i64,
    pub active_users: i64,
    pub user_growth: f64,
    pub online_users: i64,
    pub online_devices: i64,
    pub ticket_pending_total: i64,
    pub online_nodes: i64,
    pub today_traffic: TrafficSummaryDto,
    pub month_traffic: TrafficSummaryDto,
    pub total_traffic: TrafficSummaryDto,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct StatOrderQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    #[serde(rename = "type")]
    pub stat_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StatOrderSummaryDto {
    pub paid_total: i64,
    pub paid_count: i64,
    pub commission_total: i64,
    pub commission_count: i64,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub avg_paid_amount: f64,
    pub avg_commission_amount: f64,
    pub commission_rate: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StatOrderResponse {
    pub list: Vec<Value>,
    pub summary: StatOrderSummaryDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ServerRankItemDto {
    pub server_name: String,
    pub server_id: i64,
    pub server_type: String,
    pub u: i64,
    pub d: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StatUserQuery {
    pub user_id: i64,
    #[serde(alias = "pageSize")]
    pub page_size: Option<i64>,
    pub current: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StatUserItemDto {
    pub id: i64,
    pub user_id: i64,
    pub server_rate: String,
    pub u: i64,
    pub d: i64,
    pub record_type: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub record_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub created_at: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct StatUserPageResponse {
    pub data: Vec<StatUserItemDto>,
    pub total: i64,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StatRankingQuery {
    #[serde(rename = "type")]
    pub rank_type: String,
    pub limit: Option<i64>,
    pub start_at: Option<i64>,
    pub end_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StatRecordQuery {
    #[serde(rename = "type")]
    pub record_type: Option<String>,
    pub start_at: Option<i64>,
    pub end_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct StatTrafficRankQuery {
    #[serde(rename = "type")]
    pub rank_type: String,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TrafficRankItemDto {
    pub id: String,
    pub name: String,
    pub value: i64,
    pub previous_value: i64,
    pub change: f64,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct TrafficRankResponse {
    pub timestamp: String,
    pub data: Vec<TrafficRankItemDto>,
}

#[derive(Debug, Clone, Default)]
pub struct DashboardAggregateSnapshot {
    pub today_income: i64,
    pub yesterday_income: i64,
    pub current_month_income: i64,
    pub last_month_income: i64,
    pub two_months_ago_income: i64,
    pub current_month_commission_payout: i64,
    pub last_month_commission_payout: i64,
    pub two_months_ago_commission_payout: i64,
    pub current_month_new_users: i64,
    pub last_month_new_users: i64,
    pub total_users: i64,
    pub active_users: i64,
    pub online_users: i64,
    pub online_devices: i64,
    /// Nodes with a fresh runtime heartbeat (same 300s window as the
    /// nodes page `available_status`); unioned with live WS connections
    /// by the service layer.
    pub online_node_ids: Vec<i64>,
    pub ticket_pending_total: i64,
    pub commission_pending_total: i64,
    pub today_traffic: TrafficSummaryDto,
    pub month_traffic: TrafficSummaryDto,
    pub total_traffic: TrafficSummaryDto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DailyStatAggregate {
    pub record_at: DateTime<Utc>,
    pub order_count: i32,
    pub order_total: i64,
    pub commission_count: i32,
    pub commission_total: i64,
    pub paid_count: i32,
    pub paid_total: i64,
    pub register_count: i32,
    pub invite_count: i32,
    pub transfer_used_total: i64,
}

// =============================================================================
// Pure Math Helpers (no float drift on sums; rounded percentages only for display)
// =============================================================================

/// Computes growth percentage rounded to 1 decimal place (`round((cur - prev) / prev * 100, 1)`).
pub fn growth_rate_percent_1dp(current: i64, previous: i64) -> f64 {
    if previous <= 0 {
        return 0.0;
    }
    let diff = i128::from(current) - i128::from(previous);
    let prev = i128::from(previous);
    // Tenths of a percent with half-away-from-zero rounding
    let scaled = diff * 1000;
    let rounded_tenths = if scaled >= 0 {
        (scaled + prev / 2) / prev
    } else {
        (scaled - prev / 2) / prev
    };
    (rounded_tenths as f64) / 10.0
}

/// Computes `round(numerator / denominator, 2)` using integer hundredths.
pub fn ratio_rounded_2dp(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 {
        return 0.0;
    }
    let num = i128::from(numerator) * 100;
    let den = i128::from(denominator);
    let rounded = if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    };
    (rounded as f64) / 100.0
}

/// Computes percentage `round((part / total) * 100, 2)` using integer basis points.
pub fn percentage_rounded_2dp(part: i64, total: i64) -> f64 {
    if total <= 0 {
        return 0.0;
    }
    let num = i128::from(part) * 10_000;
    let den = i128::from(total);
    let rounded_bps = if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    };
    (rounded_bps as f64) / 100.0
}

pub fn start_of_day_utc(dt: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(dt.year(), dt.month(), dt.day(), 0, 0, 0)
        .single()
        .unwrap_or(dt)
}

/// CST (UTC+8, display timezone) midnight of the CST calendar day containing
/// `dt`, returned as a UTC timestamp. Display boundaries ("今日"/"本月") are
/// CST days; storage stays UTC. E.g. UTC 2026-12-09 18:00 is CST 2026-12-10
/// 02:00, so its CST day starts at UTC 2026-12-09 16:00.
pub fn start_of_day_cst(dt: DateTime<Utc>) -> DateTime<Utc> {
    let cst = dt.with_timezone(&CST);
    CST.with_ymd_and_hms(cst.year(), cst.month(), cst.day(), 0, 0, 0)
        .single()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(dt)
}

/// CST midnight of the first day of the CST calendar month containing `dt`,
/// returned as a UTC timestamp.
pub fn start_of_month_cst(dt: DateTime<Utc>) -> DateTime<Utc> {
    let cst = dt.with_timezone(&CST);
    CST.with_ymd_and_hms(cst.year(), cst.month(), 1, 0, 0, 0)
        .single()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(dt)
}

/// CST midnight of the first day of the month `months` before the CST month
/// containing `dt`, returned as a UTC timestamp.
pub fn subtract_months_start_cst(dt: DateTime<Utc>, months: u32) -> DateTime<Utc> {
    let cst = dt.with_timezone(&CST);
    let mut y = cst.year();
    let mut m = cst.month() as i32 - months as i32;
    while m <= 0 {
        m += 12;
        y -= 1;
    }
    CST.with_ymd_and_hms(y, m as u32, 1, 0, 0, 0)
        .single()
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or(dt)
}

pub fn start_of_month_utc(dt: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(dt.year(), dt.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(dt)
}

pub fn subtract_months_start_utc(dt: DateTime<Utc>, months: u32) -> DateTime<Utc> {
    let mut y = dt.year();
    let mut m = dt.month() as i32 - months as i32;
    while m <= 0 {
        m += 12;
        y -= 1;
    }
    Utc.with_ymd_and_hms(y, m as u32, 1, 0, 0, 0)
        .single()
        .unwrap_or(dt)
}

fn stat_type_label(t: &str) -> &str {
    match t {
        "paid_total" => "收款金额",
        "paid_count" => "收款笔数",
        "commission_total" => "佣金金额(已发放)",
        "commission_count" => "佣金笔数(已发放)",
        other => other,
    }
}

// =============================================================================
// Storage Abstraction & Production PostgreSQL Implementation
// =============================================================================

pub trait StatisticalStore: Send + Sync {
    fn load_dashboard_snapshot(
        &self,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DashboardAggregateSnapshot>>;

    fn list_daily_stats(
        &self,
        start_at: Option<DateTime<Utc>>,
        end_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<Vec<Stat>>>;

    fn list_server_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerRankItemDto>>>;

    fn paginate_stat_user(
        &self,
        user_id: i64,
        page: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<StatUser>, i64)>>;

    fn list_user_consumption_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>>;

    fn list_invite_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>>;

    #[allow(clippy::type_complexity)]
    fn load_traffic_rank(
        &self,
        is_node: bool,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        prev_start_at: DateTime<Utc>,
        prev_end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(i64, String, i64, i64)>>>;

    fn aggregate_daily_stat(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DailyStatAggregate>>;

    fn upsert_daily_stat(&self, stat: &DailyStatAggregate) -> BoxFuture<'_, AppResult<()>>;
}

pub struct PgStatisticalStore {
    db: PgPool,
}

impl PgStatisticalStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl StatisticalStore for PgStatisticalStore {
    fn load_dashboard_snapshot(
        &self,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DashboardAggregateSnapshot>> {
        Box::pin(async move {
            // Display boundaries are CST days/months (UTC+8); storage stays UTC.
            let today_start = start_of_day_cst(now);
            let yesterday_start = today_start - Duration::days(1);
            let cur_month_start = start_of_month_cst(now);
            let last_month_start = subtract_months_start_cst(cur_month_start, 1);
            let two_months_start = subtract_months_start_cst(cur_month_start, 2);
            // One online window for users/devices/nodes, matching the
            // device-table TTL and the nodes page `available_status`
            // check interval. The old dashboard mixed three clocks:
            // users/devices from `v2_user.t` (last traffic, 600s) plus
            // the throttled `online_count` column, nodes from live WS
            // connections only — so the three numbers never agreed with
            // each other or with the users/nodes pages.
            let online_cutoff = now - Duration::seconds(300);
            let online_cutoff_ts = now.timestamp() - 300;

            // Batch 1 (independent read queries executed concurrently to cut wall-clock latency)
            let order_income_fut = sqlx::query_as::<_, (i64, i64, i64, i64, i64)>(
                r#"
                SELECT
                    COALESCE(SUM(total_amount) FILTER (WHERE COALESCE(paid_at, created_at) >= $1 AND COALESCE(paid_at, created_at) < $2), 0)::BIGINT,
                    COALESCE(SUM(total_amount) FILTER (WHERE COALESCE(paid_at, created_at) >= $3 AND COALESCE(paid_at, created_at) < $1), 0)::BIGINT,
                    COALESCE(SUM(total_amount) FILTER (WHERE COALESCE(paid_at, created_at) >= $4 AND COALESCE(paid_at, created_at) < $2), 0)::BIGINT,
                    COALESCE(SUM(total_amount) FILTER (WHERE COALESCE(paid_at, created_at) >= $5 AND COALESCE(paid_at, created_at) < $4), 0)::BIGINT,
                    COALESCE(SUM(total_amount) FILTER (WHERE COALESCE(paid_at, created_at) >= $6 AND COALESCE(paid_at, created_at) < $5), 0)::BIGINT
                FROM v2_order
                WHERE status NOT IN (0, 2, 5)
                  AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                  AND COALESCE(paid_at, created_at) >= $6
                  AND COALESCE(paid_at, created_at) < $2
                "#,
            )
            .bind(today_start)
            .bind(now)
            .bind(yesterday_start)
            .bind(cur_month_start)
            .bind(last_month_start)
            .bind(two_months_start)
            .fetch_one(&self.db);

            let commission_payout_fut = sqlx::query_as::<_, (i64, i64, i64)>(
                r#"
                SELECT
                    COALESCE(SUM(get_amount) FILTER (WHERE created_at >= $1 AND created_at < $2), 0)::BIGINT,
                    COALESCE(SUM(get_amount) FILTER (WHERE created_at >= $3 AND created_at < $1), 0)::BIGINT,
                    COALESCE(SUM(get_amount) FILTER (WHERE created_at >= $4 AND created_at < $3), 0)::BIGINT
                FROM v2_commission_log
                WHERE created_at >= $4
                  AND created_at < $2
                "#,
            )
            .bind(cur_month_start)
            .bind(now)
            .bind(last_month_start)
            .bind(two_months_start)
            .fetch_one(&self.db);

            let user_summary_fut = sqlx::query_as::<_, (i64, i64, i64, i64)>(
                r#"
                SELECT
                    COUNT(*) FILTER (WHERE created_at >= $1 AND created_at < $2)::BIGINT,
                    COUNT(*) FILTER (WHERE created_at >= $3 AND created_at < $1)::BIGINT,
                    COUNT(*)::BIGINT,
                    COUNT(*) FILTER (WHERE expired_at IS NULL OR expired_at >= $2)::BIGINT
                FROM v2_user
                "#,
            )
            .bind(cur_month_start)
            .bind(now)
            .bind(last_month_start)
            .fetch_one(&self.db);

            // Online users/devices come from the same device table (and
            // canonicalization) as per-user device counts: a user is
            // online iff they have a countable device row inside the TTL,
            // devices are per-user canonical IPs with dual-stack pairing.
            let device_rows_fut = sqlx::query_as::<_, (i64, String)>(
                r#"
                SELECT DISTINCT user_id, ip
                FROM v2_user_node_device
                WHERE last_seen_at >= $1
                "#,
            )
            .bind(online_cutoff)
            .fetch_all(&self.db);

            // Online nodes: fresh runtime heartbeat (HTTP report or WS),
            // not WS connections alone — HTTP-only nodes are online too.
            let online_node_ids_fut = sqlx::query_scalar::<_, i64>(
                r#"
                SELECT server_id
                FROM v2_server_runtime_state
                WHERE last_check_at > $1 OR ws_alive_until > $2
                "#,
            )
            .bind(online_cutoff_ts)
            .bind(now)
            .fetch_all(&self.db);

            let (
                (
                    today_income,
                    yesterday_income,
                    current_month_income,
                    last_month_income,
                    two_months_ago_income,
                ),
                (
                    current_month_commission_payout,
                    last_month_commission_payout,
                    two_months_ago_commission_payout,
                ),
                (current_month_new_users, last_month_new_users, total_users, active_users),
                device_rows,
                online_node_ids,
            ) = tokio::try_join!(
                order_income_fut,
                commission_payout_fut,
                user_summary_fut,
                device_rows_fut,
                online_node_ids_fut
            )?;

            // Per-user canonical IP sets, counted with the same
            // dual-stack pairing as per-user device counts (one
            // device's v4+v6 pair is one device), so the dashboard
            // total agrees with the users page instead of counting
            // raw addresses.
            let mut online_ips_by_user: std::collections::BTreeMap<
                i64,
                std::collections::BTreeSet<String>,
            > = std::collections::BTreeMap::new();
            for (uid, ip) in &device_rows {
                if let Some(norm) = crate::services::device::canonical_device_ip(ip) {
                    online_ips_by_user.entry(*uid).or_default().insert(norm);
                }
            }
            let online_users = i64::try_from(online_ips_by_user.len()).unwrap_or(0);
            let online_devices: i64 = online_ips_by_user
                .values()
                .map(|ips| {
                    i64::from(crate::services::device::dual_stack_device_count(
                        ips.iter().map(String::as_str),
                    ))
                })
                .sum();

            // Batch 2 (remaining 3 independent read queries executed concurrently)
            let ticket_pending_fut = sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*)::BIGINT FROM v2_ticket WHERE status = 0",
            )
            .fetch_one(&self.db);

            let commission_pending_fut = sqlx::query_scalar::<_, i64>(
                r#"
                SELECT COUNT(*)::BIGINT
                FROM v2_order
                WHERE commission_status = 0
                  AND invite_user_id IS NOT NULL
                  AND status NOT IN (0, 2, 5)
                  AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                  AND commission_balance > 0
                "#,
            )
            .fetch_one(&self.db);

            let server_traffic_fut = sqlx::query_as::<_, (i64, i64, i64, i64, i64, i64)>(
                r#"
                SELECT
                    COALESCE(SUM(u) FILTER (WHERE record_at >= $1 AND record_at < $2), 0)::BIGINT,
                    COALESCE(SUM(d) FILTER (WHERE record_at >= $1 AND record_at < $2), 0)::BIGINT,
                    COALESCE(SUM(u) FILTER (WHERE record_at >= $3 AND record_at < $2), 0)::BIGINT,
                    COALESCE(SUM(d) FILTER (WHERE record_at >= $3 AND record_at < $2), 0)::BIGINT,
                    COALESCE(SUM(u), 0)::BIGINT,
                    COALESCE(SUM(d), 0)::BIGINT
                FROM v2_stat_server
                "#,
            )
            .bind(today_start)
            .bind(now)
            .bind(cur_month_start)
            .fetch_one(&self.db);

            let (
                ticket_pending_total,
                commission_pending_total,
                (today_u, today_d, month_u, month_d, total_u, total_d),
            ) = tokio::try_join!(
                ticket_pending_fut,
                commission_pending_fut,
                server_traffic_fut
            )?;

            Ok(DashboardAggregateSnapshot {
                today_income,
                yesterday_income,
                current_month_income,
                last_month_income,
                two_months_ago_income,
                current_month_commission_payout,
                last_month_commission_payout,
                two_months_ago_commission_payout,
                current_month_new_users,
                last_month_new_users,
                total_users,
                active_users,
                online_users,
                online_devices,
                online_node_ids,
                ticket_pending_total,
                commission_pending_total,
                today_traffic: TrafficSummaryDto {
                    upload: today_u,
                    download: today_d,
                    total: today_u.saturating_add(today_d),
                },
                month_traffic: TrafficSummaryDto {
                    upload: month_u,
                    download: month_d,
                    total: month_u.saturating_add(month_d),
                },
                total_traffic: TrafficSummaryDto {
                    upload: total_u,
                    download: total_d,
                    total: total_u.saturating_add(total_d),
                },
            })
        })
    }

    fn list_daily_stats(
        &self,
        start_at: Option<DateTime<Utc>>,
        end_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<Vec<Stat>>> {
        Box::pin(async move {
            let rows: Vec<Stat> = sqlx::query_as(
                r#"
                SELECT * FROM v2_stat
                WHERE record_type = 'd'
                  AND ($1::timestamptz IS NULL OR record_at >= $1)
                  AND ($2::timestamptz IS NULL OR record_at <= $2)
                ORDER BY record_at DESC
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn list_server_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerRankItemDto>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                server_id: i64,
                server_name: String,
                server_type: String,
                u: i64,
                d: i64,
            }

            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT
                    s.id AS server_id,
                    COALESCE(p.name, s.name) AS server_name,
                    s."type" AS server_type,
                    COALESCE(SUM(st.u), 0)::BIGINT AS u,
                    COALESCE(SUM(st.d), 0)::BIGINT AS d
                FROM v2_stat_server st
                INNER JOIN v2_server s ON s.id = st.server_id
                LEFT JOIN v2_server p ON p.id = s.parent_id
                WHERE st.record_type = 'd'
                  AND st.record_at >= $1
                  AND st.record_at < $2
                GROUP BY s.id, p.name, s.name, s."type"
                ORDER BY (COALESCE(SUM(st.u), 0) + COALESCE(SUM(st.d), 0)) DESC
                LIMIT $3
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;

            Ok(rows
                .into_iter()
                .map(|r| ServerRankItemDto {
                    server_name: r.server_name,
                    server_id: r.server_id,
                    server_type: r.server_type,
                    u: r.u,
                    d: r.d,
                    total: r.u.saturating_add(r.d),
                })
                .collect())
        })
    }

    fn paginate_stat_user(
        &self,
        user_id: i64,
        page: i64,
        page_size: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<StatUser>, i64)>> {
        Box::pin(async move {
            let safe_size = page_size.clamp(1, 200);
            let offset = page.max(1).saturating_sub(1).saturating_mul(safe_size);
            let total: i64 =
                sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_stat_user WHERE user_id = $1")
                    .bind(user_id)
                    .fetch_one(&self.db)
                    .await?;
            let rows: Vec<StatUser> = sqlx::query_as(
                "SELECT * FROM v2_stat_user WHERE user_id = $1 ORDER BY record_at DESC, id DESC LIMIT $2 OFFSET $3",
            )
            .bind(user_id)
            .bind(safe_size)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;
            Ok((rows, total))
        })
    }

    fn list_user_consumption_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                user_id: i64,
                email: Option<String>,
                u: i64,
                d: i64,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT
                    st.user_id,
                    u.email,
                    COALESCE(SUM(st.u), 0)::BIGINT AS u,
                    COALESCE(SUM(st.d), 0)::BIGINT AS d
                FROM v2_stat_user st
                LEFT JOIN v2_user u ON u.id = st.user_id
                WHERE st.record_at >= $1 AND st.record_at < $2
                GROUP BY st.user_id, u.email
                ORDER BY (COALESCE(SUM(st.u), 0) + COALESCE(SUM(st.d), 0)) DESC
                LIMIT $3
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;

            Ok(rows
                .into_iter()
                .map(|r| {
                    json!({
                        "user_id": r.user_id,
                        "email": r.email,
                        "u": r.u,
                        "d": r.d,
                        "total": r.u.saturating_add(r.d),
                    })
                })
                .collect())
        })
    }

    fn list_invite_rank(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                invite_user_id: i64,
                email: Option<String>,
                count: i64,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT
                    u.invite_user_id,
                    inv.email,
                    COUNT(*)::BIGINT AS count
                FROM v2_user u
                LEFT JOIN v2_user inv ON inv.id = u.invite_user_id
                WHERE u.created_at >= $1
                  AND u.created_at < $2
                  AND u.invite_user_id IS NOT NULL
                GROUP BY u.invite_user_id, inv.email
                ORDER BY count DESC
                LIMIT $3
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;

            Ok(rows
                .into_iter()
                .map(|r| {
                    json!({
                        "invite_user_id": r.invite_user_id,
                        "email": r.email,
                        "count": r.count,
                    })
                })
                .collect())
        })
    }

    fn load_traffic_rank(
        &self,
        is_node: bool,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
        prev_start_at: DateTime<Utc>,
        prev_end_at: DateTime<Utc>,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<(i64, String, i64, i64)>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                name: String,
                value: i64,
                prev_value: i64,
            }

            let sql = if is_node {
                r#"
                WITH cur AS (
                    SELECT server_id AS id,
                           LEAST(COALESCE(SUM(u::numeric + d::numeric), 0), 9223372036854775807)::BIGINT AS val
                    FROM v2_stat_server
                    WHERE record_at >= $1 AND record_at <= $2
                    GROUP BY server_id
                    ORDER BY val DESC
                    LIMIT $5
                ),
                prev AS (
                    SELECT server_id AS id,
                           LEAST(COALESCE(SUM(u::numeric + d::numeric), 0), 9223372036854775807)::BIGINT AS val
                    FROM v2_stat_server
                    WHERE record_at >= $3 AND record_at < $4
                    GROUP BY server_id
                )
                SELECT
                    cur.id,
                    COALESCE(s.name, 'Node ' || cur.id::text) AS name,
                    cur.val AS value,
                    COALESCE(prev.val, 0)::BIGINT AS prev_value
                FROM cur
                LEFT JOIN v2_server s ON s.id = cur.id
                LEFT JOIN prev ON prev.id = cur.id
                ORDER BY cur.val DESC
                "#
            } else {
                r#"
                WITH cur AS (
                    SELECT user_id AS id,
                           LEAST(COALESCE(SUM(u::numeric + d::numeric), 0), 9223372036854775807)::BIGINT AS val
                    FROM v2_stat_user
                    WHERE record_at >= $1 AND record_at <= $2
                    GROUP BY user_id
                    ORDER BY val DESC
                    LIMIT $5
                ),
                prev AS (
                    SELECT user_id AS id,
                           LEAST(COALESCE(SUM(u::numeric + d::numeric), 0), 9223372036854775807)::BIGINT AS val
                    FROM v2_stat_user
                    WHERE record_at >= $3 AND record_at < $4
                    GROUP BY user_id
                )
                SELECT
                    cur.id,
                    COALESCE(u.email, 'User ' || cur.id::text) AS name,
                    cur.val AS value,
                    COALESCE(prev.val, 0)::BIGINT AS prev_value
                FROM cur
                LEFT JOIN v2_user u ON u.id = cur.id
                LEFT JOIN prev ON prev.id = cur.id
                ORDER BY cur.val DESC
                "#
            };

            let rows: Vec<Row> = sqlx::query_as(sql)
                .bind(start_at)
                .bind(end_at)
                .bind(prev_start_at)
                .bind(prev_end_at)
                .bind(limit)
                .fetch_all(&self.db)
                .await?;

            Ok(rows
                .into_iter()
                .map(|r| (r.id, r.name, r.value, r.prev_value))
                .collect())
        })
    }

    fn aggregate_daily_stat(
        &self,
        start_at: DateTime<Utc>,
        end_at: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<DailyStatAggregate>> {
        Box::pin(async move {
            let (order_count, order_total): (i64, i64) = sqlx::query_as(
                r#"
                SELECT COUNT(*)::BIGINT, COALESCE(SUM(total_amount), 0)::BIGINT
                FROM v2_order
                WHERE created_at >= $1 AND created_at < $2
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_one(&self.db)
            .await?;

            let (paid_count, paid_total): (i64, i64) = sqlx::query_as(
                r#"
                SELECT COUNT(*)::BIGINT, COALESCE(SUM(total_amount), 0)::BIGINT
                FROM v2_order
                WHERE COALESCE(paid_at, created_at) >= $1
                  AND COALESCE(paid_at, created_at) < $2
                  AND status NOT IN (0, 2, 5)
                  AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_one(&self.db)
            .await?;

            let (commission_count, commission_total): (i64, i64) = sqlx::query_as(
                r#"
                SELECT COUNT(*)::BIGINT, COALESCE(SUM(get_amount), 0)::BIGINT
                FROM v2_commission_log
                WHERE created_at >= $1 AND created_at < $2
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_one(&self.db)
            .await?;

            let (register_count, invite_count): (i64, i64) = sqlx::query_as(
                r#"
                SELECT
                    COUNT(*)::BIGINT,
                    COUNT(*) FILTER (WHERE invite_user_id IS NOT NULL)::BIGINT
                FROM v2_user
                WHERE created_at >= $1 AND created_at < $2
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_one(&self.db)
            .await?;

            let transfer_used_total: i64 = sqlx::query_scalar(
                r#"
                SELECT LEAST(COALESCE(SUM(u::numeric + d::numeric), 0), 9223372036854775807)::BIGINT
                FROM v2_stat_server
                WHERE record_at >= $1 AND record_at < $2
                "#,
            )
            .bind(start_at)
            .bind(end_at)
            .fetch_one(&self.db)
            .await?;

            Ok(DailyStatAggregate {
                record_at: start_at,
                order_count: i32::try_from(order_count).unwrap_or(i32::MAX),
                order_total,
                commission_count: i32::try_from(commission_count).unwrap_or(i32::MAX),
                commission_total,
                paid_count: i32::try_from(paid_count).unwrap_or(i32::MAX),
                paid_total,
                register_count: i32::try_from(register_count).unwrap_or(i32::MAX),
                invite_count: i32::try_from(invite_count).unwrap_or(i32::MAX),
                transfer_used_total,
            })
        })
    }

    fn upsert_daily_stat(&self, stat: &DailyStatAggregate) -> BoxFuture<'_, AppResult<()>> {
        let s = stat.clone();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_stat (
                    record_at, record_type,
                    order_count, order_total,
                    commission_count, commission_total,
                    paid_count, paid_total,
                    register_count, invite_count,
                    transfer_used_total,
                    created_at, updated_at
                )
                VALUES ($1, 'd', $2, $3, $4, $5, $6, $7, $8, $9, $10, NOW(), NOW())
                ON CONFLICT (record_type, record_at)
                DO UPDATE SET
                    order_count = EXCLUDED.order_count,
                    order_total = EXCLUDED.order_total,
                    commission_count = EXCLUDED.commission_count,
                    commission_total = EXCLUDED.commission_total,
                    paid_count = EXCLUDED.paid_count,
                    paid_total = EXCLUDED.paid_total,
                    register_count = EXCLUDED.register_count,
                    invite_count = EXCLUDED.invite_count,
                    transfer_used_total = EXCLUDED.transfer_used_total,
                    updated_at = NOW()
                "#,
            )
            .bind(s.record_at)
            .bind(s.order_count)
            .bind(s.order_total)
            .bind(s.commission_count)
            .bind(s.commission_total)
            .bind(s.paid_count)
            .bind(s.paid_total)
            .bind(s.register_count)
            .bind(s.invite_count)
            .bind(s.transfer_used_total)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }
}

// =============================================================================
// StatisticalService
// =============================================================================

/// Short TTL shared across `/stat/getOverride` and `/stat/getStats` with Moka singleflight
/// coalescing so concurrent dashboard loads trigger at most one aggregate snapshot refresh.
pub const DASHBOARD_SNAPSHOT_CACHE_TTL_SECS: u64 = 20;

#[derive(Clone)]
pub struct StatisticalService {
    store: Arc<dyn StatisticalStore>,
    node_registry: NodeRegistry,
    dashboard_cache: Cache<(), Arc<DashboardAggregateSnapshot>>,
}

impl StatisticalService {
    pub fn new(store: Arc<dyn StatisticalStore>, node_registry: NodeRegistry) -> Self {
        Self::with_dashboard_cache_ttl(
            store,
            node_registry,
            std::time::Duration::from_secs(DASHBOARD_SNAPSHOT_CACHE_TTL_SECS),
        )
    }

    pub fn with_dashboard_cache_ttl(
        store: Arc<dyn StatisticalStore>,
        node_registry: NodeRegistry,
        ttl: std::time::Duration,
    ) -> Self {
        let dashboard_cache = Cache::builder().max_capacity(1).time_to_live(ttl).build();
        Self {
            store,
            node_registry,
            dashboard_cache,
        }
    }

    pub fn from_pg(db: PgPool, node_registry: NodeRegistry) -> Self {
        Self::new(Arc::new(PgStatisticalStore::new(db)), node_registry)
    }

    /// Manually invalidates the shared short-TTL dashboard aggregate snapshot cache.
    pub fn invalidate_dashboard_cache(&self) {
        self.dashboard_cache.invalidate_all();
    }

    async fn load_cached_dashboard_snapshot(&self) -> AppResult<Arc<DashboardAggregateSnapshot>> {
        let store = Arc::clone(&self.store);
        self.dashboard_cache
            .try_get_with((), async move {
                let snap = store.load_dashboard_snapshot(Utc::now()).await?;
                Ok::<Arc<DashboardAggregateSnapshot>, AppError>(Arc::new(snap))
            })
            .await
            .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                Ok(err) => err,
                Err(shared) => AppError::Internal(anyhow::anyhow!("{shared}")),
            })
    }

    /// Online nodes = fresh runtime heartbeat (snapshot, HTTP or WS)
    /// union live WS connections (a just-connected node may not have
    /// flushed its runtime row yet). Counting WS alone under-reported
    /// every HTTP-reporting node.
    fn online_node_count(&self, snap: &DashboardAggregateSnapshot) -> i64 {
        let mut ids: std::collections::BTreeSet<i64> =
            snap.online_node_ids.iter().copied().collect();
        ids.extend(self.node_registry.connected_node_ids());
        i64::try_from(ids.len()).unwrap_or(0)
    }

    /// `GET /stat/getOverride`
    pub async fn get_override(&self) -> AppResult<StatOverrideResponse> {
        let snap = self.load_cached_dashboard_snapshot().await?;
        let online_nodes = self.online_node_count(&snap);

        Ok(StatOverrideResponse {
            month_income: snap.current_month_income,
            month_register_total: snap.current_month_new_users,
            ticket_pending_total: snap.ticket_pending_total,
            commission_pending_total: snap.commission_pending_total,
            day_income: snap.today_income,
            last_month_income: snap.last_month_income,
            commission_month_payout: snap.current_month_commission_payout,
            commission_last_month_payout: snap.last_month_commission_payout,
            online_nodes,
            online_devices: snap.online_devices,
            online_users: snap.online_users,
            today_traffic: snap.today_traffic.clone(),
            month_traffic: snap.month_traffic.clone(),
            total_traffic: snap.total_traffic.clone(),
        })
    }

    /// `GET /stat/getStats`
    pub async fn get_stats(&self) -> AppResult<StatDashboardResponse> {
        let snap = self.load_cached_dashboard_snapshot().await?;
        let online_nodes = self.online_node_count(&snap);

        Ok(StatDashboardResponse {
            today_income: snap.today_income,
            day_income_growth: growth_rate_percent_1dp(snap.today_income, snap.yesterday_income),
            current_month_income: snap.current_month_income,
            last_month_income: snap.last_month_income,
            month_income_growth: growth_rate_percent_1dp(
                snap.current_month_income,
                snap.last_month_income,
            ),
            last_month_income_growth: growth_rate_percent_1dp(
                snap.last_month_income,
                snap.two_months_ago_income,
            ),
            current_month_commission_payout: snap.current_month_commission_payout,
            last_month_commission_payout: snap.last_month_commission_payout,
            commission_growth: growth_rate_percent_1dp(
                snap.last_month_commission_payout,
                snap.two_months_ago_commission_payout,
            ),
            commission_pending_total: snap.commission_pending_total,
            current_month_new_users: snap.current_month_new_users,
            total_users: snap.total_users,
            active_users: snap.active_users,
            user_growth: growth_rate_percent_1dp(
                snap.current_month_new_users,
                snap.last_month_new_users,
            ),
            online_users: snap.online_users,
            online_devices: snap.online_devices,
            ticket_pending_total: snap.ticket_pending_total,
            online_nodes,
            today_traffic: snap.today_traffic.clone(),
            month_traffic: snap.month_traffic.clone(),
            total_traffic: snap.total_traffic.clone(),
        })
    }

    /// `GET /stat/getOrder`
    pub async fn get_order(&self, query: &StatOrderQuery) -> AppResult<StatOrderResponse> {
        let start_at = match query
            .start_date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => {
                let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|_| AppError::validation("start_date must be YYYY-MM-DD"))?;
                // Date args are CST calendar days: CST 00:00 = UTC previous day 16:00.
                d.and_hms_opt(0, 0, 0)
                    .and_then(|dt| dt.and_local_timezone(CST).single())
                    .map(|d| d.with_timezone(&Utc))
            }
            None => None,
        };
        let end_at = match query
            .end_date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => {
                let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
                    .map_err(|_| AppError::validation("end_date must be YYYY-MM-DD"))?;
                d.and_hms_opt(23, 59, 59)
                    .and_then(|dt| dt.and_local_timezone(CST).single())
                    .map(|d| d.with_timezone(&Utc))
            }
            None => None,
        };

        if let Some(ref t) = query.stat_type
            && !matches!(
                t.as_str(),
                "paid_total" | "paid_count" | "commission_total" | "commission_count"
            )
        {
            return Err(AppError::validation(
                "type must be one of paid_total, paid_count, commission_total, commission_count",
            ));
        }

        let stats = self.store.list_daily_stats(start_at, end_at).await?;
        let mut paid_total: i64 = 0;
        let mut paid_count: i64 = 0;
        let mut commission_total: i64 = 0;
        let mut commission_count: i64 = 0;
        let mut daily_list = Vec::with_capacity(stats.len());

        for st in &stats {
            // X-axis label is the CST calendar date of the (UTC-stored) daily row.
            let date = st
                .record_at
                .with_timezone(&CST)
                .format("%Y-%m-%d")
                .to_string();
            paid_total = paid_total.saturating_add(st.paid_total);
            paid_count = paid_count.saturating_add(i64::from(st.paid_count));
            commission_total = commission_total.saturating_add(st.commission_total);
            commission_count = commission_count.saturating_add(i64::from(st.commission_count));

            if let Some(ref t) = query.stat_type {
                let value = match t.as_str() {
                    "paid_total" => st.paid_total,
                    "paid_count" => i64::from(st.paid_count),
                    "commission_total" => st.commission_total,
                    "commission_count" => i64::from(st.commission_count),
                    _ => 0,
                };
                daily_list.push(json!({
                    "date": date,
                    "value": value,
                    "type": stat_type_label(t),
                }));
            } else {
                daily_list.push(json!({
                    "date": date,
                    "paid_total": st.paid_total,
                    "paid_count": st.paid_count,
                    "commission_total": st.commission_total,
                    "commission_count": st.commission_count,
                    "avg_order_amount": ratio_rounded_2dp(st.paid_total, i64::from(st.paid_count)),
                    "avg_commission_amount": ratio_rounded_2dp(st.commission_total, i64::from(st.commission_count)),
                }));
            }
        }

        daily_list.reverse();

        let resolved_start = query.start_date.clone().or_else(|| {
            stats.last().map(|s| {
                s.record_at
                    .with_timezone(&CST)
                    .format("%Y-%m-%d")
                    .to_string()
            })
        });
        let resolved_end = query.end_date.clone().or_else(|| {
            stats.first().map(|s| {
                s.record_at
                    .with_timezone(&CST)
                    .format("%Y-%m-%d")
                    .to_string()
            })
        });

        Ok(StatOrderResponse {
            list: daily_list,
            summary: StatOrderSummaryDto {
                paid_total,
                paid_count,
                commission_total,
                commission_count,
                start_date: resolved_start,
                end_date: resolved_end,
                avg_paid_amount: ratio_rounded_2dp(paid_total, paid_count),
                avg_commission_amount: ratio_rounded_2dp(commission_total, commission_count),
                commission_rate: percentage_rounded_2dp(commission_total, paid_total),
            },
        })
    }

    /// `GET /stat/getServerLastRank` (`"today"`) & `GET /stat/getServerYesterdayRank` (`"yesterday"`).
    pub async fn get_server_rank(&self, period: &str) -> AppResult<Vec<ServerRankItemDto>> {
        let now = Utc::now();
        let today = start_of_day_cst(now);
        let (start_at, end_at) = match period {
            "yesterday" => (today - Duration::days(1), today),
            "last_week" => (today - Duration::days(7), today + Duration::days(1)),
            _ => (today, today + Duration::days(1)),
        };
        self.store.list_server_rank(start_at, end_at, 50).await
    }

    /// `GET|POST /stat/getStatUser`
    pub async fn get_stat_user(&self, query: &StatUserQuery) -> AppResult<StatUserPageResponse> {
        let page = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(10).clamp(1, 200);
        let (rows, total) = self
            .store
            .paginate_stat_user(query.user_id, page, page_size)
            .await?;

        let data = rows
            .into_iter()
            .map(|r| StatUserItemDto {
                id: r.id,
                user_id: r.user_id,
                server_rate: format!(
                    "{}.{:02}",
                    r.server_rate_bps / 10_000,
                    (r.server_rate_bps.abs() % 10_000) / 100
                ),
                u: r.u,
                d: r.d,
                record_type: r.record_type,
                record_at: r.record_at,
                created_at: r.created_at,
                updated_at: r.updated_at,
            })
            .collect();

        Ok(StatUserPageResponse { data, total })
    }

    /// `GET /stat/getRanking`
    pub async fn get_ranking(&self, query: &StatRankingQuery) -> AppResult<Vec<Value>> {
        let now = Utc::now();
        let start_at = query
            .start_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0))
            .unwrap_or_else(|| start_of_day_cst(now));
        let end_at = query
            .end_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0))
            .unwrap_or_else(|| start_of_day_cst(now) + Duration::days(1));
        let limit = query.limit.unwrap_or(20).clamp(1, 100);

        match query.rank_type.as_str() {
            "server_traffic_rank" => {
                let items = self.store.list_server_rank(start_at, end_at, limit).await?;
                Ok(items
                    .into_iter()
                    .map(|i| {
                        json!({
                            "server_id": i.server_id,
                            "server_name": i.server_name,
                            "server_type": i.server_type,
                            "u": i.u,
                            "d": i.d,
                            "total": i.total,
                        })
                    })
                    .collect())
            }
            "user_consumption_rank" => {
                self.store
                    .list_user_consumption_rank(start_at, end_at, limit)
                    .await
            }
            "invite_rank" => self.store.list_invite_rank(start_at, end_at, limit).await,
            _ => Err(AppError::validation(
                "type must be server_traffic_rank, user_consumption_rank, or invite_rank",
            )),
        }
    }

    /// `GET /stat/getStatRecord`
    pub async fn get_stat_record(&self, query: &StatRecordQuery) -> AppResult<Vec<Value>> {
        let now = Utc::now();
        let start_at = query
            .start_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0))
            .or_else(|| Some(start_of_day_cst(now) - Duration::days(30)));
        let end_at = query
            .end_at
            .and_then(|ts| DateTime::from_timestamp(ts, 0))
            .or(Some(now));

        let mut rows = self.store.list_daily_stats(start_at, end_at).await?;
        rows.reverse();

        let rec_type = query.record_type.as_deref().unwrap_or("paid_total");
        Ok(rows
            .into_iter()
            .map(|r| {
                let mut obj = json!({
                    "id": r.id,
                    "record_at": r.record_at.timestamp(),
                    "record_type": r.record_type,
                    "order_count": r.order_count,
                    "order_total": r.order_total,
                    "commission_count": r.commission_count,
                    "commission_total": r.commission_total,
                    "paid_count": r.paid_count,
                    "paid_total": r.paid_total,
                    "register_count": r.register_count,
                    "invite_count": r.invite_count,
                    "transfer_used_total": r.transfer_used_total,
                });
                if let Some(map) = obj.as_object_mut() {
                    if rec_type == "paid_total" {
                        map.insert(
                            "paid_total".to_string(),
                            json!(ratio_rounded_2dp(r.paid_total, 100)),
                        );
                    } else if rec_type == "commission_total" {
                        map.insert(
                            "commission_total".to_string(),
                            json!(ratio_rounded_2dp(r.commission_total, 100)),
                        );
                    }
                }
                obj
            })
            .collect())
    }

    /// `GET /stat/getTrafficRank`
    pub async fn get_traffic_rank(
        &self,
        query: &StatTrafficRankQuery,
    ) -> AppResult<TrafficRankResponse> {
        let is_node = match query.rank_type.as_str() {
            "node" => true,
            "user" => false,
            _ => return Err(AppError::validation("type must be 'node' or 'user'")),
        };

        let now = Utc::now();
        let end_ts = query.end_time.unwrap_or_else(|| now.timestamp());
        let start_ts = query
            .start_time
            .unwrap_or_else(|| (now - Duration::days(7)).timestamp());
        let span = (end_ts - start_ts).max(1);
        let prev_start_ts = start_ts.saturating_sub(span);

        let start_at = DateTime::from_timestamp(start_ts, 0).unwrap_or(now - Duration::days(7));
        let end_at = DateTime::from_timestamp(end_ts, 0).unwrap_or(now);
        let prev_start_at = DateTime::from_timestamp(prev_start_ts, 0).unwrap_or(start_at);

        let rows = self
            .store
            .load_traffic_rank(is_node, start_at, end_at, prev_start_at, start_at, 10)
            .await?;

        let end_iso = end_at.to_rfc3339();
        let data = rows
            .into_iter()
            .map(|(id, name, val, prev_val)| TrafficRankItemDto {
                id: id.to_string(),
                name,
                value: val,
                previous_value: prev_val,
                change: growth_rate_percent_1dp(val, prev_val),
                timestamp: end_iso.clone(),
            })
            .collect();

        Ok(TrafficRankResponse {
            timestamp: now.to_rfc3339(),
            data,
        })
    }

    /// Generates and upserts the daily operational summary (`xboard:statistics` cron job).
    /// `day_start` is any instant inside the CST day to aggregate; `record_at` is
    /// written as that CST day's midnight (UTC), so the trend chart's CST date
    /// labels line up with the aggregation window.
    pub async fn generate_and_upsert_daily_stat(
        &self,
        day_start: DateTime<Utc>,
    ) -> AppResult<DailyStatAggregate> {
        let start_at = start_of_day_cst(day_start);
        let end_at = start_at + Duration::days(1);
        let agg = self.store.aggregate_daily_stat(start_at, end_at).await?;
        self.store.upsert_daily_stat(&agg).await?;
        Ok(agg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_rate_and_ratio_math_match_expected_rounding() {
        assert_eq!(growth_rate_percent_1dp(150, 100), 50.0);
        assert_eq!(growth_rate_percent_1dp(75, 100), -25.0);
        assert_eq!(growth_rate_percent_1dp(100, 0), 0.0);
        assert_eq!(growth_rate_percent_1dp(103, 100), 3.0);
        assert_eq!(ratio_rounded_2dp(1000, 3), 333.33);
        assert_eq!(percentage_rounded_2dp(125, 1000), 12.5);
    }

    #[test]
    fn cst_day_and_month_boundaries_match_beijing() {
        let utc = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| {
            Utc.with_ymd_and_hms(y, mo, d, h, mi, s).single().unwrap()
        };
        // UTC 2026-12-09 18:00 = CST 2026-12-10 02:00: "今日" is CST 12-10,
        // whose midnight is UTC 2026-12-09 16:00; the CST month starts
        // 2026-12-01 00:00 CST = UTC 2026-11-30 16:00.
        let now = utc(2026, 12, 9, 18, 0, 0);
        assert_eq!(start_of_day_cst(now), utc(2026, 12, 9, 16, 0, 0));
        assert_eq!(start_of_month_cst(now), utc(2026, 11, 30, 16, 0, 0));
        // UTC 2026-12-09 00:00 = CST 2026-12-09 08:00: still CST 12-09,
        // whose midnight is UTC 2026-12-08 16:00 — NOT the UTC day start.
        let early = utc(2026, 12, 9, 0, 0, 0);
        assert_eq!(start_of_day_cst(early), utc(2026, 12, 8, 16, 0, 0));
        assert_ne!(start_of_day_cst(early), start_of_day_utc(early));
        // Month subtraction crosses the year boundary in CST terms:
        // UTC 2027-01-01 02:00 = CST 2027-01-01 10:00; one month back is
        // CST 2026-12-01 00:00 = UTC 2026-11-30 16:00.
        let jan = utc(2027, 1, 1, 2, 0, 0);
        assert_eq!(
            subtract_months_start_cst(start_of_month_cst(jan), 1),
            utc(2026, 11, 30, 16, 0, 0)
        );
        assert_eq!(
            subtract_months_start_cst(start_of_month_cst(now), 2),
            utc(2026, 9, 30, 16, 0, 0)
        );
    }

    #[tokio::test]
    async fn dashboard_snapshot_cache_shares_and_coalesces_get_override_and_get_stats() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStatStore {
            loads: AtomicUsize,
        }

        impl StatisticalStore for CountingStatStore {
            fn load_dashboard_snapshot(
                &self,
                _now: DateTime<Utc>,
            ) -> BoxFuture<'_, AppResult<DashboardAggregateSnapshot>> {
                self.loads.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Ok(DashboardAggregateSnapshot {
                        today_income: 5000,
                        current_month_income: 12000,
                        total_users: 42,
                        ..Default::default()
                    })
                })
            }
            fn list_daily_stats(
                &self,
                _start_at: Option<DateTime<Utc>>,
                _end_at: Option<DateTime<Utc>>,
            ) -> BoxFuture<'_, AppResult<Vec<Stat>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn list_server_rank(
                &self,
                _start_at: DateTime<Utc>,
                _end_at: DateTime<Utc>,
                _limit: i64,
            ) -> BoxFuture<'_, AppResult<Vec<ServerRankItemDto>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn paginate_stat_user(
                &self,
                _user_id: i64,
                _page: i64,
                _page_size: i64,
            ) -> BoxFuture<'_, AppResult<(Vec<StatUser>, i64)>> {
                Box::pin(async { Ok((vec![], 0)) })
            }
            fn list_user_consumption_rank(
                &self,
                _start_at: DateTime<Utc>,
                _end_at: DateTime<Utc>,
                _limit: i64,
            ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
                Box::pin(async { Ok(vec![]) })
            }
            fn list_invite_rank(
                &self,
                _start_at: DateTime<Utc>,
                _end_at: DateTime<Utc>,
                _limit: i64,
            ) -> BoxFuture<'_, AppResult<Vec<Value>>> {
                Box::pin(async { Ok(vec![]) })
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
                Box::pin(async { Ok(vec![]) })
            }
            fn aggregate_daily_stat(
                &self,
                start_at: DateTime<Utc>,
                _end_at: DateTime<Utc>,
            ) -> BoxFuture<'_, AppResult<DailyStatAggregate>> {
                Box::pin(async move {
                    Ok(DailyStatAggregate {
                        record_at: start_at,
                        ..Default::default()
                    })
                })
            }
            fn upsert_daily_stat(
                &self,
                _stat: &DailyStatAggregate,
            ) -> BoxFuture<'_, AppResult<()>> {
                Box::pin(async { Ok(()) })
            }
        }

        let store = Arc::new(CountingStatStore {
            loads: AtomicUsize::new(0),
        });
        let svc = StatisticalService::new(store.clone(), NodeRegistry::new());

        // Fire concurrent calls to BOTH `get_override` and `get_stats` -> singleflight must run ONCE
        let (o1, s1, o2, s2) = tokio::try_join!(
            svc.get_override(),
            svc.get_stats(),
            svc.get_override(),
            svc.get_stats(),
        )
        .unwrap();
        assert_eq!(o1.day_income, 5000);
        assert_eq!(s1.total_users, 42);
        assert_eq!(o2.month_income, 12000);
        assert_eq!(s2.today_income, 5000);
        assert_eq!(
            store.loads.load(Ordering::SeqCst),
            1,
            "concurrent get_override + get_stats must share one singleflight snapshot load"
        );

        // Subsequent call within 20s TTL hits cache with zero extra store load
        let _ = svc.get_stats().await.unwrap();
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);

        // Explicit invalidation triggers a fresh load
        svc.invalidate_dashboard_cache();
        let _ = svc.get_override().await.unwrap();
        assert_eq!(store.loads.load(Ordering::SeqCst), 2);
    }
}
