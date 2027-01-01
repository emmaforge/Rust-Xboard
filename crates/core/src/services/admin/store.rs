use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use crate::error::AppResult;
use crate::models::{
    Coupon, GiftCardCode, GiftCardTemplate, Knowledge, MailTemplate, Notice, Order, Payment, Plan,
    Plugin, Server, ServerMachine, ServerRoute, Ticket, TicketMessage, User,
};
use crate::services::admin::dto::{
    AdminCouponQuery, AdminOrderQuery, AdminTicketQuery, AdminUserBulkScopeRequest, AdminUserQuery,
    AuditLogItemDto, AuditLogQuery, BulkScope, FailedJobsPageDto, FailedJobsQuery,
    GiftCardCodeQuery, GiftCardStatisticsDto, GiftCardTemplateCreateRequest, GiftCardTemplateQuery,
    GiftCardTemplateUpdateRequest, GiftCardUpdateCodeRequest, GiftCardUsageQuery, JobRunLogItemDto,
    JobRunLogQuery, KnowledgeSaveRequest, MachineHistoryQuery, MachineLoadHistoryItemDto,
    MailLogItemDto, MailLogQuery, NewAuditLog, NormalizedPlanSave, NormalizedServerSave,
    NormalizedUserUpdate, NoticeSaveRequest, OrderClawbackRequest, OrderClawbackResultDto,
    PaymentReconciliationDto, QueueStatsDto, QueueWorkloadItemDto, ServerGroupDto,
    ServerGroupSaveRequest, ServerMachineDto, ServerMachineNodeDto, ServerMachineSaveRequest,
    ServerRouteSaveRequest, SortClause, SortItem, SubscribeAbuseItemDto, SubscribeAbuseQuery,
    SubscribeGuardDashboardDto, SubscribeLogItemDto, SubscribeLogQuery, SubscribeRiskBurnItemDto,
    SubscribeRiskBurnQuery, SubscribeRiskDashboardDto, SubscribeRiskEventItemDto,
    SubscribeRiskEventQuery, SubscribeUserIpDetailDto, SubscribeUserStatDto,
    SubscribeUserStatsQuery, SystemStatusDto, UserLoginLogItemDto, UserLoginLogQuery,
};
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// UUID and node group replaced by a committed subscription credential reset.
pub type ReplacedUserCredentials = (Uuid, Option<i64>);

/// Enabled servers in list order, each paired with all its permission groups.
pub type EnabledServerGroups = Vec<(i64, Vec<i64>)>;

/// Per-node runtime state reported by the node (`v2_server_runtime_state`):
/// last check/push timestamps, online user count, load status and metrics.
/// Mirrors the original panel's `Server` appends (`last_check_at`,
/// `last_push_at`, `online`, `load_status`, `metrics`, `online_conn`).
#[derive(Debug, Clone, Default)]
pub struct ServerRuntimeState {
    pub server_id: i64,
    pub last_check_at: Option<i64>,
    pub last_push_at: Option<i64>,
    pub online_user_count: Option<i32>,
    pub load_status: Option<Value>,
    pub last_load_at: Option<i64>,
    pub metrics: Option<Value>,
}

/// Arguments for `AdminStore::upsert_plugin` (WS4 Phase 0): one struct
/// instead of nine positional parameters. `description`/`author`/
/// `is_protected`/`source` come from the plugin manifest; on conflict the
/// row's metadata + version are refreshed but `config` and `is_enabled`
/// are never overwritten (an upgrade must not wipe config or re-enable a
/// deliberately disabled plugin).
#[derive(Debug, Clone)]
pub struct PluginUpsert<'a> {
    pub code: &'a str,
    pub name: &'a str,
    pub plugin_type: &'a str,
    pub version: &'a str,
    pub description: &'a str,
    pub author: &'a str,
    pub is_protected: bool,
    pub source: &'a str,
    pub config: Value,
}

