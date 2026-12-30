use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::models::{
    Coupon, GiftCardCode, GiftCardTemplate, Knowledge, MailTemplate, Notice, Order, Payment, Plan,
    Plugin, Server, ServerMachine, ServerRoute, Ticket, TicketMessage, User, normalize_email,
};
use crate::redis_pool::RuntimeRedisCache;
use crate::security::escape_like_pattern;
use crate::services::admin::dto::{
    AdminCouponQuery, AdminOrderQuery, AdminTicketQuery, AdminUserBulkScopeRequest, AdminUserQuery,
    AuditLogAdminBrief, AuditLogItemDto, AuditLogQuery, BulkScope, FilterItem, GiftCardCodeQuery,
    GiftCardDailyUsageDto, GiftCardStatisticsDto, GiftCardTemplateCreateRequest,
    GiftCardTemplateQuery, GiftCardTemplateUpdateRequest, GiftCardTotalStatsDto,
    GiftCardTypeStatDto, GiftCardUpdateCodeRequest, GiftCardUsageQuery, JobRunLogItemDto,
    JobRunLogQuery, KnowledgeSaveRequest, MachineHistoryQuery, MachineLoadHistoryItemDto,
    MailLogItemDto, MailLogQuery, NewAuditLog, NormalizedPlanSave, NormalizedServerSave,
    NormalizedUserUpdate, NoticeSaveRequest, OrderClawbackRequest, OrderClawbackResultDto,
    PaymentReconciliationDto, ServerGroupDto, ServerGroupSaveRequest, ServerMachineDto,
    ServerMachineNodeDto, ServerMachineSaveRequest, ServerRouteSaveRequest, SortClause, SortItem,
    SubscribeAbuseItemDto, SubscribeAbuseQuery, SubscribeGuardDashboardDto, SubscribeLogItemDto,
    SubscribeLogQuery, SubscribeRiskBurnItemDto, SubscribeRiskBurnQuery, SubscribeRiskDashboardDto,
    SubscribeRiskEventItemDto, SubscribeRiskEventQuery, SubscribeUserIpDetailDto,
    SubscribeUserStatDto, SubscribeUserStatsQuery, UserLoginLogItemDto, UserLoginLogQuery,
};
use crate::services::admin::store::{
    AdminStore, BoxFuture, GeneratedUserSpec, GiftCardCodeWithMeta, GiftCardTemplateWithStats,
    GiftCardUsageWithMeta, NewCouponSpec, NewGiftCardCodeSpec, NormalizedPaymentSave,
    OrderDetailRecord, OrderWithPlan, PlanWithStats, PluginUpsert, ServerRuntimeState,
    TicketDetailRecord, TicketWithUser, UserWithRelations,
};
use crate::services::admin_ops::validate_admin_commission_transition;
use crate::services::cache_keys;
use crate::services::client::SubscribeIpStat;
use crate::services::guest::plan_transfer_to_bytes;
use crate::services::statistical::start_of_day_cst;

fn is_pg_foreign_key_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23503")
    )
}

/// Manual log cleanup: count rows older than `before` (`None` = every row).
/// `count_sql` / `count_all_sql` are static per-table statements; only the
/// cutoff is a bound parameter, never table or column names.
async fn count_log_rows_before(
    db: &PgPool,
    count_sql: &'static str,
    count_all_sql: &'static str,
    before: Option<DateTime<Utc>>,
) -> AppResult<u64> {
    let count: i64 = match before {
        Some(cutoff) => {
            sqlx::query_scalar(count_sql)
                .bind(cutoff)
                .fetch_one(db)
                .await?
        }
        None => sqlx::query_scalar(count_all_sql).fetch_one(db).await?,
    };
    Ok(count.max(0) as u64)
}

/// Manual log cleanup: delete rows older than `before` (`None` = every row)
/// in chunks — same `ctid IN (SELECT … LIMIT 5000)` pattern as the daily
/// `reset:log` pruning, at most 200 batches, so a big table never trips
/// `statement_timeout = 25s`.
async fn delete_log_rows_before(
    db: &PgPool,
    delete_sql: &'static str,
    delete_all_sql: &'static str,
    before: Option<DateTime<Utc>>,
) -> AppResult<u64> {
    let mut total = 0_u64;
    for _ in 0..200 {
        let deleted = match before {
            Some(cutoff) => sqlx::query(delete_sql)
                .bind(cutoff)
                .execute(db)
                .await?
                .rows_affected(),
            None => sqlx::query(delete_all_sql)
                .execute(db)
                .await?
                .rows_affected(),
        };
        total = total.saturating_add(deleted);
        if deleted < 5000 {
            break;
        }
    }
    Ok(total)
}

/// Production PostgreSQL + optional Redis cache implementation of `AdminStore`.
pub struct PgRedisAdminStore {
    db: PgPool,
    redis: RuntimeRedisCache,
}

impl PgRedisAdminStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self { db, redis }
    }
}

/// Column type metadata for strictly typed PostgreSQL filter parameter binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterColType {
    Text,
    Numeric,
    Timestamp,
    Bool,
    Email,
    Uuid,
}

fn parse_filter_timestamp_str(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ts) = trimmed.parse::<i64>() {
        return DateTime::from_timestamp(ts, 0);
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::from_naive_utc_and_offset(naive, Utc));
    }
    None
}

fn parse_filter_timestamp_val(item: &Value) -> Option<DateTime<Utc>> {
    if let Some(ts) = item.as_i64() {
        return DateTime::from_timestamp(ts, 0);
    }
    item.as_str().and_then(parse_filter_timestamp_str)
}

fn resolve_order_filter_column(field_id: &str) -> Option<(&'static str, FilterColType)> {
    match field_id {
        "id" => Some(("o.id", FilterColType::Numeric)),
        "user_id" => Some(("o.user_id", FilterColType::Numeric)),
        "invite_user_id" => Some(("o.invite_user_id", FilterColType::Numeric)),
        "plan_id" => Some(("o.plan_id", FilterColType::Numeric)),
        "type" => Some(("o.\"type\"", FilterColType::Numeric)),
        "period" => Some(("o.period", FilterColType::Text)),
        "trade_no" => Some(("o.trade_no", FilterColType::Text)),
        "callback_no" => Some(("o.callback_no", FilterColType::Text)),
        "manual_paid" => Some(("o.manual_paid", FilterColType::Bool)),
        "total_amount" => Some(("o.total_amount", FilterColType::Numeric)),
        "status" => Some(("o.status", FilterColType::Numeric)),
        "commission_status" => Some(("o.commission_status", FilterColType::Numeric)),
        "commission_balance" => Some(("o.commission_balance", FilterColType::Numeric)),
        "paid_at" => Some(("o.paid_at", FilterColType::Timestamp)),
        "created_at" => Some(("o.created_at", FilterColType::Timestamp)),
        _ => None,
    }
}

fn resolve_user_filter_column(field_id: &str) -> Option<(&'static str, FilterColType)> {
    match field_id {
        "invite_user.email" => Some(("inv.email", FilterColType::Email)),
        "plan.name" => Some(("p.name", FilterColType::Text)),
        "id" => Some(("u.id", FilterColType::Numeric)),
        "email" => Some(("u.email", FilterColType::Email)),
        "uuid" => Some(("u.uuid", FilterColType::Uuid)),
        "token" => Some(("u.token", FilterColType::Text)),
        "telegram_id" => Some(("u.telegram_id", FilterColType::Numeric)),
        "invite_user_id" => Some(("u.invite_user_id", FilterColType::Numeric)),
        "plan_id" => Some(("u.plan_id", FilterColType::Numeric)),
        "group_id" | "group_ids" => Some(("u.group_id", FilterColType::Numeric)),
        "balance" => Some(("u.balance", FilterColType::Numeric)),
        "commission_balance" => Some(("u.commission_balance", FilterColType::Numeric)),
        "u" => Some(("u.u", FilterColType::Numeric)),
        "d" => Some(("u.d", FilterColType::Numeric)),
        "total_used" => Some(("(u.u::numeric + u.d::numeric)", FilterColType::Numeric)),
        "transfer_enable" => Some(("u.transfer_enable", FilterColType::Numeric)),
        "banned" => Some(("u.banned", FilterColType::Bool)),
        "is_admin" => Some(("u.is_admin", FilterColType::Bool)),
        "is_staff" => Some(("u.is_staff", FilterColType::Bool)),
        "online_count" => Some(("u.online_count", FilterColType::Numeric)),
        "remarks" => Some(("u.remarks", FilterColType::Text)),
        "expired_at" => Some(("u.expired_at", FilterColType::Timestamp)),
        "t" => Some(("u.t", FilterColType::Timestamp)),
        "created_at" => Some(("u.created_at", FilterColType::Timestamp)),
        _ => None,
    }
}

/// Validates that all user filter field names are whitelisted (never silently skipped).
pub(crate) fn validate_user_filters(filters: &[FilterItem]) -> AppResult<()> {
    for f in filters {
        if resolve_user_filter_column(&f.id).is_none() {
            return Err(AppError::validation(format!(
                "不支持的用户筛选字段: {}",
                f.id
            )));
        }
    }
    Ok(())
}

/// Safe whitelisted dynamic filter/sort helper (zero SQL injection, strictly typed PG bindings).
fn push_dynamic_filter(
    qb: &mut QueryBuilder<Postgres>,
    col_expr: &str,
    value: &Value,
    col_type: FilterColType,
) {
    if let Some(arr) = value.as_array() {
        if arr.is_empty() {
            qb.push("1=0");
            return;
        }
        match col_type {
            FilterColType::Numeric => {
                let parsed: Vec<i64> = arr
                    .iter()
                    .filter_map(|item| {
                        item.as_i64()
                            .or_else(|| item.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
                    })
                    .collect();
                if parsed.is_empty() {
                    qb.push("1=0");
                    return;
                }
                qb.push(col_expr);
                qb.push(" IN (");
                let mut sep = qb.separated(", ");
                for v in parsed {
                    sep.push_bind(v);
                }
                qb.push(")");
            }
            FilterColType::Bool => {
                let parsed: Vec<bool> = arr
                    .iter()
                    .filter_map(|item| {
                        item.as_bool()
                            .or_else(|| item.as_i64().map(|i| i != 0))
                            .or_else(|| {
                                item.as_str().and_then(|s| {
                                    match s.trim().to_ascii_lowercase().as_str() {
                                        "1" | "true" => Some(true),
                                        "0" | "false" => Some(false),
                                        _ => None,
                                    }
                                })
                            })
                    })
                    .collect();
                if parsed.is_empty() {
                    qb.push("1=0");
                    return;
                }
                qb.push(col_expr);
                qb.push(" IN (");
                let mut sep = qb.separated(", ");
                for v in parsed {
                    sep.push_bind(v);
                }
                qb.push(")");
            }
            FilterColType::Uuid => {
                let parsed: Vec<Uuid> = arr
                    .iter()
                    .filter_map(|item| item.as_str().and_then(|s| Uuid::parse_str(s.trim()).ok()))
                    .collect();
                if parsed.is_empty() {
                    qb.push("1=0");
                    return;
                }
                qb.push(col_expr);
                qb.push(" IN (");
                let mut sep = qb.separated(", ");
                for v in parsed {
                    sep.push_bind(v);
                }
                qb.push(")");
            }
            FilterColType::Timestamp => {
                let parsed: Vec<DateTime<Utc>> =
                    arr.iter().filter_map(parse_filter_timestamp_val).collect();
                if parsed.is_empty() {
                    qb.push("1=0");
                    return;
                }
                qb.push(col_expr);
                qb.push(" IN (");
                let mut sep = qb.separated(", ");
                for v in parsed {
                    sep.push_bind(v);
                }
                qb.push(")");
            }
            FilterColType::Email | FilterColType::Text => {
                qb.push(col_expr);
                qb.push(" IN (");
                let mut sep = qb.separated(", ");
                for item in arr {
                    let s = item
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| item.to_string());
                    let final_s = if col_type == FilterColType::Email {
                        normalize_email(&s)
                    } else {
                        s
                    };
                    sep.push_bind(final_s);
                }
                qb.push(")");
            }
        }
        return;
    }

    let raw_str = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => if *b { "1" } else { "0" }.to_string(),
        Value::Null => "null:".to_string(),
        _ => value.to_string(),
    };

    if let Some((op_raw, val_raw)) = raw_str.split_once(':') {
        let op = op_raw.to_ascii_lowercase();
        let val_str = if col_type == FilterColType::Email {
            normalize_email(val_raw)
        } else {
            val_raw.to_string()
        };
        match op.as_str() {
            "null" => {
                qb.push(col_expr);
                qb.push(" IS NULL");
                return;
            }
            "notnull" => {
                qb.push(col_expr);
                qb.push(" IS NOT NULL");
                return;
            }
            "eq" | "gt" | "gte" | "lt" | "lte" => {
                let sql_op = match op.as_str() {
                    "eq" => " = ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    _ => " <= ",
                };
                match col_type {
                    FilterColType::Timestamp => {
                        if let Some(dt) = parse_filter_timestamp_str(&val_str) {
                            qb.push(col_expr);
                            qb.push(sql_op);
                            qb.push_bind(dt);
                            return;
                        }
                        qb.push("1=0");
                        return;
                    }
                    FilterColType::Uuid => {
                        if let Ok(uid) = Uuid::parse_str(val_str.trim()) {
                            qb.push(col_expr);
                            qb.push(sql_op);
                            qb.push_bind(uid);
                            return;
                        }
                        if op == "eq" {
                            qb.push("1=0");
                            return;
                        }
                    }
                    FilterColType::Bool => {
                        let b =
                            matches!(val_str.trim().to_ascii_lowercase().as_str(), "1" | "true");
                        qb.push(col_expr);
                        qb.push(sql_op);
                        qb.push_bind(b);
                        return;
                    }
                    FilterColType::Numeric => {
                        if let Ok(num) = val_str.trim().parse::<i64>() {
                            qb.push(col_expr);
                            qb.push(sql_op);
                            qb.push_bind(num);
                            return;
                        }
                        qb.push("1=0");
                        return;
                    }
                    // M24: exact/comparison on text columns must not
                    // CAST (it defeats every index); email compares
                    // case-insensitively through LOWER(), which the
                    // idx_v2_user_lower_email expression index serves.
                    FilterColType::Email => {
                        qb.push("LOWER(");
                        qb.push(col_expr);
                        qb.push(")");
                        qb.push(sql_op);
                        qb.push_bind(val_str.to_ascii_lowercase());
                        return;
                    }
                    FilterColType::Text => {
                        qb.push(col_expr);
                        qb.push(sql_op);
                        qb.push_bind(val_str);
                        return;
                    }
                }
            }
            "like" | "notlike" => {
                qb.push("CAST(");
                qb.push(col_expr);
                qb.push(" AS TEXT) ");
                qb.push(if op == "notlike" {
                    "NOT ILIKE "
                } else {
                    "ILIKE "
                });
                qb.push_bind(format!(
                    "%{}%",
                    escape_like_pattern(&cap_search_pattern(&val_str))
                ));
                qb.push(" ESCAPE '\\'");
                return;
            }
            _ => {}
        }
    }

    // M24: a plain (operator-less) filter value used to become
    // `CAST(col AS TEXT) ILIKE '%v%'` for EVERY type -- a full scan
    // even for `id = 123`. Typed columns now compare exactly; a
    // complete email address compares exactly through LOWER()
    // (index); only genuinely partial text falls back to substring
    // ILIKE, with the pattern length capped. Substring search on
    // large tables additionally wants the optional pg_trgm indexes
    // in docs/migration-operations.md; admin concurrency is capped
    // by the heavy-query limiter on the admin router.
    match col_type {
        FilterColType::Numeric => {
            if let Ok(num) = raw_str.trim().parse::<i64>() {
                qb.push(col_expr);
                qb.push(" = ");
                qb.push_bind(num);
                return;
            }
        }
        FilterColType::Uuid => {
            if let Ok(uid) = Uuid::parse_str(raw_str.trim()) {
                qb.push(col_expr);
                qb.push(" = ");
                qb.push_bind(uid);
                return;
            }
        }
        FilterColType::Bool => {
            let t = raw_str.trim().to_ascii_lowercase();
            if matches!(t.as_str(), "1" | "true" | "0" | "false") {
                qb.push(col_expr);
                qb.push(" = ");
                qb.push_bind(matches!(t.as_str(), "1" | "true"));
                return;
            }
        }
        FilterColType::Email => {
            let plain = normalize_email(&raw_str);
            if is_complete_email(&plain) {
                qb.push("LOWER(");
                qb.push(col_expr);
                qb.push(") = ");
                qb.push_bind(plain);
                return;
            }
            qb.push(col_expr);
            qb.push(" ILIKE ");
            qb.push_bind(format!(
                "%{}%",
                escape_like_pattern(&cap_search_pattern(&plain))
            ));
            qb.push(" ESCAPE '\\'");
            return;
        }
        FilterColType::Text | FilterColType::Timestamp => {}
    }
    qb.push("CAST(");
    qb.push(col_expr);
    qb.push(" AS TEXT) ILIKE ");
    qb.push_bind(format!(
        "%{}%",
        escape_like_pattern(&cap_search_pattern(&raw_str))
    ));
    qb.push(" ESCAPE '\\'");
}

/// M24: bound admin substring-search patterns (a multi-KB pattern is
/// never a legitimate search and only makes the scan pricier).
fn cap_search_pattern(v: &str) -> String {
    v.chars().take(128).collect()
}