/// Live observability bridge supplied by `xboard-jobs` for `/system/*` endpoints.
pub trait SystemMetricsProvider: Send + Sync {
    fn system_status(&self) -> BoxFuture<'_, SystemStatusDto>;
    fn queue_stats(&self) -> BoxFuture<'_, QueueStatsDto>;
    fn queue_workload(&self) -> BoxFuture<'_, Vec<QueueWorkloadItemDto>>;
    fn queue_masters(&self) -> BoxFuture<'_, Value>;
    fn failed_jobs(&self, query: &FailedJobsQuery) -> BoxFuture<'_, FailedJobsPageDto>;
}

/// Default fallback metrics provider used when background scheduler is not attached.
#[derive(Default)]
pub struct NoopSystemMetricsProvider;

impl SystemMetricsProvider for NoopSystemMetricsProvider {
    fn system_status(&self) -> BoxFuture<'_, SystemStatusDto> {
        Box::pin(async {
            SystemStatusDto {
                schedule: false,
                horizon: false,
                schedule_last_runtime: None,
            }
        })
    }

    fn queue_stats(&self) -> BoxFuture<'_, QueueStatsDto> {
        Box::pin(async {
            QueueStatsDto {
                failed_jobs: 0,
                jobs_per_minute: 0.0,
                paused_masters: 0,
                periods: serde_json::json!({ "failedJobs": 10080, "recentJobs": 60 }),
                processes: 0,
                queue_with_max_runtime: None,
                queue_with_max_throughput: None,
                recent_jobs: 0,
                status: false,
                wait: serde_json::json!({}),
            }
        })
    }

    fn queue_workload(&self) -> BoxFuture<'_, Vec<QueueWorkloadItemDto>> {
        Box::pin(async { Vec::new() })
    }

    fn queue_masters(&self) -> BoxFuture<'_, Value> {
        Box::pin(async { serde_json::json!([]) })
    }

    fn failed_jobs(&self, query: &FailedJobsQuery) -> BoxFuture<'_, FailedJobsPageDto> {
        let current = query.current.unwrap_or(1).max(1);
        let page_size = query.page_size.unwrap_or(20).max(10);
        Box::pin(async move {
            FailedJobsPageDto {
                data: Vec::new(),
                total: 0,
                current,
                page_size,
            }
        })
    }
}

/// Record returned when listing plans with group name and user counts.
#[derive(Debug, Clone)]
pub struct PlanWithStats {
    pub plan: Plan,
    pub group_name: Option<String>,
    pub users_count: i64,
    pub active_users_count: i64,
}

/// Record returned when listing orders with plan name.
#[derive(Debug, Clone)]
pub struct OrderWithPlan {
    pub order: Order,
    pub plan_name: Option<String>,
    pub user_email: Option<String>,
}

/// Record returned for order detail.
#[derive(Debug, Clone)]
pub struct OrderDetailRecord {
    pub order: Order,
    pub plan: Option<Plan>,
    pub user: Option<User>,
    pub invite_user: Option<User>,
    pub surplus_orders: Vec<Order>,
}

/// Record returned when listing users with relations.
#[derive(Debug, Clone)]
pub struct UserWithRelations {
    pub user: User,
    pub plan_name: Option<String>,
    pub group_name: Option<String>,
    pub invite_user_email: Option<String>,
}

/// Input spec for creating a generated user.
#[derive(Debug, Clone)]
pub struct GeneratedUserSpec {
    pub email: String,
    pub password_hash: String,
    pub plain_password: String,
    pub uuid: Uuid,
    pub token: String,
    pub plan_id: Option<i64>,
    pub group_id: Option<i64>,
    pub transfer_enable: i64,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub expired_at: Option<DateTime<Utc>>,
    pub remind_expire: bool,
    pub remind_traffic: bool,
}

/// Input spec for inserting coupons.
#[derive(Debug, Clone)]
pub struct NewCouponSpec {
    pub code: String,
    pub name: String,
    pub coupon_type: i16,
    pub value: i64,
    pub show: bool,
    pub limit_use: Option<i32>,
    pub limit_use_with_user: Option<i32>,
    pub limit_plan_ids: Option<Vec<i64>>,
    pub limit_period: Option<Vec<String>>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
}

/// Gift card template with code/usage counts.
#[derive(Debug, Clone)]
pub struct GiftCardTemplateWithStats {
    pub template: GiftCardTemplate,
    pub codes_count: i64,
    pub used_count: i64,
}

/// Gift card code with template name and optional user email.
#[derive(Debug, Clone)]
pub struct GiftCardCodeWithMeta {
    pub code: GiftCardCode,
    pub template_name: String,
    pub user_email: Option<String>,
}

/// Gift card usage with template, code, user, inviter metadata.
#[derive(Debug, Clone)]
pub struct GiftCardUsageWithMeta {
    pub id: i64,
    pub code: String,
    pub template_name: String,
    pub user_email: String,
    pub invite_user_email: Option<String>,
    pub rewards_given: Value,
    pub invite_rewards: Option<Value>,
    pub multiplier_bps: i32,
    pub created_at: DateTime<Utc>,
}

/// Input spec for creating a gift card code row.
#[derive(Debug, Clone)]
pub struct NewGiftCardCodeSpec {
    pub template_id: i64,
    pub code: String,
    pub batch_id: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub max_usage: i32,
}

/// Ticket with user relations.
#[derive(Debug, Clone)]
pub struct TicketWithUser {
    pub ticket: Ticket,
    pub user: Option<UserWithRelations>,
}

/// Ticket detail with messages & user.
#[derive(Debug, Clone)]
pub struct TicketDetailRecord {
    pub ticket: Ticket,
    pub user: Option<UserWithRelations>,
    pub messages: Vec<TicketMessage>,
}

/// Payment save normalized payload.
#[derive(Debug, Clone)]
pub struct NormalizedPaymentSave {
    pub id: Option<i64>,
    pub uuid: String,
    pub payment: String,
    pub name: String,
    pub icon: Option<String>,
    pub config: Value,
    pub notify_domain: Option<String>,
    pub handling_fee_fixed: Option<i64>,
    pub handling_fee_percent_bps: Option<i32>,
    /// Round-26 A26-P2-1 (`round26_carry_equal_in_tx`):
    /// out-of-range stored fee / non-object stored config
    /// carried verbatim. The write transaction re-verifies
    /// equality against the CURRENT row under its lock; a
    /// stale form is loud-rejected instead of resurrecting
    /// a value another admin already corrected.
    pub carry_fee_fixed: Option<i64>,
    pub carry_fee_percent_bps: Option<i32>,
    pub carry_config: Option<Value>,
    /// Round-27 A27-P2-1 (`round27_payment_config_merge_in_tx`):
    /// the RAW submitted object config for an existing row.
    /// Unknown-key preservation + masked-secret restore are
    /// recomputed inside the write transaction from the
    /// CURRENT row, so a stale form cannot resurrect a
    /// rotated secret or a corrected unknown key. `None`
    /// (new row / non-object carry / direct constructions)
    /// keeps `config` as the final value.
    pub submitted_config: Option<Value>,
}

/// Core persistence abstraction for all V2 Admin endpoints.
pub trait AdminStore: Send + Sync {
    // --- Subscribe & Mail Templates ---
    fn load_subscribe_templates(&self) -> BoxFuture<'_, AppResult<HashMap<String, String>>>;
    fn upsert_subscribe_template(&self, name: &str, content: &str) -> BoxFuture<'_, AppResult<()>>;

    fn list_mail_templates(&self) -> BoxFuture<'_, AppResult<Vec<MailTemplate>>>;
    fn get_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<Option<MailTemplate>>>;
    fn upsert_mail_template(
        &self,
        name: &str,
        subject: &str,
        content: &str,
    ) -> BoxFuture<'_, AppResult<()>>;
    fn delete_mail_template(&self, name: &str) -> BoxFuture<'_, AppResult<()>>;