/// Whether `v` looks like a complete email address (one `@`, a dot
/// in the domain) and can therefore take the exact-match path.
fn is_complete_email(v: &str) -> bool {
    let Some((local, domain)) = v.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

fn push_order_filters(qb: &mut QueryBuilder<Postgres>, query: &AdminOrderQuery) -> AppResult<()> {
    if query.is_commission == Some(true) {
        qb.push(" AND o.invite_user_id IS NOT NULL AND o.status NOT IN (0, 2, 5) AND o.commission_balance > 0 AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id)");
    }
    for f in &query.filter {
        let Some((col, col_type)) = resolve_order_filter_column(&f.id) else {
            return Err(AppError::validation(format!(
                "不支持的订单筛选字段: {}",
                f.id
            )));
        };
        qb.push(" AND (");
        push_dynamic_filter(qb, col, &f.value, col_type);
        qb.push(")");
    }
    Ok(())
}

/// Appends user filters wrapped in an outer `AND (...)` group so `OR` clauses can never
/// escape base predicates such as `WHERE 1=1` or pagination cursors (`WHERE u.id > $1`).
pub(crate) fn push_user_filters(
    qb: &mut QueryBuilder<Postgres>,
    filters: &[FilterItem],
) -> AppResult<()> {
    validate_user_filters(filters)?;
    if filters.is_empty() {
        return Ok(());
    }
    qb.push(" AND (");
    for (idx, f) in filters.iter().enumerate() {
        let (col, col_type) = resolve_user_filter_column(&f.id)
            .ok_or_else(|| AppError::validation(format!("不支持的用户筛选字段: {}", f.id)))?;
        if idx > 0 {
            if f.logic
                .as_deref()
                .is_some_and(|l| l.eq_ignore_ascii_case("or"))
            {
                qb.push(" OR ");
            } else {
                qb.push(" AND ");
            }
        }
        qb.push("(");
        push_dynamic_filter(qb, col, &f.value, col_type);
        qb.push(")");
    }
    qb.push(")");
    Ok(())
}

fn push_user_sort(qb: &mut QueryBuilder<Postgres>, sorts: &[SortClause]) {
    let mut pushed = false;
    for s in sorts {
        let col = match s.id.as_str() {
            "id" => "u.id",
            "email" => "u.email",
            "balance" => "u.balance",
            "commission_balance" => "u.commission_balance",
            "transfer_enable" => "u.transfer_enable",
            "total_used" => "(u.u::numeric + u.d::numeric)",
            "u" => "u.u",
            "d" => "u.d",
            "expired_at" => "u.expired_at",
            "online_count" => "u.online_count",
            "banned" => "u.banned",
            "t" => "u.t",
            "created_at" => "u.created_at",
            _ => continue,
        };
        if !pushed {
            qb.push(" ORDER BY ");
            pushed = true;
        } else {
            qb.push(", ");
        }
        qb.push(col);
        qb.push(if s.desc {
            " DESC NULLS LAST"
        } else {
            " ASC NULLS LAST"
        });
    }
    if !pushed {
        qb.push(" ORDER BY u.id DESC");
    } else {
        qb.push(", u.id DESC");
    }
}

/// Node-list column sorting (server-side). The whitelist maps the frontend
/// sort ids to `v2_server` columns (`s.*`) and the joined runtime state
/// (`r.*`); anything else is ignored. `available_status` mirrors
/// `node_available_status` (CHECK_INTERVAL 300s) as a CASE expression so
/// status sorting matches the status chip the list renders. With no valid
/// clause the manual drag-sort order is kept.
fn push_server_sort(qb: &mut QueryBuilder<Postgres>, sorts: &[SortClause]) {
    const CHECK_INTERVAL: i64 = 300;
    let mut pushed = false;
    for s in sorts {
        let col: String = match s.id.as_str() {
            "id" => "s.id".to_string(),
            "name" => "s.name".to_string(),
            "rate" => "s.rate_bps".to_string(),
            "traffic" => "(s.u::numeric + s.d::numeric)".to_string(),
            "transfer_enable" => "s.transfer_enable".to_string(),
            "created_at" => "s.created_at".to_string(),
            "online" => "r.online_user_count".to_string(),
            "show" => "s.show".to_string(),
            "enabled" => "s.enabled".to_string(),
            "type" => "s.type".to_string(),
            "available_status" => format!(
                "CASE WHEN r.last_check_at IS NULL OR (EXTRACT(EPOCH FROM now())::bigint - r.last_check_at) >= {CHECK_INTERVAL} THEN 0 WHEN r.last_push_at IS NULL OR (EXTRACT(EPOCH FROM now())::bigint - r.last_push_at) >= {CHECK_INTERVAL} THEN 1 ELSE 2 END"
            ),
            _ => continue,
        };
        if !pushed {
            qb.push(" ORDER BY ");
            pushed = true;
        } else {
            qb.push(", ");
        }
        qb.push(col);
        qb.push(if s.desc {
            " DESC NULLS LAST"
        } else {
            " ASC NULLS LAST"
        });
    }
    if !pushed {
        qb.push(" ORDER BY s.sort ASC NULLS LAST, s.id ASC");
    } else {
        qb.push(", s.sort ASC NULLS LAST, s.id ASC");
    }
}

#[derive(sqlx::FromRow)]
struct JoinedUserRow {
    #[sqlx(flatten)]
    user: User,
    plan_name: Option<String>,
    group_name: Option<String>,
    invite_user_email: Option<String>,
    /// M24: `COUNT(*) OVER()` from `query_users` (single scan
    /// instead of COUNT + page queries); absent in other queries.
    #[sqlx(default)]
    total_count: i64,
}

impl From<JoinedUserRow> for UserWithRelations {
    fn from(r: JoinedUserRow) -> Self {
        Self {
            user: r.user,
            plan_name: r.plan_name,
            group_name: r.group_name,
            invite_user_email: r.invite_user_email,
        }
    }
}

/// One row of `v2_server_runtime_state` (node-reported runtime state).
#[derive(sqlx::FromRow)]
struct ServerRuntimeStateRow {
    server_id: i64,
    last_check_at: Option<i64>,
    last_push_at: Option<i64>,
    online_user_count: Option<i32>,
    load_status: Option<serde_json::Value>,
    last_load_at: Option<i64>,
    metrics: Option<serde_json::Value>,
}

impl AdminStore for PgRedisAdminStore {
    // -------------------------------------------------------------------------
    // Subscribe & Mail Templates
    // -------------------------------------------------------------------------
    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<HashMap<String, String>>> {
        Box::pin(async move {
            let rows: Vec<(String, Option<String>)> =
                sqlx::query_as("SELECT name, content FROM v2_subscribe_templates")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows
                .into_iter()
                .map(|(k, v)| (k, v.unwrap_or_default()))
                .collect())
        })
    }

    fn upsert_subscribe_template(&self, name: &str, content: &str) -> BoxFuture<'_, AppResult<()>> {
        let k = name.to_string();
        let v = content.to_string();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_subscribe_templates (name, content, created_at, updated_at)
                VALUES ($1, $2, NOW(), NOW())
                ON CONFLICT (name) DO UPDATE SET content = EXCLUDED.content, updated_at = NOW()
                "#,
            )
            .bind(&k)
            .bind(&v)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn list_mail_templates(&self) -> BoxFuture<'_, AppResult<Vec<MailTemplate>>> {
        Box::pin(async move {
            let rows: Vec<MailTemplate> =
                sqlx::query_as("SELECT * FROM v2_mail_templates ORDER BY id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn get_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<Option<MailTemplate>>> {
        let n = name.to_string();
        Box::pin(async move {
            let row: Option<MailTemplate> =
                sqlx::query_as("SELECT * FROM v2_mail_templates WHERE name = $1")
                    .bind(&n)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn upsert_mail_template(
        &self,
        name: &str,
        subject: &str,
        content: &str,
    ) -> BoxFuture<'_, AppResult<()>> {
        let n = name.to_string();
        let s = subject.to_string();
        let c = content.to_string();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_mail_templates (name, subject, content, created_at, updated_at)
                VALUES ($1, $2, $3, NOW(), NOW())
                ON CONFLICT (name) DO UPDATE
                SET subject = EXCLUDED.subject, content = EXCLUDED.content, updated_at = NOW()
                "#,
            )
            .bind(&n)
            .bind(&s)
            .bind(&c)
            .execute(&self.db)
            .await?;
            self.redis.del(&cache_keys::mail_template(&n)).await;
            Ok(())
        })
    }

    fn delete_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let n = name.to_string();
        Box::pin(async move {
            sqlx::query("DELETE FROM v2_mail_templates WHERE name = $1")
                .bind(&n)
                .execute(&self.db)
                .await?;
            self.redis.del(&cache_keys::mail_template(&n)).await;
            Ok(())
        })
    }

    // -------------------------------------------------------------------------
    // Plugins & Audit Logs
    // -------------------------------------------------------------------------
    fn list_plugins(&self) -> BoxFuture<'_, AppResult<Vec<Plugin>>> {
        Box::pin(async move {
            let rows: Vec<Plugin> = sqlx::query_as("SELECT * FROM v2_plugins ORDER BY id ASC")
                .fetch_all(&self.db)
                .await?;
            Ok(rows)
        })
    }

    fn find_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Plugin>>> {
        let c = code.to_string();
        Box::pin(async move {
            let row: Option<Plugin> = sqlx::query_as("SELECT * FROM v2_plugins WHERE code = $1")
                .bind(&c)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn upsert_plugin(&self, plugin: PluginUpsert<'_>) -> BoxFuture<'_, AppResult<()>> {
        let p = plugin;
        let code = p.code.to_string();
        let name = p.name.to_string();
        let ptype = p.plugin_type.to_string();
        let ver = p.version.to_string();
        let description = p.description.to_string();
        let author = p.author.to_string();
        let is_protected = p.is_protected;
        let source = p.source.to_string();
        let config = p.config;
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_plugins (name, code, "type", version, description, author, is_enabled, is_protected, source, config, installed_at, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $6, TRUE, $7, $8, $9, NOW(), NOW(), NOW())
                ON CONFLICT (code) DO UPDATE
                SET name = EXCLUDED.name, "type" = EXCLUDED."type", version = EXCLUDED.version,
                    description = EXCLUDED.description, author = EXCLUDED.author,
                    is_protected = EXCLUDED.is_protected, source = EXCLUDED.source,
                    updated_at = NOW()
                "#,
            )
            .bind(&name)
            .bind(&code)
            .bind(&ptype)
            .bind(&ver)
            .bind(&description)
            .bind(&author)
            .bind(is_protected)
            .bind(&source)
            .bind(Json(config))
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn set_plugin_enabled(&self, code: &str, enabled: bool) -> BoxFuture<'_, AppResult<bool>> {
        let c = code.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_plugins SET is_enabled = $1, updated_at = NOW() WHERE code = $2",
            )
            .bind(enabled)
            .bind(&c)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn update_plugin_config(&self, code: &str, config: Value) -> BoxFuture<'_, AppResult<bool>> {
        let c = code.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_plugins SET config = $1, updated_at = NOW() WHERE code = $2",
            )
            .bind(Json(config))
            .bind(&c)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn update_plugin_config_merged_round27(
        &self,
        code: &str,
        submitted: Value,
        payment_method: Option<String>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let c = code.to_string();
        let db = self.db.clone();
        Box::pin(async move {
            // Round-27 A27-P2-1 (`round27_payment_config_merge_in_tx`):
            // merge + masked-restore from the CURRENT row under
            // its lock; a stale form's snapshot can no longer
            // resurrect a rotated secret / corrected key.
            let mut tx = db.begin().await?;
            let row: Option<Option<Json<Value>>> =
                sqlx::query_scalar("SELECT config FROM v2_plugins WHERE code = $1 FOR UPDATE")
                    .bind(&c)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(stored) = row else {
                tx.rollback().await?;
                return Ok(false);
            };
            let stored = stored.map(|j| j.0);
            let merged = crate::plugins::info::merge_plugin_config(stored.as_ref(), &submitted);
            let config = match payment_method.as_deref() {
                Some(method) => crate::plugins::forms::restore_masked_payment_config(
                    method,
                    merged,
                    stored.as_ref(),
                ),
                None => merged,
            };
            let res = sqlx::query(
                "UPDATE v2_plugins SET config = $1, updated_at = NOW() WHERE code = $2",
            )
            .bind(Json(config))
            .bind(&c)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn delete_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<bool>> {
        let c = code.to_string();
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_plugins WHERE code = $1")
                .bind(&c)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn insert_audit_log(&self, log: &NewAuditLog) -> BoxFuture<'_, AppResult<()>> {
        let l = log.clone();
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_admin_audit_log (admin_id, action, method, uri, request_data, ip, created_at, updated_at)
                VALUES ($1, $2, $3, $4, $5, $6, NOW(), NOW())
                "#,
            )
            .bind(l.admin_id)
            .bind(&l.action)
            .bind(&l.method)
            .bind(&l.uri)
            .bind(l.request_data.map(Json))
            .bind(&l.ip)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }

    fn query_audit_logs(
        &self,
        query: &AuditLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<AuditLogItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(10, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_admin_audit_log a WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT a.id, a.admin_id, u.email AS admin_email, a.action, a.method, a.uri, \
                 a.request_data, a.ip, a.created_at, a.updated_at \
                 FROM v2_admin_audit_log a LEFT JOIN v2_user u ON u.id = a.admin_id WHERE 1=1",
            );

            macro_rules! push_audit_filters {
                ($qb:expr) => {
                    if let Some(ref action) = q.action {
                        if !action.trim().is_empty() {
                            $qb.push(" AND a.action = ");
                            $qb.push_bind(action.trim().to_string());
                        }
                    }
                    if let Some(admin_id) = q.admin_id {
                        $qb.push(" AND a.admin_id = ");
                        $qb.push_bind(admin_id);
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (a.uri ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR CAST(a.request_data AS TEXT) ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                };
            }
            push_audit_filters!(count_qb);
            push_audit_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY a.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                admin_id: i64,
                admin_email: Option<String>,
                action: String,
                method: String,
                uri: String,
                request_data: Option<Json<Value>>,
                ip: Option<String>,
                created_at: DateTime<Utc>,
                updated_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| AuditLogItemDto {
                    id: r.id,
                    admin_id: r.admin_id,
                    admin: r.admin_email.map(|email| AuditLogAdminBrief {
                        id: r.admin_id,
                        email,
                    }),
                    action: r.action,
                    method: r.method,
                    uri: r.uri,
                    request_data: r.request_data.map(|j| j.0),
                    ip: r.ip,
                    created_at: r.created_at,
                    updated_at: r.updated_at,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn query_user_login_logs(
        &self,
        query: &UserLoginLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserLoginLogItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(10, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_user_login_log l WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT l.id, l.user_id, l.email, l.ip, l.user_agent, l.success, l.failure_reason, l.created_at FROM v2_user_login_log l WHERE 1=1",
            );

            macro_rules! push_login_log_filters {
                ($qb:expr) => {
                    if let Some(success) = q.success {
                        $qb.push(" AND l.success = ");
                        $qb.push_bind(success);
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (l.email ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR l.ip ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                };
            }
            push_login_log_filters!(count_qb);
            push_login_log_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY l.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                user_id: Option<i64>,
                email: String,
                ip: Option<String>,
                user_agent: Option<String>,
                success: bool,
                failure_reason: Option<String>,
                created_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| UserLoginLogItemDto {
                    id: r.id,
                    user_id: r.user_id,
                    email: r.email,
                    ip: r
                        .ip
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "未知 IP".to_string()),
                    device: crate::user_agent::describe_user_agent(r.user_agent.as_deref()),
                    user_agent: r.user_agent,
                    success: r.success,
                    failure_reason: r.failure_reason,
                    created_at: r.created_at,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn query_job_run_logs(
        &self,
        query: &JobRunLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<JobRunLogItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(10, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            // NOTE: keep the SQL on single physical lines. A `\\` + newline
            // inside a Rust string literal is a line continuation, but a
            // literal `\\\n` (backslash + `n`) lands in the SQL as a stray
            // backslash and PostgreSQL rejects it — that exact typo 500'd
            // the login-log list endpoint once (2026-12-08).
            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_job_run_log l WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT l.id, l.queue, l.job_name, l.success, l.error, l.attempts, l.duration_ms, l.started_at, l.finished_at FROM v2_job_run_log l WHERE 1=1",
            );

            macro_rules! push_job_run_log_filters {
                ($qb:expr) => {
                    if let Some(success) = q.success {
                        $qb.push(" AND l.success = ");
                        $qb.push_bind(success);
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (l.job_name ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR l.queue ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                };
            }
            push_job_run_log_filters!(count_qb);
            push_job_run_log_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY l.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                queue: String,
                job_name: String,
                success: bool,
                error: Option<String>,
                attempts: i32,
                duration_ms: i64,
                started_at: DateTime<Utc>,
                finished_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| JobRunLogItemDto {
                    id: r.id,
                    queue: r.queue,
                    job_name: r.job_name,
                    success: r.success,
                    error: r.error,
                    attempts: r.attempts,
                    duration_ms: r.duration_ms,
                    started_at: r.started_at,
                    finished_at: r.finished_at,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn query_mail_logs(
        &self,
        query: &MailLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<MailLogItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(10, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            // NOTE: keep the SQL on single physical lines (see the note in
            // `query_job_run_logs` — a stray backslash once 500'd a log list).
            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_mail_log l WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT l.id, l.email, l.subject, l.template_name, l.error, l.created_at FROM v2_mail_log l WHERE 1=1",
            );

            macro_rules! push_mail_log_filters {
                ($qb:expr) => {
                    if let Some(success) = q.success {
                        if success {
                            $qb.push(" AND l.error IS NULL");
                        } else {
                            $qb.push(" AND l.error IS NOT NULL");
                        }
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (l.email ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR l.subject ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                    if let Some(ref tpl) = q.template_name {
                        if !tpl.trim().is_empty() {
                            $qb.push(" AND l.template_name = ");
                            $qb.push_bind(tpl.trim().to_string());
                        }
                    }
                    if let Some(start) = q.start {
                        $qb.push(" AND l.created_at >= ");
                        $qb.push_bind(start);
                    }
                    if let Some(end) = q.end {
                        $qb.push(" AND l.created_at < ");
                        $qb.push_bind(end);
                    }
                };
            }
            push_mail_log_filters!(count_qb);
            push_mail_log_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY l.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                email: String,
                subject: String,
                template_name: String,
                error: Option<String>,
                created_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| MailLogItemDto {
                    id: r.id,
                    email: r.email,
                    subject: r.subject,
                    template_name: r.template_name,
                    success: r.error.is_none(),
                    error: r.error,
                    created_at: r.created_at,
                })
                .collect();
            Ok((items, total))
        })
    }

    // -------------------------------------------------------------------------
    // Manual log cleanup (admin "清理日志" button)
    // -------------------------------------------------------------------------

    fn count_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            count_log_rows_before(
                &db,
                "SELECT COUNT(*)::BIGINT FROM v2_user_login_log WHERE created_at < $1",
                "SELECT COUNT(*)::BIGINT FROM v2_user_login_log",
                before,
            )
            .await
        })
    }

    fn count_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            count_log_rows_before(
                &db,
                "SELECT COUNT(*)::BIGINT FROM v2_admin_audit_log WHERE created_at < $1",
                "SELECT COUNT(*)::BIGINT FROM v2_admin_audit_log",
                before,
            )
            .await
        })
    }

    fn count_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            count_log_rows_before(
                &db,
                "SELECT COUNT(*)::BIGINT FROM v2_job_run_log WHERE started_at < $1",
                "SELECT COUNT(*)::BIGINT FROM v2_job_run_log",
                before,
            )
            .await
        })
    }

    fn count_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            count_log_rows_before(
                &db,
                "SELECT COUNT(*)::BIGINT FROM v2_mail_log WHERE created_at < $1",
                "SELECT COUNT(*)::BIGINT FROM v2_mail_log",
                before,
            )
            .await
        })
    }

    fn delete_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            delete_log_rows_before(
                &db,
                "DELETE FROM v2_user_login_log WHERE ctid IN (SELECT ctid FROM v2_user_login_log WHERE created_at < $1 LIMIT 5000)",
                "DELETE FROM v2_user_login_log WHERE ctid IN (SELECT ctid FROM v2_user_login_log LIMIT 5000)",
                before,
            )
            .await
        })
    }

    fn delete_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            delete_log_rows_before(
                &db,
                "DELETE FROM v2_admin_audit_log WHERE ctid IN (SELECT ctid FROM v2_admin_audit_log WHERE created_at < $1 LIMIT 5000)",
                "DELETE FROM v2_admin_audit_log WHERE ctid IN (SELECT ctid FROM v2_admin_audit_log LIMIT 5000)",
                before,
            )
            .await
        })
    }

    fn delete_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            delete_log_rows_before(
                &db,
                "DELETE FROM v2_job_run_log WHERE ctid IN (SELECT ctid FROM v2_job_run_log WHERE started_at < $1 LIMIT 5000)",
                "DELETE FROM v2_job_run_log WHERE ctid IN (SELECT ctid FROM v2_job_run_log LIMIT 5000)",
                before,
            )
            .await
        })
    }

    fn delete_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let db = self.db.clone();
        Box::pin(async move {
            delete_log_rows_before(
                &db,
                "DELETE FROM v2_mail_log WHERE ctid IN (SELECT ctid FROM v2_mail_log WHERE created_at < $1 LIMIT 5000)",
                "DELETE FROM v2_mail_log WHERE ctid IN (SELECT ctid FROM v2_mail_log LIMIT 5000)",
                before,
            )
            .await
        })
    }

    // -------------------------------------------------------------------------
    // SubscriptionGuard (`v2_subscribe_log` / `v2_subscribe_abuse`)
    // -------------------------------------------------------------------------
    fn get_subscribe_guard_dashboard(
        &self,
    ) -> BoxFuture<'_, AppResult<SubscribeGuardDashboardDto>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Counts {
                today_pulls: i64,
                today_users: i64,
                suspicious_users: i64,
                total_abuse: i64,
                total_logs: i64,
            }
            // "今日" is the Beijing (CST) calendar day; the DB session runs in
            // UTC, so the boundary is computed in Rust and bound, not
            // `date_trunc('day', NOW())`.
            let today_start = start_of_day_cst(Utc::now());
            let counts: Counts = sqlx::query_as(
                r#"
                SELECT
                    (SELECT COUNT(*)::bigint FROM v2_subscribe_log
                      WHERE created_at >= $1) AS today_pulls,
                    (SELECT COUNT(DISTINCT user_id)::bigint FROM v2_subscribe_log
                      WHERE created_at >= $1
                        AND user_id IS NOT NULL) AS today_users,
                    (SELECT COUNT(*)::bigint FROM (
                        SELECT user_id FROM v2_subscribe_log
                        WHERE created_at >= NOW() - INTERVAL '24 hours'
                          AND success = TRUE AND user_id IS NOT NULL
                        GROUP BY user_id HAVING COUNT(DISTINCT ip) >= 3
                    ) s) AS suspicious_users,
                    (SELECT COUNT(*)::bigint FROM v2_subscribe_abuse) AS total_abuse,
                    (SELECT COUNT(*)::bigint FROM v2_subscribe_log) AS total_logs
                "#,
            )
            .bind(today_start)
            .fetch_one(&self.db)
            .await?;
            Ok(SubscribeGuardDashboardDto {
                today_pulls: counts.today_pulls,
                today_users: counts.today_users,
                suspicious_users: counts.suspicious_users,
                total_abuse: counts.total_abuse,
                total_logs: counts.total_logs,
            })
        })
    }

    fn query_subscribe_logs(
        &self,
        query: &SubscribeLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeLogItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 100);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_subscribe_log l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT l.id, l.user_id, u.email, l.ip, l.ip_region, l.user_agent, \
                 l.client, l.token_prefix, l.success, l.failure_reason, l.created_at, \
                 COALESCE(u.banned, FALSE) AS user_banned \
                 FROM v2_subscribe_log l LEFT JOIN v2_user u ON u.id = l.user_id WHERE 1=1",
            );
            macro_rules! push_subscribe_log_filters {
                ($qb:expr) => {
                    if let Some(uid) = q.user_id {
                        $qb.push(" AND l.user_id = ");
                        $qb.push_bind(uid);
                    }
                    if let Some(success) = q.success {
                        $qb.push(" AND l.success = ");
                        $qb.push_bind(success);
                    }
                    if let Some(start) = q.start_ts {
                        $qb.push(" AND l.created_at >= to_timestamp(");
                        $qb.push_bind(start as f64);
                        $qb.push(")");
                    }
                    if let Some(end) = q.end_ts {
                        $qb.push(" AND l.created_at <= to_timestamp(");
                        $qb.push_bind(end as f64);
                        $qb.push(")");
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (u.email ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR l.ip ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                };
            }
            push_subscribe_log_filters!(count_qb);
            push_subscribe_log_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY l.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                user_id: Option<i64>,
                email: Option<String>,
                ip: Option<String>,
                ip_region: Option<String>,
                user_agent: Option<String>,
                client: Option<String>,
                token_prefix: Option<String>,
                success: bool,
                failure_reason: Option<String>,
                created_at: DateTime<Utc>,
                user_banned: bool,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| SubscribeLogItemDto {
                    id: r.id,
                    user_id: r.user_id,
                    email: r.email,
                    ip: r.ip.unwrap_or_else(|| "未知 IP".to_string()),
                    ip_region: r.ip_region,
                    client: r
                        .client
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "未知".to_string()),
                    user_agent: r.user_agent,
                    token_prefix: r.token_prefix,
                    success: r.success,
                    failure_reason: r.failure_reason,
                    created_at: r.created_at,
                    user_banned: r.user_banned,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn query_subscribe_abuse(
        &self,
        query: &SubscribeAbuseQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeAbuseItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 100);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_subscribe_abuse a LEFT JOIN v2_user u ON u.id = a.user_id WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT a.id, a.user_id, u.email, a.unique_ip_count, a.ip_list, \
                 a.action_taken, a.details, a.created_at, COALESCE(u.banned, FALSE) AS user_banned \
                 FROM v2_subscribe_abuse a LEFT JOIN v2_user u ON u.id = a.user_id WHERE 1=1",
            );
            macro_rules! push_subscribe_abuse_filters {
                ($qb:expr) => {
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND u.email ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\'");
                        }
                    }
                };
            }
            push_subscribe_abuse_filters!(count_qb);
            push_subscribe_abuse_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY a.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                user_id: i64,
                email: Option<String>,
                unique_ip_count: i16,
                ip_list: Value,
                action_taken: String,
                details: Option<Value>,
                created_at: DateTime<Utc>,
                user_banned: bool,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| SubscribeAbuseItemDto {
                    id: r.id,
                    user_id: r.user_id,
                    email: r.email,
                    unique_ip_count: i64::from(r.unique_ip_count),
                    ip_list: r.ip_list,
                    action_taken: r.action_taken,
                    details: r.details,
                    created_at: r.created_at,
                    user_banned: r.user_banned,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn get_subscribe_user_stats(
        &self,
        query: &SubscribeUserStatsQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeUserStatDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let hours = q.hours.unwrap_or(24).max(1);
            let min_ips = q.min_ips.unwrap_or(2).max(1);
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 100);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let (total,): (i64,) = sqlx::query_as(
                r#"
                SELECT COUNT(*)::bigint FROM (
                    SELECT user_id FROM v2_subscribe_log
                    WHERE created_at >= NOW() - ($1 * INTERVAL '1 hour')
                      AND success = TRUE AND user_id IS NOT NULL
                    GROUP BY user_id HAVING COUNT(DISTINCT ip) >= $2
                ) t
                "#,
            )
            .bind(hours)
            .bind(min_ips)
            .fetch_one(&self.db)
            .await?;

            #[derive(sqlx::FromRow)]
            struct Row {
                user_id: i64,
                email: Option<String>,
                unique_ips: i64,
                total_pulls: i64,
                last_pull: DateTime<Utc>,
                user_banned: bool,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT l.user_id, u.email,
                       COUNT(DISTINCT l.ip)::bigint AS unique_ips,
                       COUNT(*)::bigint AS total_pulls,
                       MAX(l.created_at) AS last_pull,
                       COALESCE(BOOL_OR(u.banned), FALSE) AS user_banned
                FROM v2_subscribe_log l
                LEFT JOIN v2_user u ON u.id = l.user_id
                WHERE l.created_at >= NOW() - ($1 * INTERVAL '1 hour')
                  AND l.success = TRUE AND l.user_id IS NOT NULL
                GROUP BY l.user_id, u.email
                HAVING COUNT(DISTINCT l.ip) >= $2
                ORDER BY unique_ips DESC, total_pulls DESC
                LIMIT $3 OFFSET $4
                "#,
            )
            .bind(hours)
            .bind(min_ips)
            .bind(page_size)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;
            let items = rows
                .into_iter()
                .map(|r| SubscribeUserStatDto {
                    user_id: r.user_id,
                    email: r.email,
                    unique_ips: r.unique_ips,
                    total_pulls: r.total_pulls,
                    last_pull: r.last_pull,
                    user_banned: r.user_banned,
                })
                .collect();
            Ok((items, total))
        })
    }

    fn get_subscribe_user_ip_detail(
        &self,
        user_id: i64,
        hours: i64,
    ) -> BoxFuture<'_, AppResult<SubscribeUserIpDetailDto>> {
        let hours = hours.max(1);
        Box::pin(async move {
            let email: Option<String> =
                sqlx::query_scalar("SELECT email FROM v2_user WHERE id = $1")
                    .bind(user_id)
                    .fetch_optional(&self.db)
                    .await?;
            let rows: Vec<(String, Option<String>, i64, DateTime<Utc>)> = sqlx::query_as(
                r#"
                SELECT ip, MAX(ip_region), COUNT(*)::bigint, MAX(created_at)
                FROM v2_subscribe_log
                WHERE user_id = $1 AND success = TRUE
                  AND created_at >= NOW() - ($2 * INTERVAL '1 hour')
                GROUP BY ip
                ORDER BY COUNT(*) DESC, MAX(created_at) DESC
                "#,
            )
            .bind(user_id)
            .bind(hours)
            .fetch_all(&self.db)
            .await?;
            let total_pulls: i64 = rows.iter().map(|r| r.2).sum();
            let ips = rows
                .into_iter()
                .map(|(ip, region, pull_count, last_pull)| SubscribeIpStat {
                    ip,
                    region,
                    pull_count,
                    last_pull,
                })
                .collect::<Vec<_>>();
            let unique_ips = ips.len() as i64;
            Ok(SubscribeUserIpDetailDto {
                user_id,
                email,
                hours,
                unique_ips,
                total_pulls,
                ips,
            })
        })
    }

    fn delete_subscribe_abuse(&self, user_id: i64) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_subscribe_abuse WHERE user_id = $1")
                .bind(user_id)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected())
        })
    }

    fn clean_subscribe_logs(&self, days: i64) -> BoxFuture<'_, AppResult<u64>> {
        // Round-3 P1-17: floor at 1 day (service layer rejects < 1;
        // this is the backstop) and delete in bounded chunks so a
        // huge backlog cannot hold one long transaction / blow the
        // request timeout mid-delete.
        let days = days.max(1);
        Box::pin(async move {
            let mut total: u64 = 0;
            loop {
                let res = sqlx::query(
                    "DELETE FROM v2_subscribe_log WHERE id IN (\
                         SELECT id FROM v2_subscribe_log \
                         WHERE created_at < NOW() - ($1 * INTERVAL '1 day') \
                         LIMIT 5000)",
                )
                .bind(days)
                .execute(&self.db)
                .await?;
                let n = res.rows_affected();
                total += n;
                if n < 5000 {
                    break;
                }
            }
            Ok(total)
        })
    }

    fn get_subscribe_risk_dashboard(&self) -> BoxFuture<'_, AppResult<SubscribeRiskDashboardDto>> {
        Box::pin(async move {
            // Original `RiskAdminController::dashboard`: today counts are
            // computed in the server's local day (events store unix
            // seconds; `to_timestamp` converts them to timestamptz).
            #[derive(sqlx::FromRow)]
            struct Counts {
                today_allowed: i64,
                today_blocked: i64,
                pending_burns: i64,
                total_events: i64,
            }
            // "今日" is the Beijing (CST) calendar day. `created_at` here is
            // unix seconds, so the boundary is the CST-midnight unix timestamp
            // computed in Rust — `date_trunc('day', NOW())` is UTC midnight.
            let today_start_ts = start_of_day_cst(Utc::now()).timestamp();
            let counts: Counts = sqlx::query_as(
                r#"
                SELECT
                    (SELECT COUNT(*)::bigint FROM v2_subscription_risk_events
                      WHERE created_at >= $1
                        AND decision = 'allow') AS today_allowed,
                    (SELECT COUNT(*)::bigint FROM v2_subscription_risk_events
                      WHERE created_at >= $1
                        AND decision = 'deny') AS today_blocked,
                    (SELECT COUNT(*)::bigint FROM v2_subscription_risk_burns
                      WHERE rotated_at IS NULL AND cancelled_at IS NULL) AS pending_burns,
                    (SELECT COUNT(*)::bigint FROM v2_subscription_risk_events) AS total_events
                "#,
            )
            .bind(today_start_ts)
            .fetch_one(&self.db)
            .await?;
            Ok(SubscribeRiskDashboardDto {
                today_allowed: counts.today_allowed,
                today_blocked: counts.today_blocked,
                pending_burns: counts.pending_burns,
                total_events: counts.total_events,
            })
        })
    }

    fn query_subscribe_risk_events(
        &self,
        query: &SubscribeRiskEventQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskEventItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 100);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_subscription_risk_events e WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT e.id, e.user_id, u.email, e.ip, e.user_agent, e.decision, \
                 e.reason, e.response_status::BIGINT, e.blocked_until, e.created_at \
                 FROM v2_subscription_risk_events e LEFT JOIN v2_user u ON u.id = e.user_id WHERE 1=1",
            );
            macro_rules! push_subscribe_risk_filters {
                ($qb:expr) => {
                    if let Some(uid) = q.user_id {
                        $qb.push(" AND e.user_id = ");
                        $qb.push_bind(uid);
                    }
                    if let Some(ref decision) = q.decision {
                        let decision = decision.trim();
                        if !decision.is_empty() {
                            $qb.push(" AND e.decision = ");
                            $qb.push_bind(decision.to_string());
                        }
                    }
                    if let Some(ref reason) = q.reason {
                        let reason = reason.trim();
                        if !reason.is_empty() {
                            $qb.push(" AND e.reason = ");
                            $qb.push_bind(reason.to_string());
                        }
                    }
                    if let Some(start) = q.start_ts {
                        $qb.push(" AND e.created_at >= ");
                        $qb.push_bind(start);
                    }
                    if let Some(end) = q.end_ts {
                        $qb.push(" AND e.created_at <= ");
                        $qb.push_bind(end);
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND (u.email ILIKE ");
                            $qb.push_bind(pat.clone());
                            $qb.push(" ESCAPE '\\' OR e.ip ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\')");
                        }
                    }
                };
            }
            push_subscribe_risk_filters!(count_qb);
            push_subscribe_risk_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY e.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                user_id: i64,
                email: Option<String>,
                ip: Option<String>,
                user_agent: Option<String>,
                decision: String,
                reason: String,
                response_status: Option<i64>,
                blocked_until: Option<i64>,
                created_at: i64,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| SubscribeRiskEventItemDto {
                    id: r.id,
                    user_id: r.user_id,
                    email: r.email,
                    ip: r.ip.clone(),
                    ip_region: r
                        .ip
                        .as_deref()
                        .map(crate::geo::lookup_geo)
                        .filter(|g| !g.is_empty()),
                    user_agent: r.user_agent,
                    decision: r.decision,
                    reason: r.reason,
                    response_status: r.response_status,
                    blocked_until: r.blocked_until,
                    created_at: DateTime::from_timestamp(r.created_at, 0).unwrap_or_default(),
                })
                .collect();
            Ok((items, total))
        })
    }

    fn query_subscribe_risk_burns(
        &self,
        query: &SubscribeRiskBurnQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskBurnItemDto>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 100);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_subscription_risk_burns b WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT b.user_id, u.email, b.first_success_at, b.expires_at, \
                 b.rotated_at, b.cancelled_at \
                 FROM v2_subscription_risk_burns b LEFT JOIN v2_user u ON u.id = b.user_id WHERE 1=1",
            );
            macro_rules! push_subscribe_risk_burn_filters {
                ($qb:expr) => {
                    if let Some(uid) = q.user_id {
                        $qb.push(" AND b.user_id = ");
                        $qb.push_bind(uid);
                    }
                    if let Some(ref status) = q.status {
                        match status.trim() {
                            "pending" => {
                                $qb.push(" AND b.rotated_at IS NULL AND b.cancelled_at IS NULL");
                            }
                            "rotated" => {
                                $qb.push(" AND b.rotated_at IS NOT NULL");
                            }
                            "cancelled" => {
                                $qb.push(" AND b.cancelled_at IS NOT NULL");
                            }
                            _ => {}
                        }
                    }
                    if let Some(ref kw) = q.keyword {
                        if !kw.trim().is_empty() {
                            let pat = format!("%{}%", escape_like_pattern(kw.trim()));
                            $qb.push(" AND u.email ILIKE ");
                            $qb.push_bind(pat);
                            $qb.push(" ESCAPE '\\'");
                        }
                    }
                };
            }
            push_subscribe_risk_burn_filters!(count_qb);
            push_subscribe_risk_burn_filters!(data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY b.expires_at DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                user_id: i64,
                email: Option<String>,
                first_success_at: i64,
                expires_at: i64,
                rotated_at: Option<i64>,
                cancelled_at: Option<i64>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let items = rows
                .into_iter()
                .map(|r| {
                    let status = if r.rotated_at.is_some() {
                        "rotated"
                    } else if r.cancelled_at.is_some() {
                        "cancelled"
                    } else {
                        "pending"
                    };
                    SubscribeRiskBurnItemDto {
                        user_id: r.user_id,
                        email: r.email,
                        first_success_at: DateTime::from_timestamp(r.first_success_at, 0)
                            .unwrap_or_default(),
                        expires_at: DateTime::from_timestamp(r.expires_at, 0).unwrap_or_default(),
                        rotated_at: r.rotated_at.and_then(|ts| DateTime::from_timestamp(ts, 0)),
                        cancelled_at: r
                            .cancelled_at
                            .and_then(|ts| DateTime::from_timestamp(ts, 0)),
                        status: status.to_string(),
                    }
                })
                .collect();
            Ok((items, total))
        })
    }

    fn cancel_subscribe_risk_burn(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(
            async move { crate::services::risk::burn_cancel(&self.db, user_id, Utc::now()).await },
        )
    }

    fn clean_subscribe_risk_events(
        &self,
        start_at: i64,
        end_at: i64,
    ) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            // Original `RiskAdminController::cleanEvents`: batched deletes
            // of 1000 rows inside the [start_at, end_at] unix range.
            let mut total = 0_u64;
            for _ in 0..200 {
                let deleted = sqlx::query(
                    "DELETE FROM v2_subscription_risk_events \
                     WHERE ctid IN (SELECT ctid FROM v2_subscription_risk_events \
                                    WHERE created_at BETWEEN $1 AND $2 LIMIT 1000)",
                )
                .bind(start_at)
                .bind(end_at)
                .execute(&self.db)
                .await?
                .rows_affected();
                total = total.saturating_add(deleted);
                if deleted < 1000 {
                    break;
                }
            }
            Ok(total)
        })
    }

    // -------------------------------------------------------------------------
    // Server Groups & Routes
    // -------------------------------------------------------------------------
    fn list_server_groups(&self) -> BoxFuture<'_, AppResult<Vec<ServerGroupDto>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                name: String,
                users_count: i64,
                server_count: i64,
                created_at: DateTime<Utc>,
                updated_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT
                    g.id, g.name, g.created_at, g.updated_at,
                    (SELECT COUNT(*)::BIGINT FROM v2_user u WHERE u.group_id = g.id) AS users_count,
                    (SELECT COUNT(*)::BIGINT FROM v2_server s
                     WHERE s.group_ids @> jsonb_build_array(g.id)
                        OR s.group_ids @> jsonb_build_array(g.id::text)) AS server_count
                FROM v2_server_group g
                ORDER BY g.id DESC
                "#,
            )
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| ServerGroupDto {
                    id: r.id,
                    name: r.name,
                    users_count: r.users_count,
                    server_count: r.server_count,
                    created_at: r.created_at,
                    updated_at: r.updated_at,
                })
                .collect())
        })
    }

    fn save_server_group(&self, req: &ServerGroupSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let id = req.id;
        let name = req.name.clone();
        Box::pin(async move {
            if let Some(gid) = id {
                let res = sqlx::query(
                    "UPDATE v2_server_group SET name = $1, updated_at = NOW() WHERE id = $2",
                )
                .bind(&name)
                .bind(gid)
                .execute(&self.db)
                .await?;
                if res.rows_affected() == 0 {
                    return Err(AppError::business(404, 400202, "组不存在"));
                }
            } else {
                sqlx::query(
                    "INSERT INTO v2_server_group (name, created_at, updated_at) VALUES ($1, NOW(), NOW())",
                )
                .bind(&name)
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn drop_server_group(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // cascade/multi-class write joins the same advisory lock
            // (chosen over a reference guard: guard leaves a race window).
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_server_group WHERE id = $1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if !exists {
                return Err(AppError::business(404, 400202, "组不存在"));
            }
            let in_servers: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_server WHERE group_ids @> jsonb_build_array($1::bigint) OR group_ids @> jsonb_build_array($1::text))",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if in_servers {
                return Err(AppError::business(400, 400, "该组已被节点所使用，无法删除"));
            }
            let in_plans: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_plan WHERE group_id = $1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if in_plans {
                return Err(AppError::business(400, 400, "该组已被订阅所使用，无法删除"));
            }
            let in_users: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE group_id = $1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if in_users {
                return Err(AppError::business(400, 400, "该组已被用户所使用，无法删除"));
            }
            sqlx::query("DELETE FROM v2_server_group WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(true)
        })
    }

    fn list_server_routes(&self) -> BoxFuture<'_, AppResult<Vec<ServerRoute>>> {
        Box::pin(async move {
            let rows: Vec<ServerRoute> =
                sqlx::query_as("SELECT * FROM v2_server_route ORDER BY id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn save_server_route(&self, req: &ServerRouteSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let r = req.clone();
        Box::pin(async move {
            let filtered_matches: Vec<String> = r
                .matches
                .into_iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
            if let Some(rid) = r.id {
                // Round-27 cross-face
                // (`round27_node_route_carry_in_tx`): unknown
                // action preservation re-verified against the
                // CURRENT row under its lock -- a stale form
                // cannot resurrect an action another admin
                // already corrected.
                let mut tx = self.db.begin().await?;
                let current_action: Option<String> = sqlx::query_scalar(
                    "SELECT action FROM v2_server_route WHERE id = $1 FOR UPDATE",
                )
                .bind(rid)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(current_action) = current_action else {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "路由不存在"));
                };
                if !matches!(r.action.as_str(), "block" | "direct" | "dns" | "proxy")
                    && current_action != r.action
                {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "动作类型存量保全与现有路由不一致（可能已被其他管理员修改，请刷新后重试）",
                    ));
                }
                let res = sqlx::query(
                    r#"
                    UPDATE v2_server_route
                    SET remarks = $1, match = $2, action = $3, action_value = $4, updated_at = NOW()
                    WHERE id = $5
                    "#,
                )
                .bind(&r.remarks)
                .bind(Json(&filtered_matches))
                .bind(&r.action)
                .bind(&r.action_value)
                .bind(rid)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() == 0 {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "路由不存在"));
                }
                tx.commit().await?;
            } else {
                sqlx::query(
                    r#"
                    INSERT INTO v2_server_route (remarks, match, action, action_value, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, NOW(), NOW())
                    "#,
                )
                .bind(&r.remarks)
                .bind(Json(&filtered_matches))
                .bind(&r.action)
                .bind(&r.action_value)
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn drop_server_route(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_server_route WHERE id = $1")
                .bind(id)
                .execute(&self.db)
                .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(404, 400202, "路由不存在"));
            }
            Ok(true)
        })
    }

    // -------------------------------------------------------------------------
    // Servers
    // -------------------------------------------------------------------------
    fn list_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let rows: Vec<Server> =
                sqlx::query_as("SELECT * FROM v2_server ORDER BY sort ASC NULLS LAST, id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn list_servers_sorted(&self, sorts: &[SortClause]) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        // Clone the borrowed clauses: the pinned future must own its inputs.
        let sorts = sorts.to_vec();
        Box::pin(async move {
            let mut qb = QueryBuilder::new(
                "SELECT s.* FROM v2_server s \
                 LEFT JOIN v2_server_runtime_state r ON r.server_id = s.id",
            );
            push_server_sort(&mut qb, &sorts);
            let rows: Vec<Server> = qb.build_query_as().fetch_all(&self.db).await?;
            Ok(rows)
        })
    }

    fn list_server_runtime_states(&self) -> BoxFuture<'_, AppResult<Vec<ServerRuntimeState>>> {
        Box::pin(async move {
            let rows = sqlx::query_as::<_, ServerRuntimeStateRow>(
                "SELECT server_id, last_check_at, last_push_at, online_user_count, \
                 load_status, last_load_at, metrics FROM v2_server_runtime_state",
            )
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| ServerRuntimeState {
                    server_id: r.server_id,
                    last_check_at: r.last_check_at,
                    last_push_at: r.last_push_at,
                    online_user_count: r.online_user_count,
                    load_status: r.load_status,
                    last_load_at: r.last_load_at,
                    metrics: r.metrics,
                })
                .collect())
        })
    }

    fn save_server(&self, spec: &NormalizedServerSave) -> BoxFuture<'_, AppResult<bool>> {
        let s = spec.clone();
        let db = self.db.clone();
        Box::pin(async move {
            if let Some(id) = s.id {
                // Round-27 cross-face
                // (`round27_node_route_carry_in_tx`): carry
                // rate/transfer re-verified, cert masked merge
                // and absent show/enabled resolved against
                // the CURRENT row under its lock.
                let mut tx = db.begin().await?;
                type ServerSaveRow = (i64, Option<i64>, Option<Json<Value>>, bool, Option<bool>);
                let row: Option<ServerSaveRow> = sqlx::query_as(
                    "SELECT rate_bps, transfer_enable, cert_config, show, enabled \
                     FROM v2_server WHERE id = $1 FOR UPDATE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((cur_rate, cur_transfer, cur_cert, cur_show, cur_enabled)) = row else {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "服务器不存在"));
                };
                if s.carry_rate_bps.is_some() && cur_rate != s.rate_bps {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "倍率存量保全与现有节点不一致（可能已被其他管理员修改，请刷新后重试）",
                    ));
                }
                if s.carry_transfer_enable.is_some() && cur_transfer != s.transfer_enable {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "流量上限存量保全与现有节点不一致（可能已被其他管理员修改，请刷新后重试）",
                    ));
                }
                let cert_config = match &s.cert_incoming {
                    Some(incoming) => Some(super::cert_config::merge_cert_config_for_save(
                        cur_cert.as_ref().map(|j| &j.0),
                        incoming,
                    )),
                    None => s.cert_config.clone(),
                };
                let show = if s.preserve_show { cur_show } else { s.show };
                let enabled = if s.preserve_enabled {
                    cur_enabled.unwrap_or(true)
                } else {
                    s.enabled
                };
                let res = sqlx::query(
                    r#"
                    UPDATE v2_server SET
                        "type" = $1, code = $2, parent_id = $3, machine_id = $4,
                        group_ids = $5, route_ids = $6, name = $7, rate_bps = $8,
                        rate_time_enable = $9, rate_time_ranges = $10, transfer_enable = $11,
                        tags = $12, excludes = $13, ips = $14, host = $15, port = $16,
                        server_port = $17, protocol_settings = $18, custom_outbounds = $19,
                        custom_routes = $20, cert_config = $21, show = $22, enabled = $23,
                        config_version = config_version + 1,
                        updated_at = NOW()
                    WHERE id = $24
                    "#,
                )
                .bind(&s.server_type)
                .bind(&s.code)
                .bind(s.parent_id)
                .bind(s.machine_id)
                .bind(Json(&s.group_ids))
                .bind(Json(&s.route_ids))
                .bind(&s.name)
                .bind(s.rate_bps)
                .bind(s.rate_time_enable)
                .bind(s.rate_time_ranges.map(Json))
                .bind(s.transfer_enable)
                .bind(Json(&s.tags))
                .bind(s.excludes.map(Json))
                .bind(s.ips.map(Json))
                .bind(&s.host)
                .bind(&s.port)
                .bind(s.server_port)
                .bind(Json(&s.protocol_settings))
                .bind(s.custom_outbounds.map(Json))
                .bind(s.custom_routes.map(Json))
                .bind(cert_config.map(Json))
                .bind(show)
                .bind(enabled)
                .bind(id)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() == 0 {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "服务器不存在"));
                }
                tx.commit().await?;
            } else {
                sqlx::query(
                    r#"
                    INSERT INTO v2_server (
                        "type", code, parent_id, machine_id, group_ids, route_ids, name,
                        rate_bps, rate_time_enable, rate_time_ranges, transfer_enable,
                        tags, excludes, ips, host, port, server_port, protocol_settings,
                        custom_outbounds, custom_routes, cert_config, show, enabled,
                        created_at, updated_at
                    )
                    VALUES (
                        $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                        $15, $16, $17, $18, $19, $20, $21, $22, $23, NOW(), NOW()
                    )
                    "#,
                )
                .bind(&s.server_type)
                .bind(&s.code)
                .bind(s.parent_id)
                .bind(s.machine_id)
                .bind(Json(&s.group_ids))
                .bind(Json(&s.route_ids))
                .bind(&s.name)
                .bind(s.rate_bps)
                .bind(s.rate_time_enable)
                .bind(s.rate_time_ranges.map(Json))
                .bind(s.transfer_enable)
                .bind(Json(&s.tags))
                .bind(s.excludes.map(Json))
                .bind(s.ips.map(Json))
                .bind(&s.host)
                .bind(&s.port)
                .bind(s.server_port)
                .bind(Json(&s.protocol_settings))
                .bind(s.custom_outbounds.map(Json))
                .bind(s.custom_routes.map(Json))
                .bind(s.cert_config.map(Json))
                .bind(s.show)
                .bind(s.enabled)
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn quick_update_server(
        &self,
        id: i64,
        show: Option<bool>,
        machine_id: Option<Option<i64>>,
        enabled: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "UPDATE v2_server SET config_version = config_version + 1, updated_at = NOW()",
            );
            if let Some(s) = show {
                qb.push(", show = ");
                qb.push_bind(s);
            }
            if let Some(e) = enabled {
                qb.push(", enabled = ");
                qb.push_bind(e);
            }
            if let Some(mid) = machine_id {
                qb.push(", machine_id = ");
                qb.push_bind(mid);
            }
            qb.push(" WHERE id = ");
            qb.push_bind(id);
            let res = qb.build().execute(&self.db).await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(404, 400202, "服务器不存在"));
            }
            Ok(true)
        })
    }

    fn drop_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_server WHERE id = $1")
                .bind(id)
                .execute(&self.db)
                .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(404, 400202, "服务器不存在"));
            }
            Ok(true)
        })
    }

    fn copy_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let src: Option<Server> = sqlx::query_as("SELECT * FROM v2_server WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            let Some(s) = src else {
                return Err(AppError::business(404, 400202, "服务器不存在"));
            };
            sqlx::query(
                r#"
                INSERT INTO v2_server (
                    "type", code, parent_id, machine_id, group_ids, route_ids, name,
                    rate_bps, rate_time_enable, rate_time_ranges, transfer_enable, u, d,
                    tags, excludes, ips, host, port, server_port, protocol_settings,
                    custom_outbounds, custom_routes, cert_config, show, enabled, sort,
                    created_at, updated_at
                )
                VALUES (
                    $1, NULL, $2, $3, $4, $5, $6,
                    $7, $8, $9, $10, 0, 0,
                    $11, $12, $13, $14, $15, $16, $17,
                    $18, $19, $20, FALSE, $21, $22, NOW(), NOW()
                )
                "#,
            )
            .bind(&s.server_type)
            .bind(s.parent_id)
            .bind(s.machine_id)
            .bind(s.group_ids)
            .bind(s.route_ids)
            .bind(&s.name)
            .bind(s.rate_bps)
            .bind(s.rate_time_enable)
            .bind(s.rate_time_ranges)
            .bind(s.transfer_enable)
            .bind(s.tags)
            .bind(s.excludes)
            .bind(s.ips)
            .bind(&s.host)
            .bind(&s.port)
            .bind(s.server_port)
            .bind(s.protocol_settings)
            .bind(s.custom_outbounds)
            .bind(s.custom_routes)
            .bind(s.cert_config)
            // Round-8 B8-P2-9: copy starts DISABLED (and hidden,
            // show=FALSE above) -- it must not join the machine
            // and serve traffic before the admin edits/enables it.
            .bind(Some(false))
            .bind(s.sort)
            .execute(&self.db)
            .await?;
            Ok(true)
        })
    }

    fn sort_servers(&self, items: &[SortItem]) -> BoxFuture<'_, AppResult<u64>> {
        let list = items.to_vec();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let mut affected: u64 = 0;
            for item in &list {
                let res = sqlx::query("UPDATE v2_server SET sort = $1, config_version = config_version + 1, updated_at = NOW() WHERE id = $2")
                    .bind(item.order)
                    .bind(item.id)
                    .execute(&mut *tx)
                    .await?;
                affected += res.rows_affected();
            }
            tx.commit().await?;
            Ok(affected)
        })
    }

    fn batch_delete_servers(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_server WHERE id = ANY($1)")
                .bind(&list)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected())
        })
    }

    fn batch_update_servers(
        &self,
        ids: &[i64],
        show: Option<bool>,
        enabled: Option<bool>,
        machine_id: Option<Option<i64>>,
    ) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "UPDATE v2_server SET config_version = config_version + 1, updated_at = NOW()",
            );
            if let Some(s) = show {
                qb.push(", show = ");
                qb.push_bind(s);
            }
            if let Some(e) = enabled {
                qb.push(", enabled = ");
                qb.push_bind(e);
            }
            if let Some(mid) = machine_id {
                qb.push(", machine_id = ");
                qb.push_bind(mid);
            }
            qb.push(" WHERE id = ANY(");
            qb.push_bind(list);
            qb.push(")");
            let res = qb.build().execute(&self.db).await?;
            Ok(res.rows_affected())
        })
    }

    fn reset_server_traffic(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            // Keep `config_version` and `updated_at` untouched when only resetting traffic counters.
            // The single-id service wrapper turns 0 rows into a 404;
            // the batch wrapper reports the count as-is.
            let res = sqlx::query("UPDATE v2_server SET u = 0, d = 0 WHERE id = ANY($1)")
                .bind(&list)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected())
        })
    }

    // -------------------------------------------------------------------------
    // Machines
    // -------------------------------------------------------------------------
    fn list_machines(&self) -> BoxFuture<'_, AppResult<Vec<ServerMachineDto>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                name: String,
                notes: Option<String>,
                is_active: bool,
                last_seen_at: Option<DateTime<Utc>>,
                load_status: Option<Json<Value>>,
                servers_count: i64,
                created_at: DateTime<Utc>,
                updated_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT m.id, m.name, m.notes, m.is_active, m.last_seen_at, m.load_status,
                       (SELECT COUNT(*)::BIGINT FROM v2_server s WHERE s.machine_id = m.id) AS servers_count,
                       m.created_at, m.updated_at
                FROM v2_server_machine m
                ORDER BY m.id ASC
                "#,
            )
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| ServerMachineDto {
                    id: r.id,
                    name: r.name,
                    notes: r.notes,
                    is_active: r.is_active,
                    last_seen_at: r.last_seen_at,
                    load_status: r.load_status.map(|j| j.0),
                    servers_count: r.servers_count,
                    created_at: r.created_at,
                    updated_at: r.updated_at,
                })
                .collect())
        })
    }

    fn find_machine(&self, id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        Box::pin(async move {
            let row: Option<ServerMachine> =
                sqlx::query_as("SELECT * FROM v2_server_machine WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn save_machine(
        &self,
        req: &ServerMachineSaveRequest,
        new_token: Option<&str>,
    ) -> BoxFuture<'_, AppResult<ServerMachine>> {
        let r = req.clone();
        let tok = new_token.map(str::to_string);
        Box::pin(async move {
            if let Some(mid) = r.id {
                let row: Option<ServerMachine> = sqlx::query_as(
                    r#"
                    UPDATE v2_server_machine
                    SET name = $1,
                        notes = COALESCE($2, notes),
                        is_active = COALESCE($3, is_active),
                        updated_at = NOW()
                    WHERE id = $4
                    RETURNING *
                    "#,
                )
                .bind(&r.name)
                .bind(&r.notes)
                .bind(r.is_active)
                .bind(mid)
                .fetch_optional(&self.db)
                .await?;
                row.ok_or_else(|| AppError::NotFound("机器不存在".to_string()))
            } else {
                let row: ServerMachine = sqlx::query_as(
                    r#"
                    INSERT INTO v2_server_machine (name, token, notes, is_active, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, NOW(), NOW())
                    RETURNING *
                    "#,
                )
                .bind(&r.name)
                .bind(tok.unwrap_or_default())
                .bind(&r.notes)
                .bind(r.is_active.unwrap_or(true))
                .fetch_one(&self.db)
                .await?;
                Ok(row)
            }
        })
    }

    fn update_machine_token(&self, id: i64, token: &str) -> BoxFuture<'_, AppResult<bool>> {
        let tok = token.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_server_machine SET token = $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(&tok)
            .bind(id)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn drop_machine(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            sqlx::query("UPDATE v2_server SET machine_id = NULL, config_version = config_version + 1, updated_at = NOW() WHERE machine_id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            let res = sqlx::query("DELETE FROM v2_server_machine WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn list_machine_nodes(
        &self,
        machine_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerMachineNodeDto>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                name: String,
                #[sqlx(rename = "type")]
                server_type: String,
                host: String,
                port: String,
                show: bool,
                enabled: Option<bool>,
                sort: Option<i32>,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT id, name, "type", host, port, show, enabled, sort
                FROM v2_server
                WHERE machine_id = $1
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .bind(machine_id)
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| ServerMachineNodeDto {
                    id: r.id,
                    name: r.name,
                    server_type: r.server_type,
                    host: r.host,
                    port: r.port,
                    show: r.show,
                    enabled: r.enabled.unwrap_or(true),
                    sort: r.sort,
                })
                .collect())
        })
    }

    fn list_machine_history(
        &self,
        query: &MachineHistoryQuery,
    ) -> BoxFuture<'_, AppResult<Vec<MachineLoadHistoryItemDto>>> {
        let q = query.clone();
        Box::pin(async move {
            let limit = q.limit.unwrap_or(60).clamp(10, 1440);
            let since = q
                .range_hours
                .map(|h| Utc::now() - Duration::hours(h.clamp(1, 24)));

            #[derive(sqlx::FromRow)]
            struct Row {
                cpu_bps: i32,
                mem_total: i64,
                mem_used: i64,
                disk_total: i64,
                disk_used: i64,
                net_in_speed: Option<i64>,
                net_out_speed: Option<i64>,
                recorded_at: DateTime<Utc>,
            }

            let mut rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT cpu_bps, mem_total, mem_used, disk_total, disk_used,
                       net_in_speed, net_out_speed, recorded_at
                FROM v2_server_machine_load_history
                WHERE machine_id = $1
                  AND ($2::timestamptz IS NULL OR recorded_at >= $2)
                ORDER BY recorded_at DESC
                LIMIT $3
                "#,
            )
            .bind(q.machine_id)
            .bind(since)
            .bind(limit)
            .fetch_all(&self.db)
            .await?;

            rows.reverse();
            Ok(rows
                .into_iter()
                .map(|r| MachineLoadHistoryItemDto {
                    cpu: f64::from(r.cpu_bps) / 100.0,
                    mem_total: r.mem_total,
                    mem_used: r.mem_used,
                    disk_total: r.disk_total,
                    disk_used: r.disk_used,
                    net_in_speed: r.net_in_speed,
                    net_out_speed: r.net_out_speed,
                    recorded_at: r.recorded_at,
                })
                .collect())
        })
    }

    // -------------------------------------------------------------------------
    // Plans
    // -------------------------------------------------------------------------
    fn list_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithStats>>> {
        Box::pin(async move {
            #[derive(sqlx::FromRow)]
            struct Row {
                #[sqlx(flatten)]
                plan: Plan,
                group_name: Option<String>,
                users_count: i64,
                active_users_count: i64,
            }
            let rows: Vec<Row> = sqlx::query_as(
                r#"
                SELECT p.*, g.name AS group_name,
                       (SELECT COUNT(*)::BIGINT FROM v2_user u WHERE u.plan_id = p.id) AS users_count,
                       (SELECT COUNT(*)::BIGINT FROM v2_user u WHERE u.plan_id = p.id AND (u.expired_at IS NULL OR u.expired_at > NOW())) AS active_users_count
                FROM v2_plan p
                LEFT JOIN v2_server_group g ON g.id = p.group_id
                ORDER BY p.sort ASC NULLS LAST, p.id ASC
                "#,
            )
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|r| PlanWithStats {
                    plan: r.plan,
                    group_name: r.group_name,
                    users_count: r.users_count,
                    active_users_count: r.active_users_count,
                })
                .collect())
        })
    }

    fn find_plan(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>> {
        Box::pin(async move {
            let row: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn save_plan(&self, spec: &NormalizedPlanSave) -> BoxFuture<'_, AppResult<bool>> {
        let s = spec.clone();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            if let Some(pid) = s.id {
                // Audit #12: fetch the OLD plan traffic base before overwriting
                // it — the force-sync below only follows `transfer_enable`
                // for holders whose value still equals that old base (a
                // gift-card/manual top-up above the base is kept).
                let old_transfer_gb: Option<i64> =
                    sqlx::query_scalar("SELECT transfer_enable FROM v2_plan WHERE id = $1")
                        .bind(pid)
                        .fetch_optional(&mut *tx)
                        .await?;
                let old_transfer_bytes = old_transfer_gb.map(plan_transfer_to_bytes).unwrap_or(0);
                // Round-28 A28-P2-1
                // (`round28_plan_carry_transfer_in_tx`):
                // small-bytes carry must STILL equal the
                // current stored raw value inside this tx.
                if let Some(carry) = s.carry_transfer_bytes
                    && old_transfer_gb != Some(carry)
                {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "存量小字节流量配额保全与现有套餐不一致（可能已被其他管理员修改，请刷新后重试）",
                    ));
                }
                // Round-26 A26-P2-1 (`round26_carry_equal_in_tx`):
                // verbatim-carried price entries must STILL equal
                // the current stored prices inside this write
                // transaction (advisory lock held). The service
                // layer compared against a pre-transaction read;
                // without this recheck a stale form resurrects a
                // dirty price another admin already corrected.
                if !s.carry_prices_cents.is_empty() {
                    let current: Option<Json<BTreeMap<String, i64>>> =
                        sqlx::query_scalar("SELECT prices FROM v2_plan WHERE id = $1 FOR UPDATE")
                            .bind(pid)
                            .fetch_optional(&mut *tx)
                            .await?;
                    let current = current.map(|j| j.0).unwrap_or_default();
                    for (key, cents) in &s.carry_prices_cents {
                        if current.get(key) != Some(cents) {
                            tx.rollback().await?;
                            return Err(AppError::validation(format!(
                                "存量价格保全与现有套餐不一致（可能已被其他管理员修改，请刷新后重试）: {key}"
                            )));
                        }
                    }
                }
                let res = sqlx::query(
                    r#"
                    UPDATE v2_plan SET
                        name = $1, content = $2, reset_traffic_method = $3,
                        transfer_enable = $4, prices = $5, group_id = $6,
                        speed_limit = $7, device_limit = $8, capacity_limit = $9,
                        tags = $10, force_update = $11, updated_at = NOW()
                    WHERE id = $12
                    "#,
                )
                .bind(&s.name)
                .bind(&s.content)
                .bind(s.reset_traffic_method)
                .bind(s.transfer_enable_bytes)
                .bind(Json(&s.prices_cents))
                .bind(s.group_id)
                .bind(s.speed_limit)
                .bind(s.device_limit)
                .bind(s.capacity_limit)
                .bind(Json(&s.tags))
                .bind(s.force_update)
                .bind(pid)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() == 0 {
                    return Err(AppError::business(404, 400202, "该订阅不存在"));
                }
                // `force_update` is now the plan's persisted switch: saving
                // with it on re-syncs all current holders (group, traffic
                // cap, speed limit, device limit — never expiry, balance or
                // used traffic); saving with it off touches no holder.
                //
                // Audit #12: only unexpired, unbanned holders are synced
                // (expired/banned users keep their row untouched), and
                // `transfer_enable` follows the new base ONLY when the
                // holder's value still equals the old plan base — a manual
                // or gift-card top-up above the base survives the sync.
                if s.force_update {
                    sqlx::query(
                        r#"
                        UPDATE v2_user
                        SET group_id = $1,
                            transfer_enable = CASE WHEN transfer_enable = $6 THEN $2 ELSE transfer_enable END,
                            speed_limit = $3, device_limit = $4, updated_at = NOW()
                        WHERE plan_id = $5
                          AND (expired_at IS NULL OR expired_at > NOW())
                          AND banned = FALSE
                        "#,
                    )
                    .bind(s.group_id)
                    .bind(s.transfer_enable_bytes)
                    .bind(s.speed_limit)
                    .bind(s.device_limit)
                    .bind(pid)
                    .bind(old_transfer_bytes)
                    .execute(&mut *tx)
                    .await?;
                }
            } else {
                if !s.carry_prices_cents.is_empty() || s.carry_transfer_bytes.is_some() {
                    tx.rollback().await?;
                    return Err(AppError::validation("存量价格保全仅适用于已有套餐"));
                }
                sqlx::query(
                    r#"
                    INSERT INTO v2_plan (
                        name, content, reset_traffic_method, transfer_enable, prices,
                        group_id, speed_limit, device_limit, capacity_limit, tags,
                        force_update, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
                    "#,
                )
                .bind(&s.name)
                .bind(&s.content)
                .bind(s.reset_traffic_method)
                .bind(s.transfer_enable_bytes)
                .bind(Json(&s.prices_cents))
                .bind(s.group_id)
                .bind(s.speed_limit)
                .bind(s.device_limit)
                .bind(s.capacity_limit)
                .bind(Json(&s.tags))
                .bind(s.force_update)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    fn quick_update_plan(
        &self,
        id: i64,
        show: Option<bool>,
        renew: Option<bool>,
        sell: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut qb: QueryBuilder<Postgres> =
                QueryBuilder::new("UPDATE v2_plan SET updated_at = NOW()");
            if let Some(v) = show {
                qb.push(", show = ");
                qb.push_bind(v);
            }
            if let Some(v) = renew {
                qb.push(", renew = ");
                qb.push_bind(v);
            }
            if let Some(v) = sell {
                qb.push(", sell = ");
                qb.push_bind(v);
            }
            qb.push(" WHERE id = ");
            qb.push_bind(id);
            let res = qb.build().execute(&self.db).await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(404, 400202, "该订阅不存在"));
            }
            Ok(true)
        })
    }

    fn drop_plan(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // cascade/multi-class write joins the same advisory lock
            // (chosen over a reference guard: guard leaves a race window).
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let has_orders: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_order WHERE plan_id = $1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if has_orders {
                return Err(AppError::business(400, 400201, "该订阅下存在订单无法删除"));
            }
            let has_users: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE plan_id = $1)")
                    .bind(id)
                    .fetch_one(&mut *tx)
                    .await?;
            if has_users {
                return Err(AppError::business(400, 400201, "该订阅下存在用户无法删除"));
            }
            let res = sqlx::query("DELETE FROM v2_plan WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            if res.rows_affected() == 0 {
                return Err(AppError::business(404, 400202, "该订阅不存在"));
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    fn sort_plans(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(0);
            }
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // cascade/multi-class write joins the same advisory lock
            // (chosen over a reference guard: guard leaves a race window).
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // Multi-plan row locks in input order could ring with
            // open's id-ordered target/old plan locks.
            let sorts: Vec<i32> = (1..=list.len())
                .map(|i| i32::try_from(i).unwrap_or(i32::MAX))
                .collect();
            let res = sqlx::query(
                r#"
                UPDATE v2_plan AS t
                SET sort = batch.sort_val, updated_at = NOW()
                FROM UNNEST($1::bigint[], $2::int4[]) AS batch(id, sort_val)
                WHERE t.id = batch.id
                "#,
            )
            .bind(&list)
            .bind(&sorts)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(res.rows_affected())
        })
    }

    // -------------------------------------------------------------------------
    // Orders
    // -------------------------------------------------------------------------
    fn query_orders(
        &self,
        query: &AdminOrderQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<OrderWithPlan>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_order o WHERE 1=1");
            push_order_filters(&mut count_qb, &q)?;
            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;

            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT o.*, p.name AS plan_name, u.email AS user_email FROM v2_order o LEFT JOIN v2_plan p ON p.id = o.plan_id LEFT JOIN v2_user u ON u.id = o.user_id WHERE 1=1",
            );
            push_order_filters(&mut data_qb, &q)?;

            let mut sorted = false;
            for s in &q.sort {
                let col = match s.id.as_str() {
                    "id" => "o.id",
                    "total_amount" => "o.total_amount",
                    "status" => "o.status",
                    "commission_status" => "o.commission_status",
                    "paid_at" => "o.paid_at",
                    "created_at" => "o.created_at",
                    _ => continue,
                };
                data_qb.push(if !sorted { " ORDER BY " } else { ", " });
                sorted = true;
                data_qb.push(col);
                data_qb.push(if s.desc { " DESC" } else { " ASC" });
            }
            if !sorted {
                data_qb.push(" ORDER BY o.created_at DESC, o.id DESC");
            } else {
                data_qb.push(", o.id DESC");
            }
            data_qb.push(" LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                #[sqlx(flatten)]
                order: Order,
                plan_name: Option<String>,
                user_email: Option<String>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            Ok((
                rows.into_iter()
                    .map(|r| OrderWithPlan {
                        order: r.order,
                        plan_name: r.plan_name,
                        user_email: r.user_email,
                    })
                    .collect(),
                total,
            ))
        })
    }

    fn find_order_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<OrderDetailRecord>>> {
        Box::pin(async move {
            let Some(order): Option<Order> = sqlx::query_as("SELECT * FROM v2_order WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?
            else {
                return Ok(None);
            };
            let plan = sqlx::query_as::<_, Plan>("SELECT * FROM v2_plan WHERE id = $1")
                .bind(order.plan_id)
                .fetch_optional(&self.db)
                .await?;
            let user = sqlx::query_as::<_, User>("SELECT * FROM v2_user WHERE id = $1")
                .bind(order.user_id)
                .fetch_optional(&self.db)
                .await?;
            let invite_user = if let Some(iid) = order.invite_user_id {
                sqlx::query_as::<_, User>("SELECT * FROM v2_user WHERE id = $1")
                    .bind(iid)
                    .fetch_optional(&self.db)
                    .await?
            } else {
                None
            };
            let surplus_orders = if let Some(ref ids) = order.surplus_order_ids
                && !ids.0.is_empty()
            {
                sqlx::query_as::<_, Order>("SELECT * FROM v2_order WHERE id = ANY($1)")
                    .bind(&ids.0)
                    .fetch_all(&self.db)
                    .await?
            } else {
                Vec::new()
            };
            Ok(Some(OrderDetailRecord {
                order,
                plan,
                user,
                invite_user,
                surplus_orders,
            }))
        })
    }

    fn list_payment_reconciliations(
        &self,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<PaymentReconciliationDto>, i64)>> {
        let status = status.map(str::to_string);
        Box::pin(async move {
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::BIGINT FROM v2_payment_reconciliation WHERE ($1::text IS NULL OR status = $1)",
            )
            .bind(&status)
            .fetch_one(&self.db)
            .await?;
            let rows: Vec<PaymentReconciliationDto> = sqlx::query_as(
                "SELECT * FROM v2_payment_reconciliation WHERE ($1::text IS NULL OR status = $1) ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3",
            )
            .bind(&status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;
            Ok((rows, total))
        })
    }

    fn update_payment_reconciliation_status(
        &self,
        id: i64,
        status: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let status = status.to_string();
        Box::pin(async move {
            // Round-16 A16-P2-1 (`round16_close_terminal_guard`):
            // transaction + order lock + terminal close, so an
            // admin registration on a terminal order cannot leave
            // an imported open_failed row pending beside it.
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order_row: Option<(i64, i16)> = sqlx::query_as(
                "SELECT o.id, o.status FROM v2_order o \
                 JOIN v2_payment_reconciliation r ON r.order_id = o.id \
                 WHERE r.id = $1 FOR UPDATE OF o",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let updated = sqlx::query(
                r#"
                UPDATE v2_payment_reconciliation
                SET status = $2, updated_at = NOW()
                WHERE id = $1 AND status = 'pending_refund' AND $2 IN ('refunded', 'confirmed')
                "#,
            )
            .bind(id)
            .bind(&status)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 1
                && let Some((order_id, order_status)) = order_row
            {
                crate::services::admin_ops::close_open_failed_if_terminal_round16(
                    &mut tx,
                    order_id,
                    order_status,
                    "admin reconciliation registration on terminal order",
                )
                .await?;
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
        })
    }

    fn update_payment_reconciliation_registration(
        &self,
        id: i64,
        status: &str,
        admin_id: Option<i64>,
        gateway_refund_no: Option<String>,
        refund_amount: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let status = status.to_string();
        Box::pin(async move {
            // R2/D-M7: recorded refund metadata must be sane (business
            // error, not a DB truncation/constraint failure).
            if let Some(amount) = refund_amount
                && amount <= 0
            {
                return Err(AppError::validation("退款金额必须大于 0（不确定可不填）"));
            }
            if let Some(ref no) = gateway_refund_no
                && no.trim().chars().count() > 255
            {
                return Err(AppError::validation("退款单号过长"));
            }
            // Round-14 A14-P2-5: registration refund_amount is
            // capped at the row's paid_amount, same口径 as the
            // clawback path (a stray extra zero must not land).
            if let Some(amount) = refund_amount {
                let paid: Option<i64> = sqlx::query_scalar(
                    "SELECT paid_amount FROM v2_payment_reconciliation WHERE id = $1",
                )
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
                if let Some(paid) = paid
                    && paid > 0
                    && amount > paid
                {
                    return Err(AppError::validation(
                        "退款金额超过该对账记录的金额（不确定可不填）",
                    ));
                }
            }
            // Round-16 A16-P2-1: same tx + terminal close.
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let order_row: Option<(i64, i16)> = sqlx::query_as(
                "SELECT o.id, o.status FROM v2_order o \
                 JOIN v2_payment_reconciliation r ON r.order_id = o.id \
                 WHERE r.id = $1 FOR UPDATE OF o",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let updated = sqlx::query(
                r#"
                UPDATE v2_payment_reconciliation
                SET status = $2, handled_by = $3, handled_at = NOW(),
                    gateway_refund_no = COALESCE($4, gateway_refund_no),
                    refund_amount = COALESCE($5, refund_amount),
                    updated_at = NOW()
                WHERE id = $1 AND status = 'pending_refund' AND $2 IN ('refunded', 'confirmed')
                  AND ($5::bigint IS NULL OR paid_amount <= 0 OR $5 <= paid_amount)
                "#,
            )
            .bind(id)
            .bind(&status)
            .bind(admin_id)
            .bind(gateway_refund_no.as_deref())
            .bind(refund_amount)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() == 1
                && let Some((order_id, order_status)) = order_row
            {
                crate::services::admin_ops::close_open_failed_if_terminal_round16(
                    &mut tx,
                    order_id,
                    order_status,
                    "admin reconciliation registration on terminal order",
                )
                .await?;
            }
            tx.commit().await?;
            Ok(updated.rows_affected() == 1)
        })
    }

    fn clawback_order(
        &self,
        req: OrderClawbackRequest,
        admin_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<OrderClawbackResultDto>> {
        Box::pin(async move {
            if !req.confirm_refund_returned {
                return Err(AppError::validation(
                    "请先确认已在支付平台完成退款/确认拒付，再收回权益和佣金",
                ));
            }
            let gateway_refund_no = req.gateway_refund_no.trim().to_string();
            if gateway_refund_no.is_empty() {
                return Err(AppError::validation(
                    "请填写支付平台的退款单号（面板登记不会向网关发起退款）",
                ));
            }
            if gateway_refund_no.chars().count() > 255 {
                return Err(AppError::validation("退款单号过长"));
            }
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;

            // Resolve the order (by reconciliation row or trade_no) and
            // lock it FIRST (global lock order order -> recon -> users,
            // matching the callback path which locks the order before
            // touching reconciliation rows): clawback serialises
            // against settlement/open.
            let order: Option<Order> = if let Some(recon_id) = req.reconciliation_id {
                sqlx::query_as(
                    r#"
                    SELECT o.* FROM v2_order o
                    JOIN v2_payment_reconciliation r ON r.order_id = o.id
                    WHERE r.id = $1
                    FOR UPDATE OF o
                    "#,
                )
                .bind(recon_id)
                .fetch_optional(&mut *tx)
                .await?
            } else if let Some(ref tno) = req.trade_no {
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(tno.trim())
                    .fetch_optional(&mut *tx)
                    .await?
            } else {
                None
            };
            let Some(order) = order else {
                tx.rollback().await?;
                return Err(AppError::business(404, 400202, "订单不存在"));
            };
            if let Some(ref tno) = req.trade_no
                && tno.trim() != order.trade_no
            {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400,
                    "对账记录与订单号不一致，已拒绝收回",
                ));
            }

            // Round-21 A21-P2-1 (`round21_surplus_prelock`):
            // surplus restore below UPDATEs surplus source rows
            // after the user set locks; a concurrent clawback of
            // a surplus source holds that row and waits for the
            // buyer -- one row rings. Pre-lock surplus rows in
            // id order right after the main order lock (set is
            // read under the main lock, so it cannot move; no
            // retry needed on this side). Round-22 A22-P2-1:
            // narrowed to when the restore actually runs
            // (completed orders only -- discounted is
            // commission-only and never restores, other
            // statuses are rejected below), and the mutual-
            // surplus dirty edge is covered by the money-graph
            // advisory lock taken first above, not by row
            // order alone.
            if order.status == Order::STATUS_COMPLETED
                && let Some(ref ids) = order.surplus_order_ids
                && !ids.0.is_empty()
            {
                let mut surplus_lock_ids = ids.0.clone();
                surplus_lock_ids.sort_unstable();
                surplus_lock_ids.dedup();
                for oid in surplus_lock_ids {
                    if oid == order.id {
                        continue;
                    }
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_order WHERE id = $1 FOR UPDATE")
                            .bind(oid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
            }

            // R2/P0-4 (D-H5): when triggered from a reconciliation row,
            // lock THAT row and validate it before touching money: only
            // a still-pending gateway refund/dispute row may claw back
            // entitlement. Duplicate/mismatch/late rows describe money
            // that never opened this order — registering their refund
            // result is the correct handling, not clawback.
            if let Some(recon_id) = req.reconciliation_id {
                let recon: Option<(String, String, i64)> = sqlx::query_as(
                    "SELECT status, reason, paid_amount \
                     FROM v2_payment_reconciliation WHERE id = $1 FOR UPDATE",
                )
                .bind(recon_id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((recon_status, recon_reason, recon_paid)) = recon else {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "对账记录不存在"));
                };
                if recon_status != "pending_refund"
                    || !crate::services::order::clawback_recon_reason_eligible(&recon_reason)
                {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        "该对账记录不能触发权益收回：只有待处理的网关退款/拒付记录可以收回权益，重复付款/金额不符等记录请只登记退款结果",
                    ));
                }
                if let Some(amount) = req.refund_amount
                    && recon_paid > 0
                    && amount > recon_paid
                {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "退款金额超过该对账记录的金额（不确定可不填）",
                    ));
                }
            }

            // R2/D-M7: refund amount cannot exceed external payment.
            if let Err(msg) = crate::services::order::validate_refund_amount(
                req.refund_amount,
                order.total_amount,
                order.handling_amount,
            ) {
                tx.rollback().await?;
                return Err(AppError::validation(msg));
            }

            // Idempotency anchor: one clawback row per order, ever.
            let existing: Option<(i64, String, i64, i64, i64, i64, i64)> = sqlx::query_as(
                r#"
                SELECT id, entitlement_action, commission_clawed, commission_debt,
                       balance_clawed, balance_debt, balance_restored
                FROM v2_order_clawback WHERE order_id = $1
                "#,
            )
            .bind(order.id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((
                clawback_id,
                entitlement_action,
                commission_clawed,
                commission_debt,
                balance_clawed,
                balance_debt,
                balance_restored,
            )) = existing
            {
                // Round-21 A21-P2-2 (`round21_repeat_coupon_heal_order`):
                // coupon heal BEFORE the buyer/admin user locks.
                // It used to run after them (order -> users ->
                // coupon), ringing with create-order (coupon ->
                // buyer). Marker-gated once-only semantics
                // unchanged; recon handled_by updates stay after
                // the user locks (FK KEY SHARE on held admin).
                // Round-14 A14-P2-4 heal: clawbacks done before
                // this fix never restored the coupon pool. A
                // repeat clawback on a clawed-back order restores
                // it once (marker cleared atomically, so repeats
                // after that are no-ops).
                // A15-P2-3 (`round15_discounted_coupon_restore`):
                // heal also covers discounted commission-only
                // clawbacks done before the global pool restore
                // existed (marker-gated, once).
                if (order.status == crate::services::order::ORDER_STATUS_CLAWED_BACK
                    || order.status == Order::STATUS_DISCOUNTED)
                    && let Some(cid) = order.coupon_id
                {
                    sqlx::query(
                        "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL AND EXISTS (SELECT 1 FROM v2_order WHERE id = $2 AND coupon_limit_deducted)",
                    )
                    .bind(cid)
                    .bind(order.id)
                    .execute(&mut *tx)
                    .await?;
                    sqlx::query(
                        "UPDATE v2_order SET coupon_limit_deducted = false, updated_at = NOW() WHERE id = $1 AND coupon_limit_deducted",
                    )
                    .bind(order.id)
                    .execute(&mut *tx)
                    .await?;
                }
                // Round-20 A20-P2-1 (`round20_clawback_anchor_after_users`):
                // the recon updates below write handled_by = admin,
                // whose FK KEY SHARE must not wait while holding
                // only the order lock. Lock buyer + admin in id
                // order first (same set discipline as the first
                // clawback path).
                let mut repeat_lock_ids = vec![order.user_id];
                if let Some(aid) = admin_id
                    && aid != order.user_id
                {
                    repeat_lock_ids.push(aid);
                }
                repeat_lock_ids.sort_unstable();
                for uid in repeat_lock_ids {
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                            .bind(uid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
                // Round-10 A10-P2-4: repeat clawback closes ALL
                // pending gateway rows for the order (same as the
                // first clawback), not just the triggering row --
                // rows that arrived after the first clawback must
                // not each demand a manual repeat.
                sqlx::query(
                    r#"
                    UPDATE v2_payment_reconciliation
                    SET status = 'refunded', handled_by = $2, handled_at = NOW(),
                        gateway_refund_no = COALESCE(gateway_refund_no, $3),
                        notes = COALESCE(notes, '') || $4,
                        updated_at = NOW()
                    WHERE order_id = $1 AND status = 'pending_refund'
                      AND (reason LIKE 'gateway_refund%' OR reason LIKE 'gateway_dispute%')
                    "#,
                )
                .bind(order.id)
                .bind(admin_id)
                .bind(&gateway_refund_no)
                .bind(format!("; closed by clawback #{clawback_id} (repeat)"))
                .execute(&mut *tx)
                .await?;
                // R2/D-M1: a repeat clawback still closes the (already
                // validated eligible) reconciliation row that led here.
                if let Some(recon_id) = req.reconciliation_id {
                    sqlx::query(
                        r#"
                        UPDATE v2_payment_reconciliation
                        SET status = 'refunded', handled_by = $2, handled_at = NOW(),
                            gateway_refund_no = $3,
                            refund_amount = COALESCE($4, refund_amount),
                            updated_at = NOW()
                        WHERE id = $1 AND status = 'pending_refund'
                        "#,
                    )
                    .bind(recon_id)
                    .bind(admin_id)
                    .bind(&gateway_refund_no)
                    .bind(req.refund_amount)
                    .execute(&mut *tx)
                    .await?;
                }
                // A15-P2-1 (`round15_close_terminal_paths`):
                // repeat clawback also closes imported
                // open_failed rows (terminal order).
                crate::services::admin_ops::close_open_failed_recon_tx(
                    &mut tx,
                    order.id,
                    "order clawed back",
                )
                .await?;
                tx.commit().await?;
                return Ok(OrderClawbackResultDto {
                    clawback_id,
                    order_id: order.id,
                    trade_no: order.trade_no,
                    user_id: order.user_id,
                    already_done: true,
                    entitlement_action,
                    commission_clawed,
                    commission_debt,
                    balance_clawed,
                    balance_debt,
                    balance_restored,
                });
            }

            // Round-7 A7-P1-3: a DISCOUNTED order refunded at the
            // gateway gets a commission-only clawback. Its
            // entitlement was consumed by the surplus upgrade (the
            // replacement order is separate real money -- clawing
            // THAT would be wrong), but discounted commission is
            // paid out, so refund-after-upgrade needs a recovery
            // channel + audit row instead of manual balance edits.
            let commission_only = order.status == Order::STATUS_DISCOUNTED;
            if !commission_only && order.status != Order::STATUS_COMPLETED {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400,
                    "该订单尚未开通权益，无需收回；只需在对账页登记退款结果",
                ));
            }

            // Round-20 A20-P2-1 (`round20_clawback_anchor_after_users`):
            // the idempotency anchor INSERT writes user_id +
            // admin_id; its FK KEY SHARE on buyer/admin used to
            // fire here, BEFORE the id-ordered user locks below,
            // ringing with assign/create (plan -> buyer+inviter).
            // The anchor now inserts after those locks (order row
            // lock already serialises same-order clawbacks and
            // the existing-anchor check above runs under it, so
            // idempotency is unchanged).

            // Round-14 A14-P2-4 (`clawback_restore_coupon_round14`):
            // restore the limited coupon's global limit_use, same
            // shape as every cancel path (per-user counting already
            // excludes clawed orders; the global pool was silently
            // short one forever). Lock order order -> coupon ->
            // user, before the user locks below. The deducted
            // marker is cleared in the same transaction so a repeat
            // clawback can never restore twice.
            // A15-P2-3 (`round15_discounted_coupon_restore`,
            // coordinator ruling: both limits consistent):
            // per-user counting already releases clawed orders
            // incl. discounted, so the global pool restores for
            // commission-only too -- marker/idempotency prevents
            // double restore. A15-P2-2: stock completed/discounted
            // markers are backfilled by migration 00007 / importer.
            if let Some(cid) = order.coupon_id {
                sqlx::query(
                    "UPDATE v2_coupon SET limit_use = limit_use + 1, updated_at = NOW() WHERE id = $1 AND limit_use IS NOT NULL AND EXISTS (SELECT 1 FROM v2_order WHERE id = $2 AND coupon_limit_deducted)",
                )
                .bind(cid)
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "UPDATE v2_order SET coupon_limit_deducted = false, updated_at = NOW() WHERE id = $1 AND coupon_limit_deducted",
                )
                .bind(order.id)
                .execute(&mut *tx)
                .await?;
            }

            // Commission actually paid out for this order, per inviter.
            let commission_rows: Vec<(i64, i64)> = sqlx::query_as(
                r#"
                SELECT invite_user_id, COALESCE(SUM(get_amount), 0)::bigint
                FROM v2_commission_log
                WHERE trade_no = $1
                GROUP BY invite_user_id
                HAVING COALESCE(SUM(get_amount), 0) > 0
                ORDER BY invite_user_id ASC
                "#,
            )
            .bind(&order.trade_no)
            .fetch_all(&mut *tx)
            .await?;

            // Round-8附带: commission marked VALID but no log rows
            // (import/manual state) recovers 0 -- surface it instead
            // of letting the admin believe it was recovered.
            let commission_no_log =
                commission_rows.is_empty() && order.actual_commission_balance.unwrap_or(0) > 0;
            if commission_no_log {
                tracing::warn!(
                    order_id = order.id,
                    actual_commission_balance = order.actual_commission_balance,
                    "clawback: commission marked paid but no commission_log rows; recovered 0 (commission_no_log)"
                );
            }

            // Round-19 A19-P2-1 (`round19_clawback_plan_key_share`):
            // read the open snapshot and pre-lock its plan/group
            // FOR KEY SHARE BEFORE the user FOR UPDATE locks.
            // The snapshot restore UPDATE writes user.plan_id /
            // group_id, whose FK checks take KEY SHARE; taking
            // it after the user locks ringed with assign/create
            // (plan FOR UPDATE -> user). The snapshot is
            // immutable for a completed order, so reading it
            // before the user locks changes no semantics.
            #[allow(clippy::type_complexity)]
            let snapshot: Option<(
                Option<i64>,
                Option<i64>,
                Option<DateTime<Utc>>,
                i64,
                i64,
                i64,
                Option<i32>,
                Option<i32>,
                Option<DateTime<Utc>>,
            )> = sqlx::query_as(
                r#"
                SELECT plan_id, group_id, expired_at, transfer_enable, u, d,
                       speed_limit, device_limit, next_reset_at
                FROM v2_order_open_snapshot WHERE order_id = $1
                "#,
            )
            .bind(order.id)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some((snap_plan, snap_group, ..)) = &snapshot {
                if let Some(pid) = snap_plan {
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                            .bind(pid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
                if let Some(gid) = snap_group {
                    let _: Option<i64> = sqlx::query_scalar(
                        "SELECT id FROM v2_server_group WHERE id = $1 FOR KEY SHARE",
                    )
                    .bind(gid)
                    .fetch_optional(&mut *tx)
                    .await?;
                }
            }

            // Lock every involved user row in id order (deadlock-free).
            let mut user_ids: Vec<i64> = commission_rows.iter().map(|(id, _)| *id).collect();
            user_ids.push(order.user_id);
            if let Some(aid) = admin_id {
                user_ids.push(aid);
            }
            user_ids.sort_unstable();
            user_ids.dedup();
            let mut users: HashMap<i64, User> = HashMap::new();
            for uid in &user_ids {
                if let Some(u) =
                    sqlx::query_as::<_, User>("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                        .bind(uid)
                        .fetch_optional(&mut *tx)
                        .await?
                {
                    users.insert(*uid, u);
                }
            }
            let Some(mut user) = users.remove(&order.user_id) else {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "该用户不存在"));
            };
            let clawback_id: i64 = sqlx::query_scalar(
                r#"
                INSERT INTO v2_order_clawback (
                    order_id, trade_no, user_id, admin_id, gateway_refund_no,
                    refund_amount, entitlement_action, created_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, 'in_progress', NOW())
                RETURNING id
                "#,
            )
            .bind(order.id)
            .bind(&order.trade_no)
            .bind(order.user_id)
            .bind(admin_id)
            .bind(&gateway_refund_no)
            .bind(req.refund_amount)
            .fetch_one(&mut *tx)
            .await?;

            let (mut balance, mut balance_debt): (i64, i64) =
                sqlx::query_as("SELECT balance, balance_debt FROM v2_user WHERE id = $1")
                    .bind(order.user_id)
                    .fetch_one(&mut *tx)
                    .await?;

            // --- Entitlement rollback ---------------------------------
            // (snapshot read + FK pre-locks moved above the user
            // locks, round-19 A19-P2-1)
            let later_order_exists: bool = sqlx::query_scalar(
                r#"
                SELECT EXISTS(
                    SELECT 1 FROM v2_order
                    WHERE user_id = $1 AND id <> $2 AND status IN (3, 4)
                      AND "type" <> $3
                      AND COALESCE(paid_at, created_at) > COALESCE($4, $5)
                )
                "#,
            )
            .bind(order.user_id)
            .bind(order.id)
            .bind(Order::TYPE_TOPUP)
            .bind(order.paid_at)
            .bind(order.created_at)
            .fetch_one(&mut *tx)
            .await?;
            // R2/P1-3 (D-H6): a later plan-changing order (new purchase /
            // upgrade / onetime) re-based the entitlement; renewal month
            // subtraction against the current expiry is then wrong even
            // if the user later changed back to the same plan. Later
            // renewals / reset packs stacking on top are fine.
            let later_plan_change_exists: bool = sqlx::query_scalar(
                r#"
                SELECT EXISTS(
                    SELECT 1 FROM v2_order
                    WHERE user_id = $1 AND id <> $2 AND status IN (3, 4)
                      AND "type" NOT IN ($3, $4, $5)
                      AND COALESCE(paid_at, created_at) > COALESCE($6, $7)
                )
                "#,
            )
            .bind(order.user_id)
            .bind(order.id)
            .bind(Order::TYPE_TOPUP)
            .bind(Order::TYPE_RENEWAL)
            .bind(Order::TYPE_RESET_TRAFFIC)
            .bind(order.paid_at)
            .bind(order.created_at)
            .fetch_one(&mut *tx)
            .await?;

            let now = Utc::now();
            let period = crate::models::PlanPeriod::parse_flexible(&order.period);
            let entitlement_action: String;
            let mut balance_deduct: i64 = 0;
            if commission_only {
                entitlement_action = "discounted_commission_only".to_string();
            } else if order.order_type == Order::TYPE_TOPUP {
                // Top-up never granted entitlements; claw the credit.
                balance_deduct = balance_deduct.saturating_add(order.total_amount);
                entitlement_action = "topup_balance_clawed".to_string();
            } else if period == Some(crate::models::PlanPeriod::ResetTraffic) {
                if later_order_exists {
                    // R2/P1-3: a newer order/reset re-based counters;
                    // pushing pre-reset counters onto it would swallow
                    // the new entitlement. Manual review instead.
                    entitlement_action = "reset_traffic_later_order_manual_check".to_string();
                } else if let Some((_, _, _, _, snap_u, snap_d, _, _, _)) = snapshot {
                    // Restore at least the pre-reset counters (usage
                    // since the reset stays counted on top via MAX).
                    user.u = user.u.max(snap_u);
                    user.d = user.d.max(snap_d);
                    entitlement_action = "reset_traffic_counters_restored".to_string();
                } else {
                    entitlement_action = "reset_traffic_no_snapshot_manual_check".to_string();
                }
            } else if order.order_type == Order::TYPE_RENEWAL && user.plan_id == Some(order.plan_id)
            {
                if later_plan_change_exists {
                    entitlement_action = "renewal_later_plan_change_manual_check".to_string();
                } else if user.expired_at.is_none() {
                    // R2/P1-3: lifetime expiry cannot have renewal
                    // months subtracted; never record a fake success.
                    entitlement_action = "renewal_lifetime_manual_check".to_string();
                } else if !later_order_exists
                    && let Some((
                        snap_plan,
                        snap_group,
                        snap_exp,
                        snap_transfer,
                        snap_u,
                        snap_d,
                        snap_speed,
                        snap_device,
                        snap_next_reset,
                    )) = snapshot
                {
                    // No later order: full snapshot restore also undoes
                    // transfer/speed/device/next_reset changes the
                    // renewal grant made (month subtraction alone did not).
                    user.plan_id = snap_plan;
                    user.group_id = snap_group;
                    user.expired_at = snap_exp;
                    user.transfer_enable = snap_transfer;
                    user.u = user.u.max(snap_u);
                    user.d = user.d.max(snap_d);
                    user.speed_limit = snap_speed;
                    user.device_limit = snap_device;
                    user.next_reset_at = snap_next_reset;
                    entitlement_action = "snapshot_restored".to_string();
                } else if let Some(months) = period.and_then(|p| p.months()) {
                    // Later renewals stacked on top: subtract exactly
                    // the months this order added.
                    if let Some(exp) = user.expired_at {
                        user.expired_at = exp
                            .checked_sub_months(chrono::Months::new(months))
                            .map(|e| if e < now { now } else { e });
                    }
                    entitlement_action = format!("renewal_months_subtracted:{months}");
                } else {
                    entitlement_action = "renewal_unknown_period_manual_check".to_string();
                }
            } else if later_order_exists {
                // A newer order now defines the entitlement; restoring
                // this order's snapshot would clobber it. Commission /
                // balance below are still clawed; admin reviews manually.
                entitlement_action = "skipped_later_order_exists".to_string();
            } else if let Some((
                snap_plan,
                snap_group,
                snap_exp,
                snap_transfer,
                snap_u,
                snap_d,
                snap_speed,
                snap_device,
                snap_next_reset,
            )) = snapshot
            {
                user.plan_id = snap_plan;
                user.group_id = snap_group;
                user.expired_at = snap_exp;
                user.transfer_enable = snap_transfer;
                user.u = user.u.max(snap_u);
                user.d = user.d.max(snap_d);
                user.speed_limit = snap_speed;
                user.device_limit = snap_device;
                user.next_reset_at = snap_next_reset;
                entitlement_action = "snapshot_restored".to_string();
            } else if user.plan_id == Some(order.plan_id) {
                // Pre-snapshot order: expire now and zero the quota.
                user.expired_at = Some(now);
                user.transfer_enable = 0;
                entitlement_action = "expired_no_snapshot".to_string();
            } else {
                entitlement_action = "plan_already_changed".to_string();
            }

            // Surplus credit granted by this order is clawed; the
            // balance portion the user paid from balance is restored
            // (the gateway refund only returns the external payment).
            if !commission_only {
                balance_deduct =
                    balance_deduct.saturating_add(order.surplus_credit.unwrap_or(0).max(0));
            }
            let balance_restore = if commission_only {
                0
            } else {
                order.balance_amount.unwrap_or(0).max(0)
            };
            let (new_balance, new_debt, balance_clawed, balance_debt_added, balance_restored) =
                crate::services::admin::dto::clawback_balance_math(
                    balance,
                    balance_debt,
                    balance_deduct,
                    balance_restore,
                );
            balance = new_balance;
            balance_debt = new_debt;

            // Restore surplus-replaced orders to completed — except
            // any that were themselves clawed back (R2/D-M5: a restored
            // clawed order would become surplus-eligible again).
            if !commission_only
                && let Some(ref ids) = order.surplus_order_ids
                && !ids.0.is_empty()
            {
                // Round-16 A16-P2-2 (`round16_close_actual_flipped`):
                // restored discounted->completed orders close
                // open_failed rows imported while discounted;
                // only actually-restored rows (RETURNING).
                let restored: Vec<i64> = sqlx::query_scalar(
                    "UPDATE v2_order SET status = $1, updated_at = NOW() \
                     WHERE id = ANY($2) AND user_id = $3 AND status = $4 \
                       AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c \
                                       WHERE c.order_id = v2_order.id) \
                     RETURNING id",
                )
                .bind(Order::STATUS_COMPLETED)
                .bind(&ids.0)
                .bind(order.user_id)
                .bind(Order::STATUS_DISCOUNTED)
                .fetch_all(&mut *tx)
                .await?;
                crate::services::admin_ops::close_open_failed_recon_many_tx(
                    &mut tx,
                    &restored,
                    "surplus restored to completed",
                )
                .await?;
            }

            sqlx::query(
                r#"
                UPDATE v2_user
                SET balance = $1, balance_debt = $2, u = $3, d = $4,
                    transfer_enable = $5, plan_id = $6, group_id = $7,
                    expired_at = $8, speed_limit = $9, device_limit = $10,
                    next_reset_at = $11, updated_at = NOW()
                WHERE id = $12
                "#,
            )
            .bind(balance)
            .bind(balance_debt)
            .bind(user.u)
            .bind(user.d)
            .bind(user.transfer_enable)
            .bind(user.plan_id)
            .bind(user.group_id)
            .bind(user.expired_at)
            .bind(user.speed_limit)
            .bind(user.device_limit)
            .bind(user.next_reset_at)
            .bind(user.id)
            .execute(&mut *tx)
            .await?;

            // --- Commission clawback ----------------------------------
            let mut commission_clawed: i64 = 0;
            let mut commission_debt_total: i64 = 0;
            let mut commission_missing_inviter: i64 = 0;
            for (inviter_id, amount) in &commission_rows {
                // R2/D-M6: a deleted inviter must not roll back the
                // whole clawback; record the unrecoverable amount.
                if !users.contains_key(inviter_id) && *inviter_id != order.user_id {
                    commission_missing_inviter = commission_missing_inviter.saturating_add(*amount);
                    continue;
                }
                let Some((comm_balance, comm_debt)): Option<(i64, i64)> = sqlx::query_as(
                    "SELECT commission_balance, commission_debt FROM v2_user WHERE id = $1",
                )
                .bind(inviter_id)
                .fetch_optional(&mut *tx)
                .await?
                else {
                    commission_missing_inviter = commission_missing_inviter.saturating_add(*amount);
                    continue;
                };
                let (nb, nd, clawed, debt_added, _) =
                    crate::services::admin::dto::clawback_balance_math(
                        comm_balance,
                        comm_debt,
                        *amount,
                        0,
                    );
                commission_clawed = commission_clawed.saturating_add(clawed);
                commission_debt_total = commission_debt_total.saturating_add(debt_added);
                sqlx::query(
                    "UPDATE v2_user SET commission_balance = $1, commission_debt = $2, updated_at = NOW() WHERE id = $3",
                )
                .bind(nb)
                .bind(nd)
                .bind(inviter_id)
                .execute(&mut *tx)
                .await?;
            }
            // R2/P0-2: the clawed order leaves COMPLETED for the
            // terminal clawed-back status, so surplus / gift /
            // commission eligibility can never count the refunded
            // money again. Unsettled commission must never pay out.
            if commission_only {
                // Stay DISCOUNTED (value consumed by the upgrade);
                // the clawback row is the idempotency/audit anchor
                // and blocks surplus-restore. Unsettled commission
                // must never pay out after a refund.
                sqlx::query(
                    "UPDATE v2_order SET \
                         commission_status = CASE WHEN commission_status IN (0, 1) \
                                                  THEN 3 ELSE commission_status END, \
                         updated_at = NOW() \
                     WHERE id = $1 AND status = $2",
                )
                .bind(order.id)
                .bind(Order::STATUS_DISCOUNTED)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE v2_order SET status = $1, \
                         commission_status = CASE WHEN commission_status IN (0, 1) \
                                                  THEN 3 ELSE commission_status END, \
                         updated_at = NOW() \
                     WHERE id = $2 AND status = $3",
                )
                .bind(crate::services::order::ORDER_STATUS_CLAWED_BACK)
                .bind(order.id)
                .bind(Order::STATUS_COMPLETED)
                .execute(&mut *tx)
                .await?;
            }

            sqlx::query(
                r#"
                UPDATE v2_order_clawback
                SET entitlement_action = $1, commission_clawed = $2,
                    commission_debt = $3, balance_clawed = $4,
                    balance_debt = $5, balance_restored = $6,
                    notes = $7
                WHERE id = $8
                "#,
            )
            .bind(&entitlement_action)
            .bind(commission_clawed)
            .bind(commission_debt_total)
            .bind(balance_clawed)
            .bind(balance_debt_added)
            .bind(balance_restored)
            .bind(format!(
                "admin clawback after gateway refund {gateway_refund_no}; \
                 entitlement={entitlement_action}; \
                 commission_missing_inviter={commission_missing_inviter}; \
                 commission_no_log={commission_no_log}"
            ))
            .bind(clawback_id)
            .execute(&mut *tx)
            .await?;

            // Round-9 A9-P2-6: one refund can leave several pending
            // rows (charge.refunded cumulative + refund.* per-refund
            // + dispute stages). Close them all in this transaction
            // so they stop re-alerting and double-counting.
            sqlx::query(
                r#"
                UPDATE v2_payment_reconciliation
                SET status = 'refunded', handled_by = $2, handled_at = NOW(),
                    gateway_refund_no = COALESCE(gateway_refund_no, $3),
                    notes = COALESCE(notes, '') || $4,
                    updated_at = NOW()
                WHERE order_id = $1 AND status = 'pending_refund'
                  AND (reason LIKE 'gateway_refund%' OR reason LIKE 'gateway_dispute%')
                "#,
            )
            .bind(order.id)
            .bind(admin_id)
            .bind(&gateway_refund_no)
            .bind(format!("; closed by clawback #{clawback_id}"))
            .execute(&mut *tx)
            .await?;

            // Close the reconciliation row that led here, if any.
            if let Some(recon_id) = req.reconciliation_id {
                sqlx::query(
                    r#"
                    UPDATE v2_payment_reconciliation
                    SET status = 'refunded', handled_by = $2, handled_at = NOW(),
                        gateway_refund_no = $3,
                        refund_amount = COALESCE($4, refund_amount),
                        updated_at = NOW()
                    WHERE id = $1 AND status = 'pending_refund'
                    "#,
                )
                .bind(recon_id)
                .bind(admin_id)
                .bind(&gateway_refund_no)
                .bind(req.refund_amount)
                .execute(&mut *tx)
                .await?;
            }

            // A15-P2-1: clawback is terminal for open_failed.
            crate::services::admin_ops::close_open_failed_recon_tx(
                &mut tx,
                order.id,
                "order clawed back",
            )
            .await?;
            tx.commit().await?;
            tracing::warn!(
                order_id = order.id,
                trade_no = %order.trade_no,
                admin_id = ?admin_id,
                entitlement_action = %entitlement_action,
                commission_clawed,
                commission_debt = commission_debt_total,
                "order clawback completed"
            );
            Ok(OrderClawbackResultDto {
                clawback_id,
                order_id: order.id,
                trade_no: order.trade_no,
                user_id: order.user_id,
                already_done: false,
                entitlement_action,
                commission_clawed,
                commission_debt: commission_debt_total,
                balance_clawed,
                balance_debt: balance_debt_added,
                balance_restored,
            })
        })
    }

    fn update_order_commission_status(
        &self,
        trade_no: &str,
        commission_status: i16,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let tno = trade_no.to_string();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let Some(order): Option<Order> =
                sqlx::query_as("SELECT * FROM v2_order WHERE trade_no = $1 FOR UPDATE")
                    .bind(&tno)
                    .fetch_optional(&mut *tx)
                    .await?
            else {
                tx.rollback().await?;
                return Ok(false);
            };

            let has_commission_log: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_commission_log WHERE trade_no = $1)",
            )
            .bind(&order.trade_no)
            .fetch_one(&mut *tx)
            .await?;
            // Round-8 A8-P2-1: clawback anchor check under the row lock.
            let has_clawback: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order_clawback WHERE order_id = $1)",
            )
            .bind(order.id)
            .fetch_one(&mut *tx)
            .await?;

            if let Err(err) = validate_admin_commission_transition(
                &order,
                commission_status,
                has_commission_log,
                has_clawback,
            ) {
                tx.rollback().await?;
                return Err(err);
            }

            let res = sqlx::query(
                r#"
                UPDATE v2_order
                SET commission_status = $1, updated_at = NOW()
                WHERE id = $2 AND commission_status = $3
                "#,
            )
            .bind(commission_status)
            .bind(order.id)
            .bind(order.commission_status)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    // -------------------------------------------------------------------------
    // Users
    // -------------------------------------------------------------------------
    fn query_users(
        &self,
        query: &AdminUserQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserWithRelations>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let base_from = "FROM v2_user u \
                LEFT JOIN v2_plan p ON p.id = u.plan_id \
                LEFT JOIN v2_server_group g ON g.id = u.group_id \
                LEFT JOIN v2_user inv ON inv.id = u.invite_user_id WHERE 1=1";

            // M24: one scan -- the page query carries COUNT(*) OVER()
            // instead of a separate COUNT query re-running the same
            // (possibly ILIKE) filters. Only an empty page beyond the
            // first needs the fallback count to report a total.
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
                "SELECT u.*, p.name AS plan_name, g.name AS group_name, \
                 inv.email AS invite_user_email, COUNT(*) OVER()::BIGINT AS total_count {base_from}"
            ));
            push_user_filters(&mut data_qb, &q.filter)?;
            push_user_sort(&mut data_qb, &q.sort);
            data_qb.push(" LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            let rows: Vec<JoinedUserRow> = data_qb.build_query_as().fetch_all(&self.db).await?;
            let total = match rows.first() {
                Some(r) => r.total_count,
                None if offset == 0 => 0,
                None => {
                    let mut count_qb: QueryBuilder<Postgres> =
                        QueryBuilder::new(format!("SELECT COUNT(*)::BIGINT {base_from}"));
                    push_user_filters(&mut count_qb, &q.filter)?;
                    count_qb.build_query_scalar().fetch_one(&self.db).await?
                }
            };
            Ok((rows.into_iter().map(Into::into).collect(), total))
        })
    }

    fn list_users_by_scope_page(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
        after_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<UserWithRelations>>> {
        let r = req.clone();
        let page_limit = limit.clamp(1, 2000);
        Box::pin(async move {
            let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT u.*, p.name AS plan_name, g.name AS group_name, inv.email AS invite_user_email \
                 FROM v2_user u \
                 LEFT JOIN v2_plan p ON p.id = u.plan_id \
                 LEFT JOIN v2_server_group g ON g.id = u.group_id \
                 LEFT JOIN v2_user inv ON inv.id = u.invite_user_id \
                 WHERE u.id > ",
            );
            qb.push_bind(after_id);
            match scope {
                BulkScope::Selected => {
                    qb.push(" AND u.id = ANY(");
                    qb.push_bind(r.user_ids);
                    qb.push(")");
                }
                BulkScope::Filtered => {
                    if r.filter.is_empty() {
                        return Err(AppError::validation(
                            "filtered scope 需要至少一个有效筛选条件",
                        ));
                    }
                    push_user_filters(&mut qb, &r.filter)?;
                }
                BulkScope::All => {}
            }
            qb.push(" ORDER BY u.id ASC LIMIT ");
            qb.push_bind(page_limit);
            let rows: Vec<JoinedUserRow> = qb.build_query_as().fetch_all(&self.db).await?;
            Ok(rows.into_iter().map(Into::into).collect())
        })
    }

    fn list_users_by_scope(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<UserWithRelations>>> {
        let r = req.clone();
        Box::pin(async move {
            const CHUNK_SIZE: i64 = 1000;
            let mut last_id: i64 = 0;
            let mut out = Vec::new();
            loop {
                let page = self
                    .list_users_by_scope_page(scope, &r, last_id, CHUNK_SIZE)
                    .await?;
                let page_len = page.len() as i64;
                if let Some(last) = page.last() {
                    if last.user.id <= last_id {
                        return Err(AppError::Internal(anyhow::anyhow!(
                            "User scope pagination cursor did not advance"
                        )));
                    }
                    last_id = last.user.id;
                }
                out.extend(page);
                if page_len < CHUNK_SIZE {
                    break;
                }
            }
            Ok(out)
        })
    }

    fn find_user_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<UserWithRelations>>> {
        Box::pin(async move {
            let row: Option<JoinedUserRow> = sqlx::query_as(
                r#"
                SELECT u.*, p.name AS plan_name, g.name AS group_name, inv.email AS invite_user_email
                FROM v2_user u
                LEFT JOIN v2_plan p ON p.id = u.plan_id
                LEFT JOIN v2_server_group g ON g.id = u.group_id
                LEFT JOIN v2_user inv ON inv.id = u.invite_user_id
                WHERE u.id = $1
                "#,
            )
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
            Ok(row.map(Into::into))
        })
    }

    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>> {
        let norm = normalize_email(email);
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1")
                .bind(&norm)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_existing_emails(
        &self,
        emails: &[String],
    ) -> BoxFuture<'_, AppResult<std::collections::HashSet<String>>> {
        let normalized: Vec<String> = emails.iter().map(|e| normalize_email(e)).collect();
        Box::pin(async move {
            if normalized.is_empty() {
                return Ok(std::collections::HashSet::new());
            }
            let rows: Vec<String> =
                sqlx::query_scalar("SELECT email FROM v2_user WHERE email = ANY($1)")
                    .bind(&normalized)
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows.into_iter().collect())
        })
    }

    fn update_user(
        &self,
        spec: &NormalizedUserUpdate,
        revoke_sessions: bool,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let s = spec.clone();
        Box::pin(async move {
            // Round-21 A21-P2-2 (`round21_update_user_union_order`):
            // demote/ban used to lock target+inviter first, then
            // scan-lock all admins -- union unsorted, two such
            // updates could ring. Pre-read admin ids, lock the
            // union (target+inviter+admins) in id order once,
            // verify the admin set under lock; moved set retries
            // the whole transaction (<=5, then admin-facing error).
            for attempt in 0..5 {
                let mut tx = self.db.begin().await?;
                // Round-22 A22-P2-1 (`round22_money_graph_lock`):
                crate::services::money_graph_lock_round22(&mut tx).await?;
                let needs_admin_scan = s.is_admin == Some(false) || s.banned == Some(true);
                let pre_admin_ids: Vec<i64> = if needs_admin_scan {
                    sqlx::query_scalar("SELECT id FROM v2_user WHERE is_admin = TRUE ORDER BY id")
                        .fetch_all(&mut *tx)
                        .await?
                } else {
                    Vec::new()
                };
                // Round-20 A20-P2-2 (`round20_update_user_fk_prelock`):
                // the single UPDATE below writes plan_id / group_id /
                // invite_user_id; its FK KEY SHAREs used to fire after
                // the target row lock, ringing with assign/create
                // (plan -> buyer+inviter). Pre-lock in global order:
                // plan KEY SHARE, group KEY SHARE, then target +
                // inviter FOR UPDATE in id order, before any other
                // user lock (incl. the admin scan below).
                if let Some(Some(pid)) = s.plan_id {
                    let _: Option<i64> =
                        sqlx::query_scalar("SELECT id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                            .bind(pid)
                            .fetch_optional(&mut *tx)
                            .await?;
                }
                if let Some(Some(gid)) = s.group_id {
                    let _: Option<i64> = sqlx::query_scalar(
                        "SELECT id FROM v2_server_group WHERE id = $1 FOR KEY SHARE",
                    )
                    .bind(gid)
                    .fetch_optional(&mut *tx)
                    .await?;
                }
                {
                    let mut lock_ids = vec![s.id];
                    if let Some(Some(inv)) = s.invite_user_id
                        && inv != s.id
                    {
                        lock_ids.push(inv);
                    }
                    lock_ids.extend(pre_admin_ids.iter().copied());
                    lock_ids.sort_unstable();
                    lock_ids.dedup();
                    for uid in lock_ids {
                        let _: Option<i64> =
                            sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                                .bind(uid)
                                .fetch_optional(&mut *tx)
                                .await?;
                    }
                }
                // R3/P0-5 (D-H2/F-M17): demoting or banning the last usable
                // admin locks the panel. Lock every admin row first so two
                // concurrent demote/ban operations serialize and the second
                // one sees the updated count.
                if needs_admin_scan {
                    // All admin rows already locked above in union id
                    // order; this scan only reads + verifies the set.
                    let admins: Vec<(i64, bool)> = sqlx::query_as(
                        "SELECT id, banned FROM v2_user WHERE is_admin = TRUE ORDER BY id",
                    )
                    .fetch_all(&mut *tx)
                    .await?;
                    let scanned_ids: Vec<i64> = admins.iter().map(|(id, _)| *id).collect();
                    if scanned_ids != pre_admin_ids {
                        tx.rollback().await?;
                        if attempt == 4 {
                            return Err(AppError::business(
                                409,
                                400409,
                                "管理员名单正在变化，请刷新后重试",
                            ));
                        }
                        continue;
                    }
                    let target_usable = admins.iter().any(|(id, banned)| *id == s.id && !banned);
                    let usable = admins.iter().filter(|(_, banned)| !banned).count();
                    if target_usable && usable <= 1 {
                        tx.rollback().await?;
                        return Err(AppError::business(
                            400,
                            400203,
                            "不能降权或封禁最后一个管理员（面板会被锁死），请先设置其他管理员",
                        ));
                    }
                }
                let mut qb: QueryBuilder<Postgres> =
                    QueryBuilder::new("UPDATE v2_user SET updated_at = NOW()");
                if let Some(ref email) = s.email {
                    qb.push(", email = ");
                    qb.push_bind(email.clone());
                }
                if let Some(ref pw) = s.password_hash {
                    qb.push(", password = ");
                    qb.push_bind(pw.clone());
                    qb.push(", password_algo = NULL, password_salt = NULL");
                }
                if let Some(te) = s.transfer_enable {
                    qb.push(", transfer_enable = ");
                    qb.push_bind(te);
                }
                if let Some(exp) = s.expired_at {
                    qb.push(", expired_at = ");
                    qb.push_bind(exp);
                }
                if let Some(banned) = s.banned {
                    qb.push(", banned = ");
                    qb.push_bind(banned);
                }
                if let Some(pid) = s.plan_id {
                    qb.push(", plan_id = ");
                    qb.push_bind(pid);
                }
                if let Some(gid) = s.group_id {
                    qb.push(", group_id = ");
                    qb.push_bind(gid);
                }
                if let Some(cr) = s.commission_rate {
                    qb.push(", commission_rate = ");
                    qb.push_bind(cr);
                }
                if let Some(d) = s.discount {
                    qb.push(", discount = ");
                    qb.push_bind(d);
                }
                if let Some(v) = s.is_admin {
                    qb.push(", is_admin = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.is_staff {
                    qb.push(", is_staff = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.u {
                    qb.push(", u = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.d {
                    qb.push(", d = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.balance_cents {
                    qb.push(", balance = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.commission_type {
                    qb.push(", commission_type = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.commission_balance_cents {
                    qb.push(", commission_balance = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.invite_user_id {
                    qb.push(", invite_user_id = ");
                    qb.push_bind(v);
                }
                if let Some(ref v) = s.remarks {
                    qb.push(", remarks = ");
                    qb.push_bind(v.clone());
                }
                if let Some(v) = s.speed_limit {
                    qb.push(", speed_limit = ");
                    qb.push_bind(v);
                }
                if let Some(v) = s.device_limit {
                    qb.push(", device_limit = ");
                    qb.push_bind(v);
                }
                qb.push(" WHERE id = ");
                qb.push_bind(s.id);
                // Round-5 U2: atomic CAS for balance/commission. A
                // concurrent credit between the service pre-check and
                // this UPDATE makes rows_affected 0 instead of being
                // overwritten by the admin's stale snapshot.
                if let Some(expected) = s.expected_balance_cents {
                    qb.push(" AND balance = ");
                    qb.push_bind(expected);
                }
                if let Some(expected) = s.expected_commission_balance_cents {
                    qb.push(" AND commission_balance = ");
                    qb.push_bind(expected);
                }
                let res = qb.build().execute(&mut *tx).await?;
                if res.rows_affected() == 0 {
                    let exists: bool =
                        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM v2_user WHERE id = $1)")
                            .bind(s.id)
                            .fetch_one(&mut *tx)
                            .await?;
                    tx.rollback().await?;
                    if !exists {
                        return Err(AppError::business(404, 400202, "用户不存在"));
                    }
                    return Err(AppError::business(
                        409,
                        400409,
                        "余额已被其他操作更新，请刷新后重试",
                    ));
                }

                if revoke_sessions {
                    sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1")
                        .bind(s.id)
                        .execute(&mut *tx)
                        .await?;
                }
                tx.commit().await?;
                return Ok(true);
            }
            unreachable!("update_user retry loop returns or continues")
        })
    }

    fn create_generated_users(
        &self,
        specs: &[GeneratedUserSpec],
    ) -> BoxFuture<'_, AppResult<Vec<User>>> {
        let list = specs.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(Vec::new());
            }
            let mut emails = Vec::with_capacity(list.len());
            let mut passwords = Vec::with_capacity(list.len());
            let mut uuids = Vec::with_capacity(list.len());
            let mut tokens = Vec::with_capacity(list.len());
            let mut plan_ids = Vec::with_capacity(list.len());
            let mut group_ids = Vec::with_capacity(list.len());
            let mut transfer_enables = Vec::with_capacity(list.len());
            let mut speed_limits = Vec::with_capacity(list.len());
            let mut device_limits = Vec::with_capacity(list.len());
            let mut expired_ats = Vec::with_capacity(list.len());
            let mut remind_expires = Vec::with_capacity(list.len());
            let mut remind_traffics = Vec::with_capacity(list.len());

            for s in &list {
                emails.push(s.email.clone());
                passwords.push(s.password_hash.clone());
                uuids.push(s.uuid);
                tokens.push(s.token.clone());
                plan_ids.push(s.plan_id);
                group_ids.push(s.group_id);
                transfer_enables.push(s.transfer_enable);
                speed_limits.push(s.speed_limit);
                device_limits.push(s.device_limit);
                expired_ats.push(s.expired_at);
                remind_expires.push(s.remind_expire);
                remind_traffics.push(s.remind_traffic);
            }

            let created: Vec<User> = sqlx::query_as(
                r#"
                INSERT INTO v2_user (
                    email, password, uuid, token, plan_id, group_id,
                    transfer_enable, speed_limit, device_limit, expired_at,
                    remind_expire, remind_traffic, created_at, updated_at
                )
                SELECT
                    b.email, b.password, b.uuid, b.token, b.plan_id, b.group_id,
                    b.transfer_enable, b.speed_limit, b.device_limit, b.expired_at,
                    b.remind_expire, b.remind_traffic, NOW(), NOW()
                FROM UNNEST(
                    $1::text[], $2::text[], $3::uuid[], $4::text[],
                    $5::bigint[], $6::bigint[], $7::bigint[], $8::int4[],
                    $9::int4[], $10::timestamptz[], $11::bool[], $12::bool[]
                ) AS b(
                    email, password, uuid, token, plan_id, group_id,
                    transfer_enable, speed_limit, device_limit, expired_at,
                    remind_expire, remind_traffic
                )
                RETURNING *
                "#,
            )
            .bind(&emails)
            .bind(&passwords)
            .bind(&uuids)
            .bind(&tokens)
            .bind(&plan_ids)
            .bind(&group_ids)
            .bind(&transfer_enables)
            .bind(&speed_limits)
            .bind(&device_limits)
            .bind(&expired_ats)
            .bind(&remind_expires)
            .bind(&remind_traffics)
            .fetch_all(&self.db)
            .await?;

            Ok(created)
        })
    }

    fn ban_users_by_scope(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let r = req.clone();
        Box::pin(async move {
            // R3/P0-5 (D-H2/F-M17): bulk ban must never ban admins —
            // All/Filtered scopes silently exclude them (a whole-site
            // ban must not lock the panel), while explicitly selecting
            // an admin is an error so the admin notices (demote first).
            if scope == BulkScope::Selected {
                let admin_selected: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_user WHERE id = ANY($1) AND is_admin = TRUE)",
                )
                .bind(&r.user_ids)
                .fetch_one(&self.db)
                .await?;
                if admin_selected {
                    return Err(AppError::business(
                        400,
                        400203,
                        "不能封禁管理员账号，请先取消其管理员权限",
                    ));
                }
            }
            const CHUNK_SIZE: i64 = 1000;
            let mut last_id: i64 = 0;
            let mut all_banned_ids = Vec::new();

            loop {
                let mut tx = self.db.begin().await?;
                // Round-22 A22-P2-1 (`round22_money_graph_lock`):
                crate::services::money_graph_lock_round22(&mut tx).await?;
                let mut sel: QueryBuilder<Postgres> = QueryBuilder::new(
                    "SELECT u.id FROM v2_user u \
                     LEFT JOIN v2_plan p ON p.id = u.plan_id \
                     LEFT JOIN v2_user inv ON inv.id = u.invite_user_id \
                     WHERE u.is_admin = FALSE AND u.id > ",
                );
                sel.push_bind(last_id);
                match scope {
                    BulkScope::Selected => {
                        sel.push(" AND u.id = ANY(");
                        sel.push_bind(r.user_ids.clone());
                        sel.push(")");
                    }
                    BulkScope::Filtered => {
                        if r.filter.is_empty() {
                            tx.rollback().await?;
                            return Err(AppError::validation(
                                "filtered scope 需要至少一个有效筛选条件",
                            ));
                        }
                        push_user_filters(&mut sel, &r.filter)?;
                    }
                    BulkScope::All => {}
                }
                sel.push(" ORDER BY u.id ASC LIMIT ");
                sel.push_bind(CHUNK_SIZE);
                sel.push(" FOR UPDATE OF u");

                let ids: Vec<i64> = sel.build_query_scalar().fetch_all(&mut *tx).await?;
                if ids.is_empty() {
                    tx.rollback().await?;
                    break;
                }
                if let Some(&max_id) = ids.last() {
                    if max_id <= last_id {
                        tx.rollback().await?;
                        return Err(AppError::Internal(anyhow::anyhow!(
                            "Bulk ban pagination cursor failed to advance (last_id={last_id}, max_id={max_id})"
                        )));
                    }
                    last_id = max_id;
                }

                sqlx::query(
                    "UPDATE v2_user SET banned = TRUE, updated_at = NOW() WHERE id = ANY($1)",
                )
                .bind(&ids)
                .execute(&mut *tx)
                .await?;
                sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = ANY($1)")
                    .bind(&ids)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;

                let chunk_len = ids.len();
                all_banned_ids.extend(ids);
                if (chunk_len as i64) < CHUNK_SIZE {
                    break;
                }
            }
            Ok(all_banned_ids)
        })
    }

    fn find_cutoff_users_by_ids(
        &self,
        ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<crate::services::server::CutoffUser>>> {
        let ids = ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            // Same cutoff predicate as the traffic-report path
            // (`ServerNodeStore::find_cutoff_users`), without the
            // node-group scoping (admin action, all groups).
            let rows: Vec<(i64, Uuid, i64)> = sqlx::query_as(
                r#"
                SELECT id, uuid, group_id
                FROM v2_user
                WHERE id = ANY($1)
                  AND group_id IS NOT NULL
                  AND (
                      banned = TRUE
                      OR transfer_enable <= 0
                      OR (u::numeric + d::numeric) >= transfer_enable::numeric
                      OR (expired_at IS NOT NULL AND expired_at < NOW())
                  )
                ORDER BY id ASC
                "#,
            )
            .bind(&ids)
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|(id, uuid, group_id)| crate::services::server::CutoffUser {
                    id,
                    uuid,
                    group_id,
                })
                .collect())
        })
    }

    fn reset_user_secret(
        &self,
        id: i64,
        new_token: &str,
        new_uuid: Uuid,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let tok = new_token.to_string();
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_user SET token = $1, uuid = $2, updated_at = NOW() WHERE id = $3",
            )
            .bind(&tok)
            .bind(new_uuid)
            .bind(id)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn set_user_invite(
        &self,
        id: i64,
        invite_user_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            // Round-20 A20-P2-2 (`round20_update_user_fk_prelock`):
            // lock target + new inviter in id order before the
            // UPDATE writes invite_user_id, so its FK KEY SHARE
            // never waits while holding only the target row.
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            let mut lock_ids = vec![id];
            if let Some(inv) = invite_user_id
                && inv != id
            {
                lock_ids.push(inv);
            }
            lock_ids.sort_unstable();
            for uid in lock_ids {
                let _: Option<i64> =
                    sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
                        .bind(uid)
                        .fetch_optional(&mut *tx)
                        .await?;
            }
            let res = sqlx::query(
                "UPDATE v2_user SET invite_user_id = $1, updated_at = NOW() WHERE id = $2",
            )
            .bind(invite_user_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn destroy_user(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-22 A22-P2-1 (`round22_money_graph_lock`):
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // M22: lock the user row first so balance checks below
            // cannot race a concurrent top-up/commission credit.
            let balances: Option<(i64, i64, i64, i64, bool, String)> = sqlx::query_as(
                "SELECT balance, commission_balance, balance_debt, commission_debt, is_admin, email \
                 FROM v2_user WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((balance, commission_balance, balance_debt, commission_debt, is_admin, email)) =
                balances
            else {
                tx.rollback().await?;
                return Ok(false);
            };
            // R3/P0-5 (D-H2): never delete an admin account — that covers
            // deleting yourself, another admin, and the last admin
            // (panel lockout) in one race-free rule under the row lock.
            // Demote first (itself guarded against removing the last
            // usable admin), then delete.
            if is_admin {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400203,
                    "不能删除管理员账号，请先取消其管理员权限再删除",
                ));
            }
            // M22: a non-zero balance/commission (or outstanding
            // clawback debt) is a liability record -- deleting the
            // user would silently erase money owed either way.
            // Refuse; the admin zeroes/settles first (that action is
            // itself audit-logged), then deletes.
            if balance != 0 || commission_balance != 0 || balance_debt != 0 || commission_debt != 0
            {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400203,
                    format!(
                        "该用户仍有余额/佣金/欠款（余额 {balance} 分、佣金 {commission_balance} 分、\
                         余额欠款 {balance_debt} 分、佣金欠款 {commission_debt} 分），\
                         请先清零或结算后再删除"
                    ),
                ));
            }
            // Financial history is protected by ON DELETE RESTRICT (migration
            // 20261201000004): orders, commission logs and payment
            // reconciliation rows are never cascade-deleted with the user.
            // M22 adds gift-card usage: it is redemption audit history
            // (previously CASCADE via user_id, silently erased).
            // Refuse with a clear business error instead of letting the
            // DELETE trip the FK and surface as a bare database error.
            // R3/P1-29 (D-M9): also protect invite-side financial
            // relations — deleting the inviter used to SET NULL the
            // pending-commission attribution on other users' orders /
            // gift usages, and the redeemer attribution on gift codes;
            // snapshot/clawback rows are financial audit history too.
            let has_financial_records: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order WHERE user_id = $1 OR invite_user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_commission_log WHERE user_id = $1 OR invite_user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_payment_reconciliation WHERE user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_gift_card_usage WHERE user_id = $1 OR invite_user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_gift_card_code WHERE user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_order_open_snapshot WHERE user_id = $1) \
                 OR EXISTS(SELECT 1 FROM v2_order_clawback WHERE user_id = $1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if has_financial_records {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400203,
                    "该用户存在订单、佣金、支付对账或礼品卡兑换等财务记录，无法删除（财务记录受保护）",
                ));
            }
            // M22: tables that reference the user WITHOUT a foreign
            // key would otherwise keep orphan rows forever (polluting
            // statistics and retaining personal data). Clean them in
            // the same transaction. FK-backed tables cascade / SET
            // NULL as before (codes, stats, tickets, tokens, reset
            // logs, invite/parent links).
            for table in [
                "v2_subscribe_log",
                "v2_subscribe_abuse",
                "v2_subscription_risk_events",
                "v2_subscription_risk_burns",
                "v2_subscription_risk_blocks",
                "v2_user_node_device",
                "v2_traffic_pending_check",
                "v2_user_login_log",
                "v2_plugin_telegram_suite_prefs",
                "v2_plugin_telegram_suite_checkin",
                "v2_plugin_telegram_suite_jackpot",
            ] {
                // Table names are a fixed allowlist above, never input.
                sqlx::query(sqlx::AssertSqlSafe(
                    format!("DELETE FROM {table} WHERE user_id = $1").as_str(),
                ))
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            // R3/P1-29 (D-M10), same transaction:
            // - other users' tickets where this user was last replier:
            //   clear the dangling reference;
            // - TG suite audit: keep the audit row, anonymize target;
            // - mail log rows for this email carry personal data;
            // - pending async jobs addressed to this user must not run;
            // - suite kv cooldown / security-once keys for this user.
            // Deliberately kept: v2_admin_audit_log.admin_id,
            // v2_gift_card_template.admin_id, clawback.admin_id — admins
            // cannot be destroyed (guard above), so those references
            // cannot dangle via this path and audit history stays
            // attributable. Broadcast cursor_user_id is a pagination
            // cursor, not personal data.
            sqlx::query(
                "UPDATE v2_ticket SET last_reply_user_id = NULL WHERE last_reply_user_id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE v2_plugin_telegram_suite_audit SET target_user_id = NULL WHERE target_user_id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM v2_mail_log WHERE email = $1")
                .bind(&email)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "DELETE FROM v2_async_job WHERE status = 0 AND payload->>'user_id' = $1::text",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "DELETE FROM v2_plugin_telegram_suite_kv \
                 WHERE key = 'self_reset:' || $1::text \
                    OR key LIKE 'security_once:' || $1::text || ':%'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            let res = sqlx::query("DELETE FROM v2_user WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    // -------------------------------------------------------------------------
    // Coupons
    // -------------------------------------------------------------------------
    fn query_coupons(
        &self,
        query: &AdminCouponQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<Coupon>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_coupon WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT * FROM v2_coupon WHERE 1=1");

            macro_rules! push_coupon_filters {
                ($qb:expr) => {
                    for f in &q.filter {
                        let (col, col_type) = match f.id.as_str() {
                            "id" => ("id", FilterColType::Numeric),
                            "code" => ("code", FilterColType::Text),
                            "name" => ("name", FilterColType::Text),
                            "type" => ("\"type\"", FilterColType::Numeric),
                            "value" => ("value", FilterColType::Numeric),
                            _ => {
                                return Err(AppError::validation(format!(
                                    "不支持的优惠券筛选字段: {}",
                                    f.id
                                )));
                            }
                        };
                        $qb.push(" AND (");
                        push_dynamic_filter($qb, col, &f.value, col_type);
                        $qb.push(")");
                    }
                };
            }
            push_coupon_filters!(&mut count_qb);
            push_coupon_filters!(&mut data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            let rows: Vec<Coupon> = data_qb.build_query_as().fetch_all(&self.db).await?;
            Ok((rows, total))
        })
    }

    fn save_coupon(&self, id: Option<i64>, spec: &NewCouponSpec) -> BoxFuture<'_, AppResult<bool>> {
        let s = spec.clone();
        Box::pin(async move {
            // M1: Enforce coupon `code` uniqueness across `v2_coupon`
            let dup_exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_coupon WHERE code = $1 AND ($2::bigint IS NULL OR id != $2))",
            )
            .bind(&s.code)
            .bind(id)
            .fetch_one(&self.db)
            .await?;
            if dup_exists {
                return Err(AppError::business(400, 400, "优惠券码已存在"));
            }

            if let Some(cid) = id {
                let res = sqlx::query(
                    r#"
                    UPDATE v2_coupon SET
                        code = $1, name = $2, "type" = $3, value = $4,
                        limit_use = $5, limit_use_with_user = $6,
                        limit_plan_ids = $7, limit_period = $8,
                        started_at = $9, ended_at = $10, updated_at = NOW()
                    WHERE id = $11
                    "#,
                )
                .bind(&s.code)
                .bind(&s.name)
                .bind(s.coupon_type)
                .bind(s.value)
                .bind(s.limit_use)
                .bind(s.limit_use_with_user)
                .bind(s.limit_plan_ids.map(Json))
                .bind(s.limit_period.map(Json))
                .bind(s.started_at)
                .bind(s.ended_at)
                .bind(cid)
                .execute(&self.db)
                .await
                .map_err(|err| match err {
                    sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505") => {
                        AppError::business(400, 400, "优惠券码已存在")
                    }
                    other => AppError::Database(other),
                })?;
                if res.rows_affected() == 0 {
                    return Err(AppError::business(404, 400202, "优惠券不存在"));
                }
            } else {
                sqlx::query(
                    r#"
                    INSERT INTO v2_coupon (
                        code, name, "type", value, show, limit_use, limit_use_with_user,
                        limit_plan_ids, limit_period, started_at, ended_at, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
                    "#,
                )
                .bind(&s.code)
                .bind(&s.name)
                .bind(s.coupon_type)
                .bind(s.value)
                .bind(s.show)
                .bind(s.limit_use)
                .bind(s.limit_use_with_user)
                .bind(s.limit_plan_ids.map(Json))
                .bind(s.limit_period.map(Json))
                .bind(s.started_at)
                .bind(s.ended_at)
                .execute(&self.db)
                .await
                .map_err(|err| match err {
                    sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("23505") => {
                        AppError::business(400, 400, "优惠券码已存在")
                    }
                    other => AppError::Database(other),
                })?;
            }
            Ok(true)
        })
    }

    fn insert_coupons_batch(&self, specs: &[NewCouponSpec]) -> BoxFuture<'_, AppResult<()>> {
        let list = specs.to_vec();
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            for s in &list {
                sqlx::query(
                    r#"
                    INSERT INTO v2_coupon (
                        code, name, "type", value, show, limit_use, limit_use_with_user,
                        limit_plan_ids, limit_period, started_at, ended_at, created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NOW(), NOW())
                    "#,
                )
                .bind(&s.code)
                .bind(&s.name)
                .bind(s.coupon_type)
                .bind(s.value)
                .bind(s.show)
                .bind(s.limit_use)
                .bind(s.limit_use_with_user)
                .bind(s.limit_plan_ids.clone().map(Json))
                .bind(s.limit_period.clone().map(Json))
                .bind(s.started_at)
                .bind(s.ended_at)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            Ok(())
        })
    }

    fn find_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Coupon>>> {
        Box::pin(async move {
            let row = sqlx::query_as::<_, Coupon>("SELECT * FROM v2_coupon WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn toggle_coupon_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_coupon SET show = NOT show, updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn update_coupon_show(&self, id: i64, show: bool) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res =
                sqlx::query("UPDATE v2_coupon SET show = $1, updated_at = NOW() WHERE id = $2")
                    .bind(show)
                    .bind(id)
                    .execute(&self.db)
                    .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn drop_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // cascade/multi-class write joins the same advisory lock
            // (chosen over a reference guard: guard leaves a race window).
            crate::services::money_graph_lock_round22(&mut tx).await?;
            // DELETE cascades ON DELETE SET NULL into referencing
            // orders (RI row locks) -- that is the second class.
            let res = sqlx::query("DELETE FROM v2_coupon WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    // -------------------------------------------------------------------------
    // Gift Cards
    // -------------------------------------------------------------------------
    fn query_gift_templates(
        &self,
        query: &GiftCardTemplateQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardTemplateWithStats>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let page = q.page.unwrap_or(1).clamp(1, 100_000);
            let per_page = q.per_page.unwrap_or(15).clamp(1, 200);
            let offset = page.saturating_sub(1).saturating_mul(per_page);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_gift_card_template t WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT t.*, \
                 (SELECT COUNT(*)::BIGINT FROM v2_gift_card_code c WHERE c.template_id = t.id) AS codes_count, \
                 (SELECT COUNT(*)::BIGINT FROM v2_gift_card_usage u WHERE u.template_id = t.id) AS used_count \
                 FROM v2_gift_card_template t WHERE 1=1",
            );

            if let Some(ct) = q.card_type {
                count_qb.push(" AND t.\"type\" = ");
                count_qb.push_bind(ct);
                data_qb.push(" AND t.\"type\" = ");
                data_qb.push_bind(ct);
            }
            if let Some(st) = q.status {
                let b = st != 0;
                count_qb.push(" AND t.status = ");
                count_qb.push_bind(b);
                data_qb.push(" AND t.status = ");
                data_qb.push_bind(b);
            }

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY t.sort ASC, t.created_at DESC, t.id DESC LIMIT ");
            data_qb.push_bind(per_page);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                #[sqlx(flatten)]
                template: GiftCardTemplate,
                codes_count: i64,
                used_count: i64,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            Ok((
                rows.into_iter()
                    .map(|r| GiftCardTemplateWithStats {
                        template: r.template,
                        codes_count: r.codes_count,
                        used_count: r.used_count,
                    })
                    .collect(),
                total,
            ))
        })
    }

    fn find_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardTemplate>>> {
        Box::pin(async move {
            let row: Option<GiftCardTemplate> =
                sqlx::query_as("SELECT * FROM v2_gift_card_template WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn create_gift_template(
        &self,
        req: &GiftCardTemplateCreateRequest,
        admin_id: i64,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        let r = req.clone();
        Box::pin(async move {
            let row: GiftCardTemplate = sqlx::query_as(
                r#"
                INSERT INTO v2_gift_card_template (
                    name, description, "type", status, conditions, rewards, limits,
                    special_config, icon, background_image, theme_color, sort, admin_id,
                    created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, NOW(), NOW())
                RETURNING *
                "#,
            )
            .bind(&r.name)
            .bind(&r.description)
            .bind(r.card_type)
            .bind(r.status.unwrap_or(true))
            .bind(r.conditions.map(Json))
            .bind(Json(&r.rewards))
            .bind(r.limits.map(Json))
            .bind(r.special_config.map(Json))
            .bind(&r.icon)
            .bind(&r.background_image)
            .bind(r.theme_color.as_deref().unwrap_or("#1890ff"))
            .bind(r.sort.unwrap_or(0))
            .bind(admin_id)
            .fetch_one(&self.db)
            .await?;
            Ok(row)
        })
    }

    fn update_gift_template(
        &self,
        req: &GiftCardTemplateUpdateRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        self.update_gift_template_carry_round27(req, &[])
    }

    fn update_gift_template_carry_round27(
        &self,
        req: &GiftCardTemplateUpdateRequest,
        carry: &[String],
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        let r = req.clone();
        let carry = carry.to_vec();
        let db = self.db.clone();
        Box::pin(async move {
            // Round-27 A27-P2-3 (`round27_gift_carry_equal`):
            // carry containers re-verified against the
            // CURRENT row under its lock, in the same
            // transaction as the update.
            let mut tx = db.begin().await?;
            if !carry.is_empty() {
                type GiftCarryRow = (
                    Option<Json<Value>>,
                    Json<Value>,
                    Option<Json<Value>>,
                    Option<Json<Value>>,
                );
                let row: Option<GiftCarryRow> = sqlx::query_as(
                    "SELECT conditions, rewards, limits, special_config \
                     FROM v2_gift_card_template WHERE id = $1 FOR UPDATE",
                )
                .bind(r.id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some((cur_conditions, cur_rewards, cur_limits, cur_special)) = row else {
                    tx.rollback().await?;
                    return Err(AppError::NotFound("模板不存在".to_string()));
                };
                let mismatch = carry.iter().any(|name| match name.as_str() {
                    "conditions" => {
                        r.conditions.clone().flatten() != cur_conditions.clone().map(|j| j.0)
                            || r.conditions.is_none()
                    }
                    "rewards" => r.rewards.as_ref() != Some(&cur_rewards.0),
                    "limits" => {
                        r.limits.clone().flatten() != cur_limits.clone().map(|j| j.0)
                            || r.limits.is_none()
                    }
                    "special_config" => {
                        r.special_config.clone().flatten() != cur_special.clone().map(|j| j.0)
                            || r.special_config.is_none()
                    }
                    _ => true,
                });
                if mismatch {
                    tx.rollback().await?;
                    return Err(AppError::validation(
                        "礼品卡模板存量保全与现有模板不一致（可能已被其他管理员修改，请刷新后重试）",
                    ));
                }
            } else {
                // Still lock the row so concurrent template
                // updates serialize with carry re-verification.
                let exists: Option<i64> = sqlx::query_scalar(
                    "SELECT id FROM v2_gift_card_template WHERE id = $1 FOR UPDATE",
                )
                .bind(r.id)
                .fetch_optional(&mut *tx)
                .await?;
                if exists.is_none() {
                    tx.rollback().await?;
                    return Err(AppError::NotFound("模板不存在".to_string()));
                }
            }
            let mut qb: QueryBuilder<Postgres> =
                QueryBuilder::new("UPDATE v2_gift_card_template SET updated_at = NOW()");
            if let Some(ref v) = r.name {
                qb.push(", name = ");
                qb.push_bind(v.clone());
            }
            if let Some(ref v) = r.description {
                qb.push(", description = ");
                qb.push_bind(v.clone());
            }
            if let Some(v) = r.card_type {
                qb.push(", \"type\" = ");
                qb.push_bind(v);
            }
            if let Some(v) = r.status {
                qb.push(", status = ");
                qb.push_bind(v);
            }
            if let Some(ref v) = r.conditions {
                qb.push(", conditions = ");
                qb.push_bind(v.clone().map(Json));
            }
            if let Some(ref v) = r.rewards {
                qb.push(", rewards = ");
                qb.push_bind(Json(v.clone()));
            }
            if let Some(ref v) = r.limits {
                qb.push(", limits = ");
                qb.push_bind(v.clone().map(Json));
            }
            if let Some(ref v) = r.special_config {
                qb.push(", special_config = ");
                qb.push_bind(v.clone().map(Json));
            }
            if let Some(ref v) = r.icon {
                qb.push(", icon = ");
                qb.push_bind(v.clone());
            }
            if let Some(ref v) = r.background_image {
                qb.push(", background_image = ");
                qb.push_bind(v.clone());
            }
            if let Some(ref v) = r.theme_color {
                qb.push(", theme_color = ");
                // T8: explicit null clears to the default color
                // (column is NOT NULL).
                qb.push_bind(v.clone().unwrap_or_else(|| "#1890ff".to_string()));
            }
            if let Some(v) = r.sort {
                qb.push(", sort = ");
                qb.push_bind(v);
            }
            qb.push(" WHERE id = ");
            qb.push_bind(r.id);
            qb.push(" RETURNING *");
            let row: Option<GiftCardTemplate> =
                qb.build_query_as().fetch_optional(&mut *tx).await?;
            let Some(row) = row else {
                tx.rollback().await?;
                return Err(AppError::NotFound("模板不存在".to_string()));
            };
            tx.commit().await?;
            Ok(row)
        })
    }

    fn delete_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let exists: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_gift_card_template WHERE id = $1 FOR UPDATE")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }
            let has_codes: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_gift_card_code WHERE template_id = $1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if has_codes {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "该模板下存在兑换码，无法删除"));
            }
            let has_usages: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_gift_card_usage WHERE template_id = $1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if has_usages {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "该模板存在使用记录，无法删除"));
            }
            let res = match sqlx::query("DELETE FROM v2_gift_card_template WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await
            {
                Ok(res) => res,
                Err(err) if is_pg_foreign_key_violation(&err) => {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        "该模板存在关联兑换码或使用记录，无法删除",
                    ));
                }
                Err(err) => return Err(err.into()),
            };
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn insert_gift_codes_batch(
        &self,
        codes: &[NewGiftCardCodeSpec],
    ) -> BoxFuture<'_, AppResult<Vec<GiftCardCode>>> {
        let list = codes.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(Vec::new());
            }
            let mut template_ids = Vec::with_capacity(list.len());
            let mut code_strs = Vec::with_capacity(list.len());
            let mut batch_ids = Vec::with_capacity(list.len());
            let mut expires_ats = Vec::with_capacity(list.len());
            let mut max_usages = Vec::with_capacity(list.len());

            for c in &list {
                template_ids.push(c.template_id);
                code_strs.push(c.code.clone());
                batch_ids.push(c.batch_id.clone());
                expires_ats.push(c.expires_at);
                max_usages.push(c.max_usage);
            }

            let inserted: Vec<GiftCardCode> = sqlx::query_as(
                r#"
                INSERT INTO v2_gift_card_code (
                    template_id, code, batch_id, status, expires_at, max_usage, created_at, updated_at
                )
                SELECT
                    b.template_id, b.code, b.batch_id, 0, b.expires_at, b.max_usage, NOW(), NOW()
                FROM UNNEST(
                    $1::bigint[], $2::text[], $3::text[], $4::timestamptz[], $5::int4[]
                ) AS b(template_id, code, batch_id, expires_at, max_usage)
                ON CONFLICT (code) DO NOTHING
                RETURNING *
                "#,
            )
            .bind(&template_ids)
            .bind(&code_strs)
            .bind(&batch_ids)
            .bind(&expires_ats)
            .bind(&max_usages)
            .fetch_all(&self.db)
            .await?;

            Ok(inserted)
        })
    }

    fn query_gift_codes(
        &self,
        query: &GiftCardCodeQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardCodeWithMeta>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let page = q.page.unwrap_or(1).clamp(1, 100_000);
            let per_page = q.per_page.unwrap_or(15).clamp(1, 200);
            let offset = page.saturating_sub(1).saturating_mul(per_page);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_gift_card_code c WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT c.*, COALESCE(t.name, '') AS template_name, u.email AS user_email \
                 FROM v2_gift_card_code c \
                 LEFT JOIN v2_gift_card_template t ON t.id = c.template_id \
                 LEFT JOIN v2_user u ON u.id = c.user_id WHERE 1=1",
            );

            if let Some(tid) = q.template_id {
                count_qb.push(" AND c.template_id = ");
                count_qb.push_bind(tid);
                data_qb.push(" AND c.template_id = ");
                data_qb.push_bind(tid);
            }
            if let Some(ref bid) = q.batch_id
                && !bid.trim().is_empty()
            {
                count_qb.push(" AND c.batch_id = ");
                count_qb.push_bind(bid.trim().to_string());
                data_qb.push(" AND c.batch_id = ");
                data_qb.push_bind(bid.trim().to_string());
            }
            if let Some(st) = q.status {
                count_qb.push(" AND c.status = ");
                count_qb.push_bind(st);
                data_qb.push(" AND c.status = ");
                data_qb.push_bind(st);
            }

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY c.created_at DESC, c.id DESC LIMIT ");
            data_qb.push_bind(per_page);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                #[sqlx(flatten)]
                code: GiftCardCode,
                template_name: String,
                user_email: Option<String>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            Ok((
                rows.into_iter()
                    .map(|r| GiftCardCodeWithMeta {
                        code: r.code,
                        template_name: r.template_name,
                        user_email: r.user_email,
                    })
                    .collect(),
                total,
            ))
        })
    }

    fn list_gift_codes_by_batch(&self, batch_id: &str) -> BoxFuture<'_, AppResult<Vec<String>>> {
        let bid = batch_id.to_string();
        Box::pin(async move {
            let codes: Vec<String> = sqlx::query_scalar(
                "SELECT code FROM v2_gift_card_code WHERE batch_id = $1 ORDER BY created_at ASC, id ASC",
            )
            .bind(&bid)
            .fetch_all(&self.db)
            .await?;
            Ok(codes)
        })
    }

    fn find_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardCode>>> {
        Box::pin(async move {
            let row: Option<GiftCardCode> =
                sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn update_gift_code(
        &self,
        req: &GiftCardUpdateCodeRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardCode>> {
        let r = req.clone();
        Box::pin(async move {
            let mut qb: QueryBuilder<Postgres> =
                QueryBuilder::new("UPDATE v2_gift_card_code SET updated_at = NOW()");
            if let Some(exp) = r.expires_at {
                let dt = exp.and_then(|ts| DateTime::from_timestamp(ts, 0));
                qb.push(", expires_at = ");
                qb.push_bind(dt);
            }
            if let Some(mu) = r.max_usage {
                qb.push(", max_usage = ");
                qb.push_bind(mu);
            }
            if let Some(st) = r.status {
                qb.push(", status = ");
                qb.push_bind(st);
            }
            qb.push(" WHERE id = ");
            qb.push_bind(r.id);
            qb.push(" RETURNING *");
            let row: Option<GiftCardCode> = qb.build_query_as().fetch_optional(&self.db).await?;
            row.ok_or_else(|| AppError::NotFound("礼品卡不存在".to_string()))
        })
    }

    fn delete_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Acquire the same row-level lock order (`v2_gift_card_code FOR UPDATE`) as
            // `PgGiftCardStore::redeem_tx` so concurrent redemption and deletion serialize cleanly.
            let Some(code): Option<GiftCardCode> =
                sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE id = $1 FOR UPDATE")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
            else {
                tx.rollback().await?;
                return Err(AppError::NotFound("礼品卡不存在".to_string()));
            };
            if code.status == 1 || code.usage_count > 0 || code.used_at.is_some() {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "该礼品卡已被使用，无法删除"));
            }
            let has_usages: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_gift_card_usage WHERE code_id = $1)",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if has_usages {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400,
                    "该礼品卡存在使用记录，无法删除",
                ));
            }
            let res = match sqlx::query(
                "DELETE FROM v2_gift_card_code WHERE id = $1 AND status <> 1 AND usage_count = 0",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            {
                Ok(res) => res,
                Err(err) if is_pg_foreign_key_violation(&err) => {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        "该礼品卡存在使用记录，无法删除",
                    ));
                }
                Err(err) => return Err(err.into()),
            };
            if res.rows_affected() == 0 {
                tx.rollback().await?;
                return Err(AppError::business(400, 400, "该礼品卡已被使用，无法删除"));
            }
            tx.commit().await?;
            Ok(true)
        })
    }

    fn query_gift_usages(
        &self,
        query: &GiftCardUsageQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageWithMeta>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let page = q.page.unwrap_or(1).clamp(1, 100_000);
            let per_page = q.per_page.unwrap_or(15).clamp(1, 200);
            let offset = page.saturating_sub(1).saturating_mul(per_page);

            let mut count_qb: QueryBuilder<Postgres> =
                QueryBuilder::new("SELECT COUNT(*)::BIGINT FROM v2_gift_card_usage u WHERE 1=1");
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT u.id, COALESCE(c.code, '') AS code, COALESCE(t.name, '') AS template_name, \
                 COALESCE(usr.email, '') AS user_email, inv.email AS invite_user_email, \
                 u.rewards_given, u.invite_rewards, u.multiplier_bps, u.created_at \
                 FROM v2_gift_card_usage u \
                 LEFT JOIN v2_gift_card_code c ON c.id = u.code_id \
                 LEFT JOIN v2_gift_card_template t ON t.id = u.template_id \
                 LEFT JOIN v2_user usr ON usr.id = u.user_id \
                 LEFT JOIN v2_user inv ON inv.id = u.invite_user_id WHERE 1=1",
            );
            if let Some(tid) = q.template_id {
                count_qb.push(" AND u.template_id = ");
                count_qb.push_bind(tid);
                data_qb.push(" AND u.template_id = ");
                data_qb.push_bind(tid);
            }
            if let Some(uid) = q.user_id {
                count_qb.push(" AND u.user_id = ");
                count_qb.push_bind(uid);
                data_qb.push(" AND u.user_id = ");
                data_qb.push_bind(uid);
            }

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY u.created_at DESC, u.id DESC LIMIT ");
            data_qb.push_bind(per_page);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            #[derive(sqlx::FromRow)]
            struct Row {
                id: i64,
                code: String,
                template_name: String,
                user_email: String,
                invite_user_email: Option<String>,
                rewards_given: Json<Value>,
                invite_rewards: Option<Json<Value>>,
                multiplier_bps: i32,
                created_at: DateTime<Utc>,
            }
            let rows: Vec<Row> = data_qb.build_query_as().fetch_all(&self.db).await?;
            Ok((
                rows.into_iter()
                    .map(|r| GiftCardUsageWithMeta {
                        id: r.id,
                        code: r.code,
                        template_name: r.template_name,
                        user_email: r.user_email,
                        invite_user_email: r.invite_user_email,
                        rewards_given: r.rewards_given.0,
                        invite_rewards: r.invite_rewards.map(|j| j.0),
                        multiplier_bps: r.multiplier_bps,
                        created_at: r.created_at,
                    })
                    .collect(),
                total,
            ))
        })
    }

    fn gift_card_statistics(
        &self,
        start_date: &str,
        end_date: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardStatisticsDto>> {
        let sd = start_date.to_string();
        let ed = end_date.to_string();
        Box::pin(async move {
            let (templates_count, active_templates_count): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*)::BIGINT, COUNT(*) FILTER (WHERE status = TRUE)::BIGINT FROM v2_gift_card_template",
            )
            .fetch_one(&self.db)
            .await?;

            let (codes_count, used_codes_count): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*)::BIGINT, COUNT(*) FILTER (WHERE status = 1)::BIGINT FROM v2_gift_card_code",
            )
            .fetch_one(&self.db)
            .await?;

            let usages_count: i64 =
                sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM v2_gift_card_usage")
                    .fetch_one(&self.db)
                    .await?;

            // R3/P1-46 (F-M20): range bounds as timestamptz (indexable,
            // no per-row to_char) and type_stats honours the same range
            // (it previously ignored the dates entirely).
            let daily_rows: Vec<(String, i64)> = sqlx::query_as(
                r#"
                SELECT to_char((created_at AT TIME ZONE 'Asia/Shanghai')::date, 'YYYY-MM-DD') AS d,
                       COUNT(*)::BIGINT
                FROM v2_gift_card_usage
                WHERE created_at >= ($1::date::timestamp AT TIME ZONE 'Asia/Shanghai')
                  AND created_at < (($2::date + 1)::timestamp AT TIME ZONE 'Asia/Shanghai')
                GROUP BY d
                ORDER BY d ASC
                "#,
            )
            .bind(&sd)
            .bind(&ed)
            .fetch_all(&self.db)
            .await?;

            let type_rows: Vec<(String, i16, i64)> = sqlx::query_as(
                r#"
                SELECT COALESCE(t.name, ''), COALESCE(t."type", 1::SMALLINT), COUNT(*)::BIGINT
                FROM v2_gift_card_usage u
                LEFT JOIN v2_gift_card_template t ON t.id = u.template_id
                WHERE u.created_at >= ($1::date::timestamp AT TIME ZONE 'Asia/Shanghai')
                  AND u.created_at < (($2::date + 1)::timestamp AT TIME ZONE 'Asia/Shanghai')
                GROUP BY t.id, t.name, t."type"
                "#,
            )
            .bind(&sd)
            .bind(&ed)
            .fetch_all(&self.db)
            .await?;

            Ok(GiftCardStatisticsDto {
                total_stats: GiftCardTotalStatsDto {
                    templates_count,
                    active_templates_count,
                    codes_count,
                    used_codes_count,
                    usages_count,
                },
                daily_usages: daily_rows
                    .into_iter()
                    .map(|(date, count)| GiftCardDailyUsageDto { date, count })
                    .collect(),
                type_stats: type_rows
                    .into_iter()
                    .map(|(template_name, card_type, count)| GiftCardTypeStatDto {
                        template_name,
                        type_name: gift_card_type_name(card_type).to_string(),
                        count,
                    })
                    .collect(),
            })
        })
    }

    // -------------------------------------------------------------------------
    // Tickets
    // -------------------------------------------------------------------------
    fn query_tickets(
        &self,
        query: &AdminTicketQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<TicketWithUser>, i64)>> {
        let q = query.clone();
        Box::pin(async move {
            let current = q.current.unwrap_or(1).clamp(1, 100_000);
            let page_size = q.page_size.unwrap_or(10).clamp(1, 200);
            let offset = current.saturating_sub(1).saturating_mul(page_size);

            let mut count_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT COUNT(*)::BIGINT FROM v2_ticket tk LEFT JOIN v2_user u ON u.id = tk.user_id WHERE 1=1",
            );
            let mut data_qb: QueryBuilder<Postgres> = QueryBuilder::new(
                "SELECT tk.* FROM v2_ticket tk LEFT JOIN v2_user u ON u.id = tk.user_id WHERE 1=1",
            );

            macro_rules! push_tk_filters {
                ($qb:expr) => {
                    if let Some(st) = q.status {
                        $qb.push(" AND tk.status = ");
                        $qb.push_bind(st);
                    }
                    if !q.reply_status.is_empty() {
                        $qb.push(" AND tk.reply_status = ANY(");
                        $qb.push_bind(q.reply_status.clone());
                        $qb.push(")");
                    }
                    if let Some(ref email) = q.email {
                        if !email.trim().is_empty() {
                            $qb.push(" AND u.email = ");
                            $qb.push_bind(normalize_email(email));
                        }
                    }
                    for f in &q.filter {
                        let (col, col_type) = match f.id.as_str() {
                            "id" => ("tk.id", FilterColType::Numeric),
                            "subject" => ("tk.subject", FilterColType::Text),
                            "level" => ("tk.level", FilterColType::Numeric),
                            "status" => ("tk.status", FilterColType::Numeric),
                            "reply_status" => ("tk.reply_status", FilterColType::Numeric),
                            _ => {
                                return Err(AppError::validation(format!(
                                    "不支持的工单筛选字段: {}",
                                    f.id
                                )));
                            }
                        };
                        $qb.push(" AND (");
                        push_dynamic_filter($qb, col, &f.value, col_type);
                        $qb.push(")");
                    }
                };
            }
            push_tk_filters!(&mut count_qb);
            push_tk_filters!(&mut data_qb);

            let total: i64 = count_qb.build_query_scalar().fetch_one(&self.db).await?;
            data_qb.push(" ORDER BY tk.updated_at DESC, tk.id DESC LIMIT ");
            data_qb.push_bind(page_size);
            data_qb.push(" OFFSET ");
            data_qb.push_bind(offset);

            let tickets: Vec<Ticket> = data_qb.build_query_as().fetch_all(&self.db).await?;
            if tickets.is_empty() {
                return Ok((Vec::new(), total));
            }
            let mut uids: Vec<i64> = tickets.iter().map(|t| t.user_id).collect();
            uids.sort_unstable();
            uids.dedup();
            let user_rows: Vec<JoinedUserRow> = sqlx::query_as(
                r#"
                SELECT u.*, p.name AS plan_name, g.name AS group_name, inv.email AS invite_user_email
                FROM v2_user u
                LEFT JOIN v2_plan p ON p.id = u.plan_id
                LEFT JOIN v2_server_group g ON g.id = u.group_id
                LEFT JOIN v2_user inv ON inv.id = u.invite_user_id
                WHERE u.id = ANY($1)
                "#,
            )
            .bind(&uids)
            .fetch_all(&self.db)
            .await?;
            let user_map: std::collections::HashMap<i64, UserWithRelations> = user_rows
                .into_iter()
                .map(|r| {
                    let rel: UserWithRelations = r.into();
                    (rel.user.id, rel)
                })
                .collect();

            let mut out = Vec::with_capacity(tickets.len());
            for tk in tickets {
                let user = user_map.get(&tk.user_id).cloned();
                out.push(TicketWithUser { ticket: tk, user });
            }
            Ok((out, total))
        })
    }

    fn find_ticket_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<TicketDetailRecord>>> {
        Box::pin(async move {
            let Some(ticket): Option<Ticket> =
                sqlx::query_as("SELECT * FROM v2_ticket WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&self.db)
                    .await?
            else {
                return Ok(None);
            };
            // Round-10 E10-P2-4: same recent-500 bound as the
            // user side (unbounded fetch could OOM the panel).
            let messages: Vec<TicketMessage> = sqlx::query_as(
                "SELECT * FROM (SELECT * FROM v2_ticket_message WHERE ticket_id = $1 ORDER BY id DESC LIMIT 500) recent ORDER BY id ASC",
            )
            .bind(id)
            .fetch_all(&self.db)
            .await?;
            let user = self.find_user_by_id(ticket.user_id).await?;
            Ok(Some(TicketDetailRecord {
                ticket,
                user,
                messages,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // Payments
    // -------------------------------------------------------------------------
    fn list_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>> {
        Box::pin(async move {
            let rows: Vec<Payment> =
                sqlx::query_as("SELECT * FROM v2_payment ORDER BY sort ASC NULLS LAST, id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn find_payment(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>> {
        Box::pin(async move {
            let row: Option<Payment> = sqlx::query_as("SELECT * FROM v2_payment WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn save_payment(&self, spec: &NormalizedPaymentSave) -> BoxFuture<'_, AppResult<bool>> {
        let s = spec.clone();
        let db = self.db.clone();
        Box::pin(async move {
            if let Some(pid) = s.id {
                // Round-5 U2: lock the row and re-validate under the
                // lock. Service-side check-then-act let save (saw
                // disabled, skipped validation) interleave with
                // toggle (validated the old complete config) and
                // enable an incomplete config.
                let mut tx = db.begin().await?;
                type PaymentSaveRow = (bool, String, Json<Value>, Option<i64>, Option<i32>);
                let row: Option<PaymentSaveRow> = sqlx::query_as(
                    "SELECT enable, payment, config, handling_fee_fixed, \
                     handling_fee_percent_bps FROM v2_payment WHERE id = $1 FOR UPDATE",
                )
                .bind(pid)
                .fetch_optional(&mut *tx)
                .await?;
                let mut final_config = s.config.clone();
                match row {
                    None => {
                        tx.rollback().await?;
                        return Err(AppError::business(404, 400202, "支付方式不存在"));
                    }
                    Some((enabled, prev_payment, cur_config, cur_fee_fixed, cur_fee_bps)) => {
                        // Round-26 A26-P2-1 (`round26_carry_equal_in_tx`):
                        // carried out-of-range fee / non-object config
                        // must still equal the current row under this
                        // lock; a stale form must not resurrect a
                        // value another admin already corrected.
                        if s.carry_fee_fixed.is_some() && cur_fee_fixed != s.carry_fee_fixed {
                            tx.rollback().await?;
                            return Err(AppError::validation(
                                "固定手续费存量保全与现有渠道不一致（可能已被其他管理员修改，请刷新后重试）",
                            ));
                        }
                        if s.carry_fee_percent_bps.is_some()
                            && cur_fee_bps != s.carry_fee_percent_bps
                        {
                            tx.rollback().await?;
                            return Err(AppError::validation(
                                "百分比手续费存量保全与现有渠道不一致（可能已被其他管理员修改，请刷新后重试）",
                            ));
                        }
                        if let Some(carry) = &s.carry_config
                            && &cur_config.0 != carry
                        {
                            tx.rollback().await?;
                            return Err(AppError::validation(
                                "支付配置存量保全与现有渠道不一致（可能已被其他管理员修改，请刷新后重试）",
                            ));
                        }
                        // A7-P2-3: driver-swap check under the lock
                        // (service-side read raced with toggle).
                        if enabled
                            && crate::plugins::forms::canonical_payment_method(&prev_payment)
                                != crate::plugins::forms::canonical_payment_method(&s.payment)
                        {
                            tx.rollback().await?;
                            return Err(AppError::validation(
                                "已启用的支付渠道不能直接更换驱动，请先禁用并确认无在途订单后再改",
                            ));
                        }
                        // Round-27 A27-P2-1
                        // (`round27_payment_config_merge_in_tx`):
                        // unknown-key preservation + masked-secret
                        // restore recomputed HERE from the current
                        // row (same driver only), never from the
                        // service-side snapshot.
                        if let Some(submitted) = &s.submitted_config {
                            let same_driver =
                                crate::plugins::forms::canonical_payment_method(&prev_payment)
                                    == crate::plugins::forms::canonical_payment_method(&s.payment);
                            let mut merged = submitted.clone();
                            if same_driver
                                && let (Value::Object(stored), Value::Object(map)) =
                                    (&cur_config.0, &mut merged)
                            {
                                for (k, v) in stored {
                                    map.entry(k.clone()).or_insert_with(|| v.clone());
                                }
                            }
                            final_config = crate::plugins::forms::restore_masked_payment_config(
                                &s.payment,
                                merged,
                                if same_driver {
                                    Some(&cur_config.0)
                                } else {
                                    None
                                },
                            );
                        }
                        if let Err(err) =
                            super::validate_payment_currency_draft(&s.payment, &final_config)
                        {
                            tx.rollback().await?;
                            return Err(err);
                        }
                        if enabled
                            && let Err(err) =
                                super::validate_payment_config(&s.payment, &final_config)
                        {
                            tx.rollback().await?;
                            return Err(err);
                        }
                    }
                }
                let res = sqlx::query(
                    r#"
                    UPDATE v2_payment SET
                        payment = $1, name = $2, icon = $3, config = $4,
                        notify_domain = $5, handling_fee_fixed = $6,
                        handling_fee_percent_bps = $7, updated_at = NOW()
                    WHERE id = $8
                    "#,
                )
                .bind(&s.payment)
                .bind(&s.name)
                .bind(&s.icon)
                .bind(Json(&final_config))
                .bind(&s.notify_domain)
                .bind(s.handling_fee_fixed)
                .bind(s.handling_fee_percent_bps)
                .bind(pid)
                .execute(&mut *tx)
                .await?;
                if res.rows_affected() == 0 {
                    tx.rollback().await?;
                    return Err(AppError::business(404, 400202, "支付方式不存在"));
                }
                tx.commit().await?;
            } else {
                if s.carry_fee_fixed.is_some()
                    || s.carry_fee_percent_bps.is_some()
                    || s.carry_config.is_some()
                {
                    return Err(AppError::validation("手续费/配置存量保全仅适用于已有渠道"));
                }
                super::validate_payment_currency_draft(&s.payment, &s.config)?;
                sqlx::query(
                    r#"
                    INSERT INTO v2_payment (
                        uuid, payment, name, icon, config, notify_domain,
                        handling_fee_fixed, handling_fee_percent_bps, enable,
                        created_at, updated_at
                    )
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, FALSE, NOW(), NOW())
                    "#,
                )
                .bind(&s.uuid)
                .bind(&s.payment)
                .bind(&s.name)
                .bind(&s.icon)
                .bind(Json(&s.config))
                .bind(&s.notify_domain)
                .bind(s.handling_fee_fixed)
                .bind(s.handling_fee_percent_bps)
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn toggle_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        let db = self.db.clone();
        Box::pin(async move {
            // Round-5 U2: validate the stored config under the row
            // lock when enabling (see save_payment).
            let mut tx = db.begin().await?;
            type PaymentToggleRow = (bool, String, Json<Value>, Option<i32>, Option<i64>);
            let row: Option<PaymentToggleRow> = sqlx::query_as(
                "SELECT enable, payment, config, handling_fee_percent_bps, handling_fee_fixed \
                     FROM v2_payment WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
            let Some((enable, payment, config, fee_bps, fee_fixed)) = row else {
                tx.rollback().await?;
                return Ok(false);
            };
            if !enable {
                let canonical = crate::plugins::forms::canonical_payment_method(&payment)
                    .ok_or_else(|| AppError::validation("未知的支付方式，无法启用"))?;
                if let Err(err) = super::validate_payment_config(canonical, &config.0) {
                    tx.rollback().await?;
                    return Err(err);
                }
                // D7-P1-2: fee range under the same lock.
                if fee_bps.is_some_and(|b| !(0..=10_000).contains(&b))
                    || fee_fixed.is_some_and(|f| f < 0)
                {
                    tx.rollback().await?;
                    return Err(AppError::validation("手续费超出允许范围，请修正后再启用"));
                }
            }
            let res = sqlx::query(
                "UPDATE v2_payment SET enable = NOT enable, updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn drop_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
            // cascade/multi-class write joins the same advisory lock
            // (chosen over a reference guard: guard leaves a race window).
            crate::services::money_graph_lock_round22(&mut tx).await?;

            let exists: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_payment WHERE id = $1 FOR UPDATE")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if exists.is_none() {
                tx.rollback().await?;
                return Ok(false);
            }

            let in_use: bool = sqlx::query_scalar(
                r#"
                SELECT EXISTS(SELECT 1 FROM v2_order WHERE payment_id = $1)
                    OR EXISTS(SELECT 1 FROM v2_order_payment_attempt WHERE payment_id = $1)
                    OR EXISTS(SELECT 1 FROM v2_payment_reconciliation WHERE payment_id = $1)
                "#,
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if in_use {
                tx.rollback().await?;
                return Err(AppError::business(
                    400,
                    400,
                    "该支付渠道存在关联订单或支付记录，无法删除；如需停止新交易请将其禁用",
                ));
            }

            let res = match sqlx::query("DELETE FROM v2_payment WHERE id = $1")
                .bind(id)
                .execute(&mut *tx)
                .await
            {
                Ok(res) => res,
                Err(err) if is_pg_foreign_key_violation(&err) => {
                    tx.rollback().await?;
                    return Err(AppError::business(
                        400,
                        400,
                        "该支付渠道存在关联订单或支付记录，无法删除；如需停止新交易请将其禁用",
                    ));
                }
                Err(err) => return Err(err.into()),
            };
            tx.commit().await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn sort_payments(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(0);
            }
            let sorts: Vec<i32> = (1..=list.len())
                .map(|i| i32::try_from(i).unwrap_or(i32::MAX))
                .collect();
            let res = sqlx::query(
                r#"
                UPDATE v2_payment AS t
                SET sort = batch.sort_val, updated_at = NOW()
                FROM UNNEST($1::bigint[], $2::int4[]) AS batch(id, sort_val)
                WHERE t.id = batch.id
                "#,
            )
            .bind(&list)
            .bind(&sorts)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }

    // -------------------------------------------------------------------------
    // Notices & Knowledge
    // -------------------------------------------------------------------------
    fn list_notices(&self) -> BoxFuture<'_, AppResult<Vec<Notice>>> {
        Box::pin(async move {
            let rows: Vec<Notice> =
                sqlx::query_as("SELECT * FROM v2_notice ORDER BY sort ASC NULLS LAST, id DESC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn save_notice(&self, req: &NoticeSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let r = req.clone();
        Box::pin(async move {
            if let Some(id) = r.id {
                let res = sqlx::query(
                    r#"
                    UPDATE v2_notice
                    SET title = $1, content = $2, img_url = $3, tags = $4,
                        show = COALESCE($5, show), updated_at = NOW()
                    WHERE id = $6
                    "#,
                )
                .bind(&r.title)
                .bind(&r.content)
                .bind(&r.img_url)
                .bind(Json(&r.tags))
                .bind(r.show)
                .bind(id)
                .execute(&self.db)
                .await?;
                if res.rows_affected() == 0 {
                    return Err(AppError::business(404, 400202, "公告不存在"));
                }
            } else {
                sqlx::query(
                    r#"
                    INSERT INTO v2_notice (title, content, img_url, tags, show, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                    "#,
                )
                .bind(&r.title)
                .bind(&r.content)
                .bind(&r.img_url)
                .bind(Json(&r.tags))
                .bind(r.show.unwrap_or(false))
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn toggle_notice_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_notice SET show = NOT show, updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn drop_notice(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_notice WHERE id = $1")
                .bind(id)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn sort_notices(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(0);
            }
            let sorts: Vec<i32> = (1..=list.len())
                .map(|i| i32::try_from(i).unwrap_or(i32::MAX))
                .collect();
            let res = sqlx::query(
                r#"
                UPDATE v2_notice AS t
                SET sort = batch.sort_val, updated_at = NOW()
                FROM UNNEST($1::bigint[], $2::int4[]) AS batch(id, sort_val)
                WHERE t.id = batch.id
                "#,
            )
            .bind(&list)
            .bind(&sorts)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }

    fn list_knowledge(&self) -> BoxFuture<'_, AppResult<Vec<Knowledge>>> {
        Box::pin(async move {
            let rows: Vec<Knowledge> =
                sqlx::query_as("SELECT * FROM v2_knowledge ORDER BY sort ASC NULLS LAST, id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn find_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>> {
        Box::pin(async move {
            let row: Option<Knowledge> = sqlx::query_as("SELECT * FROM v2_knowledge WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            let cats: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT category FROM v2_knowledge ORDER BY category ASC",
            )
            .fetch_all(&self.db)
            .await?;
            Ok(cats)
        })
    }

    fn save_knowledge(&self, req: &KnowledgeSaveRequest) -> BoxFuture<'_, AppResult<bool>> {
        let r = req.clone();
        Box::pin(async move {
            if let Some(id) = r.id {
                let res = sqlx::query(
                    r#"
                    UPDATE v2_knowledge
                    SET language = $1, category = $2, title = $3, body = $4,
                        show = COALESCE($5, show), updated_at = NOW()
                    WHERE id = $6
                    "#,
                )
                .bind(&r.language)
                .bind(&r.category)
                .bind(&r.title)
                .bind(&r.body)
                .bind(r.show)
                .bind(id)
                .execute(&self.db)
                .await?;
                if res.rows_affected() == 0 {
                    return Err(AppError::business(404, 400202, "知识不存在"));
                }
            } else {
                sqlx::query(
                    r#"
                    INSERT INTO v2_knowledge (language, category, title, body, show, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, NOW(), NOW())
                    "#,
                )
                .bind(&r.language)
                .bind(&r.category)
                .bind(&r.title)
                .bind(&r.body)
                .bind(r.show.unwrap_or(false))
                .execute(&self.db)
                .await?;
            }
            Ok(true)
        })
    }

    fn toggle_knowledge_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query(
                "UPDATE v2_knowledge SET show = NOT show, updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn drop_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<bool>> {
        Box::pin(async move {
            let res = sqlx::query("DELETE FROM v2_knowledge WHERE id = $1")
                .bind(id)
                .execute(&self.db)
                .await?;
            Ok(res.rows_affected() > 0)
        })
    }

    fn sort_knowledge(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>> {
        let list = ids.to_vec();
        Box::pin(async move {
            if list.is_empty() {
                return Ok(0);
            }
            let sorts: Vec<i32> = (1..=list.len())
                .map(|i| i32::try_from(i).unwrap_or(i32::MAX))
                .collect();
            let res = sqlx::query(
                r#"
                UPDATE v2_knowledge AS t
                SET sort = batch.sort_val
                FROM UNNEST($1::bigint[], $2::int4[]) AS batch(id, sort_val)
                WHERE t.id = batch.id
                "#,
            )
            .bind(&list)
            .bind(&sorts)
            .execute(&self.db)
            .await?;
            Ok(res.rows_affected())
        })
    }
}

/// Single source of truth for gift card type names lives in
/// `crate::services::gift_card::card_type_name`; this is a thin alias so
/// admin DTOs and this store stay in sync with it.
pub fn gift_card_type_name(card_type: i16) -> &'static str {
    crate::services::gift_card::card_type_name(card_type)
}

pub fn gift_card_status_name(status: i16) -> &'static str {
    match status {
        0 => "未使用",
        1 => "已使用",
        2 => "已过期",
        3 => "已禁用",
        _ => "未知状态",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use sqlx::{Postgres, QueryBuilder};

    use super::*;

    #[test]
    fn user_filters_wrap_or_expression_inside_outer_parentheses_for_cursor_and_list() {
        // 1. Bulk ban cursor base: `WHERE u.id > $1` MUST stay conjuncted with `(cond1 OR cond2)`.
        let filters = vec![
            FilterItem {
                id: "email".into(),
                value: json!("eq:a@example.com"),
                logic: Some("and".into()),
            },
            FilterItem {
                id: "email".into(),
                value: json!("eq:b@example.com"),
                logic: Some("or".into()),
            },
        ];
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT u.id FROM v2_user u WHERE u.id > ");
        qb.push_bind(500_i64);
        push_user_filters(&mut qb, &filters).expect("valid user filters");
        let sql_owned = qb.sql();
        let sql = sql_owned.as_str();
        assert!(
            sql.contains("WHERE u.id > $1 AND (("),
            "expected outer AND ((...)) around OR filters, got: {sql}"
        );
        assert!(
            sql.contains(") OR (") && sql.ends_with("))"),
            "expected inner OR enclosed inside outer parentheses, got: {sql}"
        );

        // 2. Leading OR on `WHERE 1=1` MUST NOT degrade to `WHERE 1=1 OR (...)`.
        let leading_or = vec![FilterItem {
            id: "banned".into(),
            value: json!("eq:1"),
            logic: Some("or".into()),
        }];
        let mut qb2: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT u.id FROM v2_user u WHERE 1=1");
        push_user_filters(&mut qb2, &leading_or).expect("leading OR filter");
        let sql2_owned = qb2.sql();
        let sql2 = sql2_owned.as_str();
        assert!(
            sql2.contains("WHERE 1=1 AND ((") && !sql2.contains("WHERE 1=1 OR"),
            "leading OR must still be AND-grouped, got: {sql2}"
        );
    }

    #[test]
    fn user_filters_reject_unknown_fields_and_use_typed_uuid_timestamp_and_numeric_total_used() {
        let unknown = vec![FilterItem {
            id: "nonexistent_col".into(),
            value: json!("eq:1"),
            logic: None,
        }];
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new("SELECT 1 FROM v2_user u WHERE 1=1");
        assert!(
            push_user_filters(&mut qb, &unknown).is_err(),
            "unknown filter field must error instead of being silently skipped"
        );

        let typed_filters = vec![
            FilterItem {
                id: "uuid".into(),
                value: json!(["550e8400-e29b-41d4-a716-446655440000"]),
                logic: None,
            },
            FilterItem {
                id: "created_at".into(),
                value: json!([1_700_000_000_i64, "2026-01-01T00:00:00Z"]),
                logic: None,
            },
            FilterItem {
                id: "total_used".into(),
                value: json!("gte:1000"),
                logic: None,
            },
        ];
        let mut qb_typed: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT u.id FROM v2_user u WHERE 1=1");
        push_user_filters(&mut qb_typed, &typed_filters).expect("typed filters");
        let sql_owned = qb_typed.sql();
        let sql = sql_owned.as_str();
        assert!(sql.contains("u.uuid IN ($1)"), "uuid array SQL: {sql}");
        assert!(
            sql.contains("u.created_at IN ($2, $3)"),
            "timestamp array SQL: {sql}"
        );
        assert!(
            sql.contains("(u.u::numeric + u.d::numeric) >= $4"),
            "total_used must use numeric arithmetic to avoid BIGINT overflow: {sql}"
        );

        // Invalid UUID array yields false predicate `1=0` instead of binding text against uuid column
        let bad_uuid = vec![FilterItem {
            id: "uuid".into(),
            value: json!(["not-a-uuid"]),
            logic: None,
        }];
        let mut qb_bad: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT u.id FROM v2_user u WHERE 1=1");
        push_user_filters(&mut qb_bad, &bad_uuid).expect("invalid uuid array yields 1=0");
        assert!(
            qb_bad.sql().as_str().contains("1=0"),
            "got: {}",
            qb_bad.sql().as_str()
        );
    }

    #[test]
    fn m24_plain_filters_take_exact_paths() {
        // Plain numeric / complete-email filters must not become
        // CAST(...) ILIKE full scans.
        let filters = vec![
            FilterItem {
                id: "id".into(),
                value: json!("123"),
                logic: None,
            },
            FilterItem {
                id: "email".into(),
                value: json!("Alice@Example.com"),
                logic: None,
            },
            FilterItem {
                id: "email".into(),
                value: json!("alice@"),
                logic: None,
            },
        ];
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT u.id FROM v2_user u WHERE 1=1");
        push_user_filters(&mut qb, &filters).expect("filters");
        let sql_owned = qb.sql();
        let sql = sql_owned.as_str();
        assert!(sql.contains("u.id = $1"), "numeric exact: {sql}");
        assert!(sql.contains("LOWER(u.email) = $2"), "email exact: {sql}");
        assert!(
            sql.contains("u.email ILIKE $3"),
            "partial email substring: {sql}"
        );
        assert!(!sql.contains("CAST(u.id"), "no cast scan: {sql}");
        assert!(is_complete_email("a@b.co"));
        assert!(!is_complete_email("a@b"));
        assert!(!is_complete_email("@b.co"));
        assert_eq!(cap_search_pattern(&"x".repeat(200)).len(), 128);
    }
}