    // --- Plugins & Audit Logs ---
    fn list_plugins(&self) -> BoxFuture<'_, AppResult<Vec<Plugin>>>;
    fn find_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Plugin>>>;
    fn upsert_plugin(&self, plugin: PluginUpsert<'_>) -> BoxFuture<'_, AppResult<()>>;
    fn set_plugin_enabled(&self, code: &str, enabled: bool) -> BoxFuture<'_, AppResult<bool>>;
    fn update_plugin_config(&self, code: &str, config: Value) -> BoxFuture<'_, AppResult<bool>>;
    /// Round-27 A27-P2-1 (`round27_payment_config_merge_in_tx`):
    /// merge + masked-restore against the CURRENT stored
    /// config inside the write transaction (PG override).
    /// Default (test stores): read-merge-write.
    fn update_plugin_config_merged_round27(
        &self,
        code: &str,
        submitted: Value,
        payment_method: Option<String>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let code = code.to_string();
        Box::pin(async move {
            let stored = self
                .find_plugin(&code)
                .await?
                .and_then(|r| r.config.map(|j| j.0));
            let merged = crate::plugins::info::merge_plugin_config(stored.as_ref(), &submitted);
            let config = match payment_method.as_deref() {
                Some(method) => crate::plugins::forms::restore_masked_payment_config(
                    method,
                    merged,
                    stored.as_ref(),
                ),
                None => merged,
            };
            self.update_plugin_config(&code, config).await
        })
    }
    fn delete_plugin(&self, code: &str) -> BoxFuture<'_, AppResult<bool>>;

    fn insert_audit_log(&self, log: &NewAuditLog) -> BoxFuture<'_, AppResult<()>>;
    fn query_audit_logs(
        &self,
        query: &AuditLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<AuditLogItemDto>, i64)>>;

    /// Paginated user login attempts (`v2_user_login_log`), newest first.
    fn query_user_login_logs(
        &self,
        query: &UserLoginLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserLoginLogItemDto>, i64)>>;

    /// Paginated background-job executions (`v2_job_run_log`), newest first.
    fn query_job_run_logs(
        &self,
        query: &JobRunLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<JobRunLogItemDto>, i64)>>;

    /// Paginated email deliveries (`v2_mail_log`), newest first.
    fn query_mail_logs(
        &self,
        query: &MailLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<MailLogItemDto>, i64)>>;

    /// Manual log cleanup (admin "清理日志" button): how many rows of each
    /// log table fall inside the chosen range (`before = None` = every row).
    /// Counters are the preview shown in the confirm dialog.
    fn count_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn count_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn count_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn count_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;

    /// Manual log cleanup: delete the rows counted above, in chunks (same
    /// `ctid … LIMIT 5000` pattern as the daily `reset:log` pruning, so a
    /// big table never trips `statement_timeout`). Returns the deleted count.
    /// Only the log tables are touched — never user, order or traffic data.
    fn delete_login_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn delete_audit_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn delete_job_run_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn delete_mail_logs_before(
        &self,
        before: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, AppResult<u64>>;

    // --- SubscriptionGuard (`v2_subscribe_log` / `v2_subscribe_abuse`) ---
    /// Dashboard counters (today pulls/users, 24h suspicious users, totals).
    fn get_subscribe_guard_dashboard(&self)
    -> BoxFuture<'_, AppResult<SubscribeGuardDashboardDto>>;
    /// Paginated subscription fetch log, newest first.
    fn query_subscribe_logs(
        &self,
        query: &SubscribeLogQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeLogItemDto>, i64)>>;
    /// Paginated abuse records, newest first.
    fn query_subscribe_abuse(
        &self,
        query: &SubscribeAbuseQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeAbuseItemDto>, i64)>>;
    /// Per-user distinct-IP ranking in a window (default 24h, min 2 IPs).
    fn get_subscribe_user_stats(
        &self,
        query: &SubscribeUserStatsQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeUserStatDto>, i64)>>;
    /// Per-IP breakdown for one user in a window.
    fn get_subscribe_user_ip_detail(
        &self,
        user_id: i64,
        hours: i64,
    ) -> BoxFuture<'_, AppResult<SubscribeUserIpDetailDto>>;
    /// Deletes the abuse record(s) for a user (unban cleanup; also clears
    /// the 1-hour no-repeat-punishment marker).
    fn delete_subscribe_abuse(&self, user_id: i64) -> BoxFuture<'_, AppResult<u64>>;
    /// Deletes log rows older than `days`; returns the deleted row count.
    fn clean_subscribe_logs(&self, days: i64) -> BoxFuture<'_, AppResult<u64>>;

    // --- Subscription Risk Control (`v2_subscription_risk_events`,
    // `v2_subscription_risk_burns`, `v2_subscription_risk_blocks`) ---
    /// Dashboard counters (today allowed/blocked, pending burns, total).
    fn get_subscribe_risk_dashboard(&self) -> BoxFuture<'_, AppResult<SubscribeRiskDashboardDto>>;
    /// Paginated risk events, newest first.
    fn query_subscribe_risk_events(
        &self,
        query: &SubscribeRiskEventQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskEventItemDto>, i64)>>;
    /// Paginated burn countdowns, newest expiry first.
    fn query_subscribe_risk_burns(
        &self,
        query: &SubscribeRiskBurnQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<SubscribeRiskBurnItemDto>, i64)>>;
    /// Cancels a pending burn countdown without changing the token;
    /// `false` when nothing is pending for the user.
    fn cancel_subscribe_risk_burn(&self, user_id: i64) -> BoxFuture<'_, AppResult<bool>>;
    /// Deletes risk-event rows whose `created_at` falls inside
    /// `[start_at, end_at]` (unix seconds); returns the deleted count.
    fn clean_subscribe_risk_events(
        &self,
        start_at: i64,
        end_at: i64,
    ) -> BoxFuture<'_, AppResult<u64>>;

    // --- Server Groups & Routes ---
    fn list_server_groups(&self) -> BoxFuture<'_, AppResult<Vec<ServerGroupDto>>>;
    fn save_server_group(&self, req: &ServerGroupSaveRequest) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_server_group(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;

    fn list_server_routes(&self) -> BoxFuture<'_, AppResult<Vec<ServerRoute>>>;
    fn save_server_route(&self, req: &ServerRouteSaveRequest) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_server_route(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;

    // --- Servers ---
    fn list_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>>;
    fn enabled_server_groups(&self) -> BoxFuture<'_, AppResult<EnabledServerGroups>> {
        Box::pin(async move {
            Ok(self
                .list_servers()
                .await?
                .iter()
                .filter(|s| s.enabled.unwrap_or(true))
                .map(|s| (s.id, crate::services::server::extract_server_group_ids(s)))
                .collect())
        })
    }

    /// Same order and membership as filtering list_servers by a set of IDs.
    fn servers_by_ids(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let ids: std::collections::HashSet<_> = ids.iter().copied().collect();
        Box::pin(async move {
            let mut servers = self.list_servers().await?;
            servers.retain(|s| ids.contains(&s.id));
            Ok(servers)
        })
    }
    /// Servers ordered by the given sort clauses (node list column sorting).
    /// Unknown clause ids are ignored; with no valid clause the manual
    /// `sort` order (`sort ASC NULLS LAST, id ASC`) is used, so drag-sort
    /// order is preserved when no column sort is active.
    fn list_servers_sorted(&self, sorts: &[SortClause]) -> BoxFuture<'_, AppResult<Vec<Server>>>;
    /// Runtime state reported by nodes (`v2_server_runtime_state`), one row
    /// per node that has ever reported. Used by the node list for online
    /// users, load status and availability (original `available_status`).
    fn list_server_runtime_states(&self) -> BoxFuture<'_, AppResult<Vec<ServerRuntimeState>>>;
    fn save_server(&self, spec: &NormalizedServerSave) -> BoxFuture<'_, AppResult<bool>>;
    fn quick_update_server(
        &self,
        id: i64,
        show: Option<bool>,
        machine_id: Option<Option<i64>>,
        enabled: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn copy_server(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    /// Batch/sort operations return the number of rows actually affected,
    /// so the admin UI can report a real count (`已删除 N 个节点`, `0 个匹配`)
    /// instead of a blanket success — a batch can legitimately mix existing
    /// and already-deleted ids, so 0 is a valid count, not an error.
    fn sort_servers(&self, items: &[SortItem]) -> BoxFuture<'_, AppResult<u64>>;
    fn batch_delete_servers(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;
    fn batch_update_servers(
        &self,
        ids: &[i64],
        show: Option<bool>,
        enabled: Option<bool>,
        machine_id: Option<Option<i64>>,
    ) -> BoxFuture<'_, AppResult<u64>>;
    fn reset_server_traffic(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;

    // --- Machines ---
    fn list_machines(&self) -> BoxFuture<'_, AppResult<Vec<ServerMachineDto>>>;
    fn find_machine(&self, id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>>;
    fn save_machine(
        &self,
        req: &ServerMachineSaveRequest,
        new_token: Option<&str>,
    ) -> BoxFuture<'_, AppResult<ServerMachine>>;
    fn update_machine_token(&self, id: i64, token: &str) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_machine(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn list_machine_nodes(
        &self,
        machine_id: i64,
    ) -> BoxFuture<'_, AppResult<Vec<ServerMachineNodeDto>>>;
    fn list_machine_history(
        &self,
        query: &MachineHistoryQuery,
    ) -> BoxFuture<'_, AppResult<Vec<MachineLoadHistoryItemDto>>>;

    // --- Plans ---
    fn list_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithStats>>>;
    fn find_plan(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Plan>>>;
    fn save_plan(&self, spec: &NormalizedPlanSave) -> BoxFuture<'_, AppResult<bool>>;
    fn quick_update_plan(
        &self,
        id: i64,
        show: Option<bool>,
        renew: Option<bool>,
        sell: Option<bool>,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_plan(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn sort_plans(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;

    // --- Orders ---
    fn query_orders(
        &self,
        query: &AdminOrderQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<OrderWithPlan>, i64)>>;
    fn find_order_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<OrderDetailRecord>>>;

    /// Audit #13: list `v2_payment_reconciliation` rows (newest first),
    /// optionally filtered by status. Default impl returns an empty page so
    /// in-memory/test stores keep compiling; the Postgres store overrides it.
    fn list_payment_reconciliations(
        &self,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<PaymentReconciliationDto>, i64)>> {
        let _ = (status, limit, offset);
        Box::pin(async { Ok((Vec::new(), 0)) })
    }

    /// Audit #13: move one reconciliation row out of `pending_refund`
    /// (`refunded` | `confirmed`). Returns `false` when the row does not
    /// exist or is already handled. Default impl declines so in-memory/test
    /// stores keep compiling; the Postgres store overrides it.
    fn update_payment_reconciliation_status(
        &self,
        id: i64,
        status: &str,
    ) -> BoxFuture<'_, AppResult<bool>> {
        let _ = (id, status);
        Box::pin(async { Ok(false) })
    }

    /// M03: registration update with operator metadata (who/when,
    /// gateway refund number/amount). Default delegates to the plain
    /// status update for test stores.
    fn update_payment_reconciliation_registration(
        &self,
        id: i64,
        status: &str,
        _admin_id: Option<i64>,
        _gateway_refund_no: Option<String>,
        _refund_amount: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>> {
        self.update_payment_reconciliation_status(id, status)
    }

    /// M03: one-click clawback of entitlements + commission for an
    /// order whose money was returned at the gateway. Idempotent per
    /// order. Default declines (test stores).
    fn clawback_order(
        &self,
        _req: OrderClawbackRequest,
        _admin_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<OrderClawbackResultDto>> {
        Box::pin(async {
            Err(crate::error::AppError::business(
                501,
                501,
                "clawback is not supported by this store",
            ))
        })
    }
    fn update_order_commission_status(
        &self,
        trade_no: &str,
        commission_status: i16,
    ) -> BoxFuture<'_, AppResult<bool>>;

    // --- Users ---
    fn query_users(
        &self,
        query: &AdminUserQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<UserWithRelations>, i64)>>;
    fn list_users_by_scope(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<UserWithRelations>>>;
    /// Keyset cursor-paginated slice of users matching `scope` (`u.id > after_id ORDER BY u.id ASC LIMIT limit`).
    fn list_users_by_scope_page(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
        after_id: i64,
        limit: i64,
    ) -> BoxFuture<'_, AppResult<Vec<UserWithRelations>>> {
        let r = req.clone();
        Box::pin(async move {
            let mut all = self.list_users_by_scope(scope, &r).await?;
            all.sort_by_key(|u| u.user.id);
            Ok(all
                .into_iter()
                .filter(|u| u.user.id > after_id)
                .take(usize::try_from(limit.max(0)).unwrap_or(0))
                .collect())
        })
    }
    fn find_user_by_id(&self, id: i64) -> BoxFuture<'_, AppResult<Option<UserWithRelations>>>;
    fn find_user_by_email(&self, email: &str) -> BoxFuture<'_, AppResult<Option<User>>>;
    /// Batch-checks which normalized emails already exist in `v2_user` (avoids N+1 checks in `generate_users`).
    fn find_existing_emails(
        &self,
        emails: &[String],
    ) -> BoxFuture<'_, AppResult<std::collections::HashSet<String>>> {
        let list = emails.to_vec();
        Box::pin(async move {
            let mut found = std::collections::HashSet::new();
            for email in list {
                if self.find_user_by_email(&email).await?.is_some() {
                    found.insert(email);
                }
            }
            Ok(found)
        })
    }
    fn update_user(
        &self,
        spec: &NormalizedUserUpdate,
        revoke_sessions: bool,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn create_generated_users(
        &self,
        specs: &[GeneratedUserSpec],
    ) -> BoxFuture<'_, AppResult<Vec<User>>>;
    fn ban_users_by_scope(
        &self,
        scope: BulkScope,
        req: &AdminUserBulkScopeRequest,
    ) -> BoxFuture<'_, AppResult<Vec<i64>>>;
    /// Fast cutoff: of `ids`, users who must be removed from nodes
    /// now (banned / no quota / quota exhausted / expired) and have
    /// a permission group. Default empty (legacy behavior);
    /// production overrides it.
    fn find_cutoff_users_by_ids(
        &self,
        _ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<crate::services::server::CutoffUser>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Rotates both credentials and returns the replaced UUID and its group.
    /// Returns `None` when the user does not exist.
    fn reset_user_secret(
        &self,
        id: i64,
        new_token: &str,
        new_uuid: Uuid,
    ) -> BoxFuture<'_, AppResult<Option<ReplacedUserCredentials>>>;
    fn set_user_invite(
        &self,
        id: i64,
        invite_user_id: Option<i64>,
    ) -> BoxFuture<'_, AppResult<bool>>;
    fn destroy_user(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;

    // --- Coupons ---
    fn query_coupons(
        &self,
        query: &AdminCouponQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<Coupon>, i64)>>;
    fn save_coupon(&self, id: Option<i64>, spec: &NewCouponSpec) -> BoxFuture<'_, AppResult<bool>>;
    fn insert_coupons_batch(&self, specs: &[NewCouponSpec]) -> BoxFuture<'_, AppResult<()>>;
    fn find_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Coupon>>>;
    fn toggle_coupon_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn update_coupon_show(&self, id: i64, show: bool) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_coupon(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;

    // --- Gift Cards ---
    /// True only when both create and update check all referenced plans
    /// inside their write transaction. Other stores keep service validation.
    fn checks_gift_plans_on_write(&self) -> bool {
        false
    }
    fn query_gift_templates(
        &self,
        query: &GiftCardTemplateQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardTemplateWithStats>, i64)>>;
    fn find_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardTemplate>>>;
    fn create_gift_template(
        &self,
        req: &GiftCardTemplateCreateRequest,
        admin_id: i64,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>>;
    fn update_gift_template(
        &self,
        req: &GiftCardTemplateUpdateRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>>;
    /// Round-27 A27-P2-3 (`round27_gift_carry_equal`): carry
    /// containers (submitted exactly equal to the stored
    /// value, possibly dirty/non-object) are re-verified
    /// against the CURRENT row inside the write transaction.
    /// Default (test stores) delegates to the plain update.
    fn update_gift_template_carry_round27(
        &self,
        req: &GiftCardTemplateUpdateRequest,
        _carry: &[String],
    ) -> BoxFuture<'_, AppResult<GiftCardTemplate>> {
        self.update_gift_template(req)
    }
    fn delete_gift_template(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn insert_gift_codes_batch(
        &self,
        codes: &[NewGiftCardCodeSpec],
    ) -> BoxFuture<'_, AppResult<Vec<GiftCardCode>>>;
    fn query_gift_codes(
        &self,
        query: &GiftCardCodeQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardCodeWithMeta>, i64)>>;
    fn list_gift_codes_by_batch(&self, batch_id: &str) -> BoxFuture<'_, AppResult<Vec<String>>>;
    fn find_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<Option<GiftCardCode>>>;
    fn update_gift_code(
        &self,
        req: &GiftCardUpdateCodeRequest,
    ) -> BoxFuture<'_, AppResult<GiftCardCode>>;
    fn delete_gift_code(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn query_gift_usages(
        &self,
        query: &GiftCardUsageQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageWithMeta>, i64)>>;
    fn gift_card_statistics(
        &self,
        start_date: &str,
        end_date: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardStatisticsDto>>;

    // --- Tickets ---
    fn query_tickets(
        &self,
        query: &AdminTicketQuery,
    ) -> BoxFuture<'_, AppResult<(Vec<TicketWithUser>, i64)>>;
    fn find_ticket_detail(&self, id: i64) -> BoxFuture<'_, AppResult<Option<TicketDetailRecord>>>;

    // --- Payments ---
    fn list_payments(&self) -> BoxFuture<'_, AppResult<Vec<Payment>>>;
    fn find_payment(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Payment>>>;
    fn save_payment(&self, spec: &NormalizedPaymentSave) -> BoxFuture<'_, AppResult<bool>>;
    fn toggle_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_payment(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn sort_payments(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;

    // --- Notices & Knowledge ---
    fn list_notices(&self) -> BoxFuture<'_, AppResult<Vec<Notice>>>;
    fn save_notice(&self, req: &NoticeSaveRequest) -> BoxFuture<'_, AppResult<bool>>;
    fn toggle_notice_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_notice(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn sort_notices(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;

    fn list_knowledge(&self) -> BoxFuture<'_, AppResult<Vec<Knowledge>>>;
    fn find_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<Option<Knowledge>>>;
    fn list_knowledge_categories(&self) -> BoxFuture<'_, AppResult<Vec<String>>>;
    fn save_knowledge(&self, req: &KnowledgeSaveRequest) -> BoxFuture<'_, AppResult<bool>>;
    fn toggle_knowledge_show(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn drop_knowledge(&self, id: i64) -> BoxFuture<'_, AppResult<bool>>;
    fn sort_knowledge(&self, ids: &[i64]) -> BoxFuture<'_, AppResult<u64>>;
}
