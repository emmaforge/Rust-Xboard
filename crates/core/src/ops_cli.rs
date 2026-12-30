use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::BufReader;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

use crate::crypto::password::{hash_password_argon2, validate_new_password};
use crate::db::{create_migration_pg_pool, run_migrations};
use crate::error::{AppError, AppResult};
use crate::models::{Server, User, normalize_email};
use crate::redis_pool::RuntimeRedisCache;
use crate::services::admin::{sanitize_audit_payload, sanitize_audit_uri};
use crate::services::gift_card::{
    normalize_gift_card_integer_floats, validate_gift_card_conditions, validate_gift_card_limits,
    validate_gift_card_rewards, validate_gift_card_special_config,
};
use crate::services::guest::plan_transfer_to_bytes;
use crate::services::telegram::TelegramService;
use crate::services::telegram_suite::service::CST;
use crate::services::telegram_suite::store::is_loopback_host;
use crate::services::traffic_reset::days_in_month;
use crate::services::{cache_keys, random_hex_32, validate_and_normalize_email};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// DTOs & Operation Summaries
// =============================================================================

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub email: Option<String>,
    pub password: Option<String>,
    pub secure_path: Option<String>,
    pub server_token: Option<String>,
    /// F-H7: re-running install preserves the existing admin
    /// password / secure_path / server_token by default. Only with
    /// this flag are provided (or generated) values applied over
    /// existing ones.
    pub rotate_credentials: bool,
    /// F-H7: promoting an existing non-admin account to admin
    /// requires this explicit opt-in.
    pub promote_existing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallSummary {
    pub admin_user_id: i64,
    pub admin_email: String,
    /// The password that took effect; `None` when an existing
    /// password was preserved (F-H7).
    pub admin_password: Option<String>,
    pub secure_path: String,
    pub server_token: String,
    pub created_new_admin: bool,
    pub password_preserved: bool,
    pub secure_path_preserved: bool,
    pub server_token_preserved: bool,
    pub promoted_existing: bool,
}

/// One atomic install transaction (F-H7): admin upsert + secure_path /
/// server_token settings + session revocation on password change all
/// commit or all roll back. The store re-checks existing state inside
/// the transaction, so the preserve/promote rules hold under races.
#[derive(Debug, Clone)]
pub struct InstallAdminRequest {
    pub email: String,
    pub password_hash: String,
    pub uuid: Uuid,
    pub token: String,
    pub secure_path: String,
    pub server_token: String,
    pub rotate_credentials: bool,
    pub promote_existing: bool,
}

#[derive(Debug, Clone)]
pub struct InstallAdminOutcome {
    pub user_id: i64,
    pub created_new_admin: bool,
    pub password_changed: bool,
    pub promoted_existing: bool,
    pub secure_path: String,
    pub server_token: String,
    pub secure_path_preserved: bool,
    pub server_token_preserved: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetPasswordSummary {
    pub user_id: i64,
    pub email: String,
    pub new_password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetUsersSummary {
    pub affected_count: usize,
    pub emails: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClearUsersSummary {
    pub deleted_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineServerAlert {
    pub server_id: i64,
    pub server_type: String,
    pub name: String,
    pub host: String,
    pub last_check_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckServerSummary {
    pub checked_count: usize,
    pub offline_alerted: Vec<OfflineServerAlert>,
}

/// Legacy V2Board / Xboard migration bundle (JSON object or merged JSONL records).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyMigrationBundle {
    #[serde(default)]
    pub settings: HashMap<String, Value>,
    /// Optional per-setting metadata (`group` / `type` columns of `v2_settings`).
    /// Nothing in the Rust panel reads these columns today (all settings lookups
    /// select name/value only, and the original PHP `Setting` model/service never
    /// reference them either); they are preserved for admin-UI grouping parity
    /// and future use. Applied only for settings actually (re)written by this
    /// import, so `--overwrite-settings` semantics stay consistent.
    #[serde(default)]
    pub settings_meta: HashMap<String, LegacySettingMeta>,
    #[serde(default)]
    pub server_groups: Vec<LegacyServerGroupRecord>,
    #[serde(default)]
    pub server_routes: Vec<LegacyServerRouteRecord>,
    #[serde(default)]
    pub server_machines: Vec<LegacyServerMachineRecord>,
    #[serde(default)]
    pub plans: Vec<LegacyPlanRecord>,
    #[serde(default)]
    pub servers: Vec<LegacyServerRecord>,
    #[serde(default)]
    pub users: Vec<LegacyUserRecord>,
    // --- WS2 step 3 kinds (import order in `import_legacy_bundle` is the
    // dependency order below, not the field order here) -------------------
    #[serde(default)]
    pub payments: Vec<LegacyPaymentRecord>,
    #[serde(default)]
    pub coupons: Vec<LegacyCouponRecord>,
    #[serde(default)]
    pub invite_codes: Vec<LegacyInviteCodeRecord>,
    #[serde(default)]
    pub orders: Vec<LegacyOrderRecord>,
    #[serde(default)]
    pub commission_logs: Vec<LegacyCommissionLogRecord>,
    #[serde(default)]
    pub gift_card_templates: Vec<LegacyGiftCardTemplateRecord>,
    #[serde(default)]
    pub gift_card_codes: Vec<LegacyGiftCardCodeRecord>,
    #[serde(default)]
    pub gift_card_usages: Vec<LegacyGiftCardUsageRecord>,
    #[serde(default)]
    pub tickets: Vec<LegacyTicketRecord>,
    #[serde(default)]
    pub ticket_messages: Vec<LegacyTicketMessageRecord>,
    #[serde(default)]
    pub notices: Vec<LegacyNoticeRecord>,
    #[serde(default)]
    pub knowledge: Vec<LegacyKnowledgeRecord>,
    #[serde(default)]
    pub mail_templates: Vec<LegacyMailTemplateRecord>,
    #[serde(default)]
    pub subscribe_templates: Vec<LegacySubscribeTemplateRecord>,
    #[serde(default)]
    pub mail_logs: Vec<LegacyMailLogRecord>,
    #[serde(default)]
    pub stats: Vec<LegacyStatRecord>,
    #[serde(default)]
    pub stat_users: Vec<LegacyStatUserRecord>,
    #[serde(default)]
    pub stat_servers: Vec<LegacyStatServerRecord>,
    #[serde(default)]
    pub traffic_reset_logs: Vec<LegacyTrafficResetLogRecord>,
    #[serde(default)]
    pub admin_audit_logs: Vec<LegacyAdminAuditLogRecord>,
    #[serde(default)]
    pub access_tokens: Vec<LegacyAccessTokenRecord>,
    #[serde(default)]
    pub machine_load_history: Vec<LegacyMachineLoadRecord>,
    /// Plugin rows are DROPPED ENTIRELY by user decision (2026-12-07):
    /// neither native nor externally imported plugin records are imported
    /// and no inventory is kept. The field exists only so the importer can
    /// count (and report) how many rows were skipped.
    #[serde(default)]
    pub plugins: Vec<Value>,
    /// Retention cutoffs (unix seconds, per kind) carried by the v2
    /// manifest (`retention_cutoffs`) — the ONE canonical definition
    /// (original ResetLog/heartbeat, anchored at export start except
    /// `stat_users`, anchored at the dump's latest `record_at`). Set
    /// by `load_v2_bundle_dir`, never by `bundle.json` itself; empty
    /// on the v1 path, where the importer falls back to `exported_at_epoch`
    /// (also from the manifest) and then to import time. A present key
    /// with value `None` is the exporter's explicit keep-all (`null`
    /// in the manifest, e.g. a `--*-days 0` override) and must NOT be
    /// confused with an absent key, which keeps the fallback (BJ-L1).
    /// See `retention_cutoff` in `import_legacy_bundle`.
    #[serde(default)]
    pub retention_cutoffs: BTreeMap<String, Option<i64>>,
    /// Export timestamp (unix seconds) from `manifest.exported_at`,
    /// when the bundle carries one. The fallback anchor for retention
    /// cutoffs on manifests without explicit `retention_cutoffs`.
    #[serde(default)]
    pub exported_at_epoch: Option<i64>,
}

/// `group` / `type` metadata for one setting row (`v2_settings`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacySettingMeta {
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub r#type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyServerGroupRecord {
    pub id: i64,
    pub name: String,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyPlanRecord {
    pub id: i64,
    pub group_id: i64,
    pub transfer_enable: i64,
    pub name: String,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    #[serde(default = "default_true")]
    pub show: bool,
    #[serde(default = "default_true")]
    pub sell: bool,
    #[serde(default = "default_true")]
    pub renew: bool,
    pub content: Option<String>,
    /// Display sort order (nullable in both panels).
    #[serde(default)]
    pub sort: Option<i32>,
    /// Plan tags (JSON array in the original; accepts an array or a JSON string).
    #[serde(default)]
    pub tags: Value,
    /// Traffic-reset method: NULL = follow system, 0 = 1st of month, 1 = monthly,
    /// 2 = never, 3 = Jan 1st, 4 = yearly (`Plan::RESET_TRAFFIC_*`).
    #[serde(default)]
    pub reset_traffic_method: Option<i16>,
    /// Max subscribers; NULL = unlimited, <= 0 = sold out.
    #[serde(default)]
    pub capacity_limit: Option<i32>,
    pub month_price: Option<i64>,
    pub quarter_price: Option<i64>,
    pub half_year_price: Option<i64>,
    pub year_price: Option<i64>,
    pub two_year_price: Option<i64>,
    pub three_year_price: Option<i64>,
    pub onetime_price: Option<i64>,
    pub reset_price: Option<i64>,
    #[serde(default)]
    pub prices: BTreeMap<String, i64>,
    /// Unix seconds; preserved on import (previously both were `NOW()`).
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

impl LegacyPlanRecord {
    pub fn resolved_prices(&self) -> BTreeMap<String, i64> {
        let mut map = self.prices.clone();
        let legacy_pairs = [
            ("monthly", self.month_price),
            ("quarterly", self.quarter_price),
            ("half_yearly", self.half_year_price),
            ("yearly", self.year_price),
            ("two_yearly", self.two_year_price),
            ("three_yearly", self.three_year_price),
            ("onetime", self.onetime_price),
            ("reset_traffic", self.reset_price),
        ];
        for (key, val) in legacy_pairs {
            if let Some(p) = val {
                map.entry(key.to_string()).or_insert(p);
            }
        }
        map
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyServerRecord {
    pub id: i64,
    #[serde(rename = "type")]
    pub server_type: String,
    /// Node addressing key on the PHP side (`ServerService::getServer()` looks a
    /// node up by `code` or `id`; the 2025 unification migration sets it to the
    /// old per-type table id). Preserved verbatim; UNIQUE per (`type`, `code`).
    #[serde(default)]
    pub code: Option<String>,
    pub parent_id: Option<i64>,
    /// Managed-machine id (`v2_server_machine`). Imported only when the machine
    /// row already exists in the target (machines are imported before servers in
    /// bundle v2 order); otherwise NULL and counted in the summary.
    #[serde(default)]
    pub machine_id: Option<i64>,
    #[serde(default)]
    pub group_ids: Value,
    /// Route ids (JSON array of ints; accepts an array or a JSON string).
    #[serde(default)]
    pub route_ids: Value,
    pub name: String,
    /// Legacy string multiplier (e.g. `"1"`, `"1.5"`, `"0.5"`). Converted to exact `rate_bps` (`10000` = `1x`).
    pub rate: Option<String>,
    pub rate_bps: Option<i64>,
    /// Dynamic (time-based) rate switch.
    #[serde(default)]
    pub rate_time_enable: Option<bool>,
    /// Dynamic rate rules (JSON; nullable).
    #[serde(default)]
    pub rate_time_ranges: Value,
    /// Per-node traffic cap in bytes; NULL/0 = unlimited.
    #[serde(default)]
    pub transfer_enable: Option<i64>,
    /// Per-node traffic counters in bytes.
    #[serde(default)]
    pub u: Option<i64>,
    #[serde(default)]
    pub d: Option<i64>,
    pub host: String,
    pub port: Value,
    pub server_port: i32,
    #[serde(default)]
    pub tags: Value,
    /// Excluded IPs/hosts (JSON; nullable). NOTE: no `excludes`/`ips` column
    /// exists on the upstream `v2_server` table at repo HEAD `d826a3b` — the
    /// admin request validates them but nothing persists them. They are accepted
    /// here because the PG columns exist and the Rust admin DTOs carry them, so
    /// a live panel with these columns (schema drift) or a future upstream
    /// column migrates cleanly instead of being dropped.
    #[serde(default)]
    pub excludes: Value,
    #[serde(default)]
    pub ips: Value,
    #[serde(default = "empty_json_obj")]
    pub protocol_settings: Value,
    /// Custom outbound / route overrides and TLS cert config (JSON; nullable).
    #[serde(default)]
    pub custom_outbounds: Value,
    #[serde(default)]
    pub custom_routes: Value,
    #[serde(default)]
    pub cert_config: Value,
    #[serde(default = "default_true")]
    pub show: bool,
    /// `None` (absent) = default TRUE on insert, matching the pre-existing
    /// behaviour for legacy bundles that predate the field. An explicit `false`
    /// is now honoured — previously every imported node was forced enabled.
    #[serde(default)]
    pub enabled: Option<bool>,
    pub sort: Option<i32>,
    pub created_at: Option<i64>,
    /// Unix seconds; preserved on import (previously `NOW()`).
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LegacyUserRecord {
    /// Legacy MySQL id. PRESERVED on import (previously silently discarded and
    /// replaced by a fresh BIGSERIAL id, which broke every foreign-key remap
    /// for history import). `None`/non-positive = no legacy id; the row gets a
    /// fresh sequence id and is counted in `users_without_id`.
    #[serde(default)]
    pub id: Option<i64>,
    /// Inviter user id (legacy id). Imported in a second pass, like server
    /// parents, so an invitee listed before their inviter still links.
    #[serde(default)]
    pub invite_user_id: Option<i64>,
    /// Parent (sub-account) user id (legacy id). Same two-pass treatment.
    /// NOTE: the upstream repo has no `parent_id` column on `v2_user` (the
    /// model references it, no migration adds it) — the exporter emits this
    /// only when the column exists on the live panel; absent here = NULL.
    #[serde(default)]
    pub parent_id: Option<i64>,
    /// Telegram numeric id (unique in PG: `uq_v2_user_telegram_id`).
    #[serde(default)]
    pub telegram_id: Option<i64>,
    pub email: String,
    pub password: String,
    pub password_algo: Option<String>,
    pub password_salt: Option<String>,
    /// Balance in cents (`i64`).
    #[serde(default)]
    pub balance: i64,
    /// Per-user discount percentage (0..=100).
    #[serde(default)]
    pub discount: Option<i32>,
    /// Commission mode: 0 = system, 1 = period, 2 = onetime.
    #[serde(default)]
    pub commission_type: Option<i16>,
    /// Per-user commission rate percentage (0..=100); NULL = system default.
    #[serde(default)]
    pub commission_rate: Option<i32>,
    /// Whether commission is auto-calculated for this user.
    #[serde(default)]
    pub commission_auto_check: Option<bool>,
    /// Commission balance in cents (`i64`).
    #[serde(default)]
    pub commission_balance: i64,
    /// Last traffic-report timestamp, unix seconds (0/NULL = never).
    #[serde(default)]
    pub t: Option<i64>,
    #[serde(default)]
    pub u: i64,
    #[serde(default)]
    pub d: i64,
    /// Quota in bytes (`i64`).
    #[serde(default)]
    pub transfer_enable: i64,
    #[serde(default)]
    pub banned: bool,
    #[serde(default)]
    pub is_admin: bool,
    #[serde(default)]
    pub is_staff: bool,
    /// Last login timestamp, unix seconds.
    #[serde(default)]
    pub last_login_at: Option<i64>,
    /// Last login IP. The original stores it as an INTEGER (`ip2long`);
    /// accepts a dotted-quad string or an integer (converted to dotted-quad).
    #[serde(default)]
    pub last_login_ip: Option<Value>,
    pub uuid: Option<String>,
    pub token: Option<String>,
    pub group_id: Option<i64>,
    pub plan_id: Option<i64>,
    #[serde(default)]
    pub speed_limit: Option<i32>,
    #[serde(default)]
    pub device_limit: Option<i32>,
    /// Concurrent online count.
    #[serde(default)]
    pub online_count: Option<i32>,
    /// Last online timestamp, unix seconds.
    #[serde(default)]
    pub last_online_at: Option<i64>,
    #[serde(default)]
    pub remind_expire: Option<bool>,
    #[serde(default)]
    pub remind_traffic: Option<bool>,
    pub expired_at: Option<i64>,
    /// Next / last traffic-reset timestamps, unix seconds, and reset count.
    /// Imported verbatim: the new panel recomputing them from the plan could
    /// otherwise fire the first post-cutover reset at the wrong time.
    #[serde(default)]
    pub next_reset_at: Option<i64>,
    #[serde(default)]
    pub last_reset_at: Option<i64>,
    #[serde(default)]
    pub reset_count: Option<i32>,
    #[serde(default)]
    pub remarks: Option<String>,
    pub created_at: Option<i64>,
    /// Unix seconds; preserved on import (previously `NOW()`).
    #[serde(default)]
    pub updated_at: Option<i64>,
}

// =============================================================================
// WS2 step 3 record shapes.
//
// Bundle shapes for these kinds are defined HERE (the `Legacy*Record`
// structs are the spec) until the Step 2 worker lands the v2 bundle spec in
// `docs/migration-bundle.md`; the exporter must emit exactly these keys.
// Conventions shared with step 1: ids preserved; money in integer cents;
// timestamps are unix seconds (`0`/null/missing → NULL, except
// `created_at`/`updated_at` which fall back to `NOW()`); JSON columns accept
// a JSON value or a JSON-encoded string; re-import is a full-column upsert
// (bundle authoritative) except `created_at` (write-once everywhere) and
// the machine `token` (write-once, like the user uuid/token).
// =============================================================================

/// Orphan-plan sentinel: orders whose plan was deleted on the original panel
/// are remapped to this plan row instead of being dropped. MySQL
/// AUTO_INCREMENT never emits id `0` and PG sequences never return it, so
/// `0` can never collide with a real plan. The sentinel is hidden
/// (`show = FALSE`) and unsellable (`sell = FALSE`, `renew = FALSE`) and is
/// created ONLY when at least one orphan order exists.
pub const ORPHAN_PLAN_SENTINEL_ID: i64 = 0;
pub const ORPHAN_PLAN_SENTINEL_NAME: &str = "已删除套餐";

/// One order remapped to the orphan-plan sentinel, for the import summary.
/// The user decision is explicit: every such case must be reported, never
/// silently remapped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanOrderRemap {
    pub order_id: i64,
    pub missing_plan_id: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyServerRouteRecord {
    pub id: i64,
    pub remarks: String,
    /// Routing match rules (JSON array; accepts an array or a JSON string).
    #[serde(default, rename = "match")]
    pub match_rules: Value,
    pub action: String,
    #[serde(default)]
    pub action_value: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyServerMachineRecord {
    pub id: i64,
    pub name: String,
    /// Node auth token (UNIQUE). Write-once on re-import, like user tokens:
    /// a re-import must not revert a rotated machine token.
    pub token: String,
    #[serde(default)]
    pub notes: Option<String>,
    /// Absent → `true` (the original's column default).
    #[serde(default)]
    pub is_active: Option<bool>,
    /// Last heartbeat, unix seconds.
    #[serde(default)]
    pub last_seen_at: Option<i64>,
    #[serde(default)]
    pub load_status: Value,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyMachineLoadRecord {
    pub id: i64,
    pub machine_id: i64,
    /// CPU usage as a PERCENT (0–100, as the original stores it — the node
    /// agent reports `gopsutil cpu.Percent`). Converted to `cpu_bps`
    /// (percent × 100). `cpu_bps` wins when both are present.
    #[serde(default)]
    pub cpu: Option<f64>,
    #[serde(default)]
    pub cpu_bps: Option<i32>,
    #[serde(default)]
    pub mem_total: Option<i64>,
    #[serde(default)]
    pub mem_used: Option<i64>,
    #[serde(default)]
    pub disk_total: Option<i64>,
    #[serde(default)]
    pub disk_used: Option<i64>,
    /// Bytes/sec (original DOUBLE; rounded to integer).
    #[serde(default)]
    pub net_in_speed: Option<f64>,
    #[serde(default)]
    pub net_out_speed: Option<f64>,
    #[serde(default)]
    pub recorded_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyPaymentRecord {
    pub id: i64,
    /// Original CHAR(32) uuid (no dashes); missing/empty → fresh v4 uuid.
    #[serde(default)]
    pub uuid: Option<String>,
    /// Gateway key (`Stripe`, `EPay`, …).
    pub payment: String,
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    /// Gateway config JSON — holds live gateway secrets; never logged.
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub notify_domain: Option<String>,
    /// Fixed handling fee, cents.
    #[serde(default)]
    pub handling_fee_fixed: Option<i64>,
    /// Percent handling fee 0–100 (original DECIMAL(5,2)). Converted to
    /// `handling_fee_percent_bps` (percent × 100). `handling_fee_percent_bps`
    /// wins when both are present.
    #[serde(default)]
    pub handling_fee_percent: Option<f64>,
    #[serde(default)]
    pub handling_fee_percent_bps: Option<i32>,
    #[serde(default)]
    pub enable: Option<bool>,
    #[serde(default)]
    pub sort: Option<i32>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyCouponRecord {
    pub id: i64,
    pub code: String,
    pub name: String,
    /// 1 = fixed cents, 2 = percent (`CouponService`).
    #[serde(rename = "type")]
    pub coupon_type: i16,
    /// Cents (type 1) or percent (type 2).
    pub value: i64,
    #[serde(default)]
    pub show: Option<bool>,
    #[serde(default)]
    pub limit_use: Option<i32>,
    #[serde(default)]
    pub limit_use_with_user: Option<i32>,
    /// Plan ids the coupon applies to (JSON array of ints; nullable).
    #[serde(default)]
    pub limit_plan_ids: Value,
    /// Period keys the coupon applies to (JSON array of strings; legacy
    /// keys like `month_price` are normalized via `PlanService::getPeriodKey`).
    #[serde(default)]
    pub limit_period: Value,
    /// NOT NULL in PG; missing/0 falls back to `NOW()`.
    #[serde(default)]
    pub started_at: Option<i64>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyOrderRecord {
    pub id: i64,
    #[serde(default)]
    pub invite_user_id: Option<i64>,
    pub user_id: i64,
    /// NOT NULL with FK RESTRICT. An order whose plan no longer exists is
    /// remapped to the orphan-plan sentinel (`ORPHAN_PLAN_SENTINEL_ID`) and
    /// reported — never dropped, never pointed at a wrong plan.
    pub plan_id: i64,
    #[serde(default)]
    pub coupon_id: Option<i64>,
    #[serde(default)]
    pub payment_id: Option<i64>,
    /// 1 = new, 2 = renew, 3 = upgrade, 4 = reset_traffic.
    #[serde(rename = "type")]
    pub order_type: i16,
    /// New period key (`monthly`, …) or a legacy key (`month_price`, …)
    /// normalized on import; anything else fails the import loudly.
    pub period: String,
    pub trade_no: String,
    #[serde(default)]
    pub callback_no: Option<String>,
    /// Money in cents. `surplus_credit` is the current name;
    /// `refund_amount` is the pre-2026-05-30 column name (same cell).
    #[serde(default)]
    pub total_amount: Option<i64>,
    #[serde(default)]
    pub handling_amount: Option<i64>,
    #[serde(default)]
    pub discount_amount: Option<i64>,
    #[serde(default)]
    pub surplus_amount: Option<i64>,
    #[serde(default)]
    pub surplus_credit: Option<i64>,
    #[serde(default)]
    pub refund_amount: Option<i64>,
    #[serde(default)]
    pub balance_amount: Option<i64>,
    #[serde(default)]
    pub surplus_order_ids: Value,
    /// 0 = pending, 1 = processing, 2 = cancelled, 3 = completed,
    /// 4 = discounted.
    #[serde(default)]
    pub status: Option<i16>,
    /// 0 = pending, 1 = issuing, 2 = valid, 3 = invalid.
    #[serde(default)]
    pub commission_status: Option<i16>,
    #[serde(default)]
    pub commission_balance: Option<i64>,
    #[serde(default)]
    pub actual_commission_balance: Option<i64>,
    #[serde(default)]
    pub paid_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyInviteCodeRecord {
    pub id: i64,
    pub user_id: i64,
    pub code: String,
    /// Original column is a tinyint; accepts JSON bool or 0/1.
    #[serde(default, deserialize_with = "de_bool")]
    pub status: bool,
    #[serde(default)]
    pub pv: Option<i32>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyCommissionLogRecord {
    pub id: i64,
    pub invite_user_id: i64,
    pub user_id: i64,
    pub trade_no: String,
    /// Money in cents.
    #[serde(default)]
    pub order_amount: Option<i64>,
    #[serde(default)]
    pub get_amount: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyGiftCardTemplateRecord {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 1 balance, 2 expiry, 3 traffic, 4 reset pack, 5 plan, 6 bundle,
    /// 7 mystery box, 8 task, 9 level, 10 festival.
    #[serde(rename = "type")]
    pub template_type: i16,
    /// Original column is a tinyint (0 disabled / 1 enabled); accepts JSON
    /// bool or 0/1. Absent → enabled.
    #[serde(default = "default_true", deserialize_with = "de_bool")]
    pub status: bool,
    #[serde(default)]
    pub conditions: Value,
    #[serde(default)]
    pub rewards: Value,
    #[serde(default)]
    pub limits: Value,
    #[serde(default)]
    pub special_config: Value,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub background_image: Option<String>,
    #[serde(default)]
    pub theme_color: Option<String>,
    #[serde(default)]
    pub sort: Option<i32>,
    /// Creating admin's user id. PG has no FK here; a dangling id is kept
    /// verbatim and counted (no fallback admin is invented).
    pub admin_id: i64,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyGiftCardCodeRecord {
    pub id: i64,
    pub template_id: i64,
    pub code: String,
    #[serde(default)]
    pub batch_id: Option<String>,
    /// 0 = unused, 1 = used, 2 = expired, 3 = disabled.
    #[serde(default)]
    pub status: Option<i16>,
    #[serde(default)]
    pub user_id: Option<i64>,
    #[serde(default)]
    pub used_at: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub actual_rewards: Value,
    #[serde(default)]
    pub usage_count: Option<i32>,
    #[serde(default)]
    pub max_usage: Option<i32>,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyGiftCardUsageRecord {
    pub id: i64,
    pub code_id: i64,
    pub template_id: i64,
    pub user_id: i64,
    #[serde(default)]
    pub invite_user_id: Option<i64>,
    #[serde(default)]
    pub rewards_given: Value,
    #[serde(default)]
    pub invite_rewards: Value,
    #[serde(default)]
    pub user_level_at_use: Option<i32>,
    /// Historical snapshot; no FK — kept verbatim even if the plan is gone.
    #[serde(default)]
    pub plan_id_at_use: Option<i64>,
    /// Multiplier as a decimal (original DECIMAL(3,2), e.g. 1.50).
    /// Converted to `multiplier_bps` (×10000). `multiplier_bps` wins.
    #[serde(default)]
    pub multiplier_applied: Option<f64>,
    #[serde(default)]
    pub multiplier_bps: Option<i32>,
    #[serde(default)]
    pub ip_address: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    /// PG has no `updated_at` on this table.
    #[serde(default)]
    pub created_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyTicketRecord {
    pub id: i64,
    pub user_id: i64,
    pub subject: String,
    #[serde(default)]
    pub level: Option<i16>,
    /// 0 = open, 1 = closed.
    #[serde(default)]
    pub status: Option<i16>,
    /// 0 = waiting reply, 1 = replied.
    #[serde(default)]
    pub reply_status: Option<i16>,
    #[serde(default)]
    pub last_reply_user_id: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyTicketMessageRecord {
    pub id: i64,
    pub user_id: i64,
    pub ticket_id: i64,
    pub message: String,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyNoticeRecord {
    pub id: i64,
    #[serde(default)]
    pub sort: Option<i32>,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub show: Option<bool>,
    #[serde(default)]
    pub img_url: Option<String>,
    /// Original `array`-cast string column; garbage parses to `[]`.
    #[serde(default)]
    pub tags: Value,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyKnowledgeRecord {
    pub id: i64,
    pub language: String,
    pub category: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub sort: Option<i32>,
    #[serde(default)]
    pub show: Option<bool>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyMailTemplateRecord {
    pub id: i64,
    pub name: String,
    pub subject: String,
    pub content: String,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacySubscribeTemplateRecord {
    pub id: i64,
    pub name: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyMailLogRecord {
    pub id: i64,
    pub email: String,
    pub subject: String,
    pub template_name: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyStatRecord {
    pub id: i64,
    /// Unix seconds of the local-day start (`StatisticalService`).
    #[serde(default)]
    pub record_at: Option<i64>,
    /// `d` = day, `m` = month. Anything else fails the import loudly.
    #[serde(default)]
    pub record_type: Option<String>,
    #[serde(default)]
    pub order_count: Option<i32>,
    #[serde(default)]
    pub order_total: Option<i64>,
    #[serde(default)]
    pub commission_count: Option<i32>,
    #[serde(default)]
    pub commission_total: Option<i64>,
    #[serde(default)]
    pub paid_count: Option<i32>,
    #[serde(default)]
    pub paid_total: Option<i64>,
    #[serde(default)]
    pub register_count: Option<i32>,
    #[serde(default)]
    pub invite_count: Option<i32>,
    /// Original VARCHAR(32) holding a plain integer string (sum of `u+d`).
    /// Accepts a string or a number; non-numeric imports as 0 and is counted.
    #[serde(default)]
    pub transfer_used_total: Value,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyStatUserRecord {
    pub id: i64,
    pub user_id: i64,
    /// Traffic multiplier as a decimal (original DECIMAL(10,2), e.g. 1.50).
    /// Converted to `server_rate_bps` (×10000). `server_rate_bps` wins.
    #[serde(default)]
    pub server_rate: Option<f64>,
    #[serde(default)]
    pub server_rate_bps: Option<i64>,
    #[serde(default)]
    pub u: Option<i64>,
    #[serde(default)]
    pub d: Option<i64>,
    #[serde(default)]
    pub record_type: Option<String>,
    #[serde(default)]
    pub record_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyStatServerRecord {
    pub id: i64,
    pub server_id: i64,
    pub server_type: String,
    #[serde(default)]
    pub u: Option<i64>,
    #[serde(default)]
    pub d: Option<i64>,
    #[serde(default)]
    pub record_type: Option<String>,
    #[serde(default)]
    pub record_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyTrafficResetLogRecord {
    pub id: i64,
    pub user_id: i64,
    pub reset_type: String,
    /// Original MySQL TIMESTAMP column; the exporter normalizes to unix s.
    #[serde(default)]
    pub reset_time: Option<i64>,
    #[serde(default)]
    pub old_upload: Option<i64>,
    #[serde(default)]
    pub old_download: Option<i64>,
    #[serde(default)]
    pub old_total: Option<i64>,
    #[serde(default)]
    pub new_upload: Option<i64>,
    #[serde(default)]
    pub new_download: Option<i64>,
    #[serde(default)]
    pub new_total: Option<i64>,
    pub trigger_source: String,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyAdminAuditLogRecord {
    pub id: i64,
    /// No FK in PG; kept verbatim even if the admin user is gone.
    pub admin_id: i64,
    pub action: String,
    pub method: String,
    pub uri: String,
    /// Original TEXT holding JSON; parsed when possible, else kept verbatim
    /// as a JSON string.
    #[serde(default)]
    pub request_data: Value,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacyAccessTokenRecord {
    pub id: i64,
    /// Sanctum `tokenable_type`; default `App\Models\User`.
    #[serde(default)]
    pub tokenable_type: Option<String>,
    pub tokenable_id: i64,
    pub name: String,
    /// SHA-256 hex digest of the bearer token (UNIQUE). Never logged.
    pub token: String,
    /// Original TEXT holding a JSON array; non-array input falls back to
    /// `["*"]` (Sanctum's default).
    #[serde(default)]
    pub abilities: Value,
    #[serde(default)]
    pub last_used_at: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub created_at: Option<i64>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MigrateSummary {
    pub settings_imported: usize,
    /// Round-4 T6: bundle settings skipped inside the import
    /// transaction because the target already had them and
    /// --overwrite-settings was not given (decision made under the
    /// table lock, not before the transaction).
    #[serde(default)]
    pub settings_skipped_existing: usize,
    /// Round-4 T6: sensitive settings (secure_path / server_token)
    /// replaced under --overwrite-settings. Counted separately so
    /// an entry-path / node-token swap is never silent.
    #[serde(default)]
    pub settings_sensitive_overwritten: usize,
    /// M23: pre-existing user rows this import overwrote (id/email
    /// overlap with the bundle). Non-zero only under `--force`.
    #[serde(default)]
    pub existing_users_overwritten: usize,
    /// M23: pre-existing order rows this import overwrote.
    #[serde(default)]
    pub existing_orders_overwritten: usize,
    /// M25: live API connections detected at import start (the
    /// service was apparently not stopped). Non-zero only under
    /// `--force`; without it the import refuses.
    #[serde(default)]
    pub api_connections_detected: usize,
    /// D-M18/D-M19: pre-existing rows in bundle-covered tables that
    /// are NOT in the bundle. A `--force` re-import is a
    /// bundle-authoritative MERGE, not a restore: these rows are
    /// retained, and the count makes that visible instead of silent.
    #[serde(default)]
    pub existing_rows_retained: usize,
    /// D-M23: bundle users whose group/plan reference dangled and
    /// was imported as NULL (exporter semantics) instead of
    /// aborting the whole import on FK.
    #[serde(default)]
    pub users_dangling_ref_nulled: usize,
    /// D-M23: pre-existing users whose admin/staff/banned status
    /// this bundle changed (an old bundle can demote a promoted
    /// admin under `--force`; now counted, not silent).
    #[serde(default)]
    pub users_admin_status_changed: usize,
    /// D-M20: newer financial state rows (snapshot/clawback/
    /// attempt/reconciliation) cleared for bundle-covered orders
    /// so a force re-import cannot double-apply debt/clawback.
    #[serde(default)]
    pub order_financial_state_cleared: usize,
    /// `settings_meta` rows applied (group/type).
    #[serde(default)]
    pub settings_meta_applied: usize,
    pub groups_imported: usize,
    pub plans_imported: usize,
    pub servers_imported: usize,
    /// Server rows whose `machine_id` pointed at a machine row that does not
    /// (yet) exist in the target; imported with `machine_id = NULL`.
    #[serde(default)]
    pub servers_machine_ref_skipped: usize,
    /// Round-5 U4: imported servers whose multiplex config violated
    /// the save-time contract (Brutal / Vision+mux / AnyTLS extras /
    /// bad counts) and was sanitized instead of imported verbatim
    /// for the node to reject.
    #[serde(default)]
    pub servers_mux_sanitized: usize,
    /// Round-5 U6: stale stat rows deleted only on a true
    /// id/unique-key cross collision (counted, previously silent
    /// and unconditional on key mismatch).
    #[serde(default)]
    pub stat_stale_rows_deleted: usize,
    pub users_imported: usize,
    /// Users imported under their legacy MySQL id (the healthy case).
    #[serde(default)]
    pub users_id_preserved: usize,
    /// Users imported without a legacy id (fresh sequence ids). Should be 0
    /// for a real exporter-produced bundle; any value here means downstream
    /// history rows cannot be FK-remapped for those users.
    #[serde(default)]
    pub users_without_id: usize,
    // --- WS2 step 3 counters ------------------------------------------------
    #[serde(default)]
    pub routes_imported: usize,
    #[serde(default)]
    pub machines_imported: usize,
    #[serde(default)]
    pub machine_load_imported: usize,
    /// Load-history rows older than the original's 24h retention, skipped.
    #[serde(default)]
    pub machine_load_skipped_retention: usize,
    #[serde(default)]
    pub machine_load_skipped_missing_machine: usize,
    #[serde(default)]
    pub payments_imported: usize,
    #[serde(default)]
    pub coupons_imported: usize,
    /// Duplicate coupon codes rewritten with the `-dup-<id>` rule, as
    /// `"old -> new (id=N)"` — one entry per rewritten code.
    #[serde(default)]
    pub coupon_codes_rewritten: Vec<String>,
    #[serde(default)]
    pub invite_codes_imported: usize,
    #[serde(default)]
    pub orders_imported: usize,
    /// Orders remapped to the orphan-plan sentinel, one entry per order.
    #[serde(default)]
    pub orders_orphan_plan_remapped: Vec<OrphanOrderRemap>,
    /// Whether the orphan-plan sentinel row was created by this import.
    #[serde(default)]
    pub sentinel_plan_created: bool,
    /// Dangling nullable FKs on orders, imported as NULL instead of failing.
    #[serde(default)]
    pub orders_coupon_ref_skipped: usize,
    #[serde(default)]
    pub orders_payment_ref_skipped: usize,
    #[serde(default)]
    pub orders_invite_ref_skipped: usize,
    /// Duplicate `(payment_id, callback_no)` pairs rewritten with the
    /// `-dup-<id>` rule, as `"old -> new (order id=N)"`.
    #[serde(default)]
    pub orders_callback_rewritten: Vec<String>,
    /// `v2_order_payment_attempt` rows backfilled for pending/processing
    /// orders (same rule as migration `20261201000007`).
    #[serde(default)]
    pub orders_payment_attempts_created: usize,
    #[serde(default)]
    pub commission_logs_imported: usize,
    /// Legacy duplicate payouts flagged `is_legacy_duplicate = TRUE`
    /// (same `ROW_NUMBER()` rule as migration `20261201000007`).
    #[serde(default)]
    pub commission_logs_flagged_legacy_duplicate: usize,
    #[serde(default)]
    pub gift_templates_imported: usize,
    /// Gift templates whose `admin_id` has no user row (kept verbatim).
    #[serde(default)]
    pub gift_templates_admin_ref_missing: usize,
    #[serde(default)]
    pub gift_codes_imported: usize,
    #[serde(default)]
    pub gift_codes_user_ref_skipped: usize,
    #[serde(default)]
    pub gift_usages_imported: usize,
    #[serde(default)]
    pub gift_usages_invite_ref_skipped: usize,
    #[serde(default)]
    pub tickets_imported: usize,
    #[serde(default)]
    pub tickets_last_reply_ref_skipped: usize,
    #[serde(default)]
    pub ticket_messages_imported: usize,
    #[serde(default)]
    pub notices_imported: usize,
    #[serde(default)]
    pub knowledge_imported: usize,
    #[serde(default)]
    pub mail_templates_imported: usize,
    #[serde(default)]
    pub subscribe_templates_imported: usize,
    /// Mail logs have NO retention in the original (never deleted) — every
    /// row is imported.
    #[serde(default)]
    pub mail_logs_imported: usize,
    #[serde(default)]
    pub stats_imported: usize,
    /// `v2_stat.transfer_used_total` cells that were not numeric (imported 0).
    #[serde(default)]
    pub stats_transfer_total_unparseable: usize,
    #[serde(default)]
    pub stat_users_imported: usize,
    /// Per-user stat rows older than the 7-day retention, skipped.
    #[serde(default)]
    pub stat_users_skipped_retention: usize,
    #[serde(default)]
    pub stat_users_skipped_missing_user: usize,
    #[serde(default)]
    pub stat_servers_imported: usize,
    #[serde(default)]
    pub stat_servers_skipped_retention: usize,
    #[serde(default)]
    pub stat_servers_skipped_missing_server: usize,
    #[serde(default)]
    pub traffic_reset_logs_imported: usize,
    #[serde(default)]
    pub traffic_reset_logs_skipped_missing_user: usize,
    #[serde(default)]
    pub audit_logs_imported: usize,
    /// Audit rows older than the original's 3-month retention, skipped.
    #[serde(default)]
    pub audit_logs_skipped_retention: usize,
    /// Round-4 T3: imported audit rows whose request_data and/or uri
    /// had secret material stripped by sanitize_audit_payload /
    /// sanitize_audit_uri (old bundles carry pre-scrub payloads).
    #[serde(default)]
    pub audit_logs_sanitized: usize,
    /// R3 P1-9: stat rows folded into a same-unique-key row during
    /// import (stats/stat_users/stat_servers summed, not aborted).
    #[serde(default)]
    pub stat_rows_merged: usize,
    /// R3 D3-M6: history rows skipped because their event
    /// timestamp was missing (previously imported as "now").
    #[serde(default)]
    pub rows_skipped_missing_timestamp: usize,
    /// R3 P1-12: sessions whose abilities value was present but not
    /// an array; imported with `[]` (no access), never `["*"]`.
    #[serde(default)]
    pub sessions_abilities_invalid: usize,
    /// Round-4 T6: sessions whose abilities were absent/null and
    /// received Sanctum's ["*"] default (kept, but counted).
    #[serde(default)]
    pub sessions_abilities_defaulted: usize,
    /// Round-4 T6: stat rows skipped for an illegal record_type
    /// (previously aborted the whole import).
    #[serde(default)]
    pub stat_rows_skipped_invalid_record_type: usize,
    /// Round-4 T6: negative / out-of-range numeric cells clamped
    /// to the valid range instead of aborting or importing raw.
    #[serde(default)]
    pub numeric_values_clamped: usize,
    /// Round-6 V4: non-mux shape fields stripped on server import.
    #[serde(default)]
    pub servers_shape_fields_stripped: usize,
    /// Round-6 V4 (D6-M3): users whose uuid/token had to be
    /// regenerated (subscription identity rotated).
    #[serde(default)]
    pub users_identity_regenerated: usize,
    /// Round-6 V7 (D6-L5): protected settings skipped on import.
    #[serde(default)]
    pub settings_protected_skipped: usize,
    /// R3 P1-12: sessions skipped for a non-User tokenable_type.
    #[serde(default)]
    pub sessions_skipped_invalid: usize,
    #[serde(default)]
    pub sessions_imported: usize,
    #[serde(default)]
    pub sessions_skipped_missing_user: usize,
    /// Plugin rows in the bundle, skipped entirely by user decision.
    #[serde(default)]
    pub plugins_skipped: usize,
    /// Over-long VARCHAR values truncated to the PG limit (see the log for
    /// the per-kind rule; every truncation is counted here).
    #[serde(default)]
    pub strings_truncated: usize,
    // --- WS2 step 2b (v2 chunked bundle reader) ---------------------------
    /// Bundle format the import came from: 1 = single `bundle.json` file,
    /// 2 = chunked bundle directory (`manifest.json` + `bundle.json` +
    /// `*.jsonl`). Set by `OpsCliService::migrate_from_v2b[_dir]`, not by
    /// the store (the store only sees the merged bundle).
    #[serde(default)]
    pub bundle_format_version: u32,
    /// Manifest files whose SHA-256 was recomputed and matched before the
    /// import started (v2 directory imports only; 0 for v1 file imports).
    #[serde(default)]
    pub manifest_files_verified: usize,
    /// Chunked JSONL data files actually read and merged (v2 only;
    /// quarantine files are not counted here).
    #[serde(default)]
    pub chunks_loaded: usize,
    /// Quarantined rows shipped with the bundle: reported, never imported.
    #[serde(default)]
    pub quarantine_rows: usize,
    /// Quarantine rows by exporter `reason` (e.g. `dangling_user_id`).
    #[serde(default)]
    pub quarantine_by_reason: BTreeMap<String, usize>,
    /// Orphan orders the manifest lists (`orders_missing_plan` /
    /// `orphan_plan_orders`). The importer recomputes the remap itself;
    /// a mismatch against `orders_orphan_plan_remapped.len()` is a
    /// manifest-vs-bundle discrepancy worth flagging at cutover.
    #[serde(default)]
    pub manifest_orphan_orders: usize,
}

fn default_true() -> bool {
    true
}

fn empty_json_obj() -> Value {
    json!({})
}
/// Round-5 U4: imported multiplex must satisfy the same contract
/// as panel save. Old bundles may carry Brutal / Vision+mux /
/// AnyTLS extras the node rejects wholesale; sanitize (disable the
/// offending part) and count, rather than aborting the migration
/// or importing a node-down config verbatim. Returns true if the
/// settings were changed.
pub fn sanitize_imported_multiplex(server_type: &str, settings: &mut Value) -> bool {
    // Round-6 V4 (D6-M1): mux-only cleaning. The old version ran
    // whole-shape validation first, so a bad listen_ip/finalmask
    // also rewrote/deleted a healthy mux and inflated the count,
    // while the illegal field itself imported verbatim. Shape
    // fields are stripped separately (sanitize_imported_server_shapes).
    let ty = server_type.trim().to_ascii_lowercase();
    let before = settings.clone();
    let Some(obj) = settings.as_object_mut() else {
        return false;
    };
    let vision = obj.get("flow").and_then(Value::as_str).is_some_and(|f| {
        f.trim()
            .to_ascii_lowercase()
            .starts_with("xtls-rprx-vision")
    });
    // Round-14 D14-P2-2: v2ray is vmess; its mux must survive.
    let supports = matches!(
        ty.as_str(),
        "vmess" | "v2ray" | "vless" | "trojan" | "anytls"
    );
    if let Some(mux) = obj.get_mut("multiplex") {
        match mux {
            Value::Bool(enabled) => {
                if *enabled && (vision || !supports) {
                    *enabled = false;
                }
            }
            Value::Object(m) => {
                // Brutal rejected on every protocol: strip it.
                m.remove("brutal");
                if ty == "anytls" {
                    for field in ["protocol", "padding", "max_connections", "min_streams"] {
                        m.remove(field);
                    }
                }
                if let Some(proto) = m.get("protocol").cloned() {
                    match proto.as_str().map(|s| s.trim().to_ascii_lowercase()) {
                        Some(n) if matches!(n.as_str(), "smux" | "yamux" | "h2mux") => {
                            m.insert("protocol".to_string(), Value::String(n));
                        }
                        _ => {
                            m.remove("protocol");
                        }
                    }
                }
                for (field, cap) in [
                    ("max_connections", 1024),
                    ("min_streams", 65535),
                    ("max_streams", if ty == "anytls" { 1024 } else { 65535 }),
                ] {
                    match m.get(field).and_then(Value::as_i64) {
                        Some(n) => {
                            m.insert(field.to_string(), json!(n.clamp(0, cap)));
                        }
                        None => {
                            if m.get(field).is_some_and(|v| !v.is_null()) {
                                m.remove(field);
                            }
                        }
                    }
                }
                for field in ["enabled", "padding"] {
                    if m.get(field)
                        .is_some_and(|v| !v.is_boolean() && !v.is_null())
                    {
                        m.remove(field);
                    }
                }
                let count = |m: &serde_json::Map<String, Value>, name: &str| {
                    m.get(name).and_then(Value::as_i64).unwrap_or(0)
                };
                if count(m, "max_connections") > 0
                    && (count(m, "min_streams") > 0 || count(m, "max_streams") > 0)
                {
                    m.remove("min_streams");
                    m.remove("max_streams");
                }
                if count(m, "max_streams") > 0 && count(m, "min_streams") > count(m, "max_streams")
                {
                    let max = count(m, "max_streams");
                    m.insert("min_streams".to_string(), json!(max));
                }
                let enabled = m.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                if enabled && ((vision && ty == "vless") || !supports) {
                    m.insert("enabled".to_string(), Value::Bool(false));
                    m.insert("padding".to_string(), Value::Bool(false));
                }
                if !m.get("enabled").and_then(Value::as_bool).unwrap_or(false)
                    && m.get("padding").and_then(Value::as_bool).unwrap_or(false)
                {
                    m.insert("padding".to_string(), Value::Bool(false));
                }
                m.retain(|k, _| {
                    matches!(
                        k.as_str(),
                        "enabled"
                            | "protocol"
                            | "max_connections"
                            | "min_streams"
                            | "max_streams"
                            | "padding"
                    )
                });
            }
            Value::Null => {}
            _ => {
                obj.remove("multiplex");
            }
        }
    }
    *settings != before
}

/// Round-11 D11-P1-1 + Round-13 D13-P2-1: hysteria (incl. the
/// legacy `hysteria2` alias save/render accept)/tuic/anytls carry
/// `tls` as an
/// OBJECT ({server_name, allow_insecure, alpn, ech}), not the
/// vmess/vless 0/1/2 number. The round-9/10 tls normalization
/// only knew the numeric shape, so importer stripped the object,
/// migration 00003 stripped stored rows, save-time rejected
/// re-entry, and verify mirrored the strip -- three faces, one
/// wrong premise. All three faces now branch on server_type.
/// NOTE: rows already stripped by 00003 lost the data; only an
/// operator re-entry (now possible) restores SNI/alpn/ech.
pub fn is_tls_object_server_type(server_type: &str) -> bool {
    matches!(
        server_type.trim().to_ascii_lowercase().as_str(),
        "hysteria" | "hysteria2" | "tuic" | "anytls"
    )
}

fn tls_boolish(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => match n.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Import-side cleaning of a tls object: known fields normalized
/// or stripped (counted), unknown preserved keys kept (forward
/// compat with sing-box style extras). Returns fields stripped.
pub fn sanitize_tls_object(tls: &mut serde_json::Map<String, Value>) -> usize {
    let mut stripped = 0;
    if let Some(sn) = tls.get("server_name").cloned().filter(|v| !v.is_null()) {
        match sn.as_str().map(str::trim).filter(|s| s.len() <= 1024) {
            Some(s) => {
                tls.insert("server_name".to_string(), Value::String(s.to_string()));
            }
            None => {
                tls.remove("server_name");
                stripped += 1;
            }
        }
    }
    if let Some(ai) = tls.get("allow_insecure").cloned().filter(|v| !v.is_null()) {
        match tls_boolish(&ai) {
            Some(b) => {
                tls.insert("allow_insecure".to_string(), Value::Bool(b));
            }
            None => {
                tls.remove("allow_insecure");
                stripped += 1;
            }
        }
    }
    if let Some(alpn) = tls.get("alpn").cloned().filter(|v| !v.is_null()) {
        let items: Option<Vec<String>> = match &alpn {
            Value::Array(arr) => Some(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && s.len() <= 64)
                    .take(16)
                    .map(str::to_string)
                    .collect(),
            ),
            Value::String(s) => Some(
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty() && x.len() <= 64)
                    .take(16)
                    .map(str::to_string)
                    .collect(),
            ),
            _ => None,
        };
        match items {
            Some(items) => {
                if alpn != json!(items) {
                    stripped += 1;
                }
                tls.insert("alpn".to_string(), json!(items));
            }
            None => {
                tls.remove("alpn");
                stripped += 1;
            }
        }
    }
    if let Some(ech) = tls.get_mut("ech").filter(|v| !v.is_null()) {
        match ech.as_object_mut() {
            Some(map) => {
                if let Some(en) = map.get("enabled").cloned().filter(|v| !v.is_null()) {
                    match tls_boolish(&en) {
                        Some(b) => {
                            map.insert("enabled".to_string(), Value::Bool(b));
                        }
                        None => {
                            map.remove("enabled");
                            stripped += 1;
                        }
                    }
                }
                for key in ["config", "key"] {
                    if map
                        .get(key)
                        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.len() > 16384))
                    {
                        map.remove(key);
                        stripped += 1;
                    }
                }
            }
            None => {
                tls.remove("ech");
                stripped += 1;
            }
        }
    }
    stripped
}

/// Save-side validation of a tls object (panel writes canonical
/// types; unknown preserved keys pass, known fields must be
/// well-typed so a dirty object cannot save and mis-render).
pub fn validate_tls_object(tls: &Value) -> Result<(), String> {
    let Some(map) = tls.as_object() else {
        return Err("tls 必须是对象（server_name/allow_insecure/alpn/ech）".to_string());
    };
    if serde_json::to_string(tls).is_ok_and(|s| s.len() > 32768) {
        return Err("tls 对象过大".to_string());
    }
    if let Some(sn) = map.get("server_name").filter(|v| !v.is_null())
        && sn.as_str().is_none_or(|s| s.len() > 1024)
    {
        return Err("tls.server_name 必须是字符串".to_string());
    }
    if let Some(ai) = map.get("allow_insecure").filter(|v| !v.is_null())
        && !ai.is_boolean()
    {
        return Err("tls.allow_insecure 必须是布尔值".to_string());
    }
    if let Some(alpn) = map.get("alpn").filter(|v| !v.is_null()) {
        let ok = alpn.as_array().is_some_and(|arr| {
            arr.len() <= 16
                && arr.iter().all(|v| {
                    v.as_str()
                        .is_some_and(|s| !s.trim().is_empty() && s.len() <= 64)
                })
        });
        if !ok {
            return Err("tls.alpn 必须是字符串数组".to_string());
        }
    }
    if let Some(ech) = map.get("ech").filter(|v| !v.is_null()) {
        let Some(em) = ech.as_object() else {
            return Err("tls.ech 必须是对象".to_string());
        };
        if let Some(en) = em.get("enabled").filter(|v| !v.is_null())
            && !en.is_boolean()
        {
            return Err("tls.ech.enabled 必须是布尔值".to_string());
        }
        for key in ["config", "key"] {
            if em
                .get(key)
                .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| s.len() > 16384))
            {
                return Err(format!("tls.ech.{key} 必须是字符串"));
            }
        }
    }
    Ok(())
}

/// Round-12 D12-P2-2: save-side trim write-back for a tls object,
/// matching importer/verify/migration. Without it a direct-API
/// save stored " a.com " / [" h3 "] verbatim and the node got a
/// space-padded SNI/alpn at handshake time.
pub fn normalize_tls_object_trim(tls: &mut Value) {
    let Some(map) = tls.as_object_mut() else {
        return;
    };
    if let Some(sn) = map
        .get("server_name")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        map.insert(
            "server_name".to_string(),
            Value::String(sn.trim().to_string()),
        );
    }
    if let Some(arr) = map.get_mut("alpn").and_then(Value::as_array_mut) {
        for item in arr.iter_mut() {
            if let Some(v) = item.as_str().map(str::to_string) {
                *item = Value::String(v.trim().to_string());
            }
        }
    }
}

/// Round-6 V4 (D6-M1): strip illegal non-mux shape fields on
/// import instead of importing them verbatim (or aborting).
/// Returns how many fields were stripped.
pub fn sanitize_imported_server_shapes(
    server_type: &str,
    settings: &mut Value,
    custom_outbounds: &mut Value,
    custom_routes: &mut Value,
) -> usize {
    let mut stripped = 0;
    // D7-P2-7: non-object protocol_settings -> {} (imported
    // verbatim before, broke every consumer expecting a map).
    if !settings.is_null() && !settings.is_object() {
        *settings = json!({});
        stripped += 1;
    }
    if let Some(obj) = settings.as_object_mut() {
        for field in ["tls_settings", "network_settings"] {
            if obj
                .get(field)
                .is_some_and(|v| !v.is_null() && !v.is_object())
            {
                obj.remove(field);
                stripped += 1;
            }
        }
        if obj
            .get("flow")
            .is_some_and(|v| !v.is_null() && !v.is_string())
        {
            obj.remove("flow");
            stripped += 1;
        }
        if obj
            .get("finalmask")
            .is_some_and(|v| !v.is_null() && !v.is_object())
        {
            obj.remove("finalmask");
            stripped += 1;
        }
        let extra_bad = obj
            .get("network_settings")
            .and_then(|ns| ns.get("extra"))
            .is_some_and(|v| !v.is_null() && !v.is_object());
        // D15-P2-2 (`round15_xhttp_trim_gate`): judge on the
        // trimmed form -- network is normalized trim+lower
        // below, so " xhttp "/tab/NBSP forms must not slip the
        // Host shape gate. Header keys trimmed too.
        let host_header = obj
            .get("network")
            .and_then(Value::as_str)
            .is_some_and(|n| n.trim().eq_ignore_ascii_case("xhttp"))
            && obj
                .get("network_settings")
                .and_then(|ns| ns.get("extra"))
                .and_then(|e| e.get("headers"))
                .and_then(Value::as_object)
                .is_some_and(|h| h.keys().any(|k| k.trim().eq_ignore_ascii_case("host")));
        if (extra_bad || host_header)
            && let Some(ns) = obj
                .get_mut("network_settings")
                .and_then(Value::as_object_mut)
        {
            ns.remove("extra");
            stripped += 1;
        }
        // Round-9 D9-P2-3: tls/network/cipher normalized or
        // stripped at import (save-time parity; verbatim dirty
        // values used to reach renderers).
        if let Some(tls) = obj.get("tls").cloned().filter(|v| !v.is_null()) {
            if is_tls_object_server_type(server_type) {
                // D11-P1-1: object shape is canonical here; clean
                // known fields, keep the object (and unknown keys).
                match obj.get_mut("tls").and_then(Value::as_object_mut) {
                    Some(map) => {
                        stripped += sanitize_tls_object(map);
                        if serde_json::to_string(&obj["tls"]).is_ok_and(|t| t.len() > 32768) {
                            obj.remove("tls");
                            stripped += 1;
                        }
                    }
                    None => {
                        obj.remove("tls");
                        stripped += 1;
                    }
                }
            } else {
                let normalized = match &tls {
                    Value::Bool(true) => Some(1),
                    Value::Bool(false) => Some(0),
                    Value::String(s) => match s.trim() {
                        "true" => Some(1),
                        "false" => Some(0),
                        "0" => Some(0),
                        "1" => Some(1),
                        "2" => Some(2),
                        _ => None,
                    },
                    Value::Number(n) => n.as_i64().filter(|v| (0..=2).contains(v)),
                    _ => None,
                };
                match normalized {
                    Some(n) => {
                        obj.insert("tls".to_string(), json!(n));
                    }
                    None => {
                        obj.remove("tls");
                        stripped += 1;
                    }
                }
            }
        }
        if let Some(network) = obj.get("network").cloned().filter(|v| !v.is_null()) {
            let norm = network
                .as_str()
                .map(|n| n.trim().to_ascii_lowercase())
                .filter(|n| {
                    matches!(
                        n.as_str(),
                        "tcp"
                            | "ws"
                            | "grpc"
                            | "http"
                            | "h2"
                            | "xhttp"
                            | "httpupgrade"
                            | "kcp"
                            | "quic"
                    )
                });
            match norm {
                Some(n) => {
                    obj.insert("network".to_string(), Value::String(n));
                }
                None => {
                    obj.remove("network");
                    stripped += 1;
                }
            }
        }
        if let Some(cipher) = obj.get("cipher").cloned().filter(|v| !v.is_null()) {
            let norm = cipher
                .as_str()
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| {
                    !c.is_empty()
                        && c.len() <= 64
                        && c.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                });
            match norm {
                Some(c) => {
                    obj.insert("cipher".to_string(), Value::String(c));
                }
                None => {
                    obj.remove("cipher");
                    stripped += 1;
                }
            }
        }
        if let Some(listen_ip) = obj.get("listen_ip").filter(|v| !v.is_null()) {
            let valid = listen_ip
                .as_str()
                .map(str::trim)
                .is_some_and(|v| v.is_empty() || v.parse::<std::net::IpAddr>().is_ok());
            if !valid {
                obj.remove("listen_ip");
                stripped += 1;
            }
        }
    }
    for v in [custom_outbounds, custom_routes] {
        if !v.is_null() && !v.is_array() {
            *v = Value::Null;
            stripped += 1;
        }
    }
    stripped
}

/// Round-6 V4 (E6-M3): delivery-time defense for stored dirty
/// multiplex (pre-validation rows): clean a clone, never forward
/// Brutal/Vision+mux/over-cap counts to RsNode verbatim.
pub fn clean_multiplex_for_delivery(server_type: &str, settings: &Value) -> Value {
    let mut cleaned = settings.clone();
    sanitize_imported_multiplex(server_type, &mut cleaned);
    cleaned.get("multiplex").cloned().unwrap_or(Value::Null)
}

/// Parses a decimal multiplier string (`"1.5"` -> `15000`, `"0.25"` -> `2500`) using pure integer math.
pub fn parse_rate_to_bps(raw: &str) -> i64 {
    // D-L2: exact decimal parsing. Empty means "unset" (1.0x, the
    // historical default); anything non-numeric is 0, NOT silently
    // 1.0x -- a garbage rate must not become a full-traffic rate.
    // ".5" is 0.5, "-1.5" is -15000 (callers that need a
    // non-negative rate clamp/validate), and digits past the 4th
    // fractional place ROUND instead of truncating.
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 10_000;
    }
    let (sign, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let (whole_str, frac_str) = match body.split_once('.') {
        Some((w, f)) => (w, f),
        None => (body, ""),
    };
    if (whole_str.is_empty() && frac_str.is_empty())
        || !whole_str.bytes().all(|b| b.is_ascii_digit())
        || !frac_str.bytes().all(|b| b.is_ascii_digit())
    {
        return 0;
    }
    let whole: i64 = if whole_str.is_empty() {
        0
    } else {
        match whole_str.parse() {
            Ok(v) => v,
            Err(_) => return sign.saturating_mul(i64::MAX / 10_000),
        }
    };
    let mut frac_digits: Vec<u8> = frac_str.bytes().map(|b| b - b'0').collect();
    let round_up = frac_digits.get(4).is_some_and(|&d| d >= 5);
    frac_digits.truncate(4);
    while frac_digits.len() < 4 {
        frac_digits.push(0);
    }
    let mut frac: i64 = frac_digits
        .iter()
        .fold(0i64, |acc, &d| acc * 10 + i64::from(d));
    if round_up {
        frac += 1;
    }
    sign.saturating_mul(whole.saturating_mul(10_000).saturating_add(frac))
}

fn ts_or_now(ts: Option<i64>) -> DateTime<Utc> {
    ts.filter(|&v| v > 0)
        .and_then(|v| Utc.timestamp_opt(v, 0).single())
        .unwrap_or_else(Utc::now)
}

fn normalize_json_array_values(val: &Value) -> Vec<Value> {
    match val {
        Value::Array(arr) => arr.clone(),
        Value::String(s) => serde_json::from_str::<Vec<Value>>(s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn normalize_json_string_vec(val: &Value) -> Vec<String> {
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        Value::String(s) => serde_json::from_str::<Vec<String>>(s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Unix seconds → `TIMESTAMPTZ`; `0`, negative, missing, or out-of-range values
/// become `NULL` (never `1970-01-01` and never `NOW()` — a missing timestamp in
/// the source means "unknown", not "just now").
fn ts_opt(ts: Option<i64>) -> Option<DateTime<Utc>> {
    ts.filter(|&v| v > 0)
        .and_then(|v| Utc.timestamp_opt(v, 0).single())
}

/// `ip2long` integer → dotted-quad string (`3232235521` → `"192.168.0.1"`).
/// The original stores `v2_user.last_login_ip` as an INTEGER; PG stores text.
fn ip_int_to_dotted(v: i64) -> String {
    let u = v as u32;
    format!(
        "{}.{}.{}.{}",
        (u >> 24) & 0xff,
        (u >> 16) & 0xff,
        (u >> 8) & 0xff,
        u & 0xff
    )
}

/// Normalizes a legacy `last_login_ip` cell: dotted-quad string passes through,
/// integer (`ip2long`) converts to dotted-quad, empty/zero/garbage → `None`.
fn normalize_last_login_ip(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() || t == "0" {
                None
            } else {
                Some(t.to_string())
            }
        }
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v != 0).map(ip_int_to_dotted),
        _ => None,
    }
}

/// JSON array of integers (accepts an array of numbers/numeric strings, or a
/// JSON-encoded string of the same); anything else → empty vec.
fn normalize_json_i64_vec(val: &Value) -> Vec<i64> {
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.trim().parse::<i64>().ok(),
                _ => None,
            })
            .collect(),
        Value::String(s) => serde_json::from_str::<Value>(s)
            .map(|parsed| normalize_json_i64_vec(&parsed))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Normalizes a nullable JSONB cell: JSON `null` / missing → `None` (SQL NULL).
/// A string cell is parsed as JSON when it parses (legacy string-encoded JSON);
/// an unparseable string is kept verbatim as a JSON string so no data is lost.
fn normalize_json_nullable(val: &Value) -> Option<Value> {
    match val {
        Value::Null => None,
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) => Some(parsed),
            Err(_) => Some(Value::String(s.clone())),
        },
        other => Some(other.clone()),
    }
}

/// Accepts a JSON bool, a 0/1 integer, or a `"true"`/`"false"`/`"1"`/`"0"`
/// string. The original stores several boolean-ish columns as tinyint
/// (`v2_gift_card_template.status`, `v2_invite_code.status`), so the
/// transformer may emit 0/1 where the bundle schema says bool.
fn de_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Value::deserialize(deserializer)?;
    Ok(match v {
        Value::Bool(b) => b,
        Value::Number(n) => n.as_i64().map(|i| i != 0).unwrap_or(false),
        Value::String(s) => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
        }
        _ => false,
    })
}

/// Order period keys, new (`monthly`, …) and legacy (`month_price`, …).
/// Mirrors `Plan::LEGACY_PERIOD_MAPPING` + `PlanService::getPeriodKey`:
/// a legacy key maps to its new key, a new key passes through, anything
/// else is unknown (`None`) — an order period must never be guessed, because
/// it drives money and plan logic.
const NEW_PERIODS: [&str; 8] = [
    "monthly",
    "quarterly",
    "half_yearly",
    "yearly",
    "two_yearly",
    "three_yearly",
    "onetime",
    "reset_traffic",
];
const LEGACY_PERIOD_MAP: [(&str, &str); 8] = [
    ("month_price", "monthly"),
    ("quarter_price", "quarterly"),
    ("half_year_price", "half_yearly"),
    ("year_price", "yearly"),
    ("two_year_price", "two_yearly"),
    ("three_year_price", "three_yearly"),
    ("onetime_price", "onetime"),
    ("reset_price", "reset_traffic"),
];

pub fn normalize_period(raw: &str) -> Option<String> {
    let t = raw.trim();
    if NEW_PERIODS.contains(&t) {
        return Some(t.to_string());
    }
    LEGACY_PERIOD_MAP
        .iter()
        .find(|(legacy, _)| *legacy == t)
        .map(|(_, new)| new.to_string())
}

/// Coupon `limit_period` list, with `PlanService::getPeriodKey` semantics:
/// legacy keys map to new keys, unknown entries pass through unchanged (a
/// filter value that never matches is harmless, unlike an order period).
fn normalize_period_list(val: &Value) -> Vec<String> {
    let items: Vec<String> = match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Value::String(s) => serde_json::from_str::<Vec<String>>(s).unwrap_or_default(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .map(|p| normalize_period(&p).unwrap_or(p))
        .collect()
}

/// Percent (0–100) → basis points (100 = 1.00%). Used for the payment
/// handling-fee percent and the machine CPU percent.
fn percent_to_bps(percent: f64) -> i32 {
    (percent * 100.0).round().clamp(0.0, 10_000.0) as i32
}

/// Decimal multiplier (e.g. `1.5`) → basis points (×10000). Used for the
/// stat `server_rate` and the gift-card `multiplier_applied`.
fn decimal_to_bps(value: f64) -> i64 {
    // D-L2: NaN/inf must not saturate into a plausible rate.
    if !value.is_finite() {
        return 0;
    }
    (value * 10_000.0).round().clamp(-9.0e18, 9.0e18) as i64
}

/// Truncates a string to `max_chars` CHARACTERS (PG `VARCHAR(n)` counts
/// characters, not bytes). Returns the value and whether it was cut. The
/// assessment's rule for over-long strings is truncate + report, never fail
/// the batch; call sites count the `true` case in `strings_truncated`.
fn truncate_varchar(s: &str, max_chars: usize) -> (String, bool) {
    if s.chars().count() <= max_chars {
        return (s.to_string(), false);
    }
    (s.chars().take(max_chars).collect(), true)
}

/// Calendar-month subtraction, clamping the day to the target month's
/// last day (2026-03-31 minus 1 month is 2026-02-28). Month arithmetic
/// is done on the Asia/Shanghai wall clock, matching the exporter
/// (`tools/migrate/export_mysql.py`) and the original PHP
/// `strtotime('-N month', $now)` (app timezone Asia/Shanghai); the
/// result is stored in UTC. Clamping is deliberate, not PHP's overflow
/// (Mar 31 − 1 month → Mar 3): clamping keeps MORE rows, which is the
/// safe direction for retention cutoffs.
fn sub_calendar_months(dt: DateTime<Utc>, months: u32) -> DateTime<Utc> {
    let local = dt.with_timezone(&CST);
    let capped_months = months.min(1200);
    let total_months =
        (local.year() as i64) * 12 + (local.month0() as i64) - i64::from(capped_months);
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

/// One retention cutoff for one kind (R-M10 — ONE definition, anchored
/// at export time except `stat_users`, anchored at the dump's latest
/// `record_at`). `None` means keep-all: no row of the kind is skipped.
/// Precedence:
/// 1. the manifest's entry for the kind (`bundle.retention_cutoffs`,
///    computed by the exporter — at export start, `stat_users`
///    dump-anchored) — an explicit `null`
///    is keep-all (BJ-L1: a `--*-days 0` export kept everything, so
///    the importer must too), an exact epoch is consumed verbatim, so
///    the importer can never drop a row the exporter kept;
/// 2. the same calendar-month rule anchored at the manifest's
///    `exported_at` (manifests without an entry for the kind);
/// 3. import time (manifest-less v1 path only — the old behaviour).
fn retention_cutoff(
    bundle: &LegacyMigrationBundle,
    kind: &str,
    months: u32,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match bundle.retention_cutoffs.get(kind) {
        // Explicit null: the exporter said keep all.
        Some(None) => return None,
        Some(Some(epoch)) => {
            if let Some(dt) = DateTime::from_timestamp(*epoch, 0) {
                return Some(dt);
            }
            // Unrepresentable epoch: fall through to the derived rule
            // (the pre-BJ-L1 behaviour for a corrupt manifest value).
        }
        // Absent key: old manifest said nothing — fallback below.
        None => {}
    }
    if let Some(exported) = bundle.exported_at_epoch
        && let Some(dt) = DateTime::from_timestamp(exported, 0)
    {
        return Some(sub_calendar_months(dt, months));
    }
    Some(sub_calendar_months(now, months))
}

/// Per-user and per-server stats have different exporter retention
/// windows: `stat_users` is deliberately limited to the most recent
/// 7 days, while `stat_servers` keeps 2 months. Resolve each kind's
/// manifest cutoff independently; sharing the stat_users cutoff here
/// silently discarded most of the exported server history.
fn stat_retention_cutoffs(
    bundle: &LegacyMigrationBundle,
    now: DateTime<Utc>,
) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    (
        // Round-4 T6 (D4-L4): the fallback for stat_users is the
        // documented 7-day window, not 2 months. An explicit
        // manifest cutoff (incl. keep-all null) still wins inside
        // retention_cutoff_hours.
        retention_cutoff_hours(bundle, "stat_users", 24 * 7, now),
        retention_cutoff(bundle, "stat_servers", 2, now),
    )
}

/// Same as `retention_cutoff`, but the rule is an hour count (machine
/// load history: the original's heartbeat keeps 24h). An explicit
/// manifest `null` is keep-all here too (BJ-L1).
fn retention_cutoff_hours(
    bundle: &LegacyMigrationBundle,
    kind: &str,
    hours: i64,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match bundle.retention_cutoffs.get(kind) {
        Some(None) => return None,
        Some(Some(epoch)) => {
            if let Some(dt) = DateTime::from_timestamp(*epoch, 0) {
                return Some(dt);
            }
        }
        None => {}
    }
    if let Some(exported) = bundle.exported_at_epoch
        && let Some(dt) = DateTime::from_timestamp(exported, 0)
    {
        return Some(dt - chrono::Duration::hours(hours));
    }
    Some(now - chrono::Duration::hours(hours))
}

/// Parses `v2_stat.transfer_used_total`: the original stores it as a
/// VARCHAR(32) holding a plain integer string. Returns the value and whether
/// the cell was unparseable (imported as 0 and counted).
fn parse_transfer_used_total(val: &Value) -> (i64, bool) {
    match val {
        Value::Null => (0, false),
        Value::Number(n) => match n.as_i64() {
            Some(v) => (v, false),
            None => (0, true),
        },
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                (0, false)
            } else {
                match t.parse::<i64>() {
                    Ok(v) => (v, false),
                    Err(_) => (0, true),
                }
            }
        }
        _ => (0, true),
    }
}

/// The original's manual-settlement marker (`m8`): `callback_no` is exactly
/// `manual_operation`, or `manual_operation-dup-<id>` (with an optional
/// `-<seq>` tail, the shape the m2 dedup rewrite produces).
fn is_manual_callback(cb: &str) -> bool {
    if cb == "manual_operation" {
        return true;
    }
    let Some(rest) = cb.strip_prefix("manual_operation-dup-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let is_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match (parts.next(), parts.next(), parts.next()) {
        (Some(a), None, None) => is_digits(a),
        (Some(a), Some(b), None) => is_digits(a) && is_digits(b),
        _ => false,
    }
}

/// Splits an order `callback_no` into `(manual_paid, stored_callback_no)`,
/// mirroring migration `20261201000008`: manual rows get `manual_paid = TRUE`
/// and `callback_no = NULL` (otherwise two manual settlements on one channel
/// collide on `uq_v2_order_payment_callback`).
fn split_manual_callback(cb: Option<String>) -> (bool, Option<String>) {
    match cb {
        Some(s) if is_manual_callback(&s) => (true, None),
        other => (false, other),
    }
}

/// Validates a `record_type` cell (`d` day / `m` month; the only values the
/// original ever writes). Anything else is an unknown enum → loud failure.
fn validate_record_type(kind: &str, id: i64, raw: &Option<String>) -> AppResult<String> {
    let t = raw.as_deref().unwrap_or("d").trim().to_ascii_lowercase();
    if t == "d" || t == "m" {
        Ok(t)
    } else {
        Err(AppError::validation(format!(
            "{kind} id={id} 的 record_type 非法：{t:?}（只允许 'd' 或 'm'，导入已中止）"
        )))
    }
}

/// R3 P1-9 (D3-M1): fold stat rows sharing the target unique key
/// into one row, summing the counters. The old importer upserted
/// per id only, so a normal legacy dataset with e.g. 'D' and 'd'
/// rows for the same day (case-folded to the same key) aborted
/// the WHOLE import transaction on the unique constraint. The
/// exporter already aggregates stat_users; this covers
/// stats/stat_servers and hand-made bundles for all three.
/// Rows with a missing record_at are never merged (they are
/// skipped+counted by the caller, R3 D3-M6). Returns
/// (rows, merged_count, unparseable_transfer_count).
fn aggregate_stats(rows: &[LegacyStatRecord]) -> (Vec<LegacyStatRecord>, usize, usize) {
    use std::collections::HashMap;
    let mut order: Vec<(String, i64)> = Vec::new();
    let mut map: HashMap<(String, i64), LegacyStatRecord> = HashMap::new();
    let mut passthrough: Vec<LegacyStatRecord> = Vec::new();
    let (mut merged, mut unparseable) = (0usize, 0usize);
    for row in rows {
        let Some(record_at) = row.record_at.filter(|v| *v > 0) else {
            passthrough.push(row.clone());
            continue;
        };
        let rtype = row
            .record_type
            .as_deref()
            .unwrap_or("d")
            .trim()
            .to_ascii_lowercase();
        let key = (rtype.clone(), record_at);
        let (transfer, bad) = parse_transfer_used_total(&row.transfer_used_total);
        if bad {
            unparseable += 1;
        }
        match map.get_mut(&key) {
            None => {
                let mut rec = row.clone();
                rec.record_type = Some(rtype);
                rec.transfer_used_total = json!(transfer);
                order.push(key.clone());
                map.insert(key, rec);
            }
            Some(acc) => {
                merged += 1;
                acc.id = acc.id.min(row.id);
                macro_rules! sum {
                    ($f:ident) => {
                        acc.$f = Some(acc.$f.unwrap_or(0).saturating_add(row.$f.unwrap_or(0)))
                    };
                }
                sum!(order_count);
                sum!(order_total);
                sum!(commission_count);
                sum!(commission_total);
                sum!(paid_count);
                sum!(paid_total);
                sum!(register_count);
                sum!(invite_count);
                let prev = parse_transfer_used_total(&acc.transfer_used_total).0;
                acc.transfer_used_total = json!(prev.saturating_add(transfer));
            }
        }
    }
    let mut out: Vec<LegacyStatRecord> = order.iter().filter_map(|k| map.remove(k)).collect();
    out.extend(passthrough);
    (out, merged, unparseable)
}

fn aggregate_stat_users(rows: &[LegacyStatUserRecord]) -> (Vec<LegacyStatUserRecord>, usize) {
    use std::collections::HashMap;
    type Key = (i64, i64, String, i64);
    let mut order: Vec<Key> = Vec::new();
    let mut map: HashMap<Key, LegacyStatUserRecord> = HashMap::new();
    let mut passthrough: Vec<LegacyStatUserRecord> = Vec::new();
    let mut merged = 0usize;
    for row in rows {
        let Some(record_at) = row.record_at.filter(|v| *v > 0) else {
            passthrough.push(row.clone());
            continue;
        };
        let rtype = row
            .record_type
            .as_deref()
            .unwrap_or("d")
            .trim()
            .to_ascii_lowercase();
        let rate_bps = row
            .server_rate_bps
            .or_else(|| row.server_rate.map(decimal_to_bps))
            .unwrap_or(10_000);
        let key = (row.user_id, rate_bps, rtype.clone(), record_at);
        match map.get_mut(&key) {
            None => {
                let mut rec = row.clone();
                rec.record_type = Some(rtype);
                rec.server_rate_bps = Some(rate_bps);
                order.push(key.clone());
                map.insert(key, rec);
            }
            Some(acc) => {
                merged += 1;
                acc.id = acc.id.min(row.id);
                acc.u = Some(acc.u.unwrap_or(0).saturating_add(row.u.unwrap_or(0)));
                acc.d = Some(acc.d.unwrap_or(0).saturating_add(row.d.unwrap_or(0)));
            }
        }
    }
    let mut out: Vec<LegacyStatUserRecord> = order.iter().filter_map(|k| map.remove(k)).collect();
    out.extend(passthrough);
    (out, merged)
}

fn aggregate_stat_servers(rows: &[LegacyStatServerRecord]) -> (Vec<LegacyStatServerRecord>, usize) {
    use std::collections::HashMap;
    type Key = (i64, String, String, i64);
    let mut order: Vec<Key> = Vec::new();
    let mut map: HashMap<Key, LegacyStatServerRecord> = HashMap::new();
    let mut passthrough: Vec<LegacyStatServerRecord> = Vec::new();
    let mut merged = 0usize;
    for row in rows {
        let Some(record_at) = row.record_at.filter(|v| *v > 0) else {
            passthrough.push(row.clone());
            continue;
        };
        let rtype = row
            .record_type
            .as_deref()
            .unwrap_or("d")
            .trim()
            .to_ascii_lowercase();
        // server_type is truncated to VARCHAR(32) at insert; key on
        // the stored form so truncation collisions merge too.
        let server_type = truncate_varchar(&row.server_type, 32).0;
        let key = (row.server_id, server_type.clone(), rtype.clone(), record_at);
        match map.get_mut(&key) {
            None => {
                let mut rec = row.clone();
                rec.record_type = Some(rtype);
                rec.server_type = server_type;
                order.push(key.clone());
                map.insert(key, rec);
            }
            Some(acc) => {
                merged += 1;
                acc.id = acc.id.min(row.id);
                acc.u = Some(acc.u.unwrap_or(0).saturating_add(row.u.unwrap_or(0)));
                acc.d = Some(acc.d.unwrap_or(0).saturating_add(row.d.unwrap_or(0)));
            }
        }
    }
    let mut out: Vec<LegacyStatServerRecord> = order.iter().filter_map(|k| map.remove(k)).collect();
    out.extend(passthrough);
    (out, merged)
}

/// Probes `-dup-<id>` / `-dup-<id>-<seq>` suffixes (the m2 dedup rule)
/// until the candidate is free in `taken`. `base` is truncated so the
/// candidate fits `max_len` characters. `key` maps a candidate string to
/// the lookup key (a plain code, or a `(payment_id, callback_no)` pair).
fn probe_dedup_candidate<K, F>(
    base: &str,
    id: i64,
    max_len: usize,
    key: F,
    taken: &HashMap<K, i64>,
) -> String
where
    K: Eq + std::hash::Hash,
    F: Fn(&str) -> K,
{
    let mut seq: i64 = 0;
    loop {
        let suffix = if seq == 0 {
            format!("-dup-{id}")
        } else {
            format!("-dup-{id}-{seq}")
        };
        let keep = max_len.saturating_sub(suffix.chars().count());
        let candidate: String = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
        // A candidate owned by this very row (`id`) is free: on re-import
        // the row already holds its rewritten value, and probing past it
        // would rewrite it again on every run (no idempotency).
        if taken.get(&key(&candidate)).is_none_or(|&owner| owner == id) {
            return candidate;
        }
        seq += 1;
    }
}

fn invalid_enum(kind: &str, id: i64, field: &str, value: &str) -> AppError {
    AppError::validation(format!(
        "{kind} id={id} 的 {field} 非法：{value:?}（未知枚举值，导入已中止，请修正 bundle）"
    ))
}

// =============================================================================
// Store Trait & PostgreSQL + Redis Implementation
// =============================================================================

pub trait OpsCliStore: Send + Sync {
    fn run_db_migrations(&self) -> BoxFuture<'_, AppResult<()>>;

    fn install_admin<'a>(
        &'a self,
        req: InstallAdminRequest,
    ) -> BoxFuture<'a, AppResult<InstallAdminOutcome>>;

    fn find_user_by_email<'a>(&'a self, email: &'a str) -> BoxFuture<'a, AppResult<Option<User>>>;

    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        password_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>>;

    fn rotate_all_user_credentials(&self) -> BoxFuture<'_, AppResult<Vec<String>>>;

    fn clear_inactive_users(&self) -> BoxFuture<'_, AppResult<u64>>;

    fn list_all_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>>;

    fn get_cache_i64<'a>(&'a self, key: &'a str) -> BoxFuture<'a, AppResult<Option<i64>>>;
    fn delete_cache_key<'a>(&'a self, key: &'a str) -> BoxFuture<'a, AppResult<()>>;

    fn import_legacy_bundle(
        &self,
        bundle: LegacyMigrationBundle,
        settings_to_save: Vec<(String, Option<String>, bool)>,
        force: bool,
    ) -> BoxFuture<'_, AppResult<MigrateSummary>>;
}

#[derive(Clone)]
pub struct PgRedisOpsCliStore {
    db: PgPool,
    migration_database_url: Option<String>,
    redis: RuntimeRedisCache,
}

impl PgRedisOpsCliStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self {
            db,
            migration_database_url: None,
            redis,
        }
    }

    pub fn with_migration_database_url(mut self, url: Option<String>) -> Self {
        self.migration_database_url = url;
        self
    }
}

/// D-M23 bundle-internal uniqueness preflight. The exporter
/// quarantines duplicates, so a bundle that still contains them is
/// hand-made or corrupt; failing here (before any write, with
/// counts) beats aborting mid-import on a bare unique violation.
/// Only keys the importer cannot rewrite are checked; rewritable
/// keys (coupon code, callback_no) keep their existing dedup.
/// Round-29 D29-P2-1 (`round29_email_domain_ascii`):
/// chosen side = BOTH sides reject non-ASCII-LDH email
/// domains in migration bundles (verify.py has no WHATWG
/// domainToASCII; IDN must arrive as punycode xn--...).
/// No-'@'/empty keep prior semantics.
fn email_domain_ascii_ldh_round29(raw: &str) -> bool {
    let text = raw.trim();
    let Some((_, domain)) = text.rsplit_once('@') else {
        return true;
    };
    let domain = domain.trim();
    if domain.is_empty() || domain.len() > 253 {
        return false;
    }
    domain.split('.').all(|label| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn validate_bundle_uniqueness(bundle: &LegacyMigrationBundle) -> AppResult<()> {
    use std::collections::HashSet;
    let mut problems: Vec<String> = Vec::new();
    macro_rules! check_ids {
        ($kind:expr, $rows:expr) => {{
            let mut seen: HashSet<i64> = HashSet::new();
            let mut dup = 0usize;
            let mut non_positive = 0usize;
            for row in $rows {
                if row.id <= 0 {
                    non_positive += 1;
                }
                if !seen.insert(row.id) {
                    dup += 1;
                }
            }
            if dup > 0 {
                problems.push(format!("{} 重复 id {} 个", $kind, dup));
            }
            if non_positive > 0 {
                problems.push(format!("{} 非正 id {} 个", $kind, non_positive));
            }
        }};
    }
    // R3 P1-11 (D3-M3): EVERY kind with preserved ids is checked.
    // The old list covered 9 kinds; the other 18 silently
    // last-won on duplicate ids while the summary double-counted.
    check_ids!("server_groups", &bundle.server_groups);
    check_ids!("server_routes", &bundle.server_routes);
    check_ids!("server_machines", &bundle.server_machines);
    check_ids!("plans", &bundle.plans);
    check_ids!("servers", &bundle.servers);
    check_ids!("payments", &bundle.payments);
    check_ids!("coupons", &bundle.coupons);
    check_ids!("invite_codes", &bundle.invite_codes);
    check_ids!("orders", &bundle.orders);
    check_ids!("tickets", &bundle.tickets);
    check_ids!("ticket_messages", &bundle.ticket_messages);
    check_ids!("commission_logs", &bundle.commission_logs);
    check_ids!("gift_card_templates", &bundle.gift_card_templates);
    check_ids!("gift_card_codes", &bundle.gift_card_codes);
    check_ids!("gift_card_usages", &bundle.gift_card_usages);
    check_ids!("notices", &bundle.notices);
    check_ids!("knowledge", &bundle.knowledge);
    check_ids!("mail_templates", &bundle.mail_templates);
    check_ids!("subscribe_templates", &bundle.subscribe_templates);
    check_ids!("mail_logs", &bundle.mail_logs);
    check_ids!("stats", &bundle.stats);
    check_ids!("stat_users", &bundle.stat_users);
    check_ids!("stat_servers", &bundle.stat_servers);
    check_ids!("traffic_reset_logs", &bundle.traffic_reset_logs);
    check_ids!("admin_audit_logs", &bundle.admin_audit_logs);
    check_ids!("access_tokens", &bundle.access_tokens);
    check_ids!("machine_load_history", &bundle.machine_load_history);
    // Unique-key prechecks the importer cannot rewrite. Stat
    // unique keys are NOT rejected here: the importer aggregates
    // same-key rows by summing (R3 P1-9). Template names are
    // checked AFTER the 64-char truncation the importer applies
    // (R3 P1-10), so two long names sharing a 64-char prefix are
    // caught here with counts instead of aborting mid-import.
    macro_rules! check_keys {
        ($label:expr, $keys:expr) => {{
            let mut seen: HashSet<String> = HashSet::new();
            let mut dup = 0usize;
            for key in $keys {
                if !key.is_empty() && !seen.insert(key) {
                    dup += 1;
                }
            }
            if dup > 0 {
                problems.push(format!("{} {} 个", $label, dup));
            }
        }};
    }
    check_keys!(
        "mail_templates 重复 name(截断后)",
        bundle
            .mail_templates
            .iter()
            .map(|t| truncate_varchar(&t.name, 64).0)
    );
    check_keys!(
        "subscribe_templates 重复 name(截断后)",
        bundle
            .subscribe_templates
            .iter()
            .map(|t| truncate_varchar(&t.name, 64).0)
    );
    // Round-4 T6 (D4-M4): precheck keys use the exact stored form.
    // trade_no is truncated to VARCHAR(36) and bound untrimmed;
    // access tokens are bound verbatim; server type is stored
    // trim+lowercase while code is bound verbatim (only an
    // all-whitespace code becomes NULL). Trimming here produced
    // false positives; missing the lowercase produced aborts.
    check_keys!(
        "orders 重复 trade_no(截断后)",
        bundle
            .orders
            .iter()
            .map(|o| truncate_varchar(&o.trade_no, 36).0)
    );
    check_keys!(
        "access_tokens 重复 token",
        bundle.access_tokens.iter().map(|t| t.token.clone())
    );
    check_keys!(
        "servers 重复 (type,code)",
        bundle.servers.iter().filter_map(|srv| {
            srv.code
                .as_deref()
                .filter(|c| !c.trim().is_empty())
                .map(|c| {
                    format!(
                        "{}\u{1}{c}",
                        crate::models::ServerType::canonical_storage_type_round14(&srv.server_type)
                    )
                })
        })
    );
    // Users: id / normalized email / uuid / token / telegram.
    let mut ids: HashSet<i64> = HashSet::new();
    let mut emails: HashSet<String> = HashSet::new();
    let mut uuids: HashSet<String> = HashSet::new();
    let mut tokens: HashSet<String> = HashSet::new();
    let mut telegrams: HashSet<i64> = HashSet::new();
    let (mut d_id, mut d_email, mut d_uuid, mut d_token, mut d_tg) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut email_too_long = 0usize;
    let mut email_domain_bad = 0usize;
    for u in &bundle.users {
        if let Some(id) = u.id.filter(|i| *i > 0)
            && !ids.insert(id)
        {
            d_id += 1;
        }
        let email = normalize_email(&u.email);
        // Round-4 T6: v2_user.email is VARCHAR(64); a longer
        // normalized email used to abort mid-import on the PG
        // length error instead of failing this precheck.
        if email.chars().count() > 64 {
            email_too_long += 1;
        }
        if !email_domain_ascii_ldh_round29(&u.email) {
            email_domain_bad += 1;
        }
        if !email.is_empty() && !emails.insert(email) {
            d_email += 1;
        }
        // Round-5 U7: normalize via Uuid parse so {braced} and
        // plain forms of the same uuid collide in precheck.
        if let Some(uuid) = u
            .uuid
            .as_deref()
            .map(|v| {
                let trimmed = v.trim();
                Uuid::parse_str(trimmed)
                    .map(|parsed| parsed.to_string())
                    .unwrap_or_else(|_| trimmed.to_ascii_lowercase())
            })
            .filter(|v| !v.is_empty())
            && !uuids.insert(uuid)
        {
            d_uuid += 1;
        }
        if let Some(token) = u
            .token
            .as_deref()
            // Token is stored case-preserved; precheck exact.
            .map(|v| v.trim().to_string())
            .filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            && !tokens.insert(token)
        {
            d_token += 1;
        }
        // Round-7 D7-P1-1: telegram_id <= 0 is unbound (importer
        // nulls it); precheck must not flag duplicates of 0.
        if let Some(tg) = u.telegram_id.filter(|&tg| tg > 0)
            && !telegrams.insert(tg)
        {
            d_tg += 1;
        }
    }
    for (label, count) in [
        ("users email 超过 64 字符", email_too_long),
        (
            "users email 域名非 ASCII LDH（IDN 请用 punycode xn-- 形式）",
            email_domain_bad,
        ),
        ("users 重复 id", d_id),
        ("users 重复 email", d_email),
        ("users 重复 uuid", d_uuid),
        ("users 重复 token", d_token),
        ("users 重复 telegram_id", d_tg),
    ] {
        if count > 0 {
            problems.push(format!("{label} {count} 个"));
        }
    }
    // Round-29 D29-P2-4 (`round29_retention_derived`):
    // retention rows whose kind has no explicit cutoff and
    // no exported_at anchor would be pruned against import
    // time -- unverifiable and silently lossy. Both sides
    // reject; declare retention_cutoffs (null = keep all)
    // or exported_at. Explicit unrepresentable epochs fall
    // through to derivation, so they need the anchor too.
    // Round-30 D30-P2-3 (`round30_anchor_range`): an
    // unrepresentable anchor (v1 exported_at_epoch beyond
    // chrono) must not silently re-anchor at import time.
    if let Some(epoch) = bundle.exported_at_epoch
        && !(-62_167_219_200..=253_402_300_799).contains(&epoch)
    {
        problems.push("exported_at 锚点超出可表示范围".to_string());
    }
    if bundle.exported_at_epoch.is_none() {
        for (kind, count) in [
            ("stat_users", bundle.stat_users.len()),
            ("stat_servers", bundle.stat_servers.len()),
            ("admin_audit_logs", bundle.admin_audit_logs.len()),
            ("machine_load_history", bundle.machine_load_history.len()),
        ] {
            if count == 0 {
                continue;
            }
            let explicit_ok = match bundle.retention_cutoffs.get(kind) {
                Some(None) => true,
                Some(Some(epoch)) => (-62_167_219_200..=253_402_300_799).contains(epoch),
                None => false,
            };
            if !explicit_ok {
                problems.push(format!(
                    "{kind} 有行但无 retention_cutoffs 条目且无 exported_at 锚点"
                ));
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(AppError::validation(format!(
            "bundle 内部存在重复唯一键，导入已中止（请重新导出或修正 bundle）：{}",
            problems.join("；")
        )))
    }
}

impl OpsCliStore for PgRedisOpsCliStore {
    fn run_db_migrations(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            if let Some(ref migration_url) = self.migration_database_url {
                let mig_pool = create_migration_pg_pool(migration_url).await?;
                let mig_res = run_migrations(&mig_pool).await;
                mig_pool.close().await;
                mig_res
            } else {
                run_migrations(&self.db).await
            }
        })
    }

    fn install_admin<'a>(
        &'a self,
        req: InstallAdminRequest,
    ) -> BoxFuture<'a, AppResult<InstallAdminOutcome>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            // Lock the existing user row (if any) so the
            // preserve/promote decision cannot race a concurrent
            // install or admin change.
            let existing: Option<(i64, bool, bool)> = sqlx::query_as(
                "SELECT id, is_admin, banned FROM v2_user WHERE email = $1 FOR UPDATE",
            )
            .bind(&req.email)
            .fetch_optional(&mut *tx)
            .await?;

            // Effective settings: existing values win unless rotating.
            let current: Vec<(String, Option<String>)> = sqlx::query_as(
                "SELECT LOWER(name), value FROM v2_settings \
                 WHERE LOWER(name) IN ('secure_path', 'server_token') FOR UPDATE",
            )
            .fetch_all(&mut *tx)
            .await?;
            let current_of = |key: &str| -> Option<String> {
                current
                    .iter()
                    .find(|(n, _)| n == key)
                    .and_then(|(_, v)| v.clone())
                    .map(|v| v.trim().trim_matches('/').to_string())
                    .filter(|v| !v.is_empty())
            };
            let (secure_path, secure_path_preserved) =
                match (req.rotate_credentials, current_of("secure_path")) {
                    (false, Some(existing)) => (existing, true),
                    _ => (req.secure_path.clone(), false),
                };
            let (server_token, server_token_preserved) =
                match (req.rotate_credentials, current_of("server_token")) {
                    (false, Some(existing)) => (existing, true),
                    _ => (req.server_token.clone(), false),
                };

            let (user_id, created_new_admin, password_changed, promoted_existing) = match existing {
                Some((uid, is_admin, was_banned)) => {
                    if !is_admin && !req.promote_existing {
                        return Err(AppError::validation(format!(
                            "邮箱 {} 已是普通用户，拒绝静默提升为管理员；如确认提升请加 --promote-existing",
                            req.email
                        )));
                    }
                    let promoted = !is_admin;
                    // Password changes only on explicit rotation
                    // or promotion; a plain re-run preserves it.
                    let change_password = req.rotate_credentials || promoted;
                    if change_password {
                        sqlx::query(
                            r#"
                                UPDATE v2_user
                                SET password = $1,
                                    password_algo = NULL,
                                    password_salt = NULL,
                                    is_admin = TRUE,
                                    banned = FALSE,
                                    updated_at = NOW()
                                WHERE id = $2
                                "#,
                        )
                        .bind(&req.password_hash)
                        .bind(uid)
                        .execute(&mut *tx)
                        .await?;
                        // Revoke sessions whenever the password
                        // changes (reset_password does the same;
                        // install previously did not).
                        sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1")
                            .bind(uid)
                            .execute(&mut *tx)
                            .await?;
                        // Round-4 T6: a password reset / promotion
                        // through install also clears admin 2FA —
                        // the old TOTP secret belongs to the old
                        // credential set and would lock the
                        // recovered admin out (or stay valid for a
                        // promoted account that never set it up).
                        sqlx::query(
                            "DELETE FROM v2_admin_two_factor_recovery_codes WHERE user_id = $1",
                        )
                        .bind(uid)
                        .execute(&mut *tx)
                        .await?;
                        sqlx::query("DELETE FROM v2_admin_two_factor WHERE user_id = $1")
                            .bind(uid)
                            .execute(&mut *tx)
                            .await?;
                    } else if was_banned {
                        // Round-4 T6: install is the recovery path;
                        // a banned admin re-running it must end up
                        // usable, not silently still banned.
                        sqlx::query(
                            "UPDATE v2_user SET is_admin = TRUE, banned = FALSE, updated_at = NOW() WHERE id = $1",
                        )
                        .bind(uid)
                        .execute(&mut *tx)
                        .await?;
                        tracing::warn!(user_id = uid, "install_admin unbanned existing admin");
                    }
                    (uid, false, change_password, promoted)
                }
                None => {
                    let (uid,): (i64,) = sqlx::query_as(
                        r#"
                            INSERT INTO v2_user (
                                email, password, password_algo, password_salt,
                                uuid, token, is_admin, is_staff, banned,
                                created_at, updated_at
                            )
                            VALUES ($1, $2, NULL, NULL, $3, $4, TRUE, FALSE, FALSE, NOW(), NOW())
                            RETURNING id
                            "#,
                    )
                    .bind(&req.email)
                    .bind(&req.password_hash)
                    .bind(req.uuid)
                    .bind(&req.token)
                    .fetch_one(&mut *tx)
                    .await?;
                    (uid, true, true, false)
                }
            };

            // Settings in the SAME transaction (F-H7 non-atomicity:
            // previously the password changed first and a settings
            // failure left the admin locked out with no summary).
            sqlx::query(
                r#"
                INSERT INTO v2_settings (name, value, created_at, updated_at)
                SELECT u.name, u.value, NOW(), NOW()
                FROM UNNEST($1::text[], $2::text[]) AS u(name, value)
                ON CONFLICT (LOWER(name))
                DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()
                "#,
            )
            .bind(vec!["secure_path".to_string(), "server_token".to_string()])
            .bind(vec![secure_path.clone(), server_token.clone()])
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(InstallAdminOutcome {
                user_id,
                created_new_admin,
                password_changed,
                promoted_existing,
                secure_path,
                server_token,
                secure_path_preserved,
                server_token_preserved,
            })
        })
    }

    fn find_user_by_email<'a>(&'a self, email: &'a str) -> BoxFuture<'a, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE email = $1")
                .bind(email)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn reset_user_password<'a>(
        &'a self,
        user_id: i64,
        password_hash: &'a str,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            sqlx::query(
                r#"
                UPDATE v2_user
                SET password = $1,
                    password_algo = NULL,
                    password_salt = NULL,
                    updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(password_hash)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;

            sqlx::query("DELETE FROM personal_access_tokens WHERE tokenable_id = $1")
                .bind(user_id)
                .execute(&mut *tx)
                .await?;

            tx.commit().await?;
            Ok(())
        })
    }

    fn rotate_all_user_credentials(&self) -> BoxFuture<'_, AppResult<Vec<String>>> {
        Box::pin(async move {
            const CHUNK_SIZE: i64 = 500;
            let mut last_id: i64 = 0;
            let mut emails = Vec::new();
            // Round-4 T6: snapshot the id ceiling so users who
            // register mid-rotation are not half-included
            // depending on chunk timing.
            let max_id: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM v2_user")
                .fetch_one(&self.db)
                .await?;

            loop {
                let mut tx = self.db.begin().await?;
                let users: Vec<(i64, String)> = sqlx::query_as(
                    "SELECT id, email FROM v2_user WHERE id > $1 AND id <= $3 ORDER BY id ASC LIMIT $2 FOR UPDATE",
                )
                .bind(last_id)
                .bind(CHUNK_SIZE)
                .bind(max_id)
                .fetch_all(&mut *tx)
                .await?;

                if users.is_empty() {
                    tx.rollback().await?;
                    break;
                }

                let mut uids = Vec::with_capacity(users.len());
                let mut uuids = Vec::with_capacity(users.len());
                let mut tokens = Vec::with_capacity(users.len());
                for (uid, email) in users {
                    last_id = uid;
                    uids.push(uid);
                    uuids.push(Uuid::new_v4());
                    tokens.push(random_hex_32());
                    emails.push(email);
                }

                sqlx::query(
                    r#"
                    UPDATE v2_user AS u
                    SET uuid = batch.new_uuid, token = batch.new_token, updated_at = NOW()
                    FROM UNNEST($1::bigint[], $2::uuid[], $3::text[]) AS batch(uid, new_uuid, new_token)
                    WHERE u.id = batch.uid
                    "#,
                )
                .bind(&uids)
                .bind(&uuids)
                .bind(&tokens)
                .execute(&mut *tx)
                .await?;

                tx.commit().await?;
                // D-M28: chunks commit independently; log progress
                // so a mid-rotation failure shows exactly how many
                // users were already rotated (re-running is safe:
                // it simply rotates everyone again).
                tracing::info!(
                    rotated_so_far = emails.len(),
                    "credential rotation chunk committed"
                );
            }

            Ok(emails)
        })
    }

    fn clear_inactive_users(&self) -> BoxFuture<'_, AppResult<u64>> {
        Box::pin(async move {
            // Protect staff/admins, accounts with non-zero balances, and accounts that have any
            // business/financial history (orders, commissions, tickets, gift card usages, or invitees).
            // Round-4 T6: also protect anyone who ever came online
            // (last_online_at) or holds a gift code, and delete in
            // bounded batches instead of one giant DELETE.
            let mut total: u64 = 0;
            loop {
                let res = sqlx::query(
                    r#"
                    DELETE FROM v2_user u
                    WHERE u.id IN (
                        SELECT cand.id FROM v2_user cand
                        WHERE cand.created_at < NOW() - INTERVAL '30 days'
                          AND cand.balance_debt = 0
                          AND cand.commission_debt = 0
                          AND cand.plan_id IS NULL
                          AND cand.transfer_enable = 0
                          AND (cand.expired_at IS NULL OR cand.expired_at = TO_TIMESTAMP(0))
                          AND cand.last_login_at IS NULL
                          AND cand.last_online_at IS NULL
                          AND cand.is_admin = FALSE
                          AND cand.is_staff = FALSE
                          AND cand.balance = 0
                          AND cand.commission_balance = 0
                          AND NOT EXISTS (SELECT 1 FROM v2_order o WHERE o.user_id = cand.id)
                          AND NOT EXISTS (
                              SELECT 1 FROM v2_commission_log c
                              WHERE c.user_id = cand.id OR c.invite_user_id = cand.id
                          )
                          AND NOT EXISTS (SELECT 1 FROM v2_ticket t WHERE t.user_id = cand.id)
                          AND NOT EXISTS (SELECT 1 FROM v2_gift_card_usage g WHERE g.user_id = cand.id)
                          AND NOT EXISTS (SELECT 1 FROM v2_gift_card_code gc WHERE gc.user_id = cand.id)
                          AND NOT EXISTS (SELECT 1 FROM v2_user invited WHERE invited.invite_user_id = cand.id)
                          AND NOT EXISTS (SELECT 1 FROM v2_user child WHERE child.parent_id = cand.id)
                          AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.user_id = cand.id)
                        ORDER BY cand.id
                        LIMIT 1000
                    )
                    "#,
                )
                .execute(&self.db)
                .await?;
                let n = res.rows_affected();
                total += n;
                if n < 1000 {
                    break;
                }
            }
            Ok(total)
        })
    }

    fn list_all_servers(&self) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let rows: Vec<Server> =
                sqlx::query_as("SELECT * FROM v2_server ORDER BY sort ASC NULLS LAST, id ASC")
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows)
        })
    }

    fn get_cache_i64<'a>(&'a self, key: &'a str) -> BoxFuture<'a, AppResult<Option<i64>>> {
        Box::pin(async move {
            if let Some(raw) = self.redis.get_string(key).await
                && let Ok(v) = raw.trim().parse::<i64>()
            {
                return Ok(Some(v));
            }
            if let Some((_, id_str)) = key.rsplit_once("_LAST_CHECK_AT_")
                && let Ok(server_id) = id_str.parse::<i64>()
            {
                let ts: Option<Option<i64>> = sqlx::query_scalar(
                    "SELECT last_check_at FROM v2_server_runtime_state WHERE server_id = $1",
                )
                .bind(server_id)
                .fetch_optional(&self.db)
                .await?;
                return Ok(ts.flatten());
            }
            Ok(None)
        })
    }

    fn delete_cache_key<'a>(&'a self, key: &'a str) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            self.redis.del(key).await;
            if let Some((_, id_str)) = key.rsplit_once("_LAST_CHECK_AT_")
                && let Ok(server_id) = id_str.parse::<i64>()
            {
                sqlx::query(
                    "UPDATE v2_server_runtime_state SET last_check_at = NULL, updated_at = NOW() WHERE server_id = $1",
                )
                .bind(server_id)
                .execute(&self.db)
                .await?;
            }
            Ok(())
        })
    }

    fn import_legacy_bundle(
        &self,
        bundle: LegacyMigrationBundle,
        settings_to_save: Vec<(String, Option<String>, bool)>,
        force: bool,
    ) -> BoxFuture<'_, AppResult<MigrateSummary>> {
        Box::pin(async move {
            let mut tx = self.db.begin().await?;
            let mut summary = MigrateSummary::default();
            // Round-6 V7 (D6-L5): protected settings never import
            // from a bundle (auth/update switches are operator
            // decisions on the target, not migration data).
            let settings_to_save: Vec<(String, Option<String>, bool)> = settings_to_save
                .into_iter()
                .filter(|(name, _, _)| {
                    // D7-P2-1: single source of truth.
                    let protected = crate::services::admin::is_protected_config_key(name);
                    if protected {
                        summary.settings_protected_skipped += 1;
                    }
                    !protected
                })
                .collect();

            // M25: one supervised transaction. The pool's 25s
            // statement / 30s idle-in-transaction timeouts would kill
            // a large legitimate import mid-flight (Rust-side row
            // processing between statements counts as idle), so both
            // are lifted for THIS transaction only; lock waits stay
            // bounded so the import fails fast instead of queueing
            // behind live traffic. An advisory lock refuses a second
            // concurrent import (whose setval calls would race).
            sqlx::raw_sql(
                "SET LOCAL statement_timeout = '0'; \
                 SET LOCAL idle_in_transaction_session_timeout = '0'; \
                 SET LOCAL lock_timeout = '30s';",
            )
            .execute(&mut *tx)
            .await?;
            let import_lock: bool = sqlx::query_scalar(
                "SELECT pg_try_advisory_xact_lock(hashtext('xboard-legacy-import'))",
            )
            .fetch_one(&mut *tx)
            .await?;
            if !import_lock {
                return Err(AppError::validation(
                    "已有另一个数据导入正在运行，请等待其完成后再导入",
                ));
            }

            // M23/M25 guardrails + round-2 R4 (D-H3/D-M17/D-M18):
            //  - Offline check: live API connections mean the panel
            //    is still serving. The CLI shares the panel's
            //    application_name and pool config, so the guard
            //    must exclude THIS process's own pool connections
            //    (D-H3: previously the CLI counted itself and a
            //    fresh-DB import always demanded --force). We
            //    briefly hold every idle connection of our own
            //    pool and exclude their backend pids; connections
            //    of any OTHER process still count. A connection
            //    our own process holds elsewhere cannot be
            //    identified and counts conservatively.
            //  - Re-import guard: overlapping rows, existing
            //    orders/balances, or pre-existing rows in
            //    bundle-covered tables that the bundle does not
            //    contain (a force import is a MERGE that retains
            //    them, D-M19) require explicit `--force`.
            //  - Guard queries fail CLOSED: an error aborts the
            //    import instead of reading as "no activity".
            let mut own_pool_conns = Vec::new();
            let mut own_pids: Vec<i32> = Vec::new();
            while let Some(mut conn) = self.db.try_acquire() {
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut *conn)
                    .await?;
                own_pids.push(pid);
                own_pool_conns.push(conn);
                if own_pool_conns.len() >= 64 {
                    break;
                }
            }
            // The CLI process itself also holds one pool connection
            // permanently for the WS outbox PgListener (spawned in
            // CoreContext::bootstrap); it is never idle in the pool,
            // so try_acquire above cannot exclude it and an empty-DB
            // import still counted 1 "panel" connection (staging
            // round-2 validation, 2026-12-28). Exclude LISTEN
            // sessions: a genuinely running panel is still detected
            // through its regular pool connections.
            // R3 P1-13 (D3-M5): the connection count itself is
            // taken AFTER the table locks below (see there). The
            // old order counted first, so a panel starting between
            // the count and the lock was waved through to read the
            // pre-import snapshot; and `query NOT ILIKE` silently
            // excluded rows whose query text is NULL.

            let bundle_user_ids: Vec<i64> = bundle
                .users
                .iter()
                .filter_map(|u| u.id)
                .filter(|id| *id > 0)
                .collect();
            let bundle_user_emails: Vec<String> = bundle
                .users
                .iter()
                .map(|u| u.email.trim().to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect();
            let bundle_order_ids: Vec<i64> = bundle
                .orders
                .iter()
                .map(|o| o.id)
                .filter(|id| *id > 0)
                .collect();

            // D-M17 TOCTOU: lock every table this import writes in
            // SHARE ROW EXCLUSIVE mode (blocks concurrent writers,
            // allows readers) BEFORE the activity counts, so the
            // counts and the writes see the same target. This also
            // closes the setval race (D-M21): no panel transaction
            // can insert while sequences are reset. Lock waits are
            // bounded by the 30s lock_timeout set above; on a live
            // panel a --force import therefore pauses writes for
            // its duration -- it is an offline operation.
            sqlx::raw_sql(
                "LOCK TABLE v2_settings, v2_server_group, v2_server_route, \
                 v2_server_machine, v2_server_machine_load_history, v2_plan, \
                 v2_server, v2_server_runtime_state, v2_user, v2_payment, \
                 v2_coupon, v2_order, v2_order_payment_attempt, \
                 v2_order_open_snapshot, v2_order_clawback, \
                 v2_payment_reconciliation, v2_commission_log, \
                 v2_gift_card_template, v2_gift_card_code, v2_gift_card_usage, \
                 v2_ticket, v2_ticket_message, v2_invite_code, v2_notice, \
                 v2_knowledge, v2_mail_templates, v2_subscribe_templates, \
                 v2_mail_log, v2_stat, v2_stat_user, v2_stat_server, \
                 v2_traffic_reset_logs, v2_admin_audit_log, \
                 personal_access_tokens IN SHARE ROW EXCLUSIVE MODE",
            )
            .execute(&mut *tx)
            .await?;

            // R3 P1-13: count live panel connections now that the
            // write locks are held — a panel that started during
            // the guard setup is counted, and its writes queue
            // behind the import instead of interleaving. NULL
            // query text counts as a connection (COALESCE), only a
            // proven LISTEN session is excluded. Own pool
            // connections stay held (hence excluded by pid) until
            // the count is done.
            let api_connections: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity \
                 WHERE datname = current_database() \
                   AND pid <> pg_backend_pid() \
                   AND pid <> ALL($1) \
                   AND application_name = 'xboard-rust' \
                   AND COALESCE(query, '') NOT ILIKE 'LISTEN %'",
            )
            .bind(&own_pids)
            .fetch_one(&mut *tx)
            .await?;
            drop(own_pool_conns);

            let overlap_users: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM v2_user \
                 WHERE id = ANY($1) OR LOWER(email) = ANY($2)",
            )
            .bind(&bundle_user_ids)
            .bind(&bundle_user_emails)
            .fetch_one(&mut *tx)
            .await?;
            let overlap_orders: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM v2_order WHERE id = ANY($1)")
                    .bind(&bundle_order_ids)
                    .fetch_one(&mut *tx)
                    .await?;
            let existing_orders: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM v2_order")
                .fetch_one(&mut *tx)
                .await?;
            let nonzero_balance_users: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM v2_user WHERE balance <> 0 OR commission_balance <> 0",
            )
            .fetch_one(&mut *tx)
            .await?;
            // D-M18/D-M19: rows already in bundle-covered tables
            // that this bundle does not contain. Under --force they
            // are RETAINED (merge, not restore); without --force
            // their presence means the target is not fresh.
            // Round-4 T6 (D4-M5): retained counts EVERY
            // bundle-covered id table, not just 10. Settings are
            // the one exclusion: install seeds defaults, so
            // counting them would block every fresh import;
            // sensitive setting overwrites are counted separately
            // at write time instead.
            let retained_rows: i64 = sqlx::query_scalar(
                "SELECT \
                   (SELECT COUNT(*) FROM v2_user WHERE id <> ALL($1)) \
                 + (SELECT COUNT(*) FROM v2_order WHERE id <> ALL($2)) \
                 + (SELECT COUNT(*) FROM v2_plan WHERE id <> 0 AND id <> ALL($3)) \
                 + (SELECT COUNT(*) FROM v2_server WHERE id <> ALL($4)) \
                 + (SELECT COUNT(*) FROM v2_payment WHERE id <> ALL($5)) \
                 + (SELECT COUNT(*) FROM v2_coupon WHERE id <> ALL($6)) \
                 + (SELECT COUNT(*) FROM v2_ticket WHERE id <> ALL($7)) \
                 + (SELECT COUNT(*) FROM v2_gift_card_template WHERE id <> ALL($8)) \
                 + (SELECT COUNT(*) FROM v2_gift_card_code WHERE id <> ALL($9)) \
                 + (SELECT COUNT(*) FROM v2_commission_log WHERE id <> ALL($10)) \
                 + (SELECT COUNT(*) FROM v2_server_group WHERE id <> ALL($11)) \
                 + (SELECT COUNT(*) FROM v2_server_route WHERE id <> ALL($12)) \
                 + (SELECT COUNT(*) FROM v2_server_machine WHERE id <> ALL($13)) \
                 + (SELECT COUNT(*) FROM v2_server_machine_load_history WHERE id <> ALL($14)) \
                 + (SELECT COUNT(*) FROM v2_invite_code WHERE id <> ALL($15)) \
                 + (SELECT COUNT(*) FROM v2_gift_card_usage WHERE id <> ALL($16)) \
                 + (SELECT COUNT(*) FROM v2_ticket_message WHERE id <> ALL($17)) \
                 + (SELECT COUNT(*) FROM v2_notice WHERE id <> ALL($18)) \
                 + (SELECT COUNT(*) FROM v2_knowledge WHERE id <> ALL($19)) \
                 + (SELECT COUNT(*) FROM v2_mail_templates WHERE id <> ALL($20)) \
                 + (SELECT COUNT(*) FROM v2_subscribe_templates WHERE id <> ALL($21)) \
                 + (SELECT COUNT(*) FROM v2_mail_log WHERE id <> ALL($22)) \
                 + (SELECT COUNT(*) FROM v2_stat WHERE id <> ALL($23)) \
                 + (SELECT COUNT(*) FROM v2_stat_user WHERE id <> ALL($24)) \
                 + (SELECT COUNT(*) FROM v2_stat_server WHERE id <> ALL($25)) \
                 + (SELECT COUNT(*) FROM v2_traffic_reset_logs WHERE id <> ALL($26)) \
                 + (SELECT COUNT(*) FROM v2_admin_audit_log WHERE id <> ALL($27)) \
                 + (SELECT COUNT(*) FROM personal_access_tokens WHERE id <> ALL($28))",
            )
            .bind(&bundle_user_ids)
            .bind(&bundle_order_ids)
            .bind(bundle.plans.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.servers.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.payments.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.coupons.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.tickets.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(
                bundle
                    .gift_card_templates
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .gift_card_codes
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .commission_logs
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .server_groups
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .server_routes
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .server_machines
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .machine_load_history
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .invite_codes
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .gift_card_usages
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .ticket_messages
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(bundle.notices.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.knowledge.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(
                bundle
                    .mail_templates
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .subscribe_templates
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(bundle.mail_logs.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.stats.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(bundle.stat_users.iter().map(|r| r.id).collect::<Vec<i64>>())
            .bind(
                bundle
                    .stat_servers
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .traffic_reset_logs
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .admin_audit_logs
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .bind(
                bundle
                    .access_tokens
                    .iter()
                    .map(|r| r.id)
                    .collect::<Vec<i64>>(),
            )
            .fetch_one(&mut *tx)
            .await?;
            summary.existing_users_overwritten = overlap_users.max(0) as usize;
            summary.existing_orders_overwritten = overlap_orders.max(0) as usize;
            summary.api_connections_detected = api_connections.max(0) as usize;
            summary.existing_rows_retained = retained_rows.max(0) as usize;
            let target_has_activity = overlap_users > 0
                || overlap_orders > 0
                || existing_orders > 0
                || nonzero_balance_users > 0
                || retained_rows > 0;
            if !force && (target_has_activity || api_connections > 0) {
                return Err(AppError::validation(format!(
                    "导入已拒绝：目标库已有活动数据（与 bundle 重叠的用户 {overlap_users} 位、\
                     重叠订单 {overlap_orders} 笔、现有订单 {existing_orders} 笔、\
                     余额/佣金非零用户 {nonzero_balance_users} 位、bundle 未覆盖的已有行 {retained_rows} 行、\
                     运行中的面板连接 {api_connections} 个）。\
                     重新导入旧 bundle 会覆盖线上余额/流量/到期时间（--force 是合并而非还原，bundle 外的行会保留）。\
                     请先停面板、做备份，确认无误后加 --force 重新运行"
                )));
            }
            if force && (target_has_activity || api_connections > 0) {
                tracing::warn!(
                    overlap_users,
                    overlap_orders,
                    existing_orders,
                    nonzero_balance_users,
                    retained_rows,
                    api_connections,
                    "legacy import proceeding under --force over an active target (merge, not restore)"
                );
            }

            // D-M23 preflight: duplicate keys inside the bundle
            // itself fail here with counts, instead of aborting
            // mid-import on a bare unique violation after partial
            // (transactional, but opaque) work.
            validate_bundle_uniqueness(&bundle)?;
            // D-M23: admin/staff/banned flips this bundle would
            // apply to pre-existing users (old bundle demoting a
            // promoted admin under --force is counted, not silent).
            if overlap_users > 0 {
                let bundle_admin: Vec<(i64, bool, bool, bool)> = bundle
                    .users
                    .iter()
                    .filter_map(|u| {
                        u.id.filter(|id| *id > 0)
                            .map(|id| (id, u.is_admin, u.is_staff, u.banned))
                    })
                    .collect();
                if !bundle_admin.is_empty() {
                    let existing: Vec<(i64, bool, bool, bool)> = sqlx::query_as(
                        "SELECT id, is_admin, is_staff, banned FROM v2_user \
                         WHERE id = ANY($1)",
                    )
                    .bind(&bundle_user_ids)
                    .fetch_all(&mut *tx)
                    .await?;
                    let existing_map: std::collections::HashMap<i64, (bool, bool, bool)> = existing
                        .into_iter()
                        .map(|(id, a, s, b)| (id, (a, s, b)))
                        .collect();
                    summary.users_admin_status_changed = bundle_admin
                        .iter()
                        .filter(|(id, a, s, b)| {
                            existing_map.get(id).is_some_and(|cur| cur != &(*a, *s, *b))
                        })
                        .count();
                }
            }

            // Retention cutoffs — ONE definition, anchored at EXPORT
            // time (except `stat_users`, anchored at the dump's
            // latest `record_at`; R-M10; see notes-ws2-step3.md for
            // the original's file:line evidence): `reset:log` deletes
            // per-server stat rows older than 2 months (per-user:
            // most recent 7 days by user policy), audit rows older
            // than 3 months; heartbeat 24h history. The exporter
            // computes the exact cutoff epochs (at export start,
            // `stat_users` dump-anchored) and records them in the
            // manifest; the importer consumes them verbatim
            // (`retention_cutoff`), so
            // it can never drop a row the exporter kept. Mail logs and
            // the aggregate `v2_stat` are NEVER deleted upstream, so
            // they are imported in full.
            let import_now = Utc::now();
            let (stat_cutoff, server_stat_cutoff) = stat_retention_cutoffs(&bundle, import_now);
            let audit_cutoff = retention_cutoff(&bundle, "admin_audit_logs", 3, import_now);
            let load_cutoff =
                retention_cutoff_hours(&bundle, "machine_load_history", 24, import_now);

            // A bundle plan with id 0 would collide with the orphan-plan
            // sentinel (which claims id 0); MySQL never emits it, so its
            // presence means a broken exporter — fail loudly, up front.
            if bundle.plans.iter().any(|p| p.id == ORPHAN_PLAN_SENTINEL_ID) {
                return Err(AppError::validation(format!(
                    "bundle 中存在 id=0 的套餐，与孤儿套餐占位行（id=0，{ORPHAN_PLAN_SENTINEL_NAME}）冲突，请修正 bundle"
                )));
            }

            // Round-4 T6: settings decision inside the transaction,
            // under the v2_settings table lock taken above.
            // Overwrite entries upsert; insert-only entries use
            // ON CONFLICT DO NOTHING so a setting created after the
            // bundle was read is never silently replaced.
            let mut saved_setting_names: Vec<String> = Vec::new();
            if !settings_to_save.is_empty() {
                let entry_names: Vec<String> =
                    settings_to_save.iter().map(|(k, _, _)| k.clone()).collect();
                let existing_settings: Vec<(String, Option<String>)> = sqlx::query_as(
                    "SELECT LOWER(name), value FROM v2_settings WHERE LOWER(name) = ANY($1)",
                )
                .bind(&entry_names)
                .fetch_all(&mut *tx)
                .await?;
                let existing_map: std::collections::HashMap<String, Option<String>> =
                    existing_settings.into_iter().collect();
                for (name, value, overwrite) in &settings_to_save {
                    if *overwrite
                        && existing_map.contains_key(name)
                        && matches!(name.as_str(), "secure_path" | "server_token")
                        && existing_map.get(name) != Some(value)
                    {
                        summary.settings_sensitive_overwritten += 1;
                        tracing::warn!(
                            setting = %name,
                            "legacy import overwriting sensitive setting under --overwrite-settings"
                        );
                    }
                }
                for overwrite in [true, false] {
                    let batch: Vec<&(String, Option<String>, bool)> = settings_to_save
                        .iter()
                        .filter(|(_, _, o)| *o == overwrite)
                        .collect();
                    if batch.is_empty() {
                        continue;
                    }
                    let names: Vec<String> = batch.iter().map(|(k, _, _)| k.clone()).collect();
                    let values: Vec<Option<String>> =
                        batch.iter().map(|(_, v, _)| v.clone()).collect();
                    let sql = if overwrite {
                        "INSERT INTO v2_settings (name, value, created_at, updated_at) \
                         SELECT u.name, u.value, NOW(), NOW() \
                         FROM UNNEST($1::text[], $2::text[]) AS u(name, value) \
                         ON CONFLICT (LOWER(name)) \
                         DO UPDATE SET value = EXCLUDED.value, updated_at = NOW() \
                         RETURNING LOWER(name)"
                    } else {
                        "INSERT INTO v2_settings (name, value, created_at, updated_at) \
                         SELECT u.name, u.value, NOW(), NOW() \
                         FROM UNNEST($1::text[], $2::text[]) AS u(name, value) \
                         ON CONFLICT (LOWER(name)) DO NOTHING \
                         RETURNING LOWER(name)"
                    };
                    let saved: Vec<String> = sqlx::query_scalar(sql)
                        .bind(&names)
                        .bind(&values)
                        .fetch_all(&mut *tx)
                        .await?;
                    if !overwrite {
                        summary.settings_skipped_existing +=
                            batch.len().saturating_sub(saved.len());
                    }
                    saved_setting_names.extend(saved);
                }
                summary.settings_imported = saved_setting_names.len();
            }

            // Per-setting `group` / `type` metadata, applied only for settings
            // actually (re)written by this import (see `LegacyMigrationBundle`).
            if !bundle.settings_meta.is_empty() {
                let saved_names: std::collections::HashSet<&str> =
                    saved_setting_names.iter().map(|n| n.as_str()).collect();
                for (raw_name, meta) in &bundle.settings_meta {
                    let lower = raw_name.trim().to_ascii_lowercase();
                    if lower.is_empty() || !saved_names.contains(lower.as_str()) {
                        continue;
                    }
                    if meta.group.is_none() && meta.r#type.is_none() {
                        continue;
                    }
                    let affected = sqlx::query(
                        r#"
                        UPDATE v2_settings
                        SET "group" = COALESCE($2, "group"),
                            "type" = COALESCE($3, "type"),
                            updated_at = NOW()
                        WHERE LOWER(name) = $1
                        "#,
                    )
                    .bind(&lower)
                    .bind(&meta.group)
                    .bind(&meta.r#type)
                    .execute(&mut *tx)
                    .await?;
                    if affected.rows_affected() > 0 {
                        summary.settings_meta_applied += 1;
                    }
                }
            }

            for grp in &bundle.server_groups {
                let c_at = ts_or_now(grp.created_at);
                let u_at = ts_or_now(grp.updated_at.or(grp.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_server_group (id, name, created_at, updated_at)
                    VALUES ($1, $2, $3, $4)
                    ON CONFLICT (id) DO UPDATE SET name = EXCLUDED.name, updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(grp.id)
                .bind(&grp.name)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.groups_imported += 1;
            }
            if !bundle.server_groups.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_server_group', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_server_group), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_server_group', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_server_group', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_server_group', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Server routes (dependency of `v2_server.route_ids`, JSONB).
            for route in &bundle.server_routes {
                let c_at = ts_or_now(route.created_at);
                let u_at = ts_or_now(route.updated_at.or(route.created_at));
                let match_json =
                    normalize_json_nullable(&route.match_rules).unwrap_or_else(|| json!([]));
                sqlx::query(
                    r#"
                    INSERT INTO v2_server_route (id, remarks, match, action, action_value, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7)
                    ON CONFLICT (id) DO UPDATE SET
                        remarks = EXCLUDED.remarks,
                        match = EXCLUDED.match,
                        action = EXCLUDED.action,
                        action_value = EXCLUDED.action_value,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(route.id)
                .bind(&route.remarks)
                .bind(sqlx::types::Json(match_json))
                .bind(&route.action)
                .bind(&route.action_value)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.routes_imported += 1;
            }
            if !bundle.server_routes.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_server_route', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_server_route), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_server_route', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_server_route', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_server_route', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Managed machines (dependency of `v2_server.machine_id` — the
            // server loop below only links a machine that already exists).
            // `token` is write-once on re-import, like the user uuid/token:
            // the INSERT sets it, the upsert never overwrites it, so a
            // re-import cannot revert a rotated machine token.
            for mach in &bundle.server_machines {
                let token = mach.token.trim();
                if token.is_empty() {
                    return Err(AppError::validation(format!(
                        "机器 id={} 的 token 为空，导入已中止",
                        mach.id
                    )));
                }
                let clash: Option<(i64, String)> =
                    sqlx::query_as("SELECT id, name FROM v2_server_machine WHERE token = $1")
                        .bind(token)
                        .fetch_optional(&mut *tx)
                        .await?;
                if let Some((have_id, have_name)) = clash
                    && have_id != mach.id
                {
                    return Err(AppError::validation(format!(
                        "机器 {have_name} (id={have_id}) 与 bundle 中的机器 id={} 使用了相同的 token：请修正 bundle",
                        mach.id
                    )));
                }
                let c_at = ts_or_now(mach.created_at);
                let u_at = ts_or_now(mach.updated_at.or(mach.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_server_machine (id, name, token, notes, is_active, last_seen_at, load_status, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        notes = EXCLUDED.notes,
                        is_active = EXCLUDED.is_active,
                        last_seen_at = EXCLUDED.last_seen_at,
                        load_status = EXCLUDED.load_status,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(mach.id)
                .bind(&mach.name)
                .bind(token)
                .bind(&mach.notes)
                .bind(mach.is_active.unwrap_or(true))
                .bind(ts_opt(mach.last_seen_at))
                .bind(normalize_json_nullable(&mach.load_status).map(sqlx::types::Json))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.machines_imported += 1;
            }
            if !bundle.server_machines.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_server_machine', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_server_machine), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_server_machine', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_server_machine', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_server_machine', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for plan in &bundle.plans {
                // Round-10 C10-P1-2: negative plan limits scrub to
                // the migration-00005 meaning (speed/device NULL =
                // unlimited, capacity 0 = sold out) instead of
                // tripping the new CHECK and aborting the import.
                let plan_speed = plan.speed_limit.filter(|v| *v >= 0);
                let plan_device = plan.device_limit.filter(|v| *v >= 0);
                let plan_capacity = plan.capacity_limit.map(|v| v.max(0));
                if plan_speed != plan.speed_limit
                    || plan_device != plan.device_limit
                    || plan_capacity != plan.capacity_limit
                {
                    summary.numeric_values_clamped += 1;
                }
                let prices = plan.resolved_prices();
                let transfer_bytes = plan_transfer_to_bytes(plan.transfer_enable);
                let tags = normalize_json_string_vec(&plan.tags);
                let c_at = ts_or_now(plan.created_at);
                let u_at = ts_or_now(plan.updated_at.or(plan.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_plan (
                        id, group_id, transfer_enable, name, prices, speed_limit, device_limit,
                        show, sell, renew, content, tags, sort,
                        reset_traffic_method, capacity_limit,
                        created_at, updated_at
                    )
                    VALUES (
                        $1, $2, $3, $4, $5, $6, $7,
                        $8, $9, $10, $11, $12, $13,
                        $14, $15,
                        $16, $17
                    )
                    ON CONFLICT (id) DO UPDATE SET
                        group_id = EXCLUDED.group_id,
                        transfer_enable = EXCLUDED.transfer_enable,
                        name = EXCLUDED.name,
                        prices = EXCLUDED.prices,
                        speed_limit = EXCLUDED.speed_limit,
                        device_limit = EXCLUDED.device_limit,
                        show = EXCLUDED.show,
                        sell = EXCLUDED.sell,
                        renew = EXCLUDED.renew,
                        content = EXCLUDED.content,
                        tags = EXCLUDED.tags,
                        sort = EXCLUDED.sort,
                        reset_traffic_method = EXCLUDED.reset_traffic_method,
                        capacity_limit = EXCLUDED.capacity_limit,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(plan.id)
                .bind(plan.group_id)
                .bind(transfer_bytes)
                .bind(&plan.name)
                .bind(sqlx::types::Json(prices))
                .bind(plan_speed)
                .bind(plan_device)
                .bind(plan.show)
                .bind(plan.sell)
                .bind(plan.renew)
                .bind(&plan.content)
                .bind(sqlx::types::Json(tags))
                .bind(plan.sort)
                .bind(plan.reset_traffic_method)
                .bind(plan_capacity)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.plans_imported += 1;
            }
            if !bundle.plans.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_plan', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_plan), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_plan', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_plan', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_plan', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Pass 1: insert/upsert all servers with `parent_id = NULL` so children appearing
            // before their parent in legacy dumps never fail the self-referencing FK.
            for srv in &bundle.servers {
                // Negative/garbage rates clamp to 0 (exporter
                // quarantines them; a hand-made bundle must not
                // create a negative traffic multiplier).
                let rate_bps_raw = srv
                    .rate_bps
                    .unwrap_or_else(|| srv.rate.as_deref().map_or(10_000, parse_rate_to_bps));
                let rate_bps = rate_bps_raw.clamp(0, 1_000_000);
                if rate_bps != rate_bps_raw {
                    summary.numeric_values_clamped += 1;
                }
                let port_str = match &srv.port {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => "443".to_string(),
                };
                let group_ids = normalize_json_array_values(&srv.group_ids);
                let route_ids = normalize_json_i64_vec(&srv.route_ids);
                let tags = normalize_json_string_vec(&srv.tags);
                let c_at = ts_or_now(srv.created_at);
                let u_at = ts_or_now(srv.updated_at.or(srv.created_at));
                // Empty code is NULL (two servers of one type with `''` would
                // otherwise collide on the UNIQUE (`type`, `code`) index).
                let code = srv.code.as_deref().filter(|s| !s.trim().is_empty());
                // `machine_id` may only reference a machine row that already
                // exists in the target (bundle v2 imports machines first).
                // A dangling reference imports as NULL and is counted, so one
                // bad row never fails the whole migration.
                // Round-10 D10-P2-6: string-encoded JSON shapes
                // parse first (like cert_config/excludes), instead
                // of being silently cleared by the shape sanitizer.
                let mut protocol_settings =
                    normalize_json_nullable(&srv.protocol_settings).unwrap_or_else(|| json!({}));
                let mut custom_outbounds =
                    normalize_json_nullable(&srv.custom_outbounds).unwrap_or(Value::Null);
                let mut custom_routes =
                    normalize_json_nullable(&srv.custom_routes).unwrap_or(Value::Null);
                if sanitize_imported_multiplex(&srv.server_type, &mut protocol_settings) {
                    summary.servers_mux_sanitized += 1;
                }
                summary.servers_shape_fields_stripped += sanitize_imported_server_shapes(
                    &srv.server_type,
                    &mut protocol_settings,
                    &mut custom_outbounds,
                    &mut custom_routes,
                );
                let machine_id = match srv.machine_id.filter(|&m| m > 0) {
                    Some(mid) => {
                        let exists: bool = sqlx::query_scalar(
                            "SELECT EXISTS(SELECT 1 FROM v2_server_machine WHERE id = $1)",
                        )
                        .bind(mid)
                        .fetch_one(&mut *tx)
                        .await?;
                        if exists {
                            Some(mid)
                        } else {
                            summary.servers_machine_ref_skipped += 1;
                            None
                        }
                    }
                    None => None,
                };

                sqlx::query(
                    r#"
                    INSERT INTO v2_server (
                        id, type, code, parent_id, machine_id, group_ids, route_ids, name,
                        rate_bps, rate_time_enable, rate_time_ranges, transfer_enable, u, d,
                        tags, excludes, ips, host, port, server_port, protocol_settings,
                        custom_outbounds, custom_routes, cert_config,
                        show, enabled, sort, created_at, updated_at
                    )
                    VALUES (
                        $1, $2, $3, NULL, $4, $5, $6, $7,
                        $8, $9, $10, $11, $12, $13,
                        $14, $15, $16, $17, $18, $19, $20,
                        $21, $22, $23,
                        $24, $25, $26, $27, $28
                    )
                    ON CONFLICT (id) DO UPDATE SET
                        type = EXCLUDED.type,
                        code = EXCLUDED.code,
                        parent_id = NULL,
                        machine_id = EXCLUDED.machine_id,
                        group_ids = EXCLUDED.group_ids,
                        route_ids = EXCLUDED.route_ids,
                        name = EXCLUDED.name,
                        rate_bps = EXCLUDED.rate_bps,
                        rate_time_enable = EXCLUDED.rate_time_enable,
                        rate_time_ranges = EXCLUDED.rate_time_ranges,
                        transfer_enable = EXCLUDED.transfer_enable,
                        u = EXCLUDED.u,
                        d = EXCLUDED.d,
                        tags = EXCLUDED.tags,
                        excludes = EXCLUDED.excludes,
                        ips = EXCLUDED.ips,
                        host = EXCLUDED.host,
                        port = EXCLUDED.port,
                        server_port = EXCLUDED.server_port,
                        protocol_settings = EXCLUDED.protocol_settings,
                        custom_outbounds = EXCLUDED.custom_outbounds,
                        custom_routes = EXCLUDED.custom_routes,
                        cert_config = EXCLUDED.cert_config,
                        show = EXCLUDED.show,
                        enabled = EXCLUDED.enabled,
                        sort = EXCLUDED.sort,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(srv.id)
                // Round-14 D14-P2-2: importer stores canonical
                // type (alias folded); legacy alias rows are
                // recognized consumption-side until re-saved.
                .bind(crate::models::ServerType::canonical_storage_type_round14(
                    &srv.server_type,
                ))
                .bind(code)
                .bind(machine_id)
                .bind(sqlx::types::Json(group_ids))
                .bind(sqlx::types::Json(route_ids))
                .bind(&srv.name)
                .bind(rate_bps)
                .bind(srv.rate_time_enable.unwrap_or(false))
                .bind(normalize_json_nullable(&srv.rate_time_ranges).map(sqlx::types::Json))
                .bind(srv.transfer_enable)
                .bind(srv.u.unwrap_or(0))
                .bind(srv.d.unwrap_or(0))
                .bind(sqlx::types::Json(tags))
                .bind(normalize_json_nullable(&srv.excludes).map(sqlx::types::Json))
                .bind(normalize_json_nullable(&srv.ips).map(sqlx::types::Json))
                .bind(&srv.host)
                .bind(&port_str)
                .bind(srv.server_port)
                .bind(sqlx::types::Json(protocol_settings))
                .bind(normalize_json_nullable(&custom_outbounds).map(sqlx::types::Json))
                .bind(normalize_json_nullable(&custom_routes).map(sqlx::types::Json))
                .bind(normalize_json_nullable(&srv.cert_config).map(sqlx::types::Json))
                .bind(srv.show)
                .bind(srv.enabled.unwrap_or(true))
                .bind(srv.sort)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.servers_imported += 1;
            }
            // Pass 2: link valid non-self parent references once
            // all servers exist. D-M23: a bundle parent that is
            // absent/dangling/self CLEARS any stale link from a
            // previous import instead of leaving it in place.
            for srv in &bundle.servers {
                let parent_id = srv.parent_id.filter(|&pid| pid > 0 && pid != srv.id);
                sqlx::query(
                    r#"
                    UPDATE v2_server AS child
                    SET parent_id = (SELECT parent.id FROM v2_server AS parent
                                     WHERE parent.id = $2),
                        updated_at = NOW()
                    WHERE child.id = $1
                    "#,
                )
                .bind(srv.id)
                .bind(parent_id)
                .execute(&mut *tx)
                .await?;
            }
            if !bundle.servers.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_server', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_server), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_server', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_server', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_server', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Users — pass 1: insert/upsert every row, preserving the legacy
            // MySQL id when present. The id is the join key for ALL history
            // import (orders, tickets, commissions, ...); discarding it (the
            // old behaviour) silently broke every FK remap downstream.
            // `invite_user_id` / `parent_id` stay NULL here and are linked in
            // pass 2 below, so an invitee listed before their inviter links.
            // Credentials (`password`, `password_algo`, `password_salt`) and
            // subscription identity (`uuid`, `token`) are write-once: the
            // upsert never overwrites them, so a re-import cannot revert a
            // password change or rotate a live subscription token.
            // Both id paths share the same upsert body: the bundle is
            // authoritative — every imported column is overwritten, except
            // credentials/uuid/token (write-once, see above) and invite/parent
            // (pass 2).
            //
            // R2 (sequence): rows WITH a legacy id are inserted first and
            // the `v2_user_id_seq` is resynced to `MAX(id)` BEFORE the
            // first id-less row takes a fresh sequence value. The old
            // code resynced only after the whole loop, so an id-less
            // user listed after preserved ids 10/11 took sequence id 1
            // — sorting below the preserved ids and breaking the
            // "fresh ids sort after preserved ids" invariant (and, on a
            // non-empty target, risking a duplicate-key collision with
            // a later preserved id).
            // D-M23: user group/plan references that dangle (the
            // group/plan was quarantined at export or never
            // existed) import as NULL with a count -- exporter
            // semantics -- instead of aborting on FK.
            let valid_group_ids: HashSet<i64> =
                sqlx::query_scalar("SELECT id FROM v2_server_group")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let valid_plan_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_plan")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            // D7-P2-2: identity is write-once on upsert; a
            // regenerated value for an EXISTING row is discarded,
            // so only count regeneration for genuinely new rows.
            let existing_user_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_user")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            // Round-8 D8-P2-5: id-less rows can still conflict on
            // email (write-once identity discarded) -- count only
            // genuinely new rows by id OR email.
            let existing_user_emails: HashSet<String> =
                sqlx::query_scalar("SELECT lower(email) FROM v2_user")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut user_seq_resynced = false;
            // R3-L6: the sequence floor must cover EVERY legacy id in
            // the bundle, including rows skipped below (empty email
            // `continue`s before any insert): the old floor was only
            // `MAX(id)` in the target DB, so if the largest legacy id
            // belonged to a skipped row, the first id-less user took
            // that id and history rows referencing the skipped legacy
            // user silently attached to the wrong fresh user. Other
            // record kinds cannot hit this: only `LegacyUserRecord.id`
            // is `Option<i64>` (all other `Legacy*Record.id` are
            // mandatory), and their setvals run after their loops.
            let max_legacy_user_id: i64 = bundle
                .users
                .iter()
                .filter_map(|u| u.id.filter(|&i| i > 0))
                .max()
                .unwrap_or(0);
            for usr in bundle
                .users
                .iter()
                .filter(|u| u.id.filter(|&i| i > 0).is_some())
                .chain(
                    bundle
                        .users
                        .iter()
                        .filter(|u| u.id.filter(|&i| i > 0).is_none()),
                )
            {
                let norm_email = normalize_email(&usr.email);
                if norm_email.is_empty() {
                    continue;
                }
                let legacy_id = usr.id.filter(|&i| i > 0);
                // Round-6 V4 (D6-M3): trim like the precheck (a
                // whitespace-padded uuid/token used to silently
                // regenerate, killing subscription links), and
                // count genuine regenerations.
                let parsed_uuid = usr
                    .uuid
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s.trim()).ok());
                let parsed_token = usr
                    .token
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(str::to_string);
                if (parsed_uuid.is_none() || parsed_token.is_none())
                    && !legacy_id.is_some_and(|id| existing_user_ids.contains(&id))
                    && !existing_user_emails.contains(&norm_email.to_ascii_lowercase())
                {
                    summary.users_identity_regenerated += 1;
                }
                let uuid = parsed_uuid.unwrap_or_else(Uuid::new_v4);
                let token = parsed_token.unwrap_or_else(random_hex_32);
                // Round-6 V7 (D6-L6): telegram_id <= 0 means unbound.
                let telegram_id = usr.telegram_id.filter(|&tg| tg > 0);
                // Round-6 V3 (D6-M2): clamp rates to 100%.
                let discount = usr.discount.map(|d| {
                    let c = d.clamp(0, 100);
                    if c != d {
                        summary.numeric_values_clamped += 1;
                    }
                    c
                });
                let commission_rate = usr.commission_rate.map(|r| {
                    let c = r.clamp(0, 100);
                    if c != r {
                        summary.numeric_values_clamped += 1;
                    }
                    c
                });
                let group_id = match usr.group_id.filter(|&g| g > 0) {
                    Some(g) if valid_group_ids.contains(&g) => Some(g),
                    Some(_) => {
                        summary.users_dangling_ref_nulled += 1;
                        None
                    }
                    None => None,
                };
                let plan_id = match usr.plan_id.filter(|&pl| pl > 0) {
                    Some(pl) if valid_plan_ids.contains(&pl) => Some(pl),
                    Some(_) => {
                        summary.users_dangling_ref_nulled += 1;
                        None
                    }
                    None => None,
                };
                let exp_at = ts_opt(usr.expired_at);
                let c_at = ts_or_now(usr.created_at);
                let u_at = ts_or_now(usr.updated_at.or(usr.created_at));
                let last_login_ip = normalize_last_login_ip(usr.last_login_ip.as_ref());
                // Round-11 D11-P2-3: user-level negative limits
                // scrub to NULL (plan parity; migration 00006
                // CHECKs the column).
                let user_speed = usr.speed_limit.filter(|v| *v >= 0);
                let user_device = usr.device_limit.filter(|v| *v >= 0);
                if user_speed != usr.speed_limit || user_device != usr.device_limit {
                    summary.numeric_values_clamped += 1;
                }

                // A row imported earlier under a DIFFERENT id but the same
                // email (or telegram_id) cannot be fixed by either ON CONFLICT
                // target — fail loudly with both ids instead of aborting the
                // transaction on a bare unique-violation. This happens when a
                // target already holds users from the old id-dropping importer:
                // wipe `v2_user` (and any history imported against fresh ids)
                // and re-import, or fix the bundle.
                if let Some(want_id) = legacy_id {
                    let clashes: Vec<(i64, String)> = sqlx::query_as(
                        "SELECT id, email FROM v2_user WHERE email = $1 OR telegram_id = $2",
                    )
                    .bind(&norm_email)
                    .bind(telegram_id)
                    .fetch_all(&mut *tx)
                    .await?;
                    if let Some((have_id, have_email)) =
                        clashes.into_iter().find(|(id, _)| *id != want_id)
                    {
                        return Err(AppError::validation(format!(
                            "用户 {norm_email} 已存在于目标库 (id={have_id}, email={have_email})，与 bundle 中的 legacy id={want_id} 冲突：请清空 v2_user 后重新导入，或修正 bundle"
                        )));
                    }
                }

                // R2 (sequence): resync BEFORE the first id-less row
                // takes a fresh sequence value. Iteration is
                // preserved-first (see the loop head), so at this point
                // every preserved legacy id is already inserted and
                // `MAX(id)` includes them; the fresh id therefore sorts
                // after all preserved ids regardless of bundle order.
                if legacy_id.is_none() && !user_seq_resynced {
                    sqlx::query(
                        "SELECT setval(pg_get_serial_sequence('v2_user', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_user), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_user', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_user', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_user', 'id'), '^.*[.]', '')), 1), $1, 1), true)",
                    )
                    .bind(max_legacy_user_id)
                    .execute(&mut *tx)
                    .await?;
                    user_seq_resynced = true;
                }

                if let Some(uid) = legacy_id {
                    sqlx::query(
                        r#"
                        INSERT INTO v2_user (
                            id, email, password, password_algo, password_salt,
                            invite_user_id, parent_id, telegram_id,
                            balance, discount, commission_type, commission_rate,
                            commission_auto_check, commission_balance,
                            t, u, d, transfer_enable,
                            banned, is_admin, is_staff,
                            last_login_at, last_login_ip,
                            uuid, token, group_id, plan_id, speed_limit, device_limit,
                            online_count, last_online_at, remind_expire, remind_traffic,
                            expired_at, next_reset_at, last_reset_at, reset_count, remarks,
                            created_at, updated_at
                        )
                        VALUES (
                            $1, $2, $3, $4, $5,
                            NULL, NULL, $6,
                            $7, $8, $9, $10,
                            $11, $12,
                            $13, $14, $15, $16,
                            $17, $18, $19,
                            $20, $21,
                            $22, $23, $24, $25, $26, $27,
                            $28, $29, $30, $31,
                            $32, $33, $34, $35, $36,
                            $37, $38
                        )
                        ON CONFLICT (id) DO UPDATE SET
                            email = EXCLUDED.email,
                            telegram_id = EXCLUDED.telegram_id,
                            balance = EXCLUDED.balance,
                            discount = EXCLUDED.discount,
                            commission_type = EXCLUDED.commission_type,
                            commission_rate = EXCLUDED.commission_rate,
                            commission_auto_check = EXCLUDED.commission_auto_check,
                            commission_balance = EXCLUDED.commission_balance,
                            balance_debt = 0,
                            commission_debt = 0,
                            traffic_remainder_u = 0,
                            traffic_remainder_d = 0,
                            online_count_version = 0,
                            t = EXCLUDED.t,
                            u = EXCLUDED.u,
                            d = EXCLUDED.d,
                            transfer_enable = EXCLUDED.transfer_enable,
                            banned = EXCLUDED.banned,
                            is_admin = EXCLUDED.is_admin,
                            is_staff = EXCLUDED.is_staff,
                            last_login_at = EXCLUDED.last_login_at,
                            last_login_ip = EXCLUDED.last_login_ip,
                            group_id = EXCLUDED.group_id,
                            plan_id = EXCLUDED.plan_id,
                            speed_limit = EXCLUDED.speed_limit,
                            device_limit = EXCLUDED.device_limit,
                            online_count = EXCLUDED.online_count,
                            last_online_at = EXCLUDED.last_online_at,
                            remind_expire = EXCLUDED.remind_expire,
                            remind_traffic = EXCLUDED.remind_traffic,
                            expired_at = EXCLUDED.expired_at,
                            next_reset_at = EXCLUDED.next_reset_at,
                            last_reset_at = EXCLUDED.last_reset_at,
                            reset_count = EXCLUDED.reset_count,
                            remarks = EXCLUDED.remarks,
                            updated_at = EXCLUDED.updated_at
                        "#,
                    )
                    .bind(uid)
                    .bind(&norm_email)
                    .bind(&usr.password)
                    .bind(&usr.password_algo)
                    .bind(&usr.password_salt)
                    .bind(telegram_id)
                    .bind(usr.balance)
                    .bind(discount)
                    .bind(usr.commission_type.unwrap_or(0))
                    .bind(commission_rate)
                    .bind(usr.commission_auto_check.unwrap_or(true))
                    .bind(usr.commission_balance)
                    .bind(ts_opt(usr.t))
                    .bind(usr.u)
                    .bind(usr.d)
                    .bind(usr.transfer_enable)
                    .bind(usr.banned)
                    .bind(usr.is_admin)
                    .bind(usr.is_staff)
                    .bind(ts_opt(usr.last_login_at))
                    .bind(last_login_ip)
                    .bind(uuid)
                    .bind(&token)
                    .bind(group_id)
                    .bind(plan_id)
                    .bind(user_speed)
                    .bind(user_device)
                    .bind(usr.online_count.unwrap_or(0))
                    .bind(ts_opt(usr.last_online_at))
                    .bind(usr.remind_expire.unwrap_or(true))
                    .bind(usr.remind_traffic.unwrap_or(true))
                    .bind(exp_at)
                    .bind(ts_opt(usr.next_reset_at))
                    .bind(ts_opt(usr.last_reset_at))
                    .bind(usr.reset_count.unwrap_or(0))
                    .bind(&usr.remarks)
                    .bind(c_at)
                    .bind(u_at)
                    .execute(&mut *tx)
                    .await?;
                    summary.users_id_preserved += 1;
                } else {
                    sqlx::query(
                        r#"
                        INSERT INTO v2_user (
                            email, password, password_algo, password_salt,
                            invite_user_id, parent_id, telegram_id,
                            balance, discount, commission_type, commission_rate,
                            commission_auto_check, commission_balance,
                            t, u, d, transfer_enable,
                            banned, is_admin, is_staff,
                            last_login_at, last_login_ip,
                            uuid, token, group_id, plan_id, speed_limit, device_limit,
                            online_count, last_online_at, remind_expire, remind_traffic,
                            expired_at, next_reset_at, last_reset_at, reset_count, remarks,
                            created_at, updated_at
                        )
                        VALUES (
                            $1, $2, $3, $4,
                            NULL, NULL, $5,
                            $6, $7, $8, $9,
                            $10, $11,
                            $12, $13, $14, $15,
                            $16, $17, $18,
                            $19, $20,
                            $21, $22, $23, $24, $25, $26,
                            $27, $28, $29, $30,
                            $31, $32, $33, $34, $35,
                            $36, $37
                        )
                        ON CONFLICT (email) DO UPDATE SET
                            email = EXCLUDED.email,
                            telegram_id = EXCLUDED.telegram_id,
                            balance = EXCLUDED.balance,
                            discount = EXCLUDED.discount,
                            commission_type = EXCLUDED.commission_type,
                            commission_rate = EXCLUDED.commission_rate,
                            commission_auto_check = EXCLUDED.commission_auto_check,
                            commission_balance = EXCLUDED.commission_balance,
                            balance_debt = 0,
                            commission_debt = 0,
                            traffic_remainder_u = 0,
                            traffic_remainder_d = 0,
                            online_count_version = 0,
                            t = EXCLUDED.t,
                            u = EXCLUDED.u,
                            d = EXCLUDED.d,
                            transfer_enable = EXCLUDED.transfer_enable,
                            banned = EXCLUDED.banned,
                            is_admin = EXCLUDED.is_admin,
                            is_staff = EXCLUDED.is_staff,
                            last_login_at = EXCLUDED.last_login_at,
                            last_login_ip = EXCLUDED.last_login_ip,
                            group_id = EXCLUDED.group_id,
                            plan_id = EXCLUDED.plan_id,
                            speed_limit = EXCLUDED.speed_limit,
                            device_limit = EXCLUDED.device_limit,
                            online_count = EXCLUDED.online_count,
                            last_online_at = EXCLUDED.last_online_at,
                            remind_expire = EXCLUDED.remind_expire,
                            remind_traffic = EXCLUDED.remind_traffic,
                            expired_at = EXCLUDED.expired_at,
                            next_reset_at = EXCLUDED.next_reset_at,
                            last_reset_at = EXCLUDED.last_reset_at,
                            reset_count = EXCLUDED.reset_count,
                            remarks = EXCLUDED.remarks,
                            updated_at = EXCLUDED.updated_at
                        "#,
                    )
                    .bind(&norm_email)
                    .bind(&usr.password)
                    .bind(&usr.password_algo)
                    .bind(&usr.password_salt)
                    .bind(telegram_id)
                    .bind(usr.balance)
                    .bind(discount)
                    .bind(usr.commission_type.unwrap_or(0))
                    .bind(commission_rate)
                    .bind(usr.commission_auto_check.unwrap_or(true))
                    .bind(usr.commission_balance)
                    .bind(ts_opt(usr.t))
                    .bind(usr.u)
                    .bind(usr.d)
                    .bind(usr.transfer_enable)
                    .bind(usr.banned)
                    .bind(usr.is_admin)
                    .bind(usr.is_staff)
                    .bind(ts_opt(usr.last_login_at))
                    .bind(last_login_ip)
                    .bind(uuid)
                    .bind(&token)
                    .bind(group_id)
                    .bind(plan_id)
                    .bind(user_speed)
                    .bind(user_device)
                    .bind(usr.online_count.unwrap_or(0))
                    .bind(ts_opt(usr.last_online_at))
                    .bind(usr.remind_expire.unwrap_or(true))
                    .bind(usr.remind_traffic.unwrap_or(true))
                    .bind(exp_at)
                    .bind(ts_opt(usr.next_reset_at))
                    .bind(ts_opt(usr.last_reset_at))
                    .bind(usr.reset_count.unwrap_or(0))
                    .bind(&usr.remarks)
                    .bind(c_at)
                    .bind(u_at)
                    .execute(&mut *tx)
                    .await?;
                    summary.users_without_id += 1;
                }
                summary.users_imported += 1;
            }

            // Pass 2: link invite/parent references once all users exist in
            // `v2_user`. `updated_at` is deliberately NOT touched here — the
            // link is part of the import, not a modification, so the preserved
            // timestamp stays exact. (Server pass 2 still bumps `updated_at`;
            // pre-existing behaviour, left alone.)
            for usr in &bundle.users {
                let norm_email = normalize_email(&usr.email);
                if norm_email.is_empty() {
                    continue;
                }
                let child_id = match usr.id.filter(|&i| i > 0) {
                    Some(id) => Some(id),
                    None => {
                        // No legacy id: resolve the fresh sequence id by email.
                        sqlx::query_scalar::<_, i64>("SELECT id FROM v2_user WHERE email = $1")
                            .bind(&norm_email)
                            .fetch_optional(&mut *tx)
                            .await?
                    }
                };
                let Some(child_id) = child_id else {
                    continue;
                };
                // D-M23: set-or-clear. A bundle invite/parent that
                // is absent, dangling, or self clears any stale
                // link from a previous import.
                let inviter = usr.invite_user_id.filter(|&i| i > 0 && i != child_id);
                sqlx::query(
                    r#"
                    UPDATE v2_user AS child
                    SET invite_user_id = (SELECT parent.id FROM v2_user AS parent
                                          WHERE parent.id = $2)
                    WHERE child.id = $1
                    "#,
                )
                .bind(child_id)
                .bind(inviter)
                .execute(&mut *tx)
                .await?;
                let parent = usr.parent_id.filter(|&i| i > 0 && i != child_id);
                sqlx::query(
                    r#"
                    UPDATE v2_user AS child
                    SET parent_id = (SELECT parent.id FROM v2_user AS parent
                                     WHERE parent.id = $2)
                    WHERE child.id = $1
                    "#,
                )
                .bind(child_id)
                .bind(parent)
                .execute(&mut *tx)
                .await?;
            }
            if !bundle.users.is_empty() {
                // R3-L6: same floor as the lazy resync above — without
                // it this final resync could LOWER the sequence back
                // below a skipped legacy id.
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_user', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_user), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_user', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_user', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_user', 'id'), '^.*[.]', '')), 1), $1, 1), true)",
                )
                .bind(max_legacy_user_id)
                .execute(&mut *tx)
                .await?;
            }

            // --- WS2 step 3: history kinds --------------------------------
            // Reference sets/maps, loaded once after the step-1 kinds (so
            // rows just imported are included). FK checks below are
            // in-memory lookups against these sets; unique-clash checks use
            // the owner maps. Rule for dangling references:
            //  * money / support rows (orders, tickets, commissions, gift
            //    usage, invite codes) with a missing NOT NULL FK fail LOUDLY
            //    — the row must not be silently attached to a wrong owner;
            //  * nullable FKs dangle to NULL and are counted;
            //  * derived / operational history (stats, reset logs, load
            //    history, sessions) with a missing owner is skipped and
            //    counted — the owner is gone and the row has no consumer.
            let user_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_user")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let mut plan_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_plan")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let mut coupon_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_coupon")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let mut payment_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_payment")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let mut gift_template_ids: HashSet<i64> =
                sqlx::query_scalar("SELECT id FROM v2_gift_card_template")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut gift_code_ids: HashSet<i64> =
                sqlx::query_scalar("SELECT id FROM v2_gift_card_code")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut ticket_owner: HashMap<i64, i64> =
                sqlx::query_as("SELECT id, user_id FROM v2_ticket")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let server_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_server")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let machine_ids: HashSet<i64> = sqlx::query_scalar("SELECT id FROM v2_server_machine")
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            let mut payment_uuid_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT uuid, id FROM v2_payment")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut coupon_code_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT code, id FROM v2_coupon")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut trade_no_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT trade_no, id FROM v2_order")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut callback_owner: HashMap<(i64, String), i64> =
                sqlx::query_as(
                    "SELECT payment_id, callback_no, id FROM v2_order \
                     WHERE payment_id IS NOT NULL AND callback_no IS NOT NULL AND callback_no <> ''",
                )
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .map(|(p, c, id): (i64, String, i64)| ((p, c), id))
                .collect();
            let mut gift_code_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT code, id FROM v2_gift_card_code")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut invite_code_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT code, id FROM v2_invite_code")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut mail_template_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT name, id FROM v2_mail_templates")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut subscribe_template_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT name, id FROM v2_subscribe_templates")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut session_token_owner: HashMap<String, i64> =
                sqlx::query_as("SELECT token, id FROM personal_access_tokens")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            // Non-duplicate commission keys (key -> owning row id), for the
            // m7 legacy-duplicate rule.
            let mut commission_keys: HashMap<(String, i64), i64> =
                sqlx::query_as(
                    "SELECT trade_no, invite_user_id, id FROM v2_commission_log WHERE NOT is_legacy_duplicate",
                )
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .map(|(t, i, id): (String, i64, i64)| ((t, i), id))
                .collect();

            // Payments (gateway records). `config` holds live gateway secrets
            // — it is stored verbatim and never logged (nothing in this
            // importer logs row contents).
            for pay in &bundle.payments {
                let uuid = pay
                    .uuid
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                if let Some(&owner) = payment_uuid_owner.get(&uuid)
                    && owner != pay.id
                {
                    return Err(AppError::validation(format!(
                        "支付方式 {} (id={}) 的 uuid 已被 id={owner} 的支付方式占用，请修正 bundle",
                        pay.name, pay.id
                    )));
                }
                // Round-7 D7-P1-2: direct bps clamped like the
                // percent path (20000 bps = 200% fee imported
                // verbatim before); fixed fee negative -> 0.
                let fee_bps = pay
                    .handling_fee_percent_bps
                    .or_else(|| pay.handling_fee_percent.map(percent_to_bps))
                    .map(|b| {
                        let c = b.clamp(0, 10_000);
                        if c != b {
                            summary.numeric_values_clamped += 1;
                        }
                        c
                    });
                // Round-9 A9-P2-4: same 10,000,000-cent cap as
                // save-time; over-cap clamps + counts.
                let fee_fixed = pay.handling_fee_fixed.map(|f| {
                    let c = f.clamp(0, 10_000_000);
                    if c != f {
                        summary.numeric_values_clamped += 1;
                    }
                    c
                });
                // R-M1: normalise the method string to its canonical driver
                // name before storing, so a non-canonical spelling
                // ("stripe", "StripeCheckout", "epay") can never bypass the
                // F-25 secret masking that matches on canonical names.
                // Unknown methods are kept verbatim, never silently dropped.
                let canonical_opt = crate::plugins::forms::canonical_payment_method(&pay.payment);
                let canonical = canonical_opt.unwrap_or_else(|| pay.payment.trim());
                let (payment_key, trunc) = truncate_varchar(canonical, 32);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (name, trunc) = truncate_varchar(&pay.name, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (notify_domain, trunc) = pay
                    .notify_domain
                    .as_deref()
                    .map(|d| truncate_varchar(d, 255))
                    .unwrap_or_else(|| (String::new(), false));
                let notify_domain = if pay.notify_domain.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(notify_domain)
                } else {
                    None
                };
                // Round-8 A8-P2-6: import must not bypass the
                // save-time currency rejection (enabled Stripe JPY
                // reached production verbatim) nor enable a channel
                // missing required secrets. Force-disable + count;
                // the row still imports for operator repair.
                let pay_config = normalize_json_nullable(&pay.config).unwrap_or_else(|| json!({}));
                let mut pay_enable = pay.enable.unwrap_or(false);
                // Round-9 A9-P2-4: unknown driver must not import
                // enabled (save/toggle both reject it).
                if canonical_opt.is_none() && pay_enable {
                    summary.numeric_values_clamped += 1;
                    pay_enable = false;
                    tracing::warn!(
                        payment_id = pay.id,
                        method = %canonical,
                        "imported payment channel disabled: unknown payment driver"
                    );
                }
                if crate::services::admin::validate_payment_currency_draft(canonical, &pay_config)
                    .is_err()
                    || (pay_enable
                        && crate::services::admin::validate_payment_config(canonical, &pay_config)
                            .is_err())
                {
                    if pay_enable {
                        summary.numeric_values_clamped += 1;
                    }
                    pay_enable = false;
                    tracing::warn!(
                        payment_id = pay.id,
                        method = %canonical,
                        "imported payment channel disabled: currency/required-config validation failed"
                    );
                }
                let c_at = ts_or_now(pay.created_at);
                let u_at = ts_or_now(pay.updated_at.or(pay.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_payment (id, uuid, payment, name, icon, config, notify_domain, handling_fee_fixed, handling_fee_percent_bps, enable, sort, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                    ON CONFLICT (id) DO UPDATE SET
                        uuid = EXCLUDED.uuid,
                        payment = EXCLUDED.payment,
                        name = EXCLUDED.name,
                        icon = EXCLUDED.icon,
                        config = EXCLUDED.config,
                        notify_domain = EXCLUDED.notify_domain,
                        handling_fee_fixed = EXCLUDED.handling_fee_fixed,
                        handling_fee_percent_bps = EXCLUDED.handling_fee_percent_bps,
                        enable = EXCLUDED.enable,
                        sort = EXCLUDED.sort,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(pay.id)
                .bind(&uuid)
                .bind(&payment_key)
                .bind(&name)
                .bind(&pay.icon)
                .bind(sqlx::types::Json(pay_config))
                .bind(notify_domain)
                .bind(fee_fixed)
                .bind(fee_bps)
                .bind(pay_enable)
                .bind(pay.sort)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                payment_uuid_owner.insert(uuid, pay.id);
                payment_ids.insert(pay.id);
                summary.payments_imported += 1;
            }
            if !bundle.payments.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_payment', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_payment), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_payment', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_payment', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_payment', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Coupons. Duplicate codes are rewritten with the m2 rule: the
            // NEWEST row (highest id) keeps the code, older duplicates get
            // `-dup-<id>` (probed until collision-free, truncated to 64
            // chars) — so the claim pass runs in DESCENDING id order.
            let mut coupons_sorted: Vec<&LegacyCouponRecord> = bundle.coupons.iter().collect();
            coupons_sorted.sort_by_key(|c| std::cmp::Reverse(c.id));
            for cpn in coupons_sorted {
                if !(1..=2).contains(&cpn.coupon_type) {
                    return Err(invalid_enum(
                        "优惠券",
                        cpn.id,
                        "type",
                        &cpn.coupon_type.to_string(),
                    ));
                }
                let (mut code, trunc) = truncate_varchar(&cpn.code, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = coupon_code_owner.get(&code)
                    && owner != cpn.id
                {
                    let rewritten = probe_dedup_candidate(
                        &code,
                        cpn.id,
                        64,
                        |s: &str| s.to_string(),
                        &coupon_code_owner,
                    );
                    // If the row already holds the rewritten value (a
                    // re-import of a bundle whose code was rewritten on the
                    // first run), there is nothing new to report.
                    if coupon_code_owner.get(&rewritten).copied() != Some(cpn.id) {
                        summary
                            .coupon_codes_rewritten
                            .push(format!("{} -> {} (id={})", code, rewritten, cpn.id));
                    }
                    code = rewritten;
                }
                let (name, trunc) = truncate_varchar(&cpn.name, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let limit_plan_ids = normalize_json_nullable(&cpn.limit_plan_ids)
                    .map(|v| sqlx::types::Json(normalize_json_i64_vec(&v)));
                let limit_period = match &cpn.limit_period {
                    Value::Null => None,
                    v => Some(sqlx::types::Json(normalize_period_list(v))),
                };
                let started_at = ts_or_now(cpn.started_at);
                let ended_at = ts_or_now(cpn.ended_at);
                // Round-10 A10-P2-5: import must not bypass the
                // generation-time coupon ranges. Out-of-range rows
                // import disabled (show=false) + counted, percent
                // clamped to 100, so a dirty bundle cannot put a
                // >100% / negative coupon live.
                let mut cpn_value = cpn.value;
                let mut cpn_show = cpn.show.unwrap_or(false);
                let cpn_invalid = match cpn.coupon_type {
                    1 => cpn_value <= 0,
                    2 => !(1..=100).contains(&cpn_value),
                    _ => true,
                } || cpn.limit_use.is_some_and(|v| v < 0)
                    || cpn.limit_use_with_user.is_some_and(|v| v < 0)
                    || started_at > ended_at;
                if cpn.coupon_type == 2 {
                    cpn_value = cpn_value.clamp(0, 100);
                }
                if cpn_invalid {
                    if cpn_show {
                        summary.numeric_values_clamped += 1;
                        tracing::warn!(
                            coupon_id = cpn.id,
                            "imported coupon disabled: value/limit/window out of generation range"
                        );
                    }
                    cpn_show = false;
                }
                let c_at = ts_or_now(cpn.created_at);
                let u_at = ts_or_now(cpn.updated_at.or(cpn.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_coupon (id, code, name, "type", value, show, limit_use, limit_use_with_user, limit_plan_ids, limit_period, started_at, ended_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (id) DO UPDATE SET
                        code = EXCLUDED.code,
                        name = EXCLUDED.name,
                        "type" = EXCLUDED."type",
                        value = EXCLUDED.value,
                        show = EXCLUDED.show,
                        limit_use = EXCLUDED.limit_use,
                        limit_use_with_user = EXCLUDED.limit_use_with_user,
                        limit_plan_ids = EXCLUDED.limit_plan_ids,
                        limit_period = EXCLUDED.limit_period,
                        started_at = EXCLUDED.started_at,
                        ended_at = EXCLUDED.ended_at,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(cpn.id)
                .bind(&code)
                .bind(&name)
                .bind(cpn.coupon_type)
                .bind(cpn_value)
                .bind(cpn_show)
                .bind(cpn.limit_use)
                .bind(cpn.limit_use_with_user)
                .bind(limit_plan_ids)
                .bind(limit_period)
                .bind(started_at)
                .bind(ended_at)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                coupon_code_owner.insert(code, cpn.id);
                coupon_ids.insert(cpn.id);
                summary.coupons_imported += 1;
            }
            if !bundle.coupons.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_coupon', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_coupon), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_coupon', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_coupon', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_coupon', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Invite codes (1:1; only the user remap).
            for inv in &bundle.invite_codes {
                if !user_ids.contains(&inv.user_id) {
                    return Err(AppError::validation(format!(
                        "邀请码 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        inv.id, inv.user_id
                    )));
                }
                let (code, trunc) = truncate_varchar(&inv.code, 32);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = invite_code_owner.get(&code)
                    && owner != inv.id
                {
                    return Err(AppError::validation(format!(
                        "邀请码 {code} 已被 id={owner} 的邀请码占用（bundle id={}），请修正 bundle",
                        inv.id
                    )));
                }
                let c_at = ts_or_now(inv.created_at);
                let u_at = ts_or_now(inv.updated_at.or(inv.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_invite_code (id, user_id, code, status, pv, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7)
                    ON CONFLICT (id) DO UPDATE SET
                        user_id = EXCLUDED.user_id,
                        code = EXCLUDED.code,
                        status = EXCLUDED.status,
                        pv = EXCLUDED.pv,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(inv.id)
                .bind(inv.user_id)
                .bind(&code)
                .bind(inv.status)
                .bind(inv.pv.unwrap_or(0))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                invite_code_owner.insert(code, inv.id);
                summary.invite_codes_imported += 1;
            }
            if !bundle.invite_codes.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_invite_code', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_invite_code), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_invite_code', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_invite_code', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_invite_code', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Orders — the densest FK web and the only kind with a sentinel.
            // Pre-pass: find orders whose plan no longer exists. If any
            // exist, create the hidden orphan-plan sentinel FIRST (the FK
            // is NOT VALID but still enforced for new rows), then remap
            // each such order to it and report every case.
            let mut missing_plan_ids: Vec<i64> = Vec::new();
            {
                let mut seen: HashSet<i64> = HashSet::new();
                for ord in &bundle.orders {
                    if ord.plan_id != ORPHAN_PLAN_SENTINEL_ID
                        && !plan_ids.contains(&ord.plan_id)
                        && seen.insert(ord.plan_id)
                    {
                        missing_plan_ids.push(ord.plan_id);
                    }
                }
                // An order that already points at plan 0 is an orphan too.
                if bundle
                    .orders
                    .iter()
                    .any(|o| o.plan_id == ORPHAN_PLAN_SENTINEL_ID)
                    && !missing_plan_ids.contains(&ORPHAN_PLAN_SENTINEL_ID)
                {
                    missing_plan_ids.push(ORPHAN_PLAN_SENTINEL_ID);
                }
            }
            if !missing_plan_ids.is_empty() {
                sqlx::query(
                    r#"
                    INSERT INTO v2_plan (id, group_id, transfer_enable, name, prices, sell, speed_limit, device_limit, show, sort, renew, content, tags, reset_traffic_method, capacity_limit, created_at, updated_at)
                    VALUES (0, NULL, 0, $1, '{}'::jsonb, FALSE, NULL, NULL, FALSE, NULL, FALSE, '该套餐在原面板已删除；此为迁移占位套餐，不可售卖、不可见。', '[]'::jsonb, NULL, NULL, NOW(), NOW())
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        group_id = NULL,
                        transfer_enable = 0,
                        prices = '{}'::jsonb,
                        show = FALSE,
                        sell = FALSE,
                        renew = FALSE,
                        content = EXCLUDED.content,
                        updated_at = NOW()
                    "#,
                )
                .bind(ORPHAN_PLAN_SENTINEL_NAME)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_plan', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_plan), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_plan', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_plan', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_plan', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
                plan_ids.insert(ORPHAN_PLAN_SENTINEL_ID);
                summary.sentinel_plan_created = true;
            }
            // Callback dedup keeps the EARLIEST row (m2's order rule — the
            // opposite direction from coupons, mirroring the migration
            // itself), so the claim pass runs in ASCENDING id order.
            // Round-11 A附带②: coupon finite-limit map for the
            // coupon_limit_deducted backfill below (coupons are
            // imported before orders, so this sees bundle rows).
            let coupon_limit_use: std::collections::HashMap<i64, Option<i32>> =
                sqlx::query_as("SELECT id, limit_use FROM v2_coupon")
                    .fetch_all(&mut *tx)
                    .await?
                    .into_iter()
                    .collect();
            let mut orders_sorted: Vec<&LegacyOrderRecord> = bundle.orders.iter().collect();
            orders_sorted.sort_by_key(|o| o.id);
            for ord in orders_sorted {
                let period = match normalize_period(&ord.period) {
                    Some(p) => p,
                    None => {
                        return Err(invalid_enum("订单", ord.id, "period", &ord.period));
                    }
                };
                if !(1..=4).contains(&ord.order_type) {
                    return Err(invalid_enum(
                        "订单",
                        ord.id,
                        "type",
                        &ord.order_type.to_string(),
                    ));
                }
                let status = ord.status.unwrap_or(0);
                if !(0..=4).contains(&status) {
                    return Err(invalid_enum("订单", ord.id, "status", &status.to_string()));
                }
                let commission_status = ord.commission_status.unwrap_or(0);
                if !(0..=3).contains(&commission_status) {
                    return Err(invalid_enum(
                        "订单",
                        ord.id,
                        "commission_status",
                        &commission_status.to_string(),
                    ));
                }
                if !user_ids.contains(&ord.user_id) {
                    return Err(AppError::validation(format!(
                        "订单 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        ord.id, ord.user_id
                    )));
                }
                let (trade_no, trunc) = truncate_varchar(&ord.trade_no, 36);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = trade_no_owner.get(&trade_no)
                    && owner != ord.id
                {
                    return Err(AppError::validation(format!(
                        "订单 id={} 的 trade_no {trade_no} 已被订单 id={owner} 占用，请修正 bundle",
                        ord.id
                    )));
                }
                let plan_id = if plan_ids.contains(&ord.plan_id) {
                    ord.plan_id
                } else {
                    summary.orders_orphan_plan_remapped.push(OrphanOrderRemap {
                        order_id: ord.id,
                        missing_plan_id: ord.plan_id,
                    });
                    ORPHAN_PLAN_SENTINEL_ID
                };
                let invite_user_id = match ord.invite_user_id.filter(|&i| i > 0) {
                    Some(inviter) if user_ids.contains(&inviter) => Some(inviter),
                    Some(_) => {
                        summary.orders_invite_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                let coupon_id = match ord.coupon_id.filter(|&c| c > 0) {
                    Some(cid) if coupon_ids.contains(&cid) => Some(cid),
                    Some(_) => {
                        summary.orders_coupon_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                let payment_id = match ord.payment_id.filter(|&p| p > 0) {
                    Some(pid) if payment_ids.contains(&pid) => Some(pid),
                    Some(_) => {
                        summary.orders_payment_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                // Manual settlements (m8): `manual_paid = TRUE`,
                // `callback_no = NULL`. Other callbacks dedup with the m2
                // `-dup-<id>` rule against (payment_id, callback_no).
                let (manual_paid, mut callback_no) = split_manual_callback(ord.callback_no.clone());
                // Round-6 V7 (D6-M4): truncate BEFORE dedup so two
                // over-long callbacks sharing a 255-char prefix
                // dedupe instead of aborting on the unique index.
                if let Some(cb) = callback_no.clone() {
                    let (truncated, was_truncated) = truncate_varchar(&cb, 255);
                    if was_truncated {
                        summary.strings_truncated += 1;
                        callback_no = Some(truncated);
                    }
                }
                if let (Some(pid), Some(cb)) = (payment_id, callback_no.clone())
                    && !cb.is_empty()
                {
                    let key = (pid, cb.clone());
                    if let Some(&owner) = callback_owner.get(&key)
                        && owner != ord.id
                    {
                        let rewritten = probe_dedup_candidate(
                            &cb,
                            ord.id,
                            255,
                            |s: &str| (pid, s.to_string()),
                            &callback_owner,
                        );
                        // Same re-import rule as coupons: if the row already
                        // holds the rewritten value, nothing new to report.
                        if callback_owner.get(&(pid, rewritten.clone())).copied() != Some(ord.id) {
                            summary
                                .orders_callback_rewritten
                                .push(format!("{cb} -> {rewritten} (order id={})", ord.id));
                        }
                        callback_no = Some(rewritten);
                    }
                    if let Some(cb) = &callback_no {
                        callback_owner.insert((pid, cb.clone()), ord.id);
                    }
                }
                let (callback_no, trunc) = callback_no
                    .as_deref()
                    .map(|c| truncate_varchar(c, 255))
                    .unwrap_or_else(|| (String::new(), false));
                let callback_no = if ord.callback_no.is_some() && !manual_paid {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(callback_no)
                } else {
                    None
                };
                let c_at = ts_or_now(ord.created_at);
                let u_at = ts_or_now(ord.updated_at.or(ord.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_order (
                        id, invite_user_id, user_id, plan_id, coupon_id, payment_id,
                        "type", period, trade_no, callback_no,
                        total_amount, handling_amount, discount_amount, surplus_amount,
                        surplus_credit, balance_amount, surplus_order_ids,
                        status, commission_status, commission_balance, actual_commission_balance,
                        paid_at, manual_paid, created_at, updated_at, coupon_limit_deducted
                    )
                    VALUES (
                        $1, $2, $3, $4, $5, $6,
                        $7, $8, $9, $10,
                        $11, $12, $13, $14,
                        $15, $16, $17,
                        $18, $19, $20, $21,
                        $22, $23, $24, $25, $26
                    )
                    ON CONFLICT (id) DO UPDATE SET
                        invite_user_id = EXCLUDED.invite_user_id,
                        user_id = EXCLUDED.user_id,
                        plan_id = EXCLUDED.plan_id,
                        coupon_id = EXCLUDED.coupon_id,
                        payment_id = EXCLUDED.payment_id,
                        "type" = EXCLUDED."type",
                        period = EXCLUDED.period,
                        trade_no = EXCLUDED.trade_no,
                        callback_no = EXCLUDED.callback_no,
                        total_amount = EXCLUDED.total_amount,
                        handling_amount = EXCLUDED.handling_amount,
                        discount_amount = EXCLUDED.discount_amount,
                        surplus_amount = EXCLUDED.surplus_amount,
                        surplus_credit = EXCLUDED.surplus_credit,
                        balance_amount = EXCLUDED.balance_amount,
                        surplus_order_ids = EXCLUDED.surplus_order_ids,
                        status = EXCLUDED.status,
                        commission_status = EXCLUDED.commission_status,
                        commission_balance = EXCLUDED.commission_balance,
                        actual_commission_balance = EXCLUDED.actual_commission_balance,
                        paid_at = EXCLUDED.paid_at,
                        manual_paid = EXCLUDED.manual_paid,
                        updated_at = EXCLUDED.updated_at,
                        coupon_limit_deducted = EXCLUDED.coupon_limit_deducted
                    "#,
                )
                .bind(ord.id)
                .bind(invite_user_id)
                .bind(ord.user_id)
                .bind(plan_id)
                .bind(coupon_id)
                .bind(payment_id)
                .bind(ord.order_type)
                .bind(&period)
                .bind(&trade_no)
                .bind(callback_no)
                .bind(ord.total_amount.unwrap_or(0))
                .bind(ord.handling_amount)
                .bind(ord.discount_amount)
                .bind(ord.surplus_amount)
                .bind(ord.surplus_credit.or(ord.refund_amount))
                .bind(ord.balance_amount)
                .bind(normalize_json_nullable(&ord.surplus_order_ids).map(sqlx::types::Json))
                .bind(status)
                .bind(commission_status)
                .bind(ord.commission_balance.unwrap_or(0))
                .bind(ord.actual_commission_balance)
                .bind(ts_opt(ord.paid_at))
                .bind(manual_paid)
                .bind(c_at)
                .bind(u_at)
                // Round-10 A10-P2-2/D10-P2-4 + A15-P2-2
                // (`round15_coupon_marker_backfill`): pending/
                // processing AND completed(3)/discounted(4)
                // coupon orders deducted limit_use at the source;
                // completed/discounted may still claw back, so
                // their marker must exist for the pool restore.
                // Only when the coupon has a finite limit
                // (creation parity); unlimited deducts nothing.
                .bind(
                    coupon_id
                        .is_some_and(|cid| coupon_limit_use.get(&cid).is_some_and(|l| l.is_some()))
                        && matches!(status, 0 | 1 | 3 | 4),
                )
                .execute(&mut *tx)
                .await?;
                trade_no_owner.insert(trade_no, ord.id);
                summary.orders_imported += 1;
            }
            if !bundle.orders.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_order', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_order), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_order', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_order', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_order', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }
            // D-M20: clear newer financial state for bundle-covered
            // orders before backfilling attempts. A force re-import
            // overwrites the order/user money columns from the
            // bundle; leaving snapshot/clawback/reconciliation/
            // attempt rows from the newer state would let debt be
            // deducted twice or a clawback re-apply against
            // restored balances. Rows for orders NOT in the bundle
            // are retained (merge semantics, counted in
            // `existing_rows_retained`).
            if !bundle_order_ids.is_empty() {
                let mut cleared = 0u64;
                for delete_sql in [
                    "DELETE FROM v2_order_open_snapshot WHERE order_id = ANY($1)",
                    "DELETE FROM v2_order_clawback WHERE order_id = ANY($1)",
                    "DELETE FROM v2_payment_reconciliation WHERE order_id = ANY($1)",
                    "DELETE FROM v2_order_payment_attempt WHERE order_id = ANY($1)",
                ] {
                    let res = sqlx::query(delete_sql)
                        .bind(&bundle_order_ids)
                        .execute(&mut *tx)
                        .await?;
                    cleared += res.rows_affected();
                }
                summary.order_financial_state_cleared = cleared as usize;
            }
            // Backfill `v2_order_payment_attempt` for pending/processing
            // orders bound to a channel — the same SELECT as migration
            // `20261201000007` (incl. the currency snapshot CASE from
            // `20261206000001`). `NOT EXISTS` keeps re-imports idempotent.
            if !bundle.orders.is_empty() {
                let attempts = sqlx::query(
                    r#"
                    INSERT INTO v2_order_payment_attempt (
                        order_id, trade_no, payment_id, payment_method, payment_uuid,
                        total_amount, handling_amount, payable_amount, currency,
                        created_at, expires_at
                    )
                    SELECT
                        o.id,
                        o.trade_no,
                        o.payment_id,
                        p.payment,
                        p.uuid,
                        o.total_amount,
                        o.handling_amount,
                        o.total_amount + COALESCE(o.handling_amount, 0),
                        CASE
                            WHEN p.payment IN ('EPay', 'AlipayF2F') THEN 'CNY'
                            WHEN p.payment IN (
                                'StripeCheckout', 'Stripe', 'stripe', 'stripecheckout',
                                'stripecredit', 'stripealipay', 'stripewepay', 'stripeall',
                                'BTCPay', 'btcpay', 'Coinbase', 'coinbase'
                            ) THEN COALESCE(UPPER(NULLIF(p.config ->> 'currency', '')), 'CNY')
                            WHEN p.payment IN ('CoinPayments', 'coinpayments')
                                THEN UPPER(NULLIF(p.config ->> 'coinpayments_currency', ''))
                            WHEN p.payment IN ('MGate', 'mgate')
                                THEN UPPER(NULLIF(p.config ->> 'mgate_source_currency', ''))
                            ELSE NULL
                        END,
                        COALESCE(o.updated_at, o.created_at),
                        COALESCE(o.updated_at, o.created_at) + INTERVAL '2 hours'
                    FROM v2_order o
                    JOIN v2_payment p ON p.id = o.payment_id
                    WHERE o.id = ANY($1)
                      AND o.payment_id IS NOT NULL
                      AND o.status IN (0, 1)
                      AND NOT EXISTS (
                          SELECT 1
                          FROM v2_order_payment_attempt a
                          WHERE a.order_id = o.id
                            AND a.payment_id = o.payment_id
                      )
                    "#,
                )
                .bind(&bundle_order_ids)
                .execute(&mut *tx)
                .await?;
                summary.orders_payment_attempts_created = attempts.rows_affected() as usize;
            }

            // Commission / referral logs. Legacy duplicate payouts (same
            // trade_no + inviter twice — the original has no dedup) are
            // flagged `is_legacy_duplicate = TRUE` instead of being dropped,
            // using m7's rule: first row (lowest id) wins, later rows are
            // duplicates. Both user FKs are NOT NULL, so a missing user
            // fails loudly.
            let mut commission_sorted: Vec<&LegacyCommissionLogRecord> =
                bundle.commission_logs.iter().collect();
            commission_sorted.sort_by_key(|c| c.id);
            for clog in commission_sorted {
                if !user_ids.contains(&clog.invite_user_id) {
                    return Err(AppError::validation(format!(
                        "佣金记录 id={} 的邀请人 id={} 在目标库不存在，导入已中止",
                        clog.id, clog.invite_user_id
                    )));
                }
                if !user_ids.contains(&clog.user_id) {
                    return Err(AppError::validation(format!(
                        "佣金记录 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        clog.id, clog.user_id
                    )));
                }
                let (trade_no, trunc) = truncate_varchar(&clog.trade_no, 36);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let key = (trade_no.clone(), clog.invite_user_id);
                // m7's rule: the LOWEST id wins; every later row with the
                // same key is a legacy duplicate. The owner map is id-aware
                // so a re-import of the winning row does not flag itself.
                let is_legacy_duplicate = match commission_keys.get(&key) {
                    None => {
                        commission_keys.insert(key, clog.id);
                        false
                    }
                    Some(&owner) if owner == clog.id => false,
                    Some(&owner) if owner < clog.id => {
                        summary.commission_logs_flagged_legacy_duplicate += 1;
                        true
                    }
                    Some(&owner) => {
                        // An existing non-duplicate row has a HIGHER id:
                        // the imported row wins the key; flip the existing
                        // row to duplicate so the partial unique index stays
                        // satisfied and m7's lowest-id rule holds.
                        sqlx::query(
                            "UPDATE v2_commission_log SET is_legacy_duplicate = TRUE WHERE id = $1",
                        )
                        .bind(owner)
                        .execute(&mut *tx)
                        .await?;
                        summary.commission_logs_flagged_legacy_duplicate += 1;
                        commission_keys.insert(key, clog.id);
                        false
                    }
                };
                let c_at = ts_or_now(clog.created_at);
                let u_at = ts_or_now(clog.updated_at.or(clog.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_commission_log (id, invite_user_id, user_id, trade_no, order_amount, get_amount, is_legacy_duplicate, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        invite_user_id = EXCLUDED.invite_user_id,
                        user_id = EXCLUDED.user_id,
                        trade_no = EXCLUDED.trade_no,
                        order_amount = EXCLUDED.order_amount,
                        get_amount = EXCLUDED.get_amount,
                        is_legacy_duplicate = EXCLUDED.is_legacy_duplicate,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(clog.id)
                .bind(clog.invite_user_id)
                .bind(clog.user_id)
                .bind(&trade_no)
                .bind(clog.order_amount.unwrap_or(0))
                .bind(clog.get_amount.unwrap_or(0))
                .bind(is_legacy_duplicate)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.commission_logs_imported += 1;
            }
            if !bundle.commission_logs.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_commission_log', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_commission_log), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_commission_log', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_commission_log', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_commission_log', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Gift-card templates → codes → usages (import order is the FK
            // chain; usage FKs were tightened to RESTRICT in m7).
            for tpl in &bundle.gift_card_templates {
                if !(1..=10).contains(&tpl.template_type) {
                    return Err(invalid_enum(
                        "礼品卡模板",
                        tpl.id,
                        "type",
                        &tpl.template_type.to_string(),
                    ));
                }
                if !user_ids.contains(&tpl.admin_id) {
                    // No FK in PG and no fallback admin is invented: keep
                    // the id verbatim, count it, report it.
                    summary.gift_templates_admin_ref_missing += 1;
                }
                let (name, trunc) = truncate_varchar(&tpl.name, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (icon, trunc) = tpl
                    .icon
                    .as_deref()
                    .map(|s| truncate_varchar(s, 255))
                    .unwrap_or_else(|| (String::new(), false));
                let icon = if tpl.icon.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(icon)
                } else {
                    None
                };
                let (background_image, trunc) = tpl
                    .background_image
                    .as_deref()
                    .map(|s| truncate_varchar(s, 255))
                    .unwrap_or_else(|| (String::new(), false));
                let background_image = if tpl.background_image.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(background_image)
                } else {
                    None
                };
                let (theme_color, trunc) = tpl
                    .theme_color
                    .as_deref()
                    .map(|s| truncate_varchar(s, 16))
                    .unwrap_or_else(|| ("#1890ff".to_string(), false));
                if trunc {
                    summary.strings_truncated += 1;
                }
                // A: normalize integer-valued floats (10.0 -> 10) in
                // template JSON; reject true fractions naming the
                // template, instead of importing a card that grants 0.
                let mut tpl_conditions = normalize_json_nullable(&tpl.conditions);
                let mut tpl_rewards =
                    normalize_json_nullable(&tpl.rewards).unwrap_or_else(|| json!({}));
                let mut tpl_limits = normalize_json_nullable(&tpl.limits);
                let mut tpl_special = normalize_json_nullable(&tpl.special_config);
                for field in [
                    tpl_conditions.as_mut(),
                    Some(&mut tpl_rewards),
                    tpl_limits.as_mut(),
                    tpl_special.as_mut(),
                ]
                .into_iter()
                .flatten()
                {
                    normalize_gift_card_integer_floats(field).map_err(|e| {
                        AppError::validation(format!(
                            "礼品卡模板 id={} name={} 导入已中止: {e}",
                            tpl.id, tpl.name
                        ))
                    })?;
                }
                // Round-10 A10-P2-3: imported templates run the same
                // validation as admin save (bool/id-list/negative
                // shapes included) -- never import fail-open.
                let gift_validate = (|| -> Result<(), String> {
                    validate_gift_card_conditions(tpl_conditions.as_ref())?;
                    validate_gift_card_limits(tpl_limits.as_ref())?;
                    validate_gift_card_special_config(tpl_special.as_ref())?;
                    validate_gift_card_rewards(
                        tpl.template_type,
                        &tpl_rewards,
                        tpl_special.as_ref(),
                    )
                })();
                // Invalid templates import DISABLED + counted
                // (fail-closed, codes still FK-import; operator
                // repairs then re-enables) rather than aborting a
                // whole migration or importing fail-open.
                let mut tpl_status = tpl.status;
                if let Err(e) = gift_validate {
                    if tpl_status {
                        summary.numeric_values_clamped += 1;
                    }
                    tpl_status = false;
                    tracing::warn!(
                        template_id = tpl.id,
                        error = %e,
                        "imported gift-card template disabled: validation failed"
                    );
                }
                let c_at = ts_or_now(tpl.created_at);
                let u_at = ts_or_now(tpl.updated_at.or(tpl.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_gift_card_template (id, name, description, "type", status, conditions, rewards, limits, special_config, icon, background_image, theme_color, sort, admin_id, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        description = EXCLUDED.description,
                        "type" = EXCLUDED."type",
                        status = EXCLUDED.status,
                        conditions = EXCLUDED.conditions,
                        rewards = EXCLUDED.rewards,
                        limits = EXCLUDED.limits,
                        special_config = EXCLUDED.special_config,
                        icon = EXCLUDED.icon,
                        background_image = EXCLUDED.background_image,
                        theme_color = EXCLUDED.theme_color,
                        sort = EXCLUDED.sort,
                        admin_id = EXCLUDED.admin_id,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(tpl.id)
                .bind(&name)
                .bind(&tpl.description)
                .bind(tpl.template_type)
                .bind(tpl_status)
                .bind(tpl_conditions.map(sqlx::types::Json))
.bind(sqlx::types::Json(tpl_rewards))
                .bind(tpl_limits.map(sqlx::types::Json))
                .bind(tpl_special.map(sqlx::types::Json))
                .bind(icon)
                .bind(background_image)
                .bind(&theme_color)
                .bind(tpl.sort.unwrap_or(0))
                .bind(tpl.admin_id)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                gift_template_ids.insert(tpl.id);
                summary.gift_templates_imported += 1;
            }
            if !bundle.gift_card_templates.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_gift_card_template', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_gift_card_template), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_gift_card_template', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_gift_card_template', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_gift_card_template', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for code in &bundle.gift_card_codes {
                if !gift_template_ids.contains(&code.template_id) {
                    return Err(AppError::validation(format!(
                        "礼品卡兑换码 id={} 的模板 id={} 在目标库不存在，导入已中止",
                        code.id, code.template_id
                    )));
                }
                let status = code.status.unwrap_or(0);
                if !(0..=3).contains(&status) {
                    return Err(invalid_enum(
                        "礼品卡兑换码",
                        code.id,
                        "status",
                        &status.to_string(),
                    ));
                }
                let (code_str, trunc) = truncate_varchar(&code.code, 32);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = gift_code_owner.get(&code_str)
                    && owner != code.id
                {
                    return Err(AppError::validation(format!(
                        "礼品卡兑换码 {code_str} 已被 id={owner} 的兑换码占用（bundle id={}），请修正 bundle",
                        code.id
                    )));
                }
                let user_id = match code.user_id.filter(|&u| u > 0) {
                    Some(uid) if user_ids.contains(&uid) => Some(uid),
                    Some(_) => {
                        summary.gift_codes_user_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                let (batch_id, trunc) = code
                    .batch_id
                    .as_deref()
                    .map(|s| truncate_varchar(s, 32))
                    .unwrap_or_else(|| (String::new(), false));
                let batch_id = if code.batch_id.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(batch_id)
                } else {
                    None
                };
                let c_at = ts_or_now(code.created_at);
                let u_at = ts_or_now(code.updated_at.or(code.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_gift_card_code (id, template_id, code, batch_id, status, user_id, used_at, expires_at, actual_rewards, usage_count, max_usage, metadata, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (id) DO UPDATE SET
                        template_id = EXCLUDED.template_id,
                        code = EXCLUDED.code,
                        batch_id = EXCLUDED.batch_id,
                        status = EXCLUDED.status,
                        user_id = EXCLUDED.user_id,
                        used_at = EXCLUDED.used_at,
                        expires_at = EXCLUDED.expires_at,
                        actual_rewards = EXCLUDED.actual_rewards,
                        usage_count = EXCLUDED.usage_count,
                        max_usage = EXCLUDED.max_usage,
                        metadata = EXCLUDED.metadata,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(code.id)
                .bind(code.template_id)
                .bind(&code_str)
                .bind(batch_id)
                .bind(status)
                .bind(user_id)
                .bind(ts_opt(code.used_at))
                .bind(ts_opt(code.expires_at))
                .bind(normalize_json_nullable(&code.actual_rewards).map(sqlx::types::Json))
                .bind(code.usage_count.unwrap_or(0).max(0))
                .bind(code.max_usage.unwrap_or(1).max(0))
                .bind(normalize_json_nullable(&code.metadata).map(sqlx::types::Json))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                gift_code_owner.insert(code_str, code.id);
                gift_code_ids.insert(code.id);
                summary.gift_codes_imported += 1;
            }
            if !bundle.gift_card_codes.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_gift_card_code', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_gift_card_code), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_gift_card_code', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_gift_card_code', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_gift_card_code', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for usage in &bundle.gift_card_usages {
                if !gift_code_ids.contains(&usage.code_id) {
                    return Err(AppError::validation(format!(
                        "礼品卡使用记录 id={} 的兑换码 id={} 在目标库不存在，导入已中止",
                        usage.id, usage.code_id
                    )));
                }
                if !gift_template_ids.contains(&usage.template_id) {
                    return Err(AppError::validation(format!(
                        "礼品卡使用记录 id={} 的模板 id={} 在目标库不存在，导入已中止",
                        usage.id, usage.template_id
                    )));
                }
                if !user_ids.contains(&usage.user_id) {
                    return Err(AppError::validation(format!(
                        "礼品卡使用记录 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        usage.id, usage.user_id
                    )));
                }
                let invite_user_id = match usage.invite_user_id.filter(|&i| i > 0) {
                    Some(inviter) if user_ids.contains(&inviter) => Some(inviter),
                    Some(_) => {
                        summary.gift_usages_invite_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                let multiplier_bps = usage.multiplier_bps.unwrap_or_else(|| {
                    usage
                        .multiplier_applied
                        .map(|m| decimal_to_bps(m) as i32)
                        .unwrap_or(10_000)
                });
                let (ip_address, trunc) = usage
                    .ip_address
                    .as_deref()
                    .map(|s| truncate_varchar(s, 128))
                    .unwrap_or_else(|| (String::new(), false));
                let ip_address = if usage.ip_address.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(ip_address)
                } else {
                    None
                };
                let c_at = ts_or_now(usage.created_at);
                sqlx::query(
                    r#"
                    INSERT INTO v2_gift_card_usage (id, code_id, template_id, user_id, invite_user_id, rewards_given, invite_rewards, user_level_at_use, plan_id_at_use, multiplier_bps, ip_address, user_agent, notes, created_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (id) DO UPDATE SET
                        code_id = EXCLUDED.code_id,
                        template_id = EXCLUDED.template_id,
                        user_id = EXCLUDED.user_id,
                        invite_user_id = EXCLUDED.invite_user_id,
                        rewards_given = EXCLUDED.rewards_given,
                        invite_rewards = EXCLUDED.invite_rewards,
                        user_level_at_use = EXCLUDED.user_level_at_use,
                        plan_id_at_use = EXCLUDED.plan_id_at_use,
                        multiplier_bps = EXCLUDED.multiplier_bps,
                        ip_address = EXCLUDED.ip_address,
                        user_agent = EXCLUDED.user_agent,
                        notes = EXCLUDED.notes
                    "#,
                )
                .bind(usage.id)
                .bind(usage.code_id)
                .bind(usage.template_id)
                .bind(usage.user_id)
                .bind(invite_user_id)
                .bind(sqlx::types::Json(
                    normalize_json_nullable(&usage.rewards_given).unwrap_or_else(|| json!({})),
                ))
                .bind(normalize_json_nullable(&usage.invite_rewards).map(sqlx::types::Json))
                .bind(usage.user_level_at_use)
                .bind(usage.plan_id_at_use)
                .bind(multiplier_bps)
                .bind(ip_address)
                .bind(&usage.user_agent)
                .bind(&usage.notes)
                .bind(c_at)
                .execute(&mut *tx)
                .await?;
                summary.gift_usages_imported += 1;
            }
            if !bundle.gift_card_usages.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_gift_card_usage', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_gift_card_usage), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_gift_card_usage', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_gift_card_usage', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_gift_card_usage', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Tickets + messages. `is_admin` is PG-only, derived exactly by
            // the original's own rule (`TicketService.php:25`): a message is
            // from an admin iff its author is not the ticket's owner.
            for tick in &bundle.tickets {
                if !user_ids.contains(&tick.user_id) {
                    return Err(AppError::validation(format!(
                        "工单 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        tick.id, tick.user_id
                    )));
                }
                let status = tick.status.unwrap_or(0);
                if !(0..=1).contains(&status) {
                    return Err(invalid_enum("工单", tick.id, "status", &status.to_string()));
                }
                let reply_status = tick.reply_status.unwrap_or(0);
                if !(0..=1).contains(&reply_status) {
                    return Err(invalid_enum(
                        "工单",
                        tick.id,
                        "reply_status",
                        &reply_status.to_string(),
                    ));
                }
                let last_reply_user_id = match tick.last_reply_user_id.filter(|&u| u > 0) {
                    Some(uid) if user_ids.contains(&uid) => Some(uid),
                    Some(_) => {
                        summary.tickets_last_reply_ref_skipped += 1;
                        None
                    }
                    None => None,
                };
                let (subject, trunc) = truncate_varchar(&tick.subject, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(tick.created_at);
                let u_at = ts_or_now(tick.updated_at.or(tick.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_ticket (id, user_id, subject, level, status, reply_status, last_reply_user_id, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        user_id = EXCLUDED.user_id,
                        subject = EXCLUDED.subject,
                        level = EXCLUDED.level,
                        status = EXCLUDED.status,
                        reply_status = EXCLUDED.reply_status,
                        last_reply_user_id = EXCLUDED.last_reply_user_id,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(tick.id)
                .bind(tick.user_id)
                .bind(&subject)
                .bind(tick.level.unwrap_or(0).max(0))
                .bind(status)
                .bind(reply_status)
                .bind(last_reply_user_id)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                ticket_owner.insert(tick.id, tick.user_id);
                summary.tickets_imported += 1;
            }
            if !bundle.tickets.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_ticket', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_ticket), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_ticket', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_ticket', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_ticket', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for msg in &bundle.ticket_messages {
                let Some(&owner) = ticket_owner.get(&msg.ticket_id) else {
                    return Err(AppError::validation(format!(
                        "工单消息 id={} 的工单 id={} 在目标库不存在，导入已中止",
                        msg.id, msg.ticket_id
                    )));
                };
                if !user_ids.contains(&msg.user_id) {
                    return Err(AppError::validation(format!(
                        "工单消息 id={} 的用户 id={} 在目标库不存在，导入已中止",
                        msg.id, msg.user_id
                    )));
                }
                let is_admin = msg.user_id != owner;
                let c_at = ts_or_now(msg.created_at);
                let u_at = ts_or_now(msg.updated_at.or(msg.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_ticket_message (id, user_id, ticket_id, message, is_admin, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7)
                    ON CONFLICT (id) DO UPDATE SET
                        user_id = EXCLUDED.user_id,
                        ticket_id = EXCLUDED.ticket_id,
                        message = EXCLUDED.message,
                        is_admin = EXCLUDED.is_admin,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(msg.id)
                .bind(msg.user_id)
                .bind(msg.ticket_id)
                .bind(&msg.message)
                .bind(is_admin)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.ticket_messages_imported += 1;
            }
            if !bundle.ticket_messages.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_ticket_message', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_ticket_message), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_ticket_message', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_ticket_message', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_ticket_message', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Notices + knowledge articles.
            for ntc in &bundle.notices {
                let (title, trunc) = truncate_varchar(&ntc.title, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (img_url, trunc) = ntc
                    .img_url
                    .as_deref()
                    .map(|u| truncate_varchar(u, 512))
                    .unwrap_or_else(|| (String::new(), false));
                let img_url = if ntc.img_url.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(img_url)
                } else {
                    None
                };
                let c_at = ts_or_now(ntc.created_at);
                let u_at = ts_or_now(ntc.updated_at.or(ntc.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_notice (id, sort, title, content, show, img_url, tags, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        sort = EXCLUDED.sort,
                        title = EXCLUDED.title,
                        content = EXCLUDED.content,
                        show = EXCLUDED.show,
                        img_url = EXCLUDED.img_url,
                        tags = EXCLUDED.tags,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(ntc.id)
                .bind(ntc.sort)
                .bind(&title)
                .bind(&ntc.content)
                .bind(ntc.show.unwrap_or(false))
                .bind(img_url)
                .bind(sqlx::types::Json(normalize_json_string_vec(&ntc.tags)))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.notices_imported += 1;
            }
            if !bundle.notices.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_notice', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_notice), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_notice', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_notice', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_notice', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for kb in &bundle.knowledge {
                let (language, trunc) = truncate_varchar(&kb.language, 16);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (category, trunc) = truncate_varchar(&kb.category, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (title, trunc) = truncate_varchar(&kb.title, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(kb.created_at);
                let u_at = ts_or_now(kb.updated_at.or(kb.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_knowledge (id, language, category, title, body, sort, show, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        language = EXCLUDED.language,
                        category = EXCLUDED.category,
                        title = EXCLUDED.title,
                        body = EXCLUDED.body,
                        sort = EXCLUDED.sort,
                        show = EXCLUDED.show,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(kb.id)
                .bind(&language)
                .bind(&category)
                .bind(&title)
                .bind(&kb.body)
                .bind(kb.sort)
                .bind(kb.show.unwrap_or(false))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.knowledge_imported += 1;
            }
            if !bundle.knowledge.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_knowledge', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_knowledge), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_knowledge', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_knowledge', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_knowledge', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Mail + subscribe templates. `name` is UNIQUE: a clash under a
            // different id fails loudly (same rule as the user email clash).
            for tpl in &bundle.mail_templates {
                // R3 P1-10 (D3-M2): truncate FIRST, then check the
                // owner map with the stored form. Checking the raw
                // name let two >64-char names sharing a prefix both
                // pass and abort on the UNIQUE constraint mid-import.
                let (name, trunc) = truncate_varchar(&tpl.name, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = mail_template_owner.get(&name)
                    && owner != tpl.id
                {
                    return Err(AppError::validation(format!(
                        "邮件模板 {} 已被 id={owner} 的模板占用（bundle id={}），请修正 bundle",
                        tpl.name, tpl.id
                    )));
                }
                let (subject, trunc) = truncate_varchar(&tpl.subject, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(tpl.created_at);
                let u_at = ts_or_now(tpl.updated_at.or(tpl.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_mail_templates (id, name, subject, content, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6)
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        subject = EXCLUDED.subject,
                        content = EXCLUDED.content,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(tpl.id)
                .bind(&name)
                .bind(&subject)
                .bind(&tpl.content)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                mail_template_owner.insert(name, tpl.id);
                summary.mail_templates_imported += 1;
            }
            if !bundle.mail_templates.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_mail_templates', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_mail_templates), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_mail_templates', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_mail_templates', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_mail_templates', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            for tpl in &bundle.subscribe_templates {
                // R3 P1-10 (D3-M2): truncate FIRST, then check the
                // owner map with the stored form. Checking the raw
                // name let two >64-char names sharing a prefix both
                // pass and abort on the UNIQUE constraint mid-import.
                let (name, trunc) = truncate_varchar(&tpl.name, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                if let Some(&owner) = subscribe_template_owner.get(&name)
                    && owner != tpl.id
                {
                    return Err(AppError::validation(format!(
                        "订阅模板 {} 已被 id={owner} 的模板占用（bundle id={}），请修正 bundle",
                        tpl.name, tpl.id
                    )));
                }
                let c_at = ts_or_now(tpl.created_at);
                let u_at = ts_or_now(tpl.updated_at.or(tpl.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_subscribe_templates (id, name, content, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5)
                    ON CONFLICT (id) DO UPDATE SET
                        name = EXCLUDED.name,
                        content = EXCLUDED.content,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(tpl.id)
                .bind(&name)
                .bind(&tpl.content)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                subscribe_template_owner.insert(name, tpl.id);
                summary.subscribe_templates_imported += 1;
            }
            if !bundle.subscribe_templates.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_subscribe_templates', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_subscribe_templates), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_subscribe_templates', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_subscribe_templates', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_subscribe_templates', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Mail logs — no retention in the original (never deleted), no
            // FKs: every row is imported.
            for ml in &bundle.mail_logs {
                let (email, trunc) = truncate_varchar(&ml.email, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (subject, trunc) = truncate_varchar(&ml.subject, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (template_name, trunc) = truncate_varchar(&ml.template_name, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(ml.created_at);
                let u_at = ts_or_now(ml.updated_at.or(ml.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_mail_log (id, email, subject, template_name, error, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7)
                    ON CONFLICT (id) DO UPDATE SET
                        email = EXCLUDED.email,
                        subject = EXCLUDED.subject,
                        template_name = EXCLUDED.template_name,
                        error = EXCLUDED.error,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(ml.id)
                .bind(&email)
                .bind(&subject)
                .bind(&template_name)
                .bind(&ml.error)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.mail_logs_imported += 1;
            }
            if !bundle.mail_logs.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_mail_log', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_mail_log), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_mail_log', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_mail_log', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_mail_log', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Aggregate stats — the original never deletes `v2_stat`, so
            // every row is imported. `record_at` is the local-day start
            // (`StatisticalService`); the instant is preserved as-is.
            let (agg_stats, merged, unparseable) = aggregate_stats(&bundle.stats);
            summary.stat_rows_merged += merged;
            summary.stats_transfer_total_unparseable += unparseable;
            for st in &agg_stats {
                let record_type = match validate_record_type("统计", st.id, &st.record_type) {
                    Ok(t) => t,
                    Err(_) => {
                        summary.stat_rows_skipped_invalid_record_type += 1;
                        continue;
                    }
                };
                let (transfer_used_total, _) = parse_transfer_used_total(&st.transfer_used_total);
                // R3 D3-M6: missing record_at is skipped+counted,
                // never imported as "now" (it also bypassed
                // retention that way).
                let Some(record_at) = ts_opt(st.record_at) else {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                };
                let c_at = ts_or_now(st.created_at);
                let u_at = ts_or_now(st.updated_at.or(st.created_at));
                // Round-4 T6 (D4-M3): id/unique-key cross collision.
                // If this id exists under a different key while the
                // target key is held by another id, ON CONFLICT on
                // the unique key cannot arbitrate the PK and the
                // whole import aborts. The bundle row is
                // authoritative for its key: drop the stale id row
                // first, then upsert by key.
                // Round-5 U6: delete the stale id row ONLY on a true
                // cross collision (another id holds the target key);
                // count it. No collision: the upsert below arbitrates
                // on id and moves the row to the bundle key.
                let stat_collision: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_stat WHERE record_type = $1 AND record_at = $2 AND id <> $3)",
                )
                .bind(&record_type)
                .bind(record_at)
                .bind(st.id)
                .fetch_one(&mut *tx)
                .await?;
                if stat_collision {
                    let deleted = sqlx::query(
                        "DELETE FROM v2_stat WHERE id = $1 AND NOT (record_type = $2 AND record_at = $3)",
                    )
                    .bind(st.id)
                    .bind(&record_type)
                    .bind(record_at)
                    .execute(&mut *tx)
                    .await?;
                    summary.stat_stale_rows_deleted += deleted.rows_affected() as usize;
                }
                sqlx::query(if stat_collision {
                    r#"
                    INSERT INTO v2_stat (id, record_at, record_type, order_count, order_total, commission_count, commission_total, paid_count, paid_total, register_count, invite_count, transfer_used_total, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (record_type, record_at) DO UPDATE SET
                        order_count = EXCLUDED.order_count,
                        order_total = EXCLUDED.order_total,
                        commission_count = EXCLUDED.commission_count,
                        commission_total = EXCLUDED.commission_total,
                        paid_count = EXCLUDED.paid_count,
                        paid_total = EXCLUDED.paid_total,
                        register_count = EXCLUDED.register_count,
                        invite_count = EXCLUDED.invite_count,
                        transfer_used_total = EXCLUDED.transfer_used_total,
                        updated_at = EXCLUDED.updated_at
                    "#
                } else {
                    r#"
                    INSERT INTO v2_stat (id, record_at, record_type, order_count, order_total, commission_count, commission_total, paid_count, paid_total, register_count, invite_count, transfer_used_total, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (id) DO UPDATE SET
                        record_at = EXCLUDED.record_at,
                        record_type = EXCLUDED.record_type,
                        order_count = EXCLUDED.order_count,
                        order_total = EXCLUDED.order_total,
                        commission_count = EXCLUDED.commission_count,
                        commission_total = EXCLUDED.commission_total,
                        paid_count = EXCLUDED.paid_count,
                        paid_total = EXCLUDED.paid_total,
                        register_count = EXCLUDED.register_count,
                        invite_count = EXCLUDED.invite_count,
                        transfer_used_total = EXCLUDED.transfer_used_total,
                        updated_at = EXCLUDED.updated_at
                    "#
                })
                .bind(st.id)
                .bind(record_at)
                .bind(&record_type)
                .bind(st.order_count.unwrap_or(0).max(0))
                .bind(st.order_total.unwrap_or(0).max(0))
                .bind(st.commission_count.unwrap_or(0).max(0))
                .bind(st.commission_total.unwrap_or(0).max(0))
                .bind(st.paid_count.unwrap_or(0).max(0))
                .bind(st.paid_total.unwrap_or(0).max(0))
                .bind(st.register_count.unwrap_or(0).max(0))
                .bind(st.invite_count.unwrap_or(0).max(0))
                .bind(transfer_used_total.max(0))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.numeric_values_clamped += [
                    st.order_count.map(i64::from),
                    st.order_total,
                    st.commission_count.map(i64::from),
                    st.commission_total,
                    st.paid_count.map(i64::from),
                    st.paid_total,
                    st.register_count.map(i64::from),
                    st.invite_count.map(i64::from),
                    Some(transfer_used_total),
                ]
                .iter()
                .filter(|v| v.is_some_and(|n| n < 0))
                .count();
                summary.stats_imported += 1;
            }
            if !bundle.stats.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_stat', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_stat), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_stat', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_stat', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_stat', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Per-user stats — retention: user policy keeps only the
            // most recent 7 days (manifest cutoff), so older rows are
            // skipped (counted), not imported. Ownerless rows (user
            // gone) are skipped the same way (derived aggregate).
            let (agg_stat_users, merged) = aggregate_stat_users(&bundle.stat_users);
            summary.stat_rows_merged += merged;
            for su in &agg_stat_users {
                let record_type = match validate_record_type("用户统计", su.id, &su.record_type)
                {
                    Ok(t) => t,
                    Err(_) => {
                        summary.stat_rows_skipped_invalid_record_type += 1;
                        continue;
                    }
                };
                let Some(record_at) = ts_opt(su.record_at) else {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                };
                if stat_cutoff.is_some_and(|cutoff| record_at < cutoff) {
                    summary.stat_users_skipped_retention += 1;
                    continue;
                }
                if !user_ids.contains(&su.user_id) {
                    summary.stat_users_skipped_missing_user += 1;
                    continue;
                }
                let server_rate_bps = su
                    .server_rate_bps
                    .or_else(|| su.server_rate.map(decimal_to_bps));
                let c_at = ts_or_now(su.created_at);
                let u_at = ts_or_now(su.updated_at.or(su.created_at));
                let stat_collision: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_stat_user WHERE user_id = $1 AND server_rate_bps = $2 AND record_type = $3 AND record_at = $4 AND id <> $5)",
                )
                .bind(su.user_id)
                .bind(server_rate_bps.unwrap_or(10_000))
                .bind(&record_type)
                .bind(record_at)
                .bind(su.id)
                .fetch_one(&mut *tx)
                .await?;
                if stat_collision {
                    let deleted = sqlx::query(
                        "DELETE FROM v2_stat_user WHERE id = $1 AND NOT (user_id = $2 AND server_rate_bps = $3 AND record_type = $4 AND record_at = $5)",
                    )
                    .bind(su.id)
                    .bind(su.user_id)
                    .bind(server_rate_bps.unwrap_or(10_000))
                    .bind(&record_type)
                    .bind(record_at)
                    .execute(&mut *tx)
                    .await?;
                    summary.stat_stale_rows_deleted += deleted.rows_affected() as usize;
                }
                sqlx::query(if stat_collision {
                    r#"
                    INSERT INTO v2_stat_user (id, user_id, server_rate_bps, u, d, record_type, record_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (user_id, server_rate_bps, record_type, record_at) DO UPDATE SET
                        u = EXCLUDED.u,
                        d = EXCLUDED.d,
                        updated_at = EXCLUDED.updated_at
                    "#
                } else {
                    r#"
                    INSERT INTO v2_stat_user (id, user_id, server_rate_bps, u, d, record_type, record_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        user_id = EXCLUDED.user_id,
                        server_rate_bps = EXCLUDED.server_rate_bps,
                        u = EXCLUDED.u,
                        d = EXCLUDED.d,
                        record_type = EXCLUDED.record_type,
                        record_at = EXCLUDED.record_at,
                        updated_at = EXCLUDED.updated_at
                    "#
                })
                .bind(su.id)
                .bind(su.user_id)
                .bind(server_rate_bps.unwrap_or(10_000))
                .bind(su.u.unwrap_or(0).max(0))
                .bind(su.d.unwrap_or(0).max(0))
                .bind(&record_type)
                .bind(record_at)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.numeric_values_clamped += [su.u, su.d]
                    .iter()
                    .filter(|v| v.is_some_and(|n| n < 0))
                    .count();
                summary.stat_users_imported += 1;
            }
            if !bundle.stat_users.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_stat_user', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_stat_user), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_stat_user', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_stat_user', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_stat_user', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Per-server stats — the manifest's `stat_servers` 2-month
            // retention cutoff (not the 7-day `stat_users` cutoff), with
            // the same ownerless-skip rule as per-user stats.
            let (agg_stat_servers, merged) = aggregate_stat_servers(&bundle.stat_servers);
            summary.stat_rows_merged += merged;
            for ss in &agg_stat_servers {
                let record_type = match validate_record_type("节点统计", ss.id, &ss.record_type)
                {
                    Ok(t) => t,
                    Err(_) => {
                        summary.stat_rows_skipped_invalid_record_type += 1;
                        continue;
                    }
                };
                let Some(record_at) = ts_opt(ss.record_at) else {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                };
                if server_stat_cutoff.is_some_and(|cutoff| record_at < cutoff) {
                    summary.stat_servers_skipped_retention += 1;
                    continue;
                }
                if !server_ids.contains(&ss.server_id) {
                    summary.stat_servers_skipped_missing_server += 1;
                    continue;
                }
                let (server_type, trunc) = truncate_varchar(&ss.server_type, 32);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(ss.created_at);
                let u_at = ts_or_now(ss.updated_at.or(ss.created_at));
                let stat_collision: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM v2_stat_server WHERE server_id = $1 AND server_type = $2 AND record_type = $3 AND record_at = $4 AND id <> $5)",
                )
                .bind(ss.server_id)
                .bind(&server_type)
                .bind(&record_type)
                .bind(record_at)
                .bind(ss.id)
                .fetch_one(&mut *tx)
                .await?;
                if stat_collision {
                    let deleted = sqlx::query(
                        "DELETE FROM v2_stat_server WHERE id = $1 AND NOT (server_id = $2 AND server_type = $3 AND record_type = $4 AND record_at = $5)",
                    )
                    .bind(ss.id)
                    .bind(ss.server_id)
                    .bind(&server_type)
                    .bind(&record_type)
                    .bind(record_at)
                    .execute(&mut *tx)
                    .await?;
                    summary.stat_stale_rows_deleted += deleted.rows_affected() as usize;
                }
                sqlx::query(if stat_collision {
                    r#"
                    INSERT INTO v2_stat_server (id, server_id, server_type, u, d, record_type, record_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (server_id, server_type, record_type, record_at) DO UPDATE SET
                        u = EXCLUDED.u,
                        d = EXCLUDED.d,
                        updated_at = EXCLUDED.updated_at
                    "#
                } else {
                    r#"
                    INSERT INTO v2_stat_server (id, server_id, server_type, u, d, record_type, record_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        server_id = EXCLUDED.server_id,
                        server_type = EXCLUDED.server_type,
                        u = EXCLUDED.u,
                        d = EXCLUDED.d,
                        record_type = EXCLUDED.record_type,
                        record_at = EXCLUDED.record_at,
                        updated_at = EXCLUDED.updated_at
                    "#
                })
                .bind(ss.id)
                .bind(ss.server_id)
                .bind(&server_type)
                .bind(ss.u.unwrap_or(0).max(0))
                .bind(ss.d.unwrap_or(0).max(0))
                .bind(&record_type)
                .bind(record_at)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.numeric_values_clamped += [ss.u, ss.d]
                    .iter()
                    .filter(|v| v.is_some_and(|n| n < 0))
                    .count();
                summary.stat_servers_imported += 1;
            }
            if !bundle.stat_servers.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_stat_server', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_stat_server), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_stat_server', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_stat_server', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_stat_server', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Traffic-reset logs — never deleted upstream, so no retention
            // cutoff; a row whose user is gone is skipped (operational
            // history with no owner and no consumer).
            for rl in &bundle.traffic_reset_logs {
                if ts_opt(rl.reset_time).is_none() {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                }
                if !user_ids.contains(&rl.user_id) {
                    summary.traffic_reset_logs_skipped_missing_user += 1;
                    continue;
                }
                let (reset_type, trunc) = truncate_varchar(&rl.reset_type, 50);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (trigger_source, trunc) = truncate_varchar(&rl.trigger_source, 50);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let c_at = ts_or_now(rl.created_at);
                let u_at = ts_or_now(rl.updated_at.or(rl.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_traffic_reset_logs (id, user_id, reset_type, reset_time, old_upload, old_download, old_total, new_upload, new_download, new_total, trigger_source, metadata, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                    ON CONFLICT (id) DO UPDATE SET
                        user_id = EXCLUDED.user_id,
                        reset_type = EXCLUDED.reset_type,
                        reset_time = EXCLUDED.reset_time,
                        old_upload = EXCLUDED.old_upload,
                        old_download = EXCLUDED.old_download,
                        old_total = EXCLUDED.old_total,
                        new_upload = EXCLUDED.new_upload,
                        new_download = EXCLUDED.new_download,
                        new_total = EXCLUDED.new_total,
                        trigger_source = EXCLUDED.trigger_source,
                        metadata = EXCLUDED.metadata,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(rl.id)
                .bind(rl.user_id)
                .bind(&reset_type)
                .bind(ts_or_now(rl.reset_time))
                .bind(rl.old_upload.unwrap_or(0))
                .bind(rl.old_download.unwrap_or(0))
                .bind(rl.old_total.unwrap_or(0))
                .bind(rl.new_upload.unwrap_or(0))
                .bind(rl.new_download.unwrap_or(0))
                .bind(rl.new_total.unwrap_or(0))
                .bind(&trigger_source)
                .bind(normalize_json_nullable(&rl.metadata).map(sqlx::types::Json))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.traffic_reset_logs_imported += 1;
            }
            if !bundle.traffic_reset_logs.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_traffic_reset_logs', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_traffic_reset_logs), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_traffic_reset_logs', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_traffic_reset_logs', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_traffic_reset_logs', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Admin audit log — retention: the original's daily `reset:log`
            // deletes rows older than 3 months, so older rows are skipped
            // (counted). Pre-2026-03-11 `v2_log` rows have no PG table and
            // are NOT imported at all (drop with a report, per assessment);
            // the exporter reports their count.
            for al in &bundle.admin_audit_logs {
                let Some(created) = ts_opt(al.created_at) else {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                };
                if audit_cutoff.is_some_and(|cutoff| created < cutoff) {
                    summary.audit_logs_skipped_retention += 1;
                    continue;
                }
                let (action, trunc) = truncate_varchar(&al.action, 64);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (method, trunc) = truncate_varchar(&al.method, 10);
                if trunc {
                    summary.strings_truncated += 1;
                }
                // Round-4 T3 (D4-M1/L10): imported audit rows go
                // through the same scrub as live writes. The old
                // bundle predates the scrub, so request_data can
                // carry key_content/passwords and uri the real
                // secure_path / subscription token; importing them
                // verbatim re-polluted the cleaned table (00004 only
                // cleaned rows present at migration time).
                let sanitized_uri = sanitize_audit_uri(&al.uri);
                let (uri, trunc) = truncate_varchar(&sanitized_uri, 512);
                if trunc {
                    summary.strings_truncated += 1;
                }
                let (ip, trunc) = al
                    .ip
                    .as_deref()
                    .map(|s| truncate_varchar(s, 128))
                    .unwrap_or_else(|| (String::new(), false));
                let ip = if al.ip.is_some() {
                    if trunc {
                        summary.strings_truncated += 1;
                    }
                    Some(ip)
                } else {
                    None
                };
                let raw_request_data = normalize_json_nullable(&al.request_data);
                let request_data = raw_request_data
                    .as_ref()
                    .map(sanitize_audit_payload)
                    .filter(|v| !v.is_null());
                if request_data != raw_request_data || sanitized_uri != al.uri {
                    summary.audit_logs_sanitized += 1;
                }
                let c_at = ts_or_now(al.created_at);
                let u_at = ts_or_now(al.updated_at.or(al.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_admin_audit_log (id, admin_id, action, method, uri, request_data, ip, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                    ON CONFLICT (id) DO UPDATE SET
                        admin_id = EXCLUDED.admin_id,
                        action = EXCLUDED.action,
                        method = EXCLUDED.method,
                        uri = EXCLUDED.uri,
                        request_data = EXCLUDED.request_data,
                        ip = EXCLUDED.ip,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(al.id)
                .bind(al.admin_id)
                .bind(&action)
                .bind(&method)
                .bind(&uri)
                .bind(request_data.map(sqlx::types::Json))
                .bind(ip)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.audit_logs_imported += 1;
            }
            if !bundle.admin_audit_logs.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_admin_audit_log', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_admin_audit_log), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_admin_audit_log', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_admin_audit_log', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_admin_audit_log', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Login sessions (Sanctum tokens). Importing them preserves
            // logged-in sessions across cutover. A session whose user is
            // gone is skipped (ephemeral auth state, no owner).
            for tok in &bundle.access_tokens {
                // Round-5 U7: tokenable_type skip FIRST — a non-User
                // row with empty token must skip, not abort the
                // import, and must not pollute abilities counters.
                match tok.tokenable_type.as_deref() {
                    Some(tt) if tt.trim() == "App\\Models\\User" => {}
                    _ => {
                        summary.sessions_skipped_invalid += 1;
                        continue;
                    }
                }
                if !user_ids.contains(&tok.tokenable_id) {
                    summary.sessions_skipped_missing_user += 1;
                    continue;
                }
                if tok.token.trim().is_empty() {
                    return Err(AppError::validation(format!(
                        "会话 id={} 的 token 为空，导入已中止",
                        tok.id
                    )));
                }
                if let Some(&owner) = session_token_owner.get(&tok.token)
                    && owner != tok.id
                {
                    return Err(AppError::validation(format!(
                        "会话 id={} 的 token 已被 id={owner} 的会话占用，导入已中止",
                        tok.id
                    )));
                }
                let (name, trunc) = truncate_varchar(&tok.name, 255);
                if trunc {
                    summary.strings_truncated += 1;
                }
                // R3 P1-12 (D3-M4): only a genuinely absent/null
                // abilities gets Sanctum's full-access default. A
                // present-but-not-an-array value (object, string,
                // number) is corrupt data — it used to be promoted
                // to ["*"], turning damage into a valid full
                // session. Now it imports as [] (no access) and is
                // counted.
                let abilities = match normalize_json_nullable(&tok.abilities) {
                    None => {
                        summary.sessions_abilities_defaulted += 1;
                        sqlx::types::Json(json!(["*"]))
                    }
                    Some(Value::Array(arr)) => sqlx::types::Json(Value::Array(arr)),
                    Some(_) => {
                        summary.sessions_abilities_invalid += 1;
                        sqlx::types::Json(json!([]))
                    }
                };
                // tokenable_type checked at loop top (round-5 U7).
                let c_at = ts_or_now(tok.created_at);
                let u_at = ts_or_now(tok.updated_at.or(tok.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO personal_access_tokens (id, tokenable_type, tokenable_id, name, token, abilities, last_used_at, expires_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                    ON CONFLICT (id) DO UPDATE SET
                        tokenable_type = EXCLUDED.tokenable_type,
                        tokenable_id = EXCLUDED.tokenable_id,
                        name = EXCLUDED.name,
                        token = EXCLUDED.token,
                        abilities = EXCLUDED.abilities,
                        last_used_at = EXCLUDED.last_used_at,
                        expires_at = EXCLUDED.expires_at,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(tok.id)
                .bind("App\\Models\\User")
                .bind(tok.tokenable_id)
                .bind(&name)
                .bind(&tok.token)
                .bind(abilities)
                .bind(ts_opt(tok.last_used_at))
                .bind(ts_opt(tok.expires_at))
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                session_token_owner.insert(tok.token.clone(), tok.id);
                summary.sessions_imported += 1;
            }
            if !bundle.access_tokens.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('personal_access_tokens', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM personal_access_tokens), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('personal_access_tokens', 'id')) > 0 THEN split_part(pg_get_serial_sequence('personal_access_tokens', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('personal_access_tokens', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Machine load history — retention: the original's heartbeat
            // keeps 24h per machine (probabilistic cleanup on ~5% of
            // heartbeats), so older rows are skipped (counted). A row whose
            // machine is gone is skipped the same way (telemetry, no owner).
            for lh in &bundle.machine_load_history {
                let Some(recorded) = ts_opt(lh.recorded_at) else {
                    summary.rows_skipped_missing_timestamp += 1;
                    continue;
                };
                if load_cutoff.is_some_and(|cutoff| recorded < cutoff) {
                    summary.machine_load_skipped_retention += 1;
                    continue;
                }
                if !machine_ids.contains(&lh.machine_id) {
                    summary.machine_load_skipped_missing_machine += 1;
                    continue;
                }
                let cpu_bps_raw = lh
                    .cpu_bps
                    .or_else(|| lh.cpu.map(percent_to_bps))
                    .unwrap_or(0);
                let cpu_bps = cpu_bps_raw.clamp(0, 10_000);
                if cpu_bps != cpu_bps_raw {
                    summary.numeric_values_clamped += 1;
                }
                let c_at = ts_or_now(lh.created_at);
                let u_at = ts_or_now(lh.updated_at.or(lh.created_at));
                sqlx::query(
                    r#"
                    INSERT INTO v2_server_machine_load_history (id, machine_id, cpu_bps, mem_total, mem_used, disk_total, disk_used, net_in_speed, net_out_speed, recorded_at, created_at, updated_at)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                    ON CONFLICT (id) DO UPDATE SET
                        machine_id = EXCLUDED.machine_id,
                        cpu_bps = EXCLUDED.cpu_bps,
                        mem_total = EXCLUDED.mem_total,
                        mem_used = EXCLUDED.mem_used,
                        disk_total = EXCLUDED.disk_total,
                        disk_used = EXCLUDED.disk_used,
                        net_in_speed = EXCLUDED.net_in_speed,
                        net_out_speed = EXCLUDED.net_out_speed,
                        recorded_at = EXCLUDED.recorded_at,
                        updated_at = EXCLUDED.updated_at
                    "#,
                )
                .bind(lh.id)
                .bind(lh.machine_id)
                .bind(cpu_bps)
                .bind(lh.mem_total.unwrap_or(0).max(0))
                .bind(lh.mem_used.unwrap_or(0).max(0))
                .bind(lh.disk_total.unwrap_or(0).max(0))
                .bind(lh.disk_used.unwrap_or(0).max(0))
                .bind(lh.net_in_speed.map(|v| (v.round() as i64).max(0)))
                .bind(lh.net_out_speed.map(|v| (v.round() as i64).max(0)))
                .bind(recorded)
                .bind(c_at)
                .bind(u_at)
                .execute(&mut *tx)
                .await?;
                summary.machine_load_imported += 1;
            }
            if !bundle.machine_load_history.is_empty() {
                sqlx::query(
                    "SELECT setval(pg_get_serial_sequence('v2_server_machine_load_history', 'id'), GREATEST((SELECT COALESCE(MAX(id), 1) FROM v2_server_machine_load_history), COALESCE((SELECT last_value FROM pg_sequences WHERE schemaname = CASE WHEN position('.' in pg_get_serial_sequence('v2_server_machine_load_history', 'id')) > 0 THEN split_part(pg_get_serial_sequence('v2_server_machine_load_history', 'id'), '.', 1) ELSE current_schema() END AND sequencename = regexp_replace(pg_get_serial_sequence('v2_server_machine_load_history', 'id'), '^.*[.]', '')), 1), 1), true)",
                )
                .execute(&mut *tx)
                .await?;
            }

            // Plugin rows are DROPPED ENTIRELY by user decision (2026-12-07):
            // neither native nor externally imported plugin records are
            // imported, and no inventory is kept. Count only, for the report.
            summary.plugins_skipped = bundle.plugins.len();

            // R3 P1-13: final guard recheck before commit. A panel
            // that started DURING the import has been serving the
            // pre-import snapshot with its writes queued behind our
            // locks; without --force that is exactly what the
            // offline check promises to prevent, so roll back
            // (dropping tx) instead of committing under it.
            if !force {
                let late_connections: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM pg_stat_activity \
                     WHERE datname = current_database() \
                       AND pid <> pg_backend_pid() \
                       AND pid <> ALL($1) \
                       AND application_name = 'xboard-rust' \
                       AND COALESCE(query, '') NOT ILIKE 'LISTEN %'",
                )
                .bind(&own_pids)
                .fetch_one(&mut *tx)
                .await?;
                if late_connections > 0 {
                    return Err(AppError::validation(format!(
                        "导入已中止并回滚：导入期间检测到 {late_connections} 个面板连接启动。\
                         请先停面板、做备份，确认无误后重新运行（或加 --force）"
                    )));
                }
            }

            tx.commit().await?;
            Ok(summary)
        })
    }
}

// =============================================================================
// WS2 step 2b — v2 chunked bundle reader (`manifest.json` + `bundle.json` +
// `*.jsonl`). Pure file IO + serde: no database access, so every failure
// here aborts BEFORE `import_legacy_bundle` opens its transaction and the
// target is left untouched.
//
// Manifest shapes accepted (the two WS2 workers disagree — see
// notes-ws2-step2b.md §1; the reader accepts both instead of picking one):
//   * Exporter shape (REAL, `tools/migrate/export_mysql.py::build_manifest`):
//     top-level `files: [{kind, path, rows, sha256, min_id, max_id}]`,
//     `kinds.<kind>.exported` (cumulative rows), `kinds.<kind>.files`,
//     bundle.json kinds carry `file: "bundle.json"` +
//     `rows_in_bundle_json`, `quarantine: {count, files, reasons}`,
//     `orphans.orders_missing_plan: [{order_id, missing_plan_id}]`.
//   * Step 4 schema shape (`tools/migrate/manifest.schema.json` +
//     `tools/migrate/fixtures/good/`): per-kind `file` (single file,
//     e.g. `"users.jsonl"`), `count`, `sha256`, `chunk_hashes`,
//     `quarantine: {file, count, sha256}`,
//     `orphan_plan_orders: [{order_id, old_plan_id}]`.
// `chunk_hashes` are canonical-row hashes, not file hashes — the importer
// does not recompute them (that is the verifier's job); a per-kind file
// `sha256` IS verified whenever the manifest supplies one.
//
// Verification order (all before any DB write): manifest parses and is
// format version 2 → every listed file exists inside the directory and
// its SHA-256 matches → every JSONL line parses → per-file row counts
// and min/max ids match → per-kind totals match the manifest → the
// quarantine total matches. Any mismatch is a loud abort naming the file
// (and line, where applicable); row contents are never logged.
//
// Resume: a resumed exporter manifest lists OLD chunk files first (carried
// over untouched) then NEW ones, with cumulative `exported` counts and a
// `latest_run` sub-object. The reader just reads every listed file in
// order — old + new — and checks the cumulative totals, so a resumed
// bundle loads exactly like a fresh one. Re-import convergence is NOT
// chunk-skipping on the importer side: the importer is bundle-authoritative
// (full-column upserts, write-once credentials), so re-importing the same
// merged bundle overwrites with the same values instead of duplicating.
// Skipping already-imported chunks would silently drop bundle-authoritative
// overwrites, so it is deliberately not done here.
//
// Memory: chunk files are streamed line-by-line for hashing/parsing, but
// the merged `LegacyMigrationBundle` still holds every row in memory —
// the same as the v1 path, because `import_legacy_bundle` works off the
// merged Vecs in one transaction. A truly streaming import would need the
// per-kind importers rewritten; out of scope for this step.
// =============================================================================

/// One entry of the exporter's top-level `files` array (per chunk file).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct V2ManifestFile {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub path: String,
    /// Rows in the file. `None` when the manifest shape does not state it
    /// (Step 4 schema shape, multi-file quarantine) — then the row count
    /// is not checked per file, only the per-kind total.
    #[serde(default)]
    pub rows: Option<usize>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub min_id: Option<i64>,
    #[serde(default)]
    pub max_id: Option<i64>,
}

/// One entry of `manifest.kinds` — fields differ between the exporter shape
/// (`exported`, `files`, `rows_in_bundle_json`) and the Step 4 schema shape
/// (`count`, `file`, `sha256`); every field is optional and the reader uses
/// whichever the manifest actually supplies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct V2ManifestKind {
    #[serde(default)]
    pub exported: Option<usize>,
    #[serde(default)]
    pub count: Option<usize>,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub rows_in_bundle_json: Option<usize>,
    #[serde(default)]
    pub min_id: Option<i64>,
    #[serde(default)]
    pub max_id: Option<i64>,
}

/// `manifest.quarantine` — exporter shape (`count`, `files`, `reasons`) or
/// Step 4 schema shape (`file`, `count`, `sha256`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct V2ManifestQuarantine {
    #[serde(default)]
    pub count: Option<usize>,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub reasons: BTreeMap<String, usize>,
    /// Round-28: Step4 shape may omit reasons; only a
    /// declared histogram reconciles against actual rows.
    #[serde(skip)]
    pub reasons_declared_round28: bool,
}

/// `manifest.json`, tolerant of both WS2 manifest shapes. Unknown fields
/// are ignored (the exporter adds `warnings`, `rewrites`, `extra_counts`,
/// `dropped_tables`, … which the importer does not need).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct V2BundleManifest {
    #[serde(default)]
    pub bundle_format_version: u32,
    #[serde(default)]
    pub tool: Option<String>,
    /// ISO-8601 string (exporter) or unix seconds (Step 4 schema).
    #[serde(default)]
    pub exported_at: Option<Value>,
    #[serde(default)]
    pub kinds: BTreeMap<String, V2ManifestKind>,
    #[serde(default)]
    pub files: Vec<V2ManifestFile>,
    #[serde(default)]
    pub quarantine: V2ManifestQuarantine,
    /// Exporter shape: `{orders_missing_plan: [...],
    /// orders_missing_user_quarantined: [...]}`.
    #[serde(default)]
    pub orphans: Value,
    /// Step 4 schema shape: `[{order_id, old_plan_id}]`.
    #[serde(default)]
    pub orphan_plan_orders: Vec<Value>,
    /// Exporter shape: exact retention cutoff epochs per kind
    /// (`retention_cutoffs`, unix seconds) — the single source of truth
    /// the importer and verifier consume verbatim. A `null` value is
    /// the exporter's explicit keep-all for that kind (BJ-L1). Values
    /// are kept as `Value` and parsed tolerantly (int or float, or
    /// null) by `load_v2_bundle_dir`.
    #[serde(default)]
    pub retention_cutoffs: BTreeMap<String, Value>,
    /// Exporter shape: SHA-256 of `bundle.json` itself (R-M6 — the file
    /// is not listed in `files[]`, so its hash is recorded here).
    /// Step 4 shape manifests carry the same hash per kind instead.
    #[serde(default)]
    pub bundle_json_sha256: Option<String>,
    #[serde(default)]
    pub resumed_from: Option<Value>,
}

/// One quarantined row (`quarantine.<seq>.jsonl`): `{"kind", "source_id",
/// "reason", "row"}`. The `row` is the raw dump row; it is counted and
/// reported, never imported and never logged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct V2QuarantineRow {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source_id: Option<Value>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub row: Value,
}

/// The result of loading a v2 bundle directory: the merged bundle (small
/// tables from `bundle.json` + chunked JSONL records appended in file
/// order), the quarantine rows, and the manifest bookkeeping the CLI prints.
#[derive(Debug, Clone, Default)]
pub struct LoadedV2Bundle {
    pub bundle: LegacyMigrationBundle,
    pub manifest: V2BundleManifest,
    pub quarantine_rows: Vec<V2QuarantineRow>,
    pub quarantine_by_reason: BTreeMap<String, usize>,
    /// Files whose SHA-256 was recomputed and matched.
    pub files_verified: usize,
    /// Chunked JSONL data files read (quarantine files excluded).
    pub chunks_loaded: usize,
    /// Orphan orders listed by the manifest (either spelling).
    pub manifest_orphan_orders: usize,
}

/// Small reference tables that live in `bundle.json` (exporter
/// `BUNDLE_JSON_KINDS` — the v1 keys plus the Step 3 small kinds).
pub const V2_BUNDLE_JSON_KINDS: &[&str] = &[
    "settings",
    "server_groups",
    "server_routes",
    "server_machines",
    "plans",
    "servers",
    "payments",
    "coupons",
    "gift_card_templates",
    "invite_codes",
    "notices",
    "knowledge",
    "mail_templates",
    "subscribe_templates",
];

/// Kinds shipped as chunked JSONL files (exporter `JSONL_KINDS` — file
/// names are the exact `LegacyMigrationBundle` field names).
pub const V2_JSONL_KINDS: &[&str] = &[
    "users",
    "orders",
    "commission_logs",
    "gift_card_codes",
    "gift_card_usages",
    "tickets",
    "ticket_messages",
    "mail_logs",
    "stats",
    "stat_users",
    "stat_servers",
    "traffic_reset_logs",
    "machine_load_history",
    "admin_audit_logs",
    "access_tokens",
];

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn v2_bundle_json_kind_len(bundle: &LegacyMigrationBundle, kind: &str) -> Option<usize> {
    Some(match kind {
        "settings" => bundle.settings.len(),
        "server_groups" => bundle.server_groups.len(),
        "server_routes" => bundle.server_routes.len(),
        "server_machines" => bundle.server_machines.len(),
        "plans" => bundle.plans.len(),
        "servers" => bundle.servers.len(),
        "payments" => bundle.payments.len(),
        "coupons" => bundle.coupons.len(),
        "gift_card_templates" => bundle.gift_card_templates.len(),
        "invite_codes" => bundle.invite_codes.len(),
        "notices" => bundle.notices.len(),
        "knowledge" => bundle.knowledge.len(),
        "mail_templates" => bundle.mail_templates.len(),
        "subscribe_templates" => bundle.subscribe_templates.len(),
        _ => return None,
    })
}

fn parse_v2_record<T>(value: Value, kind: &str, file: &str, lineno: usize) -> AppResult<T>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_value(value).map_err(|err| {
        AppError::validation(format!(
            "{file}:{lineno}：{kind} 记录解析失败：{err}（导入已中止）"
        ))
    })
}

/// Appends one parsed JSONL record to the matching `Vec` of the merged
/// bundle. Unknown kinds fail loudly — a chunk file the importer cannot
/// place must never be silently dropped.
fn append_v2_jsonl_record(
    bundle: &mut LegacyMigrationBundle,
    kind: &str,
    value: Value,
    file: &str,
    lineno: usize,
) -> AppResult<()> {
    match kind {
        "users" => bundle
            .users
            .push(parse_v2_record(value, kind, file, lineno)?),
        "orders" => bundle
            .orders
            .push(parse_v2_record(value, kind, file, lineno)?),
        "commission_logs" => bundle
            .commission_logs
            .push(parse_v2_record(value, kind, file, lineno)?),
        "gift_card_codes" => bundle
            .gift_card_codes
            .push(parse_v2_record(value, kind, file, lineno)?),
        "gift_card_usages" => bundle
            .gift_card_usages
            .push(parse_v2_record(value, kind, file, lineno)?),
        "tickets" => bundle
            .tickets
            .push(parse_v2_record(value, kind, file, lineno)?),
        "ticket_messages" => bundle
            .ticket_messages
            .push(parse_v2_record(value, kind, file, lineno)?),
        "mail_logs" => bundle
            .mail_logs
            .push(parse_v2_record(value, kind, file, lineno)?),
        "stats" => bundle
            .stats
            .push(parse_v2_record(value, kind, file, lineno)?),
        "stat_users" => bundle
            .stat_users
            .push(parse_v2_record(value, kind, file, lineno)?),
        "stat_servers" => bundle
            .stat_servers
            .push(parse_v2_record(value, kind, file, lineno)?),
        "traffic_reset_logs" => bundle
            .traffic_reset_logs
            .push(parse_v2_record(value, kind, file, lineno)?),
        "machine_load_history" => bundle
            .machine_load_history
            .push(parse_v2_record(value, kind, file, lineno)?),
        "admin_audit_logs" => bundle
            .admin_audit_logs
            .push(parse_v2_record(value, kind, file, lineno)?),
        "access_tokens" => bundle
            .access_tokens
            .push(parse_v2_record(value, kind, file, lineno)?),
        other => {
            return Err(AppError::validation(format!(
                "bundle 清单含未知 chunk 种类 {other:?}（文件 {file}），无法合并，导入已中止"
            )));
        }
    }
    Ok(())
}

/// Loads, verifies, and merges a v2 chunked bundle directory. See the
/// section header above for the manifest shapes, the verification order,
/// and the resume/re-import semantics.
/// R-H3 guard: refuse the v1 single-file form (`migrate_from_v2b`) when
/// the input is actually a v2 chunked bundle. The v1 form reads only
/// `bundle.json` (settings + small tables) and exits success while
/// silently dropping every user/order that lives in the chunk files.
/// The CLI routes a directory path to the v2 form already; this guard
/// catches the remaining trap — `--input <bundle-dir>/bundle.json`.
/// A bundle whose chunked kinds are all empty (small tables only) is
/// allowed through: the v1 form imports exactly what is there.
pub fn ensure_v1_input_is_not_chunked_bundle(path: &Path) -> AppResult<()> {
    // A directory is never a v1 input (the CLI dispatches directories
    // to the v2 form); reaching the v1 form with one is a caller bug.
    if path.is_dir() {
        return Err(AppError::validation(format!(
            "{} 是一个目录，不是 v1 bundle 文件：请用 v2 目录形式导入 (--input {})",
            path.display(),
            path.display()
        )));
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    // Sibling manifest.json: if it declares chunked kinds with rows, or
    // lists chunk files at all, this file is a v2 bundle.json and the
    // v1 form would silently drop the chunked data.
    let manifest_path = parent.join("manifest.json");
    if manifest_path.is_file() {
        let raw = fs::read(&manifest_path).map_err(|err| {
            AppError::validation(format!(
                "无法读取同目录的 {}：{err}（无法确认这不是 v2 bundle，导入已中止）",
                manifest_path.display()
            ))
        })?;
        let manifest: V2BundleManifest = serde_json::from_slice(&raw).map_err(|err| {
            AppError::validation(format!(
                "同目录的 manifest.json 解析失败：{err}（无法确认这不是 v2 bundle，导入已中止）"
            ))
        })?;
        let chunked: Vec<&str> = manifest
            .kinds
            .iter()
            .filter(|(kind, entry)| {
                V2_JSONL_KINDS.contains(&kind.as_str())
                    && (entry.exported.or(entry.count).unwrap_or(0) > 0
                        // A kind entry that NAMES a chunk file declares
                        // data outside bundle.json even when it carries
                        // no count (Step 4 shape without `count`, or a
                        // hand-written manifest) — the v1 form would
                        // still drop it.
                        || entry
                            .file
                            .as_deref()
                            .is_some_and(|f| f.ends_with(".jsonl"))
                        || entry.files.as_deref().is_some_and(|fs| {
                            fs.iter().any(|f| f.ends_with(".jsonl"))
                        }))
            })
            .map(|(kind, _)| kind.as_str())
            .collect();
        if !chunked.is_empty() || !manifest.files.is_empty() {
            return Err(AppError::validation(format!(
                "{} 是 v2 chunked bundle 的 bundle.json（manifest 声明了 chunk 数据：{}），\
                 v1 形式只会导入小表并静默丢掉全部用户/订单：请用目录形式导入 (--input {})",
                path.display(),
                if chunked.is_empty() {
                    "chunk 文件".to_string()
                } else {
                    chunked.join(", ")
                },
                parent.display()
            )));
        }
        // Manifest declares nothing chunked — still fall through to the
        // sibling scan below: chunk files on disk that the manifest does
        // not list are the same trap (stale/leftover/hand-copied).
    }
    // Chunk files next to bundle.json: the same trap, with no manifest
    // to prove otherwise — or a manifest that declares nothing chunked
    // (stale/leftover/hand-copied chunk files are refused either way).
    if let Ok(rd) = fs::read_dir(parent) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.ends_with(".jsonl") {
                return Err(AppError::validation(format!(
                    "{} 所在目录含有 chunk 文件（{}），疑似 v2 bundle：\
                     v1 形式只会导入小表并静默丢掉全部用户/订单：请用目录形式导入 (--input {})",
                    path.display(),
                    name,
                    parent.display()
                )));
            }
        }
    }
    Ok(())
}

/// D-M25/B-L9: bundle files are operator-supplied input. Reject
/// symlinks (a bundle dir must be self-contained; a link could
/// point at files outside it) and cap sizes before reading into
/// memory (manifest 64MiB, bundle.json 256MiB -- same caps as
/// verify.py).
fn read_bundle_file_bounded(path: &Path, max_bytes: u64, label: &str) -> AppResult<Vec<u8>> {
    use std::io::Read as _;
    // Round-4 T6 (D4-L1): O_NOFOLLOW closes the check-then-read
    // symlink TOCTOU; the take() cap bounds memory even if the
    // file grows between metadata and read.
    // Round-5 U7: refuse FIFO/device before open (open would block).
    if let Ok(meta) = fs::symlink_metadata(path)
        && !meta.is_file()
    {
        return Err(AppError::validation(format!(
            "{label} 不是普通文件，导入已中止"
        )));
    }
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc_o_nofollow());
    }
    let mut fh = opts.open(path).map_err(|err| {
        AppError::validation(format!(
            "无法读取 {}（符号链接会被拒绝）：{err}",
            path.display()
        ))
    })?;
    let meta = fh
        .metadata()
        .map_err(|err| AppError::validation(format!("无法读取 {}：{err}", path.display())))?;
    if !meta.is_file() || meta.len() > max_bytes {
        return Err(AppError::validation(format!(
            "{label} 过大或不是普通文件（{} 字节，上限 {max_bytes}），导入已中止",
            meta.len()
        )));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    fh.by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|err| AppError::validation(format!("无法读取 {}：{err}", path.display())))?;
    if buf.len() as u64 > max_bytes {
        return Err(AppError::validation(format!(
            "{label} 过大（超过 {max_bytes} 字节上限），导入已中止"
        )));
    }
    Ok(buf)
}

/// O_NOFOLLOW value without a libc dependency.
/// Linux: 0x20000 (0400000); macOS: 0x0100.
#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    #[cfg(target_os = "macos")]
    {
        0x0100
    }
    #[cfg(not(target_os = "macos"))]
    {
        0x20000
    }
}

/// Round-28 D28-P2-6 (`round28_manifest_subobjects`):
/// importer mirror of verify.py declared-sub-object
/// shapes. Garbage declarations abort instead of being
/// silently ignored on both sides.
fn validate_manifest_subobjects_round28(manifest: &Value, bundle: &Value) -> AppResult<()> {
    fn bad(msg: String) -> AppError {
        AppError::validation(format!("{msg}（导入已中止）"))
    }
    fn is_int(v: &Value) -> bool {
        v.as_i64().is_some() || v.as_u64().is_some()
    }
    fn is_nonneg(v: &Value) -> bool {
        v.as_u64().is_some()
    }
    fn obj<'a>(
        parent: &'a Value,
        key: &str,
        known: &[&str],
    ) -> AppResult<Option<&'a serde_json::Map<String, Value>>> {
        let Some(v) = parent.get(key) else {
            return Ok(None);
        };
        if v.is_null() {
            return Ok(None);
        }
        let Some(map) = v.as_object() else {
            return Err(bad(format!("manifest.json {key} 必须是对象")));
        };
        for k in map.keys() {
            if !known.contains(&k.as_str()) {
                return Err(bad(format!("manifest.json {key} 含未知字段 {k:?}")));
            }
        }
        Ok(Some(map))
    }
    fn int_map(manifest: &Value, key: &str, nonneg: bool) -> AppResult<()> {
        let Some(v) = manifest.get(key) else {
            return Ok(());
        };
        if v.is_null() {
            return Ok(());
        }
        let Some(map) = v.as_object() else {
            return Err(bad(format!("manifest.json {key} 必须是对象")));
        };
        for (k, val) in map {
            if !(if nonneg { is_nonneg(val) } else { is_int(val) }) {
                return Err(bad(format!("manifest.json {key}.{k} 必须是整数")));
            }
        }
        Ok(())
    }
    // Round-30 D30-P2-4 (`round30_declaration_layer2`):
    // declaration strings must not carry NUL (iterative).
    {
        let mut stack: Vec<&Value> = vec![manifest];
        while let Some(v) = stack.pop() {
            match v {
                Value::String(text) => {
                    if text.contains('\0') {
                        return Err(bad("manifest.json 声明字符串含 NUL".into()));
                    }
                }
                Value::Object(map) => {
                    if map.keys().any(|k| k.contains('\0')) {
                        return Err(bad("manifest.json 声明字符串含 NUL".into()));
                    }
                    stack.extend(map.values());
                }
                Value::Array(rows) => stack.extend(rows.iter()),
                _ => {}
            }
        }
    }
    // Round-30 D30-P2-3 (`round30_tolerant_values_reject`):
    // top-level exported_at grammar matches verify --
    // integer epoch in chrono range or RFC3339 string;
    // a float used to truncate-accept here, reject there.
    if let Some(v) = manifest.get("exported_at")
        && !v.is_null()
    {
        let ok = v
            .as_i64()
            .is_some_and(|n| (-62_167_219_200..=253_402_300_799).contains(&n))
            || v.as_str().is_some_and(|text| {
                DateTime::parse_from_rfc3339(text).is_ok()
                    || DateTime::parse_from_rfc3339(&text.replacen(' ', "T", 1)).is_ok()
            });
        if !ok {
            return Err(bad(
                "manifest.json exported_at 必须使用 exported_at 语法".into()
            ));
        }
    }
    int_map(manifest, "warnings", true)?;
    int_map(manifest, "extra_counts", false)?;
    int_map(manifest, "unmapped_tables", true)?;
    if let Some(we) = manifest.get("warning_examples")
        && !we.is_null()
    {
        let Some(map) = we.as_object() else {
            return Err(bad("manifest.json warning_examples 必须是对象".into()));
        };
        for (k, v) in map {
            // Round-29 D29-P2-5 (`round29_declaration_values`).
            if !v
                .as_array()
                .is_some_and(|rows| rows.iter().all(|x| is_int(x) || x.is_string()))
            {
                return Err(bad(format!(
                    "manifest.json warning_examples.{k} 必须是整数/字符串数组"
                )));
            }
        }
    }
    if let Some(rewrites) = obj(
        manifest,
        "rewrites",
        &[
            "coupon_codes",
            "callback_nos",
            "trade_nos",
            "user_uuids",
            "user_tokens",
        ],
    )? {
        for (k, v) in rewrites {
            let Some(rows) = v.as_array() else {
                return Err(bad(format!("manifest.json rewrites.{k} 必须是数组")));
            };
            for entry in rows {
                let Some(map) = entry.as_object() else {
                    return Err(bad(format!("manifest.json rewrites.{k} 条目必须是对象")));
                };
                for field in map.keys() {
                    if !["id", "user_id", "old", "new"].contains(&field.as_str()) {
                        return Err(bad(format!(
                            "manifest.json rewrites.{k} 条目含未知字段 {field:?}"
                        )));
                    }
                }
                if !map.get("id").is_some_and(is_int) && !map.get("user_id").is_some_and(is_int) {
                    return Err(bad(format!(
                        "manifest.json rewrites.{k} 条目缺少整数 id/user_id"
                    )));
                }
                // Round-30 D30-P2-4 (`round30_declaration_layer2`).
                for field in ["id", "user_id"] {
                    if let Some(v) = map.get(field)
                        && !is_int(v)
                    {
                        return Err(bad(format!(
                            "manifest.json rewrites.{k} 条目 {field} 必须是整数"
                        )));
                    }
                }
                for field in ["old", "new"] {
                    if !map.get(field).is_some_and(Value::is_string) {
                        return Err(bad(format!(
                            "manifest.json rewrites.{k} 条目 {field} 必须是字符串"
                        )));
                    }
                }
            }
        }
    }
    for key in ["dropped_tables", "skipped_tables"] {
        let Some(v) = manifest.get(key) else { continue };
        if v.is_null() {
            continue;
        }
        let Some(map) = v.as_object() else {
            return Err(bad(format!("manifest.json {key} 必须是对象")));
        };
        for (table, info) in map {
            let Some(info) = info.as_object() else {
                return Err(bad(format!("manifest.json {key}.{table} 必须是对象")));
            };
            for field in info.keys() {
                if !["rows", "min_created_at", "max_created_at", "reason"].contains(&field.as_str())
                {
                    return Err(bad(format!(
                        "manifest.json {key}.{table} 含未知字段 {field:?}"
                    )));
                }
            }
            if let Some(rows) = info.get("rows")
                && !is_nonneg(rows)
            {
                return Err(bad(format!(
                    "manifest.json {key}.{table}.rows 必须是非负整数"
                )));
            }
            for field in ["min_created_at", "max_created_at"] {
                if let Some(v) = info.get(field)
                    && !v.is_null()
                    && !is_int(v)
                {
                    return Err(bad(format!(
                        "manifest.json {key}.{table}.{field} 必须是整数或 null"
                    )));
                }
            }
            if let Some(v) = info.get("reason")
                && !v.is_null()
                && !v.is_string()
            {
                return Err(bad(format!(
                    "manifest.json {key}.{table}.reason 必须是字符串"
                )));
            }
        }
    }
    if let Some(dor) = manifest.get("dropped_other_rows")
        && !dor.is_null()
    {
        let Some(map) = dor.as_object() else {
            return Err(bad("manifest.json dropped_other_rows 必须是对象".into()));
        };
        for (kind, rows) in map {
            let Some(rows) = rows.as_array() else {
                return Err(bad(format!(
                    "manifest.json dropped_other_rows.{kind} 必须是数组"
                )));
            };
            for entry in rows {
                let Some(entry) = entry.as_object() else {
                    return Err(bad(format!(
                        "manifest.json dropped_other_rows.{kind} 条目必须是对象"
                    )));
                };
                for field in entry.keys() {
                    if !["id", "reason", "name", "tokenable_type"].contains(&field.as_str()) {
                        return Err(bad(format!(
                            "manifest.json dropped_other_rows.{kind} 条目含未知字段 {field:?}"
                        )));
                    }
                }
                if !entry.contains_key("id") || !entry.get("reason").is_some_and(Value::is_string) {
                    return Err(bad(format!(
                        "manifest.json dropped_other_rows.{kind} 条目缺少 id/reason"
                    )));
                }
                if !entry.get("id").is_some_and(|v| is_int(v) || v.is_string()) {
                    return Err(bad(format!(
                        "manifest.json dropped_other_rows.{kind} 条目 id 必须是整数或字符串"
                    )));
                }
                for field in ["name", "tokenable_type"] {
                    if let Some(v) = entry.get(field)
                        && !v.is_null()
                        && !v.is_string()
                    {
                        return Err(bad(format!(
                            "manifest.json dropped_other_rows.{kind} 条目 {field} 必须是字符串"
                        )));
                    }
                }
            }
        }
    }
    if let Some(notes) = manifest.get("schema_notes")
        && !notes.is_null()
        && !notes
            .as_array()
            .is_some_and(|rows| rows.iter().all(Value::is_string))
    {
        return Err(bad("manifest.json schema_notes 必须是字符串数组".into()));
    }
    if let Some(source) = obj(
        manifest,
        "source",
        &["dump_file", "dump_sha256", "dump_bytes", "source_tz"],
    )? {
        for field in ["dump_file", "dump_sha256", "source_tz"] {
            if let Some(v) = source.get(field)
                && !v.is_null()
                && !v.is_string()
            {
                return Err(bad(format!("manifest.json source.{field} 必须是字符串")));
            }
        }
        if let Some(v) = source.get("dump_bytes")
            && !v.is_null()
            && !is_nonneg(v)
        {
            return Err(bad("manifest.json source.dump_bytes 必须是非负整数".into()));
        }
        if let Some(v) = source.get("dump_sha256")
            && !v.is_null()
            && !v
                .as_str()
                .is_some_and(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(bad(
                "manifest.json source.dump_sha256 必须是 64 位十六进制".into()
            ));
        }
    }
    if let Some(retention) = obj(
        manifest,
        "retention",
        &[
            "rule",
            "stat_months",
            "stat_users_days",
            "audit_log_months",
            "load_history_hours",
            "mail_log_days",
            "overrides_days",
            "stat_days",
            "audit_log_days",
            "load_history_days",
            "stat_users",
            "stat_servers",
            "admin_audit_logs",
            "mail_logs",
            "server_machine_load_history",
            "machine_load_history",
        ],
    )? {
        for (k, v) in retention {
            if k == "rule" {
                if !v.is_null() && !v.is_string() {
                    return Err(bad("manifest.json retention.rule 必须是字符串".into()));
                }
            } else if k == "overrides_days" {
                if v.is_null() {
                    continue;
                }
                let Some(map) = v.as_object() else {
                    return Err(bad(
                        "manifest.json retention.overrides_days 必须是对象".into()
                    ));
                };
                for (ok, ov) in map {
                    if ![
                        "stat_days",
                        "audit_log_days",
                        "load_history_days",
                        "mail_log_days",
                    ]
                    .contains(&ok.as_str())
                        || !ov.as_i64().is_some_and(|n| (0..=36500).contains(&n))
                    {
                        return Err(bad(format!(
                            "manifest.json retention.overrides_days.{ok} 不合法"
                        )));
                    }
                }
            } else if [
                "stat_users",
                "stat_servers",
                "admin_audit_logs",
                "mail_logs",
                "server_machine_load_history",
                "machine_load_history",
            ]
            .contains(&k.as_str())
            {
                if !v.is_null() && !v.is_string() {
                    return Err(bad(format!("manifest.json retention.{k} 必须是字符串")));
                }
            } else if !v.is_null() {
                let cap = if k.ends_with("_months") {
                    1200
                } else if k.ends_with("_hours") {
                    876000
                } else {
                    36500
                };
                if !v.as_i64().is_some_and(|n| (0..=cap).contains(&n)) {
                    return Err(bad(format!(
                        "manifest.json retention.{k} 必须是 [0, {cap}] 整数或 null"
                    )));
                }
            }
        }
    }
    if let Some(rc) = manifest.get("retention_cutoffs")
        && !rc.is_null()
    {
        let Some(map) = rc.as_object() else {
            return Err(bad("manifest.json retention_cutoffs 必须是对象".into()));
        };
        for (k, v) in map {
            if ![
                "stat_users",
                "stat_servers",
                "admin_audit_logs",
                "machine_load_history",
                "mail_logs",
            ]
            .contains(&k.as_str())
            {
                return Err(bad(format!(
                    "manifest.json retention_cutoffs 含未知种类 {k:?}"
                )));
            }
            // Round-30 D30-P2-3 (`round30_tolerant_values_reject`):
            // value layer matches verify -- null / i64 int /
            // finite float in i64; string/bool/huge used to
            // drop to derived here while verify rejected.
            let ok = v.is_null()
                || v.as_i64().is_some()
                || v.as_f64()
                    .is_some_and(|f| f.is_finite() && f.abs() < 9.223_372_036_854_776e18);
            if !ok {
                return Err(bad(format!(
                    "manifest.json retention_cutoffs.{k} 必须是 i64 epoch 或 null"
                )));
            }
        }
    }
    if let Some(ao) = obj(
        manifest,
        "admin_override",
        &[
            "user_id",
            "old_email",
            "new_email",
            "password_changed",
            "password_cost",
            "other_admin_emails",
        ],
    )? {
        if let Some(v) = ao.get("user_id")
            && !v.is_null()
            && !is_int(v)
        {
            return Err(bad("manifest.json admin_override.user_id 必须是整数".into()));
        }
        for field in ["old_email", "new_email"] {
            if let Some(v) = ao.get(field)
                && !v.is_null()
                && !v.is_string()
            {
                return Err(bad(format!(
                    "manifest.json admin_override.{field} 必须是字符串"
                )));
            }
        }
        if let Some(v) = ao.get("password_changed")
            && !v.is_null()
            && !v.is_boolean()
        {
            return Err(bad(
                "manifest.json admin_override.password_changed 必须是布尔".into(),
            ));
        }
        if let Some(v) = ao.get("password_cost")
            && !v.is_null()
            && !is_nonneg(v)
        {
            return Err(bad(
                "manifest.json admin_override.password_cost 必须是非负整数".into(),
            ));
        }
        if let Some(v) = ao.get("other_admin_emails")
            && !v.is_null()
            && !v
                .as_array()
                .is_some_and(|rows| rows.iter().all(Value::is_string))
        {
            return Err(bad(
                "manifest.json admin_override.other_admin_emails 必须是字符串数组".into(),
            ));
        }
        // Round-30 D30-P2-4 (`round30_declaration_layer2`):
        // new/other are emitted rows -> ASCII LDH;
        // old_email (replaced original) exempt explicitly.
        if let Some(v) = ao.get("new_email").and_then(Value::as_str)
            && !email_domain_ascii_ldh_round29(v)
        {
            return Err(bad(
                "manifest.json admin_override.new_email 域名非 ASCII LDH".into(),
            ));
        }
        if let Some(rows) = ao.get("other_admin_emails").and_then(Value::as_array)
            && rows
                .iter()
                .filter_map(Value::as_str)
                .any(|em| !email_domain_ascii_ldh_round29(em))
        {
            return Err(bad(
                "manifest.json admin_override.other_admin_emails 域名非 ASCII LDH".into(),
            ));
        }
    }
    if let Some(sentinel) = obj(manifest, "sentinel_plan", &["id", "name"])? {
        if let Some(v) = sentinel.get("id")
            && !v.is_null()
            && !is_int(v)
        {
            return Err(bad("manifest.json sentinel_plan.id 必须是整数".into()));
        }
        if let Some(v) = sentinel.get("name")
            && !v.is_null()
            && !v.is_string()
        {
            return Err(bad("manifest.json sentinel_plan.name 必须是字符串".into()));
        }
    }
    if let Some(hidden) = manifest.get("hidden_plans")
        && !hidden.is_null()
    {
        let Some(rows) = hidden.as_array() else {
            return Err(bad("manifest.json hidden_plans 必须是数组".into()));
        };
        for entry in rows {
            let Some(entry) = entry.as_object() else {
                return Err(bad("manifest.json hidden_plans 条目必须是对象".into()));
            };
            for field in entry.keys() {
                if !["id", "name", "reason"].contains(&field.as_str()) {
                    return Err(bad(format!(
                        "manifest.json hidden_plans 条目含未知字段 {field:?}"
                    )));
                }
            }
            if !entry.get("id").is_some_and(is_int) {
                return Err(bad("manifest.json hidden_plans 条目缺少整数 id".into()));
            }
            for field in ["name", "reason"] {
                if let Some(v) = entry.get(field)
                    && !v.is_null()
                    && !v.is_string()
                {
                    return Err(bad(format!(
                        "manifest.json hidden_plans 条目 {field} 必须是字符串"
                    )));
                }
            }
        }
    }
    if let Some(dropped) = manifest.get("dropped")
        && !dropped.is_null()
    {
        let Some(rows) = dropped.as_array() else {
            return Err(bad("manifest.json dropped 必须是数组".into()));
        };
        for entry in rows {
            let Some(entry) = entry.as_object() else {
                return Err(bad("manifest.json dropped 条目必须是对象".into()));
            };
            for field in entry.keys() {
                if !["kind", "source_count", "reason", "target_expected_count"]
                    .contains(&field.as_str())
                {
                    return Err(bad(format!(
                        "manifest.json dropped 条目含未知字段 {field:?}"
                    )));
                }
            }
            if !entry.get("kind").is_some_and(Value::is_string) {
                return Err(bad("manifest.json dropped 条目缺少字符串 kind".into()));
            }
            for field in ["source_count", "target_expected_count"] {
                if let Some(v) = entry.get(field)
                    && !v.is_null()
                    && !is_nonneg(v)
                {
                    return Err(bad(format!(
                        "manifest.json dropped 条目 {field} 必须是非负整数"
                    )));
                }
            }
            if let Some(v) = entry.get("reason")
                && !v.is_null()
                && !v.is_string()
            {
                return Err(bad("manifest.json dropped 条目 reason 必须是字符串".into()));
            }
        }
    }
    for key in ["tool_version", "source_db", "exporter", "panel_tz"] {
        if let Some(v) = manifest.get(key)
            && !v.is_null()
            && !v.is_string()
        {
            return Err(bad(format!("manifest.json {key} 必须是字符串")));
        }
    }
    // Kind sub-objects: latest_run / aggregation / source_money.
    const TALLY_FIELDS: &[&str] = &[
        "source",
        "exported",
        "quarantined",
        "dropped_retention",
        "dropped_other",
        "malformed",
        "resumed",
        "merged",
    ];
    fn check_kind_meta(kind: &str, entry: &Value) -> AppResult<()> {
        let Some(map) = entry.as_object() else {
            return Err(bad(format!("manifest.json 种类 {kind} 必须是对象")));
        };
        if let Some(latest) = map.get("latest_run")
            && !latest.is_null()
        {
            let Some(latest) = latest.as_object() else {
                return Err(bad(format!(
                    "manifest.json 种类 {kind}.latest_run 必须是对象"
                )));
            };
            let mut accounted = 0u64;
            for (k, v) in latest {
                if !TALLY_FIELDS.contains(&k.as_str()) || !is_nonneg(v) {
                    return Err(bad(format!(
                        "manifest.json 种类 {kind}.latest_run.{k} 不合法"
                    )));
                }
                if k != "source" {
                    accounted = accounted.saturating_add(v.as_u64().unwrap_or(0));
                }
            }
            if let Some(source) = latest.get("source").and_then(Value::as_u64)
                && source != accounted
            {
                return Err(bad(format!(
                    "manifest.json 种类 {kind}.latest_run tallies 不对账"
                )));
            }
        }
        if let Some(agg) = map.get("aggregation")
            && !agg.is_null()
        {
            let Some(agg) = agg.as_object() else {
                return Err(bad(format!(
                    "manifest.json 种类 {kind}.aggregation 必须是对象"
                )));
            };
            for (k, v) in agg {
                if ![
                    "input_rows",
                    "output_rows",
                    "merged",
                    "groups",
                    "input_u",
                    "input_d",
                    "output_u",
                    "output_d",
                    "max_group_rows",
                ]
                .contains(&k.as_str())
                    || !is_nonneg(v)
                {
                    return Err(bad(format!(
                        "manifest.json 种类 {kind}.aggregation.{k} 不合法"
                    )));
                }
            }
        }
        if let Some(sm) = map.get("source_money")
            && !sm.is_null()
        {
            let Some(sm) = sm.as_object() else {
                return Err(bad(format!(
                    "manifest.json 种类 {kind}.source_money 必须是对象"
                )));
            };
            for (k, v) in sm {
                if !k.starts_with("prices.") || k.len() <= 7 || !is_int(v) {
                    return Err(bad(format!(
                        "manifest.json 种类 {kind}.source_money.{k} 不合法"
                    )));
                }
            }
        }
        if let Some(v) = map.get("source_money_unparseable")
            && !v.is_null()
            && !is_nonneg(v)
        {
            return Err(bad(format!(
                "manifest.json 种类 {kind}.source_money_unparseable 必须是非负整数"
            )));
        }
        Ok(())
    }
    if let Some(kinds) = manifest.get("kinds").and_then(Value::as_object) {
        for (kind, entry) in kinds {
            check_kind_meta(kind, entry)?;
        }
    }
    if let Some(resumed) = manifest.get("resumed_from")
        && !resumed.is_null()
    {
        let Some(resumed) = resumed.as_object() else {
            return Err(bad("manifest.json resumed_from 必须是对象或 null".into()));
        };
        for k in resumed.keys() {
            if !["exported_at", "previous_kinds", "dump_sha256_changed"].contains(&k.as_str()) {
                return Err(bad(format!("manifest.json resumed_from 含未知字段 {k:?}")));
            }
        }
        if let Some(v) = resumed.get("exported_at")
            && !v.is_null()
        {
            let ok = v
                .as_i64()
                .is_some_and(|n| (-62_167_219_200..=253_402_300_799).contains(&n))
                || v.as_str().is_some_and(|text| {
                    DateTime::parse_from_rfc3339(text).is_ok()
                        || DateTime::parse_from_rfc3339(&text.replacen(' ', "T", 1)).is_ok()
                });
            if !ok {
                return Err(bad(
                    "manifest.json resumed_from.exported_at 必须使用 exported_at 语法".into(),
                ));
            }
        }
        if let Some(v) = resumed.get("dump_sha256_changed")
            && !v.is_null()
            && !v.is_boolean()
        {
            return Err(bad(
                "manifest.json resumed_from.dump_sha256_changed 必须是布尔".into(),
            ));
        }
        if let Some(previous) = resumed.get("previous_kinds").and_then(Value::as_object) {
            for (kind, entry) in previous {
                check_kind_meta(kind, entry)?;
            }
        } else if resumed.get("previous_kinds").is_some_and(|v| !v.is_null()) {
            return Err(bad(
                "manifest.json resumed_from.previous_kinds 必须是对象".into()
            ));
        }
    }
    if let Some(previous) = manifest.get("previous_kinds")
        && !previous.is_null()
    {
        let Some(previous) = previous.as_object() else {
            return Err(bad("manifest.json previous_kinds 必须是对象".into()));
        };
        for (kind, entry) in previous {
            check_kind_meta(kind, entry)?;
        }
    }
    // Orphans: entry shape + double spelling.
    let exporter_orphans = manifest
        .get("orphans")
        .and_then(|o| o.get("orders_missing_plan"))
        .and_then(Value::as_array);
    let step4_orphans = manifest.get("orphan_plan_orders").and_then(Value::as_array);
    if exporter_orphans.is_some_and(|rows| !rows.is_empty())
        && step4_orphans.is_some_and(|rows| !rows.is_empty())
    {
        return Err(bad("manifest.json orphan 订单同时用两种拼写声明".into()));
    }
    for rows in [exporter_orphans, step4_orphans].into_iter().flatten() {
        for entry in rows {
            let Some(entry) = entry.as_object() else {
                return Err(bad("manifest.json orphan 条目必须是对象".into()));
            };
            for field in entry.keys() {
                if !["order_id", "missing_plan_id", "old_plan_id"].contains(&field.as_str()) {
                    return Err(bad(format!(
                        "manifest.json orphan 条目含未知字段 {field:?}"
                    )));
                }
            }
            if !entry.get("order_id").is_some_and(is_int) {
                return Err(bad("manifest.json orphan 条目缺少整数 order_id".into()));
            }
        }
    }
    if let Some(extra) = manifest
        .get("orphans")
        .and_then(|o| o.get("orders_missing_user_quarantined"))
        && !extra.is_null()
        && !extra.as_array().is_some_and(|rows| rows.iter().all(is_int))
    {
        return Err(bad(
            "manifest.json orphans.orders_missing_user_quarantined 必须是整数数组".into(),
        ));
    }
    // Quarantine reasons sum vs count (actual histogram
    // is reconciled after chunk load).
    if let Some(q) = manifest.get("quarantine").and_then(Value::as_object) {
        let count = q.get("count").and_then(Value::as_u64).unwrap_or(0);
        if let Some(reasons) = q.get("reasons").and_then(Value::as_object) {
            let sum: u64 = reasons.values().filter_map(Value::as_u64).sum();
            if reasons.values().any(|v| !is_nonneg(v)) || sum != count {
                return Err(bad(format!(
                    "manifest.json quarantine.reasons 合计 {sum} 与 count {count} 不对账"
                )));
            }
        } else if q.get("reasons").is_some_and(|v| !v.is_null()) {
            return Err(bad("manifest.json quarantine.reasons 必须是对象".into()));
        }
    }
    // bundle.json settings_meta: unknown keys + normalized
    // collision (verify first-wins vs importer last-wins).
    if let Some(meta) = bundle.get("settings_meta")
        && !meta.is_null()
    {
        let Some(meta) = meta.as_object() else {
            return Err(bad("bundle.json settings_meta 必须是对象".into()));
        };
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        for (name, entry) in meta {
            let Some(entry) = entry.as_object() else {
                return Err(bad(format!(
                    "bundle.json settings_meta[{name:?}] 必须是对象"
                )));
            };
            for field in entry.keys() {
                if !["group", "type"].contains(&field.as_str()) {
                    return Err(bad(format!(
                        "bundle.json settings_meta[{name:?}] 含未知字段 {field:?}"
                    )));
                }
            }
            let norm = name.trim().to_ascii_lowercase();
            if let Some(prev) = seen.get(&norm)
                && prev != name
            {
                return Err(bad(format!(
                    "bundle.json settings_meta 名称 {prev:?} 与 {name:?} 规范化后碰撞"
                )));
            }
            seen.insert(norm, name.clone());
        }
    }
    Ok(())
}

pub fn load_v2_bundle_dir(dir: &Path) -> AppResult<LoadedV2Bundle> {
    if !dir.is_dir() {
        return Err(AppError::validation(format!(
            "迁移 bundle 目录不存在：{}",
            dir.display()
        )));
    }
    let manifest_path = dir.join("manifest.json");
    let manifest_raw = read_bundle_file_bounded(
        &manifest_path,
        64 * 1024 * 1024,
        "manifest.json（v2 bundle 目录必须包含 manifest.json）",
    )?;
    let mut manifest: V2BundleManifest = serde_json::from_slice(&manifest_raw).map_err(|err| {
        AppError::validation(format!("manifest.json 解析失败：{err}（导入已中止）"))
    })?;
    manifest.quarantine.reasons_declared_round28 = serde_json::from_slice::<Value>(&manifest_raw)
        .ok()
        .and_then(|v| {
            v.get("quarantine")
                .and_then(|q| q.get("reasons"))
                .map(|r| !r.is_null())
        })
        .unwrap_or(false);
    if manifest.bundle_format_version != 2 {
        return Err(AppError::validation(format!(
            "manifest.json 的 bundle_format_version 为 {}，需要 2（导入已中止）",
            manifest.bundle_format_version
        )));
    }

    let bundle_path = dir.join("bundle.json");
    let bundle_raw = read_bundle_file_bounded(
        &bundle_path,
        256 * 1024 * 1024,
        "bundle.json（v2 bundle 目录必须包含 bundle.json）",
    )?;
    let mut bundle: LegacyMigrationBundle = serde_json::from_slice(&bundle_raw).map_err(|err| {
        AppError::validation(format!("bundle.json 解析失败：{err}（导入已中止）"))
    })?;
    // D-M25: unknown manifest kinds abort (verify.py parity) --
    // silently ignoring a kind would drop its rows.
    // Round-25 D25-P1-1 (`round25_subscribe_empty_import`): the
    // exporter ALWAYS emits subscribe_logs/subscribe_abuse entries
    // (drop-kinds: exported 0, files [], min/max null) on every
    // fresh bundle, and verify.py accepts that empty declaration.
    // The importer must accept the empty form too -- otherwise the
    // regular export -> verify PASS -> import flow aborts 100% at
    // step one. Any data declaration (chunk files, a file pointer,
    // a positive exported/count/rows total, a sha, or an id range)
    // still aborts: those rows have nowhere to land and must never
    // be silently dropped.
    // Round-26 D26-P2-1 (`round26_verify_importer_parity8`):
    // exported+count disagreeing, unknown kind-entry fields,
    // and unknown bundle.json top-level keys all declared
    // data one side silently dropped. Reject on both sides.
    for (kind, entry) in &manifest.kinds {
        if let (Some(exported), Some(count)) = (entry.exported, entry.count)
            && exported != count
        {
            return Err(AppError::validation(format!(
                "manifest.json 种类 {kind} 同时声明 exported={exported} 与 count={count}，两份总数不一致（导入已中止）"
            )));
        }
    }
    {
        const KNOWN_KIND_FIELDS: &[&str] = &[
            "source",
            "exported",
            "quarantined",
            "dropped_retention",
            "dropped_other",
            "malformed",
            "resumed",
            "merged",
            "latest_run",
            "aggregation",
            "file",
            "files",
            "rows_in_bundle_json",
            "min_id",
            "max_id",
            "source_money",
            "source_money_unparseable",
            "count",
            "sha256",
            "hash_fields",
            "money_columns",
            "chunk_hashes",
            "chunk_size",
        ];
        // Round-27 D27-P2-1 (`round27_verify_importer_parity9`):
        // manifest top-level / files[] / quarantine / orphans
        // unknown keys, file+files double declarations, and
        // unreconciled subscribe tallies declared data both
        // sides silently dropped. Reject on both sides
        // (verify.py normalize_manifest mirrors this).
        if let Ok(raw_manifest) = serde_json::from_slice::<Value>(&manifest_raw) {
            const KNOWN_TOP_FIELDS: &[&str] = &[
                "bundle_format_version",
                "tool",
                "tool_version",
                "exported_at",
                "source",
                "retention",
                "retention_cutoffs",
                "bundle_json_sha256",
                "kinds",
                "files",
                "quarantine",
                "warnings",
                "warning_examples",
                "extra_counts",
                "rewrites",
                "orphans",
                "dropped_other_rows",
                "admin_override",
                "dropped_tables",
                "skipped_tables",
                "unmapped_tables",
                "schema_notes",
                "resumed_from",
                "orphan_plan_orders",
                "sentinel_plan",
                "hidden_plans",
                "dropped",
                "source_db",
                "exporter",
                "panel_tz",
                "_resume_quarantine_subscribe_dropped",
                "previous_kinds",
            ];
            if let Some(obj) = raw_manifest.as_object() {
                for key in obj.keys() {
                    if !KNOWN_TOP_FIELDS.contains(&key.as_str()) {
                        return Err(AppError::validation(format!(
                            "manifest.json 含未知顶层字段 {key:?}，其中声明的数据会被静默丢弃（导入已中止）"
                        )));
                    }
                }
            }
            if let Some(files) = raw_manifest.get("files").and_then(Value::as_array) {
                const KNOWN_FILE_FIELDS: &[&str] =
                    &["kind", "path", "rows", "sha256", "min_id", "max_id"];
                for entry in files {
                    if let Some(obj) = entry.as_object() {
                        for key in obj.keys() {
                            if !KNOWN_FILE_FIELDS.contains(&key.as_str()) {
                                return Err(AppError::validation(format!(
                                    "manifest.json files 条目含未知字段 {key:?}，其中声明的数据会被静默丢弃（导入已中止）"
                                )));
                            }
                        }
                    }
                }
            }
            if let Some(q) = raw_manifest.get("quarantine").and_then(Value::as_object) {
                const KNOWN_QUARANTINE_FIELDS: &[&str] =
                    &["count", "files", "file", "sha256", "reasons"];
                for key in q.keys() {
                    if !KNOWN_QUARANTINE_FIELDS.contains(&key.as_str()) {
                        return Err(AppError::validation(format!(
                            "manifest.json quarantine 含未知字段 {key:?}，其中声明的数据会被静默丢弃（导入已中止）"
                        )));
                    }
                }
                let q_files_nonempty = q
                    .get("files")
                    .and_then(Value::as_array)
                    .is_some_and(|fs| !fs.is_empty());
                if q.get("file").is_some_and(|v| !v.is_null()) && q_files_nonempty {
                    return Err(AppError::validation(
                        "manifest.json quarantine 同时声明 file 与 files，两份清单重复（导入已中止）"
                            .to_string(),
                    ));
                }
            }
            if let Some(orphans) = raw_manifest.get("orphans").and_then(Value::as_object) {
                const KNOWN_ORPHAN_FIELDS: &[&str] =
                    &["orders_missing_plan", "orders_missing_user_quarantined"];
                for key in orphans.keys() {
                    if !KNOWN_ORPHAN_FIELDS.contains(&key.as_str()) {
                        return Err(AppError::validation(format!(
                            "manifest.json orphans 含未知字段 {key:?}，其中声明的数据会被静默丢弃（导入已中止）"
                        )));
                    }
                }
            }
            if let Some(kinds_obj) = raw_manifest.get("kinds").and_then(Value::as_object) {
                for (kind, entry) in kinds_obj {
                    if let Some(obj) = entry.as_object() {
                        for key in obj.keys() {
                            if !KNOWN_KIND_FIELDS.contains(&key.as_str()) {
                                return Err(AppError::validation(format!(
                                    "manifest.json 种类 {kind} 含未知字段 {key:?}，其中声明的数据会被静默丢弃（导入已中止）"
                                )));
                            }
                        }
                        // file + files double declaration (the
                        // identical single-path form stays legal).
                        let files_list: Vec<&str> = obj
                            .get("files")
                            .and_then(Value::as_array)
                            .map(|fs| fs.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        if let Some(single) = obj.get("file").and_then(Value::as_str)
                            && !files_list.is_empty()
                            && files_list != [single]
                        {
                            return Err(AppError::validation(format!(
                                "manifest.json 种类 {kind} 同时声明 file 与 files，两份清单重复（导入已中止）"
                            )));
                        }
                        let mut seen_files = std::collections::HashSet::new();
                        for f in &files_list {
                            if !seen_files.insert(*f) {
                                return Err(AppError::validation(format!(
                                    "manifest.json 种类 {kind} 的 files 重复声明 {f:?}（导入已中止）"
                                )));
                            }
                        }
                        if kind == "subscribe_logs" || kind == "subscribe_abuse" {
                            let tally =
                                |name: &str| obj.get(name).and_then(Value::as_u64).unwrap_or(0);
                            if obj.contains_key("source") {
                                let accounted = tally("exported")
                                    + tally("quarantined")
                                    + tally("dropped_retention")
                                    + tally("dropped_other")
                                    + tally("malformed")
                                    + tally("resumed")
                                    + tally("merged");
                                if tally("source") != accounted {
                                    return Err(AppError::validation(format!(
                                        "manifest.json 种类 {kind} 的 tallies 不对账：source={} accounted={accounted}（导入已中止）",
                                        tally("source")
                                    )));
                                }
                            }
                        }
                    }
                }
            }
        }
        const KNOWN_BUNDLE_KEYS: &[&str] = &[
            "settings",
            "settings_meta",
            "server_groups",
            "server_routes",
            "server_machines",
            "plans",
            "servers",
            "users",
            "payments",
            "coupons",
            "invite_codes",
            "orders",
            "commission_logs",
            "gift_card_templates",
            "gift_card_codes",
            "gift_card_usages",
            "tickets",
            "ticket_messages",
            "notices",
            "knowledge",
            "mail_templates",
            "subscribe_templates",
            "mail_logs",
            "stats",
            "stat_users",
            "stat_servers",
            "traffic_reset_logs",
            "admin_audit_logs",
            "access_tokens",
            "machine_load_history",
            "plugins",
            "retention_cutoffs",
            "exported_at_epoch",
        ];
        if let Ok(raw_bundle) = serde_json::from_slice::<Value>(&bundle_raw)
            && let Some(obj) = raw_bundle.as_object()
        {
            for key in obj.keys() {
                if !KNOWN_BUNDLE_KEYS.contains(&key.as_str()) {
                    return Err(AppError::validation(format!(
                        "bundle.json 含未知顶层键 {key:?}，其中行会被静默丢弃（导入已中止）"
                    )));
                }
            }
            // Round-28 D28-P2-6 (`round28_manifest_subobjects`)
            if let Ok(raw_manifest) = serde_json::from_slice::<Value>(&manifest_raw) {
                validate_manifest_subobjects_round28(&raw_manifest, &raw_bundle)?;
            }
        }
    }
    for (kind, entry) in &manifest.kinds {
        if kind == "subscribe_logs" || kind == "subscribe_abuse" {
            let declares_data = entry.exported.is_some_and(|n| n > 0)
                || entry.count.is_some_and(|n| n > 0)
                || entry.rows_in_bundle_json.is_some_and(|n| n > 0)
                || entry.files.as_deref().is_some_and(|fs| !fs.is_empty())
                || entry.file.is_some()
                || entry.sha256.is_some()
                || entry.min_id.is_some()
                || entry.max_id.is_some();
            if declares_data {
                return Err(AppError::validation(format!(
                    "manifest.json 种类 {kind:?} 声明了数据行，但订阅历史不迁移、\
                     导入器无此种类，无法导入（导入已中止，请用导出器重新导出）"
                )));
            }
            continue;
        }
        if kind == "plugins" {
            // Round-25 D25-P2-1 (`round25_importer_declaration_parity`):
            // plugins rows inside bundle.json are accepted and dropped
            // (counted), but a chunk-file declaration for plugins is
            // data the importer cannot place -- verify.py rejects it,
            // so the importer aborts too instead of ignoring it.
            if entry.files.as_deref().is_some_and(|fs| !fs.is_empty())
                || entry.file.as_deref().is_some_and(|f| f != "bundle.json")
            {
                return Err(AppError::validation(
                    "manifest.json 种类 \"plugins\" 声明了 chunk 文件，无法导入（导入已中止）"
                        .to_string(),
                ));
            }
            // Round-27 D27-P2-1: declared plugins total must
            // match bundle.json rows, else declared rows
            // would be silently discarded.
            if let Some(declared) = entry.exported.or(entry.count)
                && declared != bundle.plugins.len()
            {
                return Err(AppError::validation(format!(
                    "manifest.json 种类 \"plugins\" 声明 {declared} 行，但 bundle.json 只有 {} 行，声明行会被静默丢弃（导入已中止）",
                    bundle.plugins.len()
                )));
            }
            continue;
        }
        if !V2_BUNDLE_JSON_KINDS.contains(&kind.as_str())
            && !V2_JSONL_KINDS.contains(&kind.as_str())
            && kind != "quarantine"
        {
            return Err(AppError::validation(format!(
                "manifest.json 含未知种类 {kind:?}，无法导入（导入已中止）"
            )));
        }
    }
    // Round-25 D25-P2-1 (`round25_importer_declaration_parity`):
    // small-table rows inside bundle.json must be declared in the
    // manifest with an expected total. An undeclared kind (or a
    // declaration with no count) would import rows verify never
    // checked -- the importer aborts instead (exporter and Step 4
    // shapes always declare file + rows_in_bundle_json/count).
    for kind in V2_BUNDLE_JSON_KINDS {
        let actual = v2_bundle_json_kind_len(&bundle, kind).unwrap_or(0);
        if actual == 0 {
            continue;
        }
        let declared = manifest
            .kinds
            .get(*kind)
            .and_then(|entry| entry.rows_in_bundle_json.or(entry.exported).or(entry.count));
        if declared.is_none() {
            return Err(AppError::validation(format!(
                "bundle.json 种类 {kind} 有 {actual} 行，但 manifest 未声明该种类或未声明行数，\
                 无法验证（导入已中止，请用导出器重新导出）"
            )));
        }
    }
    // D-M25: JSONL kinds must not ALSO carry rows inside
    // bundle.json -- they would import twice (once here, once
    // from chunks).
    let embedded_jsonl_rows = bundle.users.len()
        + bundle.orders.len()
        + bundle.commission_logs.len()
        + bundle.gift_card_codes.len()
        + bundle.gift_card_usages.len()
        + bundle.tickets.len()
        + bundle.ticket_messages.len()
        + bundle.mail_logs.len()
        + bundle.stats.len()
        + bundle.stat_users.len()
        + bundle.stat_servers.len()
        + bundle.traffic_reset_logs.len()
        + bundle.machine_load_history.len()
        + bundle.admin_audit_logs.len()
        + bundle.access_tokens.len();
    if embedded_jsonl_rows > 0 {
        return Err(AppError::validation(format!(
            "bundle.json 内嵌了 {embedded_jsonl_rows} 行 JSONL 种类数据，与 chunk 文件重复（导入已中止，请重新导出）"
        )));
    }

    // Resolve the file list. Exporter shape: the top-level `files` array
    // (old chunks first on a resumed bundle, then new ones). Step 4 schema
    // shape: no `files` array — derive one entry per kind from
    // `kinds.<kind>.file`. `bundle.json` entries are skipped here (already
    // parsed above); their row counts are checked afterwards.
    let mut file_entries: Vec<V2ManifestFile> = manifest.files.clone();
    if !file_entries.is_empty() {
        // Round-25 D25-P2-1 (`round25_importer_declaration_parity`):
        // when the top-level `files[]` list is the file source, every
        // per-kind file declaration must agree with it. A kind whose
        // `files`/`file` names a chunk that `files[]` does not list
        // would otherwise be silently ignored (verify.py cross-checks
        // the two lists; the importer now aborts on disagreement
        // instead of trusting only one side).
        let listed: HashSet<&str> = file_entries.iter().map(|f| f.path.as_str()).collect();
        for (kind, entry) in &manifest.kinds {
            if let Some(paths) = &entry.files {
                for path in paths {
                    if path != "bundle.json" && !listed.contains(path.as_str()) {
                        return Err(AppError::validation(format!(
                            "manifest.json 种类 {kind} 声明的文件 {path:?} 不在 files 清单中，\
                             两份清单不一致（导入已中止）"
                        )));
                    }
                }
            }
            if let Some(path) = &entry.file
                && path != "bundle.json"
                && !listed.contains(path.as_str())
            {
                return Err(AppError::validation(format!(
                    "manifest.json 种类 {kind} 声明的文件 {path:?} 不在 files 清单中，\
                     两份清单不一致（导入已中止）"
                )));
            }
        }
        let q = &manifest.quarantine;
        if let Some(paths) = &q.files {
            for path in paths {
                if !listed.contains(path.as_str()) {
                    return Err(AppError::validation(format!(
                        "manifest.json quarantine 声明的文件 {path:?} 不在 files 清单中，\
                         两份清单不一致（导入已中止）"
                    )));
                }
            }
        }
        if let Some(path) = &q.file
            && !listed.contains(path.as_str())
        {
            return Err(AppError::validation(format!(
                "manifest.json quarantine 声明的文件 {path:?} 不在 files 清单中，\
                 两份清单不一致（导入已中止）"
            )));
        }
    }
    if file_entries.is_empty() {
        for (kind, entry) in &manifest.kinds {
            if let Some(path) = &entry.file {
                if path == "bundle.json" {
                    continue;
                }
                file_entries.push(V2ManifestFile {
                    kind: kind.clone(),
                    path: path.clone(),
                    rows: entry.count,
                    sha256: entry.sha256.clone(),
                    min_id: entry.min_id,
                    max_id: entry.max_id,
                });
            }
            // Round-25 D25-P2-1 (`round25_importer_declaration_parity`):
            // with `files[]` empty, a kind's `files` list is also a
            // file source -- deriving only from the singular `file`
            // silently dropped those chunks while verify (which reads
            // `kinds.files`) reported them verified. Derive entries
            // from `files` too: a single chunk inherits the kind's
            // count/sha/id-range; with several chunks there is no
            // per-file sha to inherit, so the mandatory-hash gate
            // below aborts loudly instead of dropping rows.
            if let Some(paths) = &entry.files {
                let chunks: Vec<&String> = paths.iter().filter(|p| *p != "bundle.json").collect();
                for path in &chunks {
                    if entry.file.as_deref() == Some(path.as_str()) {
                        continue;
                    }
                    let single = chunks.len() == 1;
                    file_entries.push(V2ManifestFile {
                        kind: kind.clone(),
                        path: (*path).clone(),
                        rows: if single {
                            entry.count.or(entry.exported)
                        } else {
                            None
                        },
                        sha256: if single { entry.sha256.clone() } else { None },
                        min_id: if single { entry.min_id } else { None },
                        max_id: if single { entry.max_id } else { None },
                    });
                }
            }
        }
        // Step 4 schema shape: the quarantine file is declared under
        // `manifest.quarantine`, not under any kind — derive its entry
        // too, or the stray-file check below would reject it.
        let q = &manifest.quarantine;
        if let Some(path) = &q.file {
            file_entries.push(V2ManifestFile {
                kind: "quarantine".to_string(),
                path: path.clone(),
                rows: q.count,
                sha256: q.sha256.clone(),
                min_id: None,
                max_id: None,
            });
        }
        if let Some(paths) = &q.files {
            for path in paths {
                file_entries.push(V2ManifestFile {
                    kind: "quarantine".to_string(),
                    path: path.clone(),
                    // Multi-file quarantine has no per-file row count in
                    // this shape; only the total is checked afterwards.
                    rows: if paths.len() == 1 { q.count } else { None },
                    // Round-26 D26-P2-4
                    // (`round26_verify_importer_parity8`): a
                    // single quarantine file inherits the
                    // declared sha like kinds derivation;
                    // multi-file stays hash-less and the
                    // mandatory gate aborts loudly.
                    sha256: if paths.len() == 1 {
                        q.sha256.clone()
                    } else {
                        None
                    },
                    min_id: None,
                    max_id: None,
                });
            }
        }
        // Derived entries come from a BTreeMap (alphabetical by kind);
        // sort by path so chunk files are read in filename (sequence) order.
        file_entries.sort_by(|a, b| a.path.cmp(&b.path));
    }
    // D-M25: a manifest listing the same path twice (or for two
    // kinds) is corrupt -- abort instead of silently deduping,
    // which could hide a missing chunk.
    {
        let mut seen = HashSet::new();
        for f in &file_entries {
            if !seen.insert(f.path.clone()) {
                return Err(AppError::validation(format!(
                    "manifest.json 重复列出文件 {:?}（导入已中止）",
                    f.path
                )));
            }
        }
    }

    // Step 4 schema shape: every small kind claims the same `sha256` for
    // `bundle.json` — verify the file itself once against those claims.
    // Exporter shape: the hash is `manifest.bundle_json_sha256` (R-M6 —
    // `bundle.json` is not listed in `files[]`, so its hash is recorded
    // there). A manifest that declares NO hash for `bundle.json` fails
    // the gate: a missing hash is a fail, never a skip.
    let mut bundle_json_claims: Vec<String> = Vec::new();
    for (kind, entry) in &manifest.kinds {
        if V2_BUNDLE_JSON_KINDS.contains(&kind.as_str())
            && let Some(sha) = &entry.sha256
            && !bundle_json_claims.contains(sha)
        {
            bundle_json_claims.push(sha.clone());
        }
    }
    if let Some(sha) = &manifest.bundle_json_sha256
        && !bundle_json_claims.contains(sha)
    {
        bundle_json_claims.push(sha.clone());
    }
    let mut files_verified = 0usize;
    if !bundle_json_claims.is_empty() {
        let actual = sha256_hex(&bundle_raw);
        for claimed in &bundle_json_claims {
            if claimed.to_ascii_lowercase() != actual {
                return Err(AppError::validation(format!(
                    "bundle.json 的 SHA-256 不匹配：清单声明 {claimed}，实际 {actual}（导入已中止）"
                )));
            }
        }
        files_verified += 1;
    } else {
        return Err(AppError::validation(
            "manifest.json 未声明 bundle.json 的 SHA-256（bundle_json_sha256 \
             或 small-kind 声明缺失）：无法验证小表完整性，导入已中止"
                .to_string(),
        ));
    }

    let mut loaded = LoadedV2Bundle {
        manifest: manifest.clone(),
        ..Default::default()
    };
    loaded.bundle = LegacyMigrationBundle::default();
    let mut rows_per_kind: BTreeMap<String, usize> = BTreeMap::new();
    // Round-28 D28-P2-6: raw per-kind id range for kinds
    // min_id/max_id declaration reconciliation.
    let mut range_per_kind: BTreeMap<String, (Option<i64>, Option<i64>)> = BTreeMap::new();
    let mut listed_paths: HashSet<String> = HashSet::new();

    let mut chunk_total_bytes: u64 = 0;
    let mut chunk_total_rows: usize = 0;
    for entry in &file_entries {
        // The manifest must not point outside the bundle directory
        // (a tampered manifest pointing at e.g. /etc/passwd would fail
        // the hash check anyway, but reject it up front).
        let rel = Path::new(&entry.path);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(AppError::validation(format!(
                "manifest.json 中的文件路径不合法：{:?}（导入已中止）",
                entry.path
            )));
        }
        if entry.path == "bundle.json" {
            continue;
        }
        listed_paths.insert(entry.path.clone());
        let full = dir.join(rel);
        // D-M25/B-L9: chunk files must not be symlinks out of the
        // bundle directory.
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(AppError::validation(format!(
                    "清单文件 {} 是符号链接，bundle 必须自包含（导入已中止）",
                    entry.path
                )));
            }
            _ => {}
        }
        let fh = {
            let mut opts = fs::OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.custom_flags(libc_o_nofollow());
            }
            opts.open(&full)
        }
        .map_err(|err| {
            AppError::validation(format!(
                "清单列出的文件缺失或无法读取：{}：{err}（导入已中止）",
                entry.path
            ))
        })?;
        let is_quarantine = entry.kind == "quarantine";
        if !is_quarantine && !V2_JSONL_KINDS.contains(&entry.kind.as_str()) {
            return Err(AppError::validation(format!(
                "bundle 清单含未知种类 {:?}（文件 {}），无法合并，导入已中止",
                entry.kind, entry.path
            )));
        }
        // Round-4 T6: per-file and whole-bundle caps so a hostile
        // or corrupt manifest cannot stream unbounded data into
        // memory (merged bundle is resident by design).
        const MAX_CHUNK_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        const MAX_CHUNK_TOTAL_BYTES: u64 = 4 * 1024 * 1024 * 1024;
        const MAX_CHUNK_TOTAL_ROWS: usize = 50_000_000;
        if fh.metadata().map(|m| m.len()).unwrap_or(0) > MAX_CHUNK_FILE_BYTES {
            return Err(AppError::validation(format!(
                "{}：chunk 文件超过 2GiB 上限（导入已中止）",
                entry.path
            )));
        }
        let mut reader = BufReader::new(fh);
        let mut hasher = Sha256::new();
        let mut rows = 0usize;
        let mut min_id: Option<i64> = None;
        let mut max_id: Option<i64> = None;
        let mut lineno = 0usize;
        let mut line_bytes: Vec<u8> = Vec::new();
        loop {
            line_bytes.clear();
            // Bounded read: never materialize more than the line
            // cap + 1 byte, so a newline-free multi-GB file fails
            // fast instead of exhausting memory first (D4-L1).
            let n = {
                use std::io::{BufRead as _, Read as _};
                reader
                    .by_ref()
                    .take(16 * 1024 * 1024 + 1)
                    .read_until(b'\n', &mut line_bytes)
                    .map_err(|err| {
                        AppError::validation(format!(
                            "{}：读取失败：{err}（导入已中止）",
                            entry.path
                        ))
                    })?
            };
            if n == 0 {
                break;
            }
            if line_bytes.len() > 16 * 1024 * 1024 {
                return Err(AppError::validation(format!(
                    "{}：单行超过 16MiB 上限（导入已中止）",
                    entry.path
                )));
            }
            chunk_total_bytes = chunk_total_bytes.saturating_add(n as u64);
            if chunk_total_bytes > MAX_CHUNK_TOTAL_BYTES {
                return Err(AppError::validation(
                    "bundle chunk 总大小超过 4GiB 上限（导入已中止）".to_string(),
                ));
            }
            hasher.update(&line_bytes);
            lineno += 1;
            if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let line = String::from_utf8(line_bytes.clone()).map_err(|_| {
                AppError::validation(format!(
                    "{}:{lineno}：不是合法 UTF-8（导入已中止）",
                    entry.path
                ))
            })?;
            let value: Value = serde_json::from_str(line.trim()).map_err(|err| {
                AppError::validation(format!(
                    "{}:{lineno}：JSON 解析失败：{err}（导入已中止）",
                    entry.path
                ))
            })?;
            // min/max id: data rows use `id`; quarantine rows use
            // `source_id` (same rule as the exporter's validator).
            let rid = value
                .get("id")
                .or_else(|| {
                    if is_quarantine {
                        value.get("source_id")
                    } else {
                        None
                    }
                })
                .and_then(Value::as_i64);
            if let Some(id) = rid {
                min_id = Some(min_id.map_or(id, |m: i64| m.min(id)));
                max_id = Some(max_id.map_or(id, |m: i64| m.max(id)));
            }
            if is_quarantine {
                // Round-28 D28-P2-6 (`round28_quarantine_reconcile`)
                if let Some(obj) = value.as_object() {
                    for field in obj.keys() {
                        if !["kind", "source_id", "reason", "row"].contains(&field.as_str()) {
                            return Err(AppError::validation(format!(
                                "{}:{lineno}：隔离行含未知字段 {field:?}（导入已中止）",
                                entry.path
                            )));
                        }
                    }
                }
                let qrow: V2QuarantineRow = serde_json::from_value(value).map_err(|err| {
                    AppError::validation(format!(
                        "{}:{lineno}：隔离行解析失败：{err}（导入已中止）",
                        entry.path
                    ))
                })?;
                if qrow.kind.is_empty() || qrow.reason.is_empty() {
                    return Err(AppError::validation(format!(
                        "{}:{lineno}：隔离行缺少 kind 或 reason（导入已中止）",
                        entry.path
                    )));
                }
                *loaded
                    .quarantine_by_reason
                    .entry(qrow.reason.clone())
                    .or_insert(0) += 1;
                loaded.quarantine_rows.push(qrow);
            } else {
                append_v2_jsonl_record(&mut bundle, &entry.kind, value, &entry.path, lineno)?;
            }
            rows += 1;
            chunk_total_rows += 1;
            if chunk_total_rows > MAX_CHUNK_TOTAL_ROWS {
                return Err(AppError::validation(
                    "bundle chunk 总行数超过 5000 万上限（导入已中止）".to_string(),
                ));
            }
        }
        // R-M6: hash verification is MANDATORY for every manifest entry
        // that carries data. A manifest entry without a SHA-256 fails
        // the gate — it is never silently skipped (a hash-less manifest
        // would remove even the self-consistency check).
        let Some(want) = &entry.sha256 else {
            return Err(AppError::validation(format!(
                "manifest.json 未声明 {} 的 SHA-256：无法验证文件完整性，导入已中止",
                entry.path
            )));
        };
        let actual = hex::encode(hasher.finalize());
        if want.to_ascii_lowercase() != actual {
            return Err(AppError::validation(format!(
                "{} 的 SHA-256 不匹配：清单声明 {want}，实际 {actual}（导入已中止，请勿手工改动 bundle 文件）",
                entry.path
            )));
        }
        files_verified += 1;
        if let Some(want) = entry.rows
            && rows != want
        {
            return Err(AppError::validation(format!(
                "{}：实际 {} 行，清单声明 {want} 行（导入已中止）",
                entry.path, rows
            )));
        }
        if let Some(want) = entry.min_id
            && min_id != Some(want)
        {
            return Err(AppError::validation(format!(
                "{}：实际 min_id 为 {:?}，清单声明 {want}（导入已中止）",
                entry.path, min_id
            )));
        }
        if let Some(want) = entry.max_id
            && max_id != Some(want)
        {
            return Err(AppError::validation(format!(
                "{}：实际 max_id 为 {:?}，清单声明 {want}（导入已中止）",
                entry.path, max_id
            )));
        }
        if is_quarantine {
            *rows_per_kind.entry("quarantine".to_string()).or_insert(0) += rows;
        } else {
            *rows_per_kind.entry(entry.kind.clone()).or_insert(0) += rows;
            let range = range_per_kind
                .entry(entry.kind.clone())
                .or_insert((None, None));
            if let Some(m) = min_id {
                range.0 = Some(range.0.map_or(m, |x: i64| x.min(m)));
            }
            if let Some(m) = max_id {
                range.1 = Some(range.1.map_or(m, |x: i64| x.max(m)));
            }
            loaded.chunks_loaded += 1;
        }
    }
    loaded.files_verified = files_verified;

    // A `.jsonl` file on disk that the manifest does not list is either a
    // leftover or tampering — fail loudly instead of silently ignoring it
    // (an unlisted chunk could otherwise hide imported-or-not rows).
    {
        // Recursive (D-M25): a nested unlisted .jsonl or any
        // symlink entry is the same trap one level down.
        fn scan(base: &Path, cur: &Path, listed: &HashSet<String>, depth: usize) -> AppResult<()> {
            if depth > 8 {
                return Ok(());
            }
            let Ok(rd) = fs::read_dir(cur) else {
                return Ok(());
            };
            for ent in rd.flatten() {
                let path = ent.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    return Err(AppError::validation(format!(
                        "bundle 目录中有符号链接：{}（导入已中止）",
                        path.display()
                    )));
                }
                if meta.is_dir() {
                    scan(base, &path, listed, depth + 1)?;
                } else if path.extension().is_some_and(|e| e == "jsonl") {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace('\\', "/");
                    if !listed.contains(&rel) {
                        return Err(AppError::validation(format!(
                            "bundle 目录中有清单未列出的 chunk 文件：{rel}（导入已中止，请用导出器重新导出或核对清单）"
                        )));
                    }
                }
            }
            Ok(())
        }
        scan(dir, dir, &listed_paths, 0)?;
    }

    // Per-kind totals: exporter shape uses `exported` (cumulative across
    // resumed runs), Step 4 shape uses `count`. A kind with no expected
    // total in the manifest is not checked (tolerant read).
    for (kind, entry) in &manifest.kinds {
        let expected = entry.exported.or(entry.count);
        if V2_BUNDLE_JSON_KINDS.contains(&kind.as_str()) {
            let expected = entry.rows_in_bundle_json.or(expected);
            if let (Some(want), Some(actual)) = (expected, v2_bundle_json_kind_len(&bundle, kind))
                && actual != want
            {
                return Err(AppError::validation(format!(
                    "bundle.json 种类 {kind}：实际 {actual} 行，清单声明 {want} 行（导入已中止）"
                )));
            }
        } else if V2_JSONL_KINDS.contains(&kind.as_str()) {
            // D-M25: chunks loaded for a kind with no declared
            // total cannot be verified -- abort rather than
            // tolerant-read.
            let Some(want) = expected else {
                if rows_per_kind.get(kind).copied().unwrap_or(0) > 0 {
                    return Err(AppError::validation(format!(
                        "种类 {kind} 有 chunk 数据但 manifest 未声明总数，无法验证（导入已中止）"
                    )));
                }
                continue;
            };
            let actual = rows_per_kind.get(kind).copied().unwrap_or(0);
            if actual != want {
                return Err(AppError::validation(format!(
                    "种类 {kind}：chunk 文件共 {actual} 行，清单声明 {want} 行（导入已中止）"
                )));
            }
        }
    }
    if let Some(want) = manifest.quarantine.count
        && loaded.quarantine_rows.len() != want
    {
        return Err(AppError::validation(format!(
            "隔离行：chunk 文件共 {} 行，清单声明 {want} 行（导入已中止）",
            loaded.quarantine_rows.len()
        )));
    }
    // Round-28 D28-P2-6 (`round28_quarantine_reconcile` +
    // kinds min/max): declared reasons histogram and
    // per-kind id ranges must match actual chunk rows.
    if manifest.quarantine.reasons_declared_round28
        && loaded.quarantine_by_reason != manifest.quarantine.reasons
    {
        return Err(AppError::validation(format!(
            "隔离行 reasons 直方图 {:?} 与清单声明 {:?} 不对账（导入已中止）",
            loaded.quarantine_by_reason, manifest.quarantine.reasons
        )));
    }
    for (kind, entry) in &manifest.kinds {
        if !V2_JSONL_KINDS.contains(&kind.as_str()) {
            continue;
        }
        let (actual_min, actual_max) = range_per_kind.get(kind).copied().unwrap_or((None, None));
        if let Some(want) = entry.min_id
            && actual_min != Some(want)
        {
            return Err(AppError::validation(format!(
                "种类 {kind}：实际 min_id 为 {actual_min:?}，清单声明 {want}（导入已中止）"
            )));
        }
        if let Some(want) = entry.max_id
            && actual_max != Some(want)
        {
            return Err(AppError::validation(format!(
                "种类 {kind}：实际 max_id 为 {actual_max:?}，清单声明 {want}（导入已中止）"
            )));
        }
    }

    // Orphan orders listed by the manifest, either spelling (exporter:
    // `orphans.orders_missing_plan`; Step 4 schema: `orphan_plan_orders`).
    let exporter_orphans = manifest
        .orphans
        .get("orders_missing_plan")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    loaded.manifest_orphan_orders = exporter_orphans.max(manifest.orphan_plan_orders.len());
    loaded.bundle = bundle;
    // Retention anchoring (R-M10): the manifest's exact cutoff epochs
    // (exporter-computed; export-start-anchored except `stat_users`,
    // dump-anchored) and export timestamp ride on the bundle so
    // `import_legacy_bundle` consumes them
    // verbatim instead of recomputing cutoffs from import time.
    // Explicit `null` entries are preserved as `None` (keep-all,
    // BJ-L1); only non-numeric non-null values are dropped, leaving
    // the kind absent so the fallback rule applies.
    loaded.bundle.retention_cutoffs = manifest
        .retention_cutoffs
        .iter()
        .filter_map(|(k, v)| {
            if v.is_null() {
                Some((k.clone(), None))
            } else {
                v.as_i64()
                    .or_else(|| v.as_f64().map(|f| f as i64))
                    .map(|epoch| (k.clone(), Some(epoch)))
            }
        })
        .collect();
    loaded.bundle.exported_at_epoch = manifest_exported_at_epoch(&manifest);
    Ok(loaded)
}

/// Parses `manifest.exported_at` — ISO-8601 string (exporter) or unix
/// seconds (Step 4 schema) — to an epoch. `None` when absent or
/// unparseable (old manifests); the importer then falls back to
/// import-time cutoffs.
fn manifest_exported_at_epoch(manifest: &V2BundleManifest) -> Option<i64> {
    match manifest.exported_at.as_ref()? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp()),
        _ => None,
    }
}

// =============================================================================
// OpsCliService
// =============================================================================

#[derive(Clone)]
pub struct OpsCliService {
    settings: SettingService,
    telegram: TelegramService,
    store: Arc<dyn OpsCliStore>,
}

impl OpsCliService {
    pub fn new(
        settings: SettingService,
        telegram: TelegramService,
        store: Arc<dyn OpsCliStore>,
    ) -> Self {
        Self {
            settings,
            telegram,
            store,
        }
    }

    pub fn from_pg_redis(
        db: PgPool,
        redis: RuntimeRedisCache,
        settings: SettingService,
        telegram: TelegramService,
    ) -> Self {
        Self::from_pg_redis_with_migrator(db, None, redis, settings, telegram)
    }

    pub fn from_pg_redis_with_migrator(
        db: PgPool,
        migration_database_url: Option<String>,
        redis: RuntimeRedisCache,
        settings: SettingService,
        telegram: TelegramService,
    ) -> Self {
        Self::new(
            settings,
            telegram,
            Arc::new(
                PgRedisOpsCliStore::new(db, redis)
                    .with_migration_database_url(migration_database_url),
            ),
        )
    }

    /// `xboard-cli install` (`XboardInstall.php`).
    ///
    /// F-H7 semantics: re-running install is safe by default. An
    /// existing admin password / secure_path / server_token are
    /// PRESERVED unless `rotate_credentials` is set; an existing
    /// non-admin account is only promoted with `promote_existing`;
    /// password changes revoke sessions; user + settings commit in
    /// one transaction.
    pub async fn install(&self, opts: InstallOptions) -> AppResult<InstallSummary> {
        self.store.run_db_migrations().await?;

        let raw_email = opts
            .email
            .or_else(|| std::env::var("ADMIN_ACCOUNT").ok())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "admin@demo.com".to_string());
        let admin_email = validate_and_normalize_email(&raw_email)
            .ok_or_else(|| AppError::validation("请输入有效的管理员邮箱地址"))?;

        // Validate everything operator-supplied at this layer too
        // (scripts validate, a direct CLI run previously did not).
        if let Some(pw) = &opts.password {
            validate_new_password(pw)?;
        }
        let provided_secure_path = opts
            .secure_path
            .map(|s| s.trim().trim_matches('/').to_string())
            .filter(|s| !s.is_empty());
        if provided_secure_path.as_ref().is_some_and(|sp| {
            !(4..=64).contains(&sp.len())
                || !sp
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }) {
            return Err(AppError::validation(
                "secure_path 须为 4-64 位字母/数字/_/-",
            ));
        }
        let provided_server_token = opts
            .server_token
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if provided_server_token.as_ref().is_some_and(|tok| {
            !(16..=256).contains(&tok.len())
                || !tok
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        }) {
            return Err(AppError::validation(
                "server_token 须为 16-256 位字母/数字/._-",
            ));
        }

        let admin_password = opts.password.unwrap_or_else(random_hex_32);
        let secure_path =
            provided_secure_path.unwrap_or_else(|| format!("admin-{}", &random_hex_32()[..16]));
        let server_token = provided_server_token.unwrap_or_else(random_hex_32);

        let outcome = self
            .store
            .install_admin(InstallAdminRequest {
                email: admin_email.clone(),
                password_hash: hash_password_argon2(&admin_password)?,
                uuid: Uuid::new_v4(),
                token: random_hex_32(),
                secure_path,
                server_token,
                rotate_credentials: opts.rotate_credentials,
                promote_existing: opts.promote_existing,
            })
            .await?;
        // Settings were written in the store transaction; flush the
        // settings cache so the running panel sees them.
        let _ = self.settings.flush().await;

        Ok(InstallSummary {
            admin_user_id: outcome.user_id,
            admin_email,
            admin_password: outcome.password_changed.then_some(admin_password),
            secure_path: outcome.secure_path,
            server_token: outcome.server_token,
            created_new_admin: outcome.created_new_admin,
            password_preserved: !outcome.password_changed,
            secure_path_preserved: outcome.secure_path_preserved,
            server_token_preserved: outcome.server_token_preserved,
            promoted_existing: outcome.promoted_existing,
        })
    }

    /// `xboard-cli reset-password <email> [password]` (`ResetPassword.php`).
    pub async fn reset_password(
        &self,
        email: &str,
        password: Option<&str>,
    ) -> AppResult<ResetPasswordSummary> {
        let norm_email = normalize_email(email);
        if norm_email.is_empty() {
            return Err(AppError::validation("邮箱不能为空"));
        }

        let user = self
            .store
            .find_user_by_email(&norm_email)
            .await?
            .ok_or_else(|| AppError::NotFound("邮箱不存在".to_string()))?;

        let new_password = match password.filter(|s| !s.is_empty()) {
            Some(pw) => {
                if pw.chars().count() < 8 {
                    return Err(AppError::validation("密码长度最小为8位字符"));
                }
                pw.to_string()
            }
            None => random_hex_32(),
        };

        let hash = hash_password_argon2(&new_password)?;
        self.store.reset_user_password(user.id, &hash).await?;

        Ok(ResetPasswordSummary {
            user_id: user.id,
            email: user.email,
            new_password,
        })
    }

    /// `xboard-cli reset-user` (`ResetUser.php`).
    pub async fn reset_all_users(&self) -> AppResult<ResetUsersSummary> {
        let emails = self.store.rotate_all_user_credentials().await?;
        Ok(ResetUsersSummary {
            affected_count: emails.len(),
            emails,
        })
    }

    /// `xboard-cli clear-user` (`ClearUser.php`).
    pub async fn clear_inactive_users(&self) -> AppResult<ClearUsersSummary> {
        let deleted_count = self.store.clear_inactive_users().await?;
        Ok(ClearUsersSummary { deleted_count })
    }

    /// `xboard-cli check-server` (`CheckServer.php`).
    pub async fn check_offline_servers(&self, now_ts: i64) -> AppResult<CheckServerSummary> {
        if now_ts <= 0 {
            return Err(AppError::validation("check-server 时间戳不合法"));
        }
        let servers = self.store.list_all_servers().await?;
        let mut checked_count = 0usize;
        let mut offline_alerted = Vec::new();

        for srv in servers {
            if srv.parent_id.is_some() {
                continue;
            }
            // Announcement/fake nodes live on loopback and never report
            // heartbeats; they are not real user-facing nodes and must
            // not alert as offline on every patrol.
            if is_loopback_host(&srv.host) {
                continue;
            }
            checked_count += 1;
            let check_key = cache_keys::server_last_check_at(&srv.server_type, srv.id);
            if let Some(last_check) = self.store.get_cache_i64(&check_key).await?
                && last_check > 0
                && (now_ts - last_check) > 1800
            {
                let message = format!(
                    "节点掉线通知\r\n----\r\n节点名称：{}\r\n节点地址：{}\r\n",
                    srv.name, srv.host
                );
                // D-M29: only clear the marker (and record the
                // alert) when a message was actually delivered;
                // sent == 0 (no bot token / no admin chat) keeps
                // the marker so the next patrol retries instead of
                // losing the alert forever. A send/delete error
                // for one server must not abort the patrol.
                let sent = match self.telegram.send_message_with_admin(&message, false).await {
                    Ok(sent) => sent,
                    Err(err) => {
                        tracing::warn!(server_id = srv.id, error = %err,
                            "check-server alert send failed; marker kept");
                        continue;
                    }
                };
                if sent == 0 {
                    tracing::warn!(
                        server_id = srv.id,
                        "check-server alert not delivered (no recipient); marker kept"
                    );
                    continue;
                }
                if let Err(err) = self.store.delete_cache_key(&check_key).await {
                    tracing::warn!(server_id = srv.id, error = %err,
                        "check-server marker delete failed");
                }
                offline_alerted.push(OfflineServerAlert {
                    server_id: srv.id,
                    server_type: srv.server_type,
                    name: srv.name,
                    host: srv.host,
                    last_check_at: last_check,
                });
            }
        }

        Ok(CheckServerSummary {
            checked_count,
            offline_alerted,
        })
    }

    /// Settings rows this import will (re)write, honouring
    /// `--overwrite-settings` against the settings already in the target.
    async fn settings_entries_for(
        &self,
        bundle: &LegacyMigrationBundle,
        overwrite_settings: bool,
    ) -> AppResult<Vec<(String, Option<String>, bool)>> {
        // Round-4 T6: do NOT decide skip-vs-overwrite here. The old
        // code read existing settings before the import transaction
        // opened, so a setting created/changed in between was
        // silently overwritten. Carry the overwrite flag into the
        // transaction; the store decides under the table lock.
        let mut settings_entries: Vec<(String, Option<String>, bool)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        // D-M30: case-variant duplicate keys (HashMap iteration is
        // nondeterministic) resolve deterministically: the
        // exact-lowercase key wins, matching the exporter and the
        // batch-5 settings dedup.
        let mut setting_items: Vec<(&String, &Value)> = bundle.settings.iter().collect();
        setting_items.sort_by(|a, b| {
            let la = a.0.trim().to_ascii_lowercase();
            let lb = b.0.trim().to_ascii_lowercase();
            la.cmp(&lb)
                .then_with(|| (a.0.trim() != la).cmp(&(b.0.trim() != lb)))
                .then_with(|| a.0.cmp(b.0))
        });
        for (k, v) in setting_items {
            let lower = k.trim().to_ascii_lowercase();
            if lower.is_empty() || !seen.insert(lower.clone()) {
                continue;
            }
            settings_entries.push((
                lower,
                SettingService::encode_setting_value(v),
                overwrite_settings,
            ));
        }
        Ok(settings_entries)
    }

    /// `xboard-cli migrate-from-v2b` (`MigrateFromV2b.php` + JSON/JSONL data importer).
    pub async fn migrate_from_v2b(
        &self,
        raw_json: &str,
        overwrite_settings: bool,
        force: bool,
    ) -> AppResult<MigrateSummary> {
        let trimmed = raw_json.trim();
        if trimmed.is_empty() {
            return Err(AppError::validation("迁移数据文件内容为空"));
        }

        let bundle: LegacyMigrationBundle = serde_json::from_str(trimmed)
            .map_err(|err| AppError::validation(format!("解析迁移 JSON 数据失败: {err}")))?;

        self.migrate_from_v2b_bundle(bundle, overwrite_settings, force)
            .await
    }

    /// `xboard-cli migrate-from-v2b --input <bundle.json>` over a
    /// streaming reader (R-L29): the v1 file is parsed incrementally
    /// from a `BufReader` instead of being read whole into memory
    /// first (the old `read_to_string` path held the entire file).
    pub async fn migrate_from_v2b_reader<R: std::io::Read>(
        &self,
        reader: R,
        overwrite_settings: bool,
        force: bool,
    ) -> AppResult<MigrateSummary> {
        let bundle: LegacyMigrationBundle = serde_json::from_reader(reader)
            .map_err(|err| AppError::validation(format!("解析迁移 JSON 数据失败: {err}")))?;
        self.migrate_from_v2b_bundle(bundle, overwrite_settings, force)
            .await
    }

    /// Shared tail of both v1 entry points: settings + the single atomic
    /// transaction import.
    async fn migrate_from_v2b_bundle(
        &self,
        bundle: LegacyMigrationBundle,
        overwrite_settings: bool,
        force: bool,
    ) -> AppResult<MigrateSummary> {
        let settings_entries = self
            .settings_entries_for(&bundle, overwrite_settings)
            .await?;

        // Persist settings and all legacy entities inside ONE atomic PostgreSQL transaction.
        // Only flush the settings cache after the full migration commits cleanly.
        let mut summary = self
            .store
            .import_legacy_bundle(bundle, settings_entries, force)
            .await?;
        summary.bundle_format_version = 1;
        if summary.settings_imported > 0 {
            self.settings.flush().await?;
        }
        Ok(summary)
    }

    /// `xboard-cli migrate-from-v2b --input <bundle-dir>`: v2 chunked bundle
    /// directory. The directory is loaded and manifest-verified FIRST
    /// (`load_v2_bundle_dir` — SHA-256, counts, min/max ids, quarantine
    /// accounting); only a fully verified bundle reaches the single
    /// transaction in `import_legacy_bundle`, so a bad bundle aborts with
    /// the target untouched. Quarantine rows are reported in the summary
    /// and never imported.
    pub async fn migrate_from_v2b_dir(
        &self,
        dir: &Path,
        overwrite_settings: bool,
        force: bool,
    ) -> AppResult<MigrateSummary> {
        let loaded = load_v2_bundle_dir(dir)?;
        let settings_entries = self
            .settings_entries_for(&loaded.bundle, overwrite_settings)
            .await?;
        let mut summary = self
            .store
            .import_legacy_bundle(loaded.bundle, settings_entries, force)
            .await?;
        summary.bundle_format_version = 2;
        summary.manifest_files_verified = loaded.files_verified;
        summary.chunks_loaded = loaded.chunks_loaded;
        summary.quarantine_rows = loaded.quarantine_rows.len();
        summary.quarantine_by_reason = loaded.quarantine_by_reason;
        summary.manifest_orphan_orders = loaded.manifest_orphan_orders;
        if summary.settings_imported > 0 {
            self.settings.flush().await?;
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r3_stat_aggregation_folds_case_variant_unique_keys() {
        // P1-9: 'D' + 'd' same day must merge (sum), not abort.
        let rows = vec![
            LegacyStatServerRecord {
                id: 2,
                server_id: 7,
                server_type: "vless".into(),
                u: Some(100),
                d: Some(200),
                record_type: Some("D".into()),
                record_at: Some(1_700_000_000),
                ..Default::default()
            },
            LegacyStatServerRecord {
                id: 1,
                server_id: 7,
                server_type: "vless".into(),
                u: Some(1),
                d: Some(2),
                record_type: Some("d".into()),
                record_at: Some(1_700_000_000),
                ..Default::default()
            },
            LegacyStatServerRecord {
                id: 3,
                server_id: 7,
                server_type: "vless".into(),
                u: Some(5),
                d: Some(5),
                record_type: Some("d".into()),
                record_at: None,
                ..Default::default()
            },
        ];
        let (out, merged) = aggregate_stat_servers(&rows);
        assert_eq!(merged, 1);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, 1);
        assert_eq!(out[0].u, Some(101));
        assert_eq!(out[0].d, Some(202));
        assert_eq!(
            out[1].record_at, None,
            "missing-ts row passes through for skip+count"
        );

        let stats = vec![
            LegacyStatRecord {
                id: 1,
                record_at: Some(100),
                record_type: Some("D".into()),
                order_count: Some(2),
                transfer_used_total: json!("300"),
                ..Default::default()
            },
            LegacyStatRecord {
                id: 2,
                record_at: Some(100),
                record_type: Some("d".into()),
                order_count: Some(3),
                transfer_used_total: json!("junk"),
                ..Default::default()
            },
        ];
        let (out, merged, unparseable) = aggregate_stats(&stats);
        assert_eq!((out.len(), merged, unparseable), (1, 1, 1));
        assert_eq!(out[0].order_count, Some(5));
        assert_eq!(out[0].transfer_used_total, json!(300));
    }

    #[test]
    fn r3_bundle_uniqueness_covers_all_kinds_and_truncated_names() {
        // P1-11: duplicate id in a previously-unchecked kind.
        let mut bundle = LegacyMigrationBundle {
            notices: vec![
                LegacyNoticeRecord {
                    id: 5,
                    ..Default::default()
                },
                LegacyNoticeRecord {
                    id: 5,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let err = validate_bundle_uniqueness(&bundle).unwrap_err();
        assert!(err.to_string().contains("notices"), "{err}");
        // P1-10: template names colliding only after truncation.
        let long = "x".repeat(70);
        bundle.notices.clear();
        bundle.mail_templates = vec![
            LegacyMailTemplateRecord {
                id: 1,
                name: format!("{long}a"),
                ..Default::default()
            },
            LegacyMailTemplateRecord {
                id: 2,
                name: format!("{long}b"),
                ..Default::default()
            },
        ];
        let err = validate_bundle_uniqueness(&bundle).unwrap_err();
        assert!(err.to_string().contains("mail_templates"), "{err}");
    }

    #[test]
    fn legacy_timestamp_and_ip_helpers() {
        // `ts_opt`: positive unix seconds convert; 0 / negative / out-of-range
        // become NULL (never epoch, never NOW()).
        assert_eq!(
            ts_opt(Some(1_700_000_000)).map(|d| d.timestamp()),
            Some(1_700_000_000)
        );
        assert_eq!(ts_opt(Some(0)), None);
        assert_eq!(ts_opt(Some(-5)), None);
        assert_eq!(ts_opt(None), None);
        assert_eq!(ts_opt(Some(i64::MAX)), None);

        // `ip_int_to_dotted`: the original stores `last_login_ip` as ip2long.
        assert_eq!(ip_int_to_dotted(0), "0.0.0.0");
        assert_eq!(ip_int_to_dotted(0x7f00_0001), "127.0.0.1");
        assert_eq!(ip_int_to_dotted(3_232_235_521), "192.168.0.1");
        assert_eq!(ip_int_to_dotted(134_744_072), "8.8.8.8");

        // `normalize_last_login_ip`: string passes through, int converts.
        assert_eq!(
            normalize_last_login_ip(Some(&json!("203.0.113.7"))),
            Some("203.0.113.7".to_string())
        );
        assert_eq!(
            normalize_last_login_ip(Some(&json!(3_232_235_521_i64))),
            Some("192.168.0.1".to_string())
        );
        assert_eq!(normalize_last_login_ip(Some(&json!(""))), None);
        assert_eq!(normalize_last_login_ip(Some(&json!("0"))), None);
        assert_eq!(normalize_last_login_ip(Some(&json!(0))), None);
        assert_eq!(normalize_last_login_ip(None), None);
        assert_eq!(normalize_last_login_ip(Some(&json!(null))), None);
    }

    #[test]
    fn legacy_json_normalizers() {
        assert_eq!(normalize_json_i64_vec(&json!([1, 2, "3"])), vec![1, 2, 3]);
        assert_eq!(normalize_json_i64_vec(&json!("[4, 5]")), vec![4, 5]);
        assert_eq!(
            normalize_json_i64_vec(&json!("not json")),
            Vec::<i64>::new()
        );
        assert_eq!(normalize_json_i64_vec(&json!(null)), Vec::<i64>::new());
        assert_eq!(
            normalize_json_i64_vec(&json!(["a", 7.9, true])),
            Vec::<i64>::new()
        );

        assert_eq!(normalize_json_nullable(&json!(null)), None);
        assert_eq!(
            normalize_json_nullable(&json!({"a": 1})),
            Some(json!({"a": 1}))
        );
        // String-encoded JSON is parsed; unparseable strings are kept verbatim.
        assert_eq!(
            normalize_json_nullable(&json!("[\"x\", \"y\"]")),
            Some(json!(["x", "y"]))
        );
        assert_eq!(
            normalize_json_nullable(&json!("plain text")),
            Some(json!("plain text"))
        );

        assert_eq!(
            normalize_json_string_vec(&json!(["a", 1, "b"])),
            vec!["a".to_string(), "1".to_string(), "b".to_string()]
        );
        assert_eq!(
            normalize_json_string_vec(&json!("[\"x\", \"y\"]")),
            vec!["x".to_string(), "y".to_string()]
        );
    }

    #[test]
    fn legacy_bundle_v1_parses_full_and_minimal_records() {
        // Full synthetic bundle: every restored field present.
        let full = serde_json::from_str::<serde_json::Value>(
            r#"{
            "settings": { "app_name": "TestPanel" },
            "settings_meta": { "app_name": { "group": "general", "type": "string" } },
            "server_groups": [{ "id": 1, "name": "VIP", "created_at": 1700000000, "updated_at": 1700000100 }],
            "plans": [{
                "id": 7, "group_id": 1, "transfer_enable": 100, "name": "Pro",
                "sort": 3, "tags": ["hot"], "reset_traffic_method": 1, "capacity_limit": 50,
                "month_price": 990, "created_at": 1700000000, "updated_at": 1700000200
            }],
            "servers": [{
                "id": 9, "type": "vless", "code": "node-9", "parent_id": null,
                "machine_id": 4, "group_ids": [1], "route_ids": [2, 3], "name": "TYO",
                "rate": "1.5", "rate_time_enable": true,
                "rate_time_ranges": [{ "start": "00:00", "end": "08:00", "rate": "0.5" }],
                "transfer_enable": 107374182400, "u": 123, "d": 456,
                "host": "tyo.example.com", "port": 443, "server_port": 443,
                "tags": ["JP"], "excludes": ["10.0.0.0/8"], "ips": ["1.2.3.4"],
                "protocol_settings": { "network": "tcp" },
                "custom_outbounds": [{ "tag": "direct" }], "custom_routes": [],
                "cert_config": { "cert": "x" },
                "show": true, "enabled": false, "sort": 1,
                "created_at": 1700000000, "updated_at": 1700000300
            }],
            "users": [{
                "id": 50, "invite_user_id": 10, "parent_id": null, "telegram_id": 123456789,
                "email": "User@Example.com", "password": "$2y$10$abcdefghijklmnopqrstuv",
                "balance": 3500, "discount": 90, "commission_type": 1, "commission_rate": 15,
                "commission_auto_check": false, "commission_balance": 200,
                "t": 1700000000, "u": 1000, "d": 2000, "transfer_enable": 53687091200,
                "banned": false, "is_admin": false, "is_staff": true,
                "last_login_at": 1700000000, "last_login_ip": 3232235521,
                "uuid": "550e8400-e29b-41d4-a716-446655440000",
                "token": "0123456789abcdef0123456789abcdef",
                "group_id": 1, "plan_id": 7, "speed_limit": 100, "device_limit": 3,
                "online_count": 2, "last_online_at": 1700000000,
                "remind_expire": false, "remind_traffic": true,
                "expired_at": 1735689600, "next_reset_at": 1704067200,
                "last_reset_at": 1701388800, "reset_count": 5, "remarks": "vip",
                "created_at": 1700000000, "updated_at": 1700000400
            }]
            }"#,
        )
        .expect("test fixture is valid JSON");
        let bundle: LegacyMigrationBundle =
            serde_json::from_value(full).expect("full bundle parses");
        assert_eq!(
            bundle.settings_meta["app_name"].group.as_deref(),
            Some("general")
        );
        assert_eq!(
            bundle.settings_meta["app_name"].r#type.as_deref(),
            Some("string")
        );

        let plan = &bundle.plans[0];
        assert_eq!(plan.sort, Some(3));
        assert_eq!(plan.reset_traffic_method, Some(1));
        assert_eq!(plan.capacity_limit, Some(50));
        assert_eq!(plan.created_at, Some(1_700_000_000));
        assert_eq!(plan.resolved_prices()["monthly"], 990);

        let srv = &bundle.servers[0];
        assert_eq!(srv.code.as_deref(), Some("node-9"));
        assert_eq!(srv.machine_id, Some(4));
        assert_eq!(normalize_json_i64_vec(&srv.route_ids), vec![2, 3]);
        assert_eq!(srv.rate_time_enable, Some(true));
        assert_eq!(srv.transfer_enable, Some(107_374_182_400));
        assert_eq!(srv.u, Some(123));
        assert_eq!(srv.enabled, Some(false));
        assert_eq!(srv.updated_at, Some(1_700_000_300));

        let usr = &bundle.users[0];
        assert_eq!(usr.id, Some(50));
        assert_eq!(usr.invite_user_id, Some(10));
        assert_eq!(usr.telegram_id, Some(123_456_789));
        assert_eq!(usr.discount, Some(90));
        assert_eq!(usr.commission_type, Some(1));
        assert_eq!(usr.commission_rate, Some(15));
        assert_eq!(usr.commission_auto_check, Some(false));
        assert_eq!(usr.t, Some(1_700_000_000));
        assert_eq!(
            normalize_last_login_ip(usr.last_login_ip.as_ref()),
            Some("192.168.0.1".to_string())
        );
        assert_eq!(usr.speed_limit, Some(100));
        assert_eq!(usr.device_limit, Some(3));
        assert_eq!(usr.online_count, Some(2));
        assert_eq!(usr.remind_expire, Some(false));
        assert_eq!(usr.next_reset_at, Some(1_704_067_200));
        assert_eq!(usr.reset_count, Some(5));
        assert_eq!(usr.remarks.as_deref(), Some("vip"));
        assert_eq!(usr.updated_at, Some(1_700_000_400));

        // Minimal legacy bundle (e2e-fixture shape): everything new defaults,
        // old behaviour preserved — id IS parsed (previously ignored at import).
        let minimal = serde_json::json!({
            "server_groups": [{ "id": 1, "name": "G" }],
            "plans": [{ "id": 1, "group_id": 1, "transfer_enable": 200, "name": "P", "month_price": 1990 }],
            "servers": [{
                "id": 100, "type": "vless", "group_ids": "[1]", "name": "N",
                "rate": "1.5", "host": "h.example.com", "port": 443, "server_port": 443
            }],
            "users": [{
                "id": 50, "email": "a@example.com", "password": "x",
                "balance": 0, "transfer_enable": 0
            }]
        });
        let bundle: LegacyMigrationBundle =
            serde_json::from_value(minimal).expect("minimal bundle parses");
        assert_eq!(bundle.users[0].id, Some(50));
        assert_eq!(bundle.users[0].invite_user_id, None);
        assert_eq!(bundle.users[0].telegram_id, None);
        assert_eq!(bundle.users[0].commission_auto_check, None);
        assert_eq!(bundle.servers[0].code, None);
        assert_eq!(bundle.servers[0].machine_id, None);
        assert_eq!(bundle.servers[0].enabled, None);
        assert_eq!(bundle.servers[0].updated_at, None);
        assert_eq!(bundle.plans[0].sort, None);
        assert_eq!(bundle.plans[0].capacity_limit, None);
        assert!(bundle.settings_meta.is_empty());

        // Unknown keys are still ignored (forward-compatible bundle format).
        let extra = serde_json::json!({ "users": [], "future_kind": [{ "id": 1 }] });
        let bundle: LegacyMigrationBundle =
            serde_json::from_value(extra).expect("unknown keys ignored");
        assert!(bundle.users.is_empty());
    }

    #[test]
    fn legacy_plan_resolved_prices_explicit_map_wins_per_key() {
        let plan = LegacyPlanRecord {
            id: 1,
            group_id: 1,
            transfer_enable: 100,
            name: "P".to_string(),
            speed_limit: None,
            device_limit: None,
            show: true,
            sell: true,
            renew: true,
            content: None,
            sort: None,
            tags: json!([]),
            reset_traffic_method: None,
            capacity_limit: None,
            month_price: Some(1000),
            quarter_price: None,
            half_year_price: None,
            year_price: Some(9000),
            two_year_price: None,
            three_year_price: None,
            onetime_price: None,
            reset_price: None,
            prices: [("monthly".to_string(), 1200)].into_iter().collect(),
            created_at: None,
            updated_at: None,
        };
        let resolved = plan.resolved_prices();
        assert_eq!(resolved["monthly"], 1200); // explicit map wins over legacy column
        assert_eq!(resolved["yearly"], 9000); // legacy column fills the gap
    }

    #[test]
    fn legacy_step3_period_and_rate_helpers() {
        // `normalize_period`: legacy keys map, new keys pass through,
        // unknown keys are unknown (never guessed — they drive money).
        assert_eq!(normalize_period("month_price").as_deref(), Some("monthly"));
        assert_eq!(
            normalize_period("reset_price").as_deref(),
            Some("reset_traffic")
        );
        assert_eq!(normalize_period("monthly").as_deref(), Some("monthly"));
        assert_eq!(normalize_period("bogus"), None);
        assert_eq!(normalize_period("  yearly  ").as_deref(), Some("yearly"));

        // `normalize_period_list`: `getPeriodKey` semantics — legacy keys
        // map, unknown entries pass through unchanged (a filter value that
        // never matches is harmless).
        assert_eq!(
            normalize_period_list(&json!(["month_price", "yearly", "weird"])),
            vec![
                "monthly".to_string(),
                "yearly".to_string(),
                "weird".to_string()
            ]
        );
        assert_eq!(
            normalize_period_list(&json!("[\"quarter_price\"]")),
            vec!["quarterly".to_string()]
        );
        assert_eq!(
            normalize_period_list(&json!("garbage")),
            Vec::<String>::new()
        );

        // Percent → bps (handling fee, CPU percent): 2.5% → 250, 45% → 4500.
        assert_eq!(percent_to_bps(2.5), 250);
        assert_eq!(percent_to_bps(45.0), 4500);
        assert_eq!(percent_to_bps(45.25), 4525);
        assert_eq!(percent_to_bps(0.0), 0);
        assert_eq!(percent_to_bps(100.0), 10_000);
        assert_eq!(percent_to_bps(150.0), 10_000); // clamped
        assert_eq!(percent_to_bps(-5.0), 0); // clamped

        // Decimal multiplier → bps (stat server_rate, gift multiplier).
        assert_eq!(decimal_to_bps(1.5), 15_000);
        assert_eq!(decimal_to_bps(1.0), 10_000);
        assert_eq!(decimal_to_bps(0.25), 2_500);

        // `parse_transfer_used_total`: string ints and numbers parse;
        // garbage imports as 0 and is flagged.
        assert_eq!(
            parse_transfer_used_total(&json!("123456")),
            (123_456, false)
        );
        assert_eq!(parse_transfer_used_total(&json!(789)), (789, false));
        assert_eq!(parse_transfer_used_total(&json!("not-a-number")), (0, true));
        assert_eq!(parse_transfer_used_total(&json!(null)), (0, false));
        assert_eq!(parse_transfer_used_total(&json!("")), (0, false));

        // `truncate_varchar` counts characters, not bytes.
        assert_eq!(truncate_varchar("abc", 5), ("abc".to_string(), false));
        assert_eq!(truncate_varchar("abcdef", 3), ("abc".to_string(), true));
        assert_eq!(truncate_varchar("你好世界", 2), ("你好".to_string(), true));

        // `sub_calendar_months`: calendar months, day clamped (matches PHP
        // `strtotime('-N month')` in the original's `ResetLog` job).
        let mar31 = Utc.with_ymd_and_hms(2026, 3, 31, 0, 0, 0).unwrap();
        assert_eq!(
            sub_calendar_months(mar31, 2),
            Utc.with_ymd_and_hms(2026, 1, 31, 0, 0, 0).unwrap()
        );
        assert_eq!(
            sub_calendar_months(mar31, 1),
            Utc.with_ymd_and_hms(2026, 2, 28, 0, 0, 0).unwrap()
        );
        assert_eq!(
            sub_calendar_months(mar31, 3),
            Utc.with_ymd_and_hms(2025, 12, 31, 0, 0, 0).unwrap()
        );

        // Manual-settlement callbacks (m8): exact `manual_operation` and
        // the `-dup-<id>` shapes the m2 dedup rewrite produces.
        assert!(is_manual_callback("manual_operation"));
        assert!(is_manual_callback("manual_operation-dup-12"));
        assert!(is_manual_callback("manual_operation-dup-12-3"));
        assert!(!is_manual_callback("manual_operation-dup-x"));
        assert!(!is_manual_callback("manual_operation-foo"));
        assert!(!is_manual_callback("gw-callback-123"));
        assert_eq!(
            split_manual_callback(Some("manual_operation".to_string())),
            (true, None)
        );
        assert_eq!(
            split_manual_callback(Some("gw-123".to_string())),
            (false, Some("gw-123".to_string()))
        );
        assert_eq!(split_manual_callback(None), (false, None));

        // `validate_record_type`: only 'd' / 'm' exist upstream.
        assert_eq!(
            validate_record_type("统计", 1, &Some("d".to_string())).unwrap(),
            "d"
        );
        assert_eq!(validate_record_type("统计", 1, &None).unwrap(), "d");
        assert!(validate_record_type("统计", 1, &Some("x".to_string())).is_err());
    }

    #[test]
    fn legacy_step3_boolish_fields_accept_ints() {
        // The original stores several boolean-ish columns as tinyint, so
        // the transformer may emit 0/1 where the bundle schema says bool.
        let inv: LegacyInviteCodeRecord = serde_json::from_value(json!({
            "id": 6, "user_id": 50, "code": "INV-1", "status": 1, "pv": 3
        }))
        .expect("invite code with int status parses");
        assert!(inv.status);
        let inv: LegacyInviteCodeRecord = serde_json::from_value(json!({
            "id": 6, "user_id": 50, "code": "INV-1", "status": 0
        }))
        .expect("invite code with int status parses");
        assert!(!inv.status);
        let tpl: LegacyGiftCardTemplateRecord = serde_json::from_value(json!({
            "id": 1, "name": "T", "type": 1, "status": 0, "admin_id": 10
        }))
        .expect("gift template with int status parses");
        assert!(!tpl.status);
        let tpl: LegacyGiftCardTemplateRecord = serde_json::from_value(json!({
            "id": 1, "name": "T", "type": 1, "admin_id": 10
        }))
        .expect("gift template without status parses");
        assert!(tpl.status); // absent → enabled
    }

    #[test]
    fn legacy_sentinel_constants() {
        // MySQL AUTO_INCREMENT never emits 0 and PG sequences never return
        // it, so the sentinel id can never collide with a real plan.
        assert_eq!(ORPHAN_PLAN_SENTINEL_ID, 0);
        assert_eq!(ORPHAN_PLAN_SENTINEL_NAME, "已删除套餐");
    }

    #[test]
    fn legacy_bundle_step3_parses_full_records() {
        // Full synthetic bundle for every step-3 kind. A hidden plan
        // (show=false) must survive parsing untouched — hidden plans are
        // never deleted, only hidden.
        let bundle: LegacyMigrationBundle = serde_json::from_value(json!({
            "plans": [{ "id": 7, "group_id": 1, "transfer_enable": 100, "name": "Old",
                        "show": false, "sell": false, "renew": true }],
            "server_routes": [{ "id": 5, "remarks": "r", "match": [{ "k": "v" }],
                                "action": "proxy", "action_value": "node-9" }],
            "server_machines": [{ "id": 4, "name": "tokyo-1", "token": "tok",
                                  "is_active": true, "last_seen_at": 1700000000 }],
            "machine_load_history": [{ "id": 90, "machine_id": 4, "cpu": 45.0,
                                       "mem_total": 1000, "mem_used": 500,
                                       "recorded_at": 1700000000 }],
            "payments": [{ "id": 3, "uuid": "550e8400-e29b-41d4-a716-446655440000",
                           "payment": "Stripe", "name": "Stripe",
                           "config": { "currency": "CNY" },
                           "handling_fee_percent": 2.5, "enable": true }],
            "coupons": [{ "id": 8, "code": "SAVE10", "name": "save", "type": 2, "value": 10,
                          "limit_period": ["month_price", "yearly"],
                          "started_at": 1700000000, "ended_at": 1735689600 }],
            "invite_codes": [{ "id": 6, "user_id": 50, "code": "INV-1", "status": 1, "pv": 3 }],
            "orders": [
                { "id": 100, "user_id": 50, "plan_id": 999, "type": 1,
                  "period": "month_price", "trade_no": "T100",
                  "callback_no": "manual_operation", "total_amount": 990, "status": 3 },
                { "id": 101, "user_id": 50, "plan_id": 7, "type": 2,
                  "period": "monthly", "trade_no": "T101",
                  "callback_no": "gw-1", "total_amount": 990, "status": 0,
                  "payment_id": 3, "refund_amount": 100 }
            ],
            "commission_logs": [{ "id": 20, "invite_user_id": 10, "user_id": 50,
                                  "trade_no": "T100", "order_amount": 990, "get_amount": 99 }],
            "gift_card_templates": [{ "id": 1, "name": "T", "type": 1, "status": 1,
                                      "admin_id": 10, "rewards": { "balance": 100 } }],
            "gift_card_codes": [{ "id": 2, "template_id": 1, "code": "GC-1", "status": 0 }],
            "gift_card_usages": [{ "id": 3, "code_id": 2, "template_id": 1, "user_id": 50,
                                   "multiplier_applied": 1.5 }],
            "tickets": [{ "id": 30, "user_id": 50, "subject": "help", "level": 1,
                          "status": 0, "reply_status": 1, "last_reply_user_id": 10 }],
            "ticket_messages": [{ "id": 31, "user_id": 10, "ticket_id": 30, "message": "hi" }],
            "notices": [{ "id": 40, "title": "n", "content": "c", "show": true,
                          "tags": ["a", "b"] }],
            "knowledge": [{ "id": 41, "language": "zh-CN", "category": "faq",
                            "title": "t", "body": "b", "show": true }],
            "mail_templates": [{ "id": 42, "name": "verify", "subject": "s", "content": "c" }],
            "subscribe_templates": [{ "id": 43, "name": "clash", "content": "tpl" }],
            "mail_logs": [{ "id": 44, "email": "a@example.com", "subject": "s",
                            "template_name": "verify" }],
            "stats": [{ "id": 45, "record_at": 1700000000, "record_type": "d",
                        "order_count": 2, "transfer_used_total": "123456" }],
            "stat_users": [{ "id": 46, "user_id": 50, "server_rate": 1.5, "u": 1, "d": 2,
                             "record_type": "d", "record_at": 1700000000 }],
            "stat_servers": [{ "id": 47, "server_id": 9, "server_type": "vless",
                               "u": 3, "d": 4, "record_type": "d", "record_at": 1700000000 }],
            "traffic_reset_logs": [{ "id": 48, "user_id": 50, "reset_type": "monthly",
                                     "reset_time": 1700000000, "trigger_source": "cron" }],
            "admin_audit_logs": [{ "id": 49, "admin_id": 10, "action": "user.update",
                                   "method": "PUT", "uri": "/api/user/50",
                                   "request_data": { "banned": true },
                                   "created_at": 1700000000 }],
            "access_tokens": [{ "id": 50, "tokenable_id": 50, "name": "web",
                                "token": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                                "abilities": ["*"] }],
            "plugins": [{ "id": 1, "code": "foo" }, { "id": 2, "code": "bar" }]
        }))
        .expect("step-3 bundle parses");

        // Hidden plan preserved (never deleted, only hidden).
        assert!(!bundle.plans[0].show);
        assert!(!bundle.plans[0].sell);

        assert_eq!(bundle.server_routes[0].action, "proxy");
        assert_eq!(bundle.server_machines[0].token, "tok");
        // CPU percent 45.0 → 4500 bps (percent × 100).
        assert_eq!(
            percent_to_bps(bundle.machine_load_history[0].cpu.unwrap()),
            4500
        );
        // Handling fee 2.5% → 250 bps.
        assert_eq!(
            percent_to_bps(bundle.payments[0].handling_fee_percent.unwrap()),
            250
        );
        // Coupon limit_period legacy keys normalize; the period set itself
        // is a filter list, not money.
        assert_eq!(
            normalize_period_list(&bundle.coupons[0].limit_period),
            vec!["monthly".to_string(), "yearly".to_string()]
        );
        // Orphan order shape: plan 999 does not exist; the importer remaps
        // it to the sentinel (verified end-to-end in the PG test).
        assert_eq!(bundle.orders[0].plan_id, 999);
        assert_eq!(
            normalize_period(&bundle.orders[0].period).as_deref(),
            Some("monthly")
        );
        // Manual settlement marker + legacy refund_amount alias.
        assert!(is_manual_callback(
            bundle.orders[0].callback_no.as_deref().unwrap()
        ));
        assert_eq!(bundle.orders[1].surplus_credit, None);
        assert_eq!(bundle.orders[1].refund_amount, Some(100));
        // Gift multiplier 1.50 → 15000 bps; stat rate 1.5 → 15000 bps.
        assert_eq!(
            decimal_to_bps(bundle.gift_card_usages[0].multiplier_applied.unwrap()),
            15_000
        );
        assert_eq!(
            decimal_to_bps(bundle.stat_users[0].server_rate.unwrap()),
            15_000
        );
        // Stat transfer total is a string int upstream.
        assert_eq!(
            parse_transfer_used_total(&bundle.stats[0].transfer_used_total),
            (123_456, false)
        );
        // Ticket message author (user 10) is not the ticket owner (user 50)
        // → is_admin derives true at import (PG test asserts the column).
        assert_ne!(bundle.ticket_messages[0].user_id, bundle.tickets[0].user_id);
        // Plugin rows parse but are skipped entirely — count only.
        assert_eq!(bundle.plugins.len(), 2);
    }

    #[test]
    fn rate_bps_parser_is_exact_integer_math() {
        assert_eq!(parse_rate_to_bps("1"), 10_000);
        assert_eq!(parse_rate_to_bps("1.5"), 15_000);
        assert_eq!(parse_rate_to_bps("0.25"), 2_500);
        assert_eq!(parse_rate_to_bps("2.125"), 21_250);
        // D-L2 edges: .5, negative, garbage (not 1.0x), rounding.
        assert_eq!(parse_rate_to_bps(".5"), 5_000);
        assert_eq!(parse_rate_to_bps("-1.5"), -15_000);
        assert_eq!(parse_rate_to_bps("abc"), 0);
        assert_eq!(parse_rate_to_bps("1.23456"), 12_346);
        assert_eq!(parse_rate_to_bps(""), 10_000);
        assert_eq!(decimal_to_bps(f64::NAN), 0);
        assert_eq!(decimal_to_bps(f64::INFINITY), 0);
    }

    #[test]
    fn bundle_uniqueness_preflight_catches_duplicates() {
        let mut bundle = LegacyMigrationBundle::default();
        assert!(validate_bundle_uniqueness(&bundle).is_ok());
        let user: LegacyUserRecord = serde_json::from_value(serde_json::json!({
            "id": 1, "email": "a@example.com", "password": "hash"
        }))
        .expect("user record");
        let mut dup = user.clone();
        dup.id = Some(2);
        dup.email = "A@example.com".to_string();
        bundle.users = vec![user, dup];
        let err = validate_bundle_uniqueness(&bundle).unwrap_err();
        assert!(format!("{err}").contains("重复 email"), "{err}");
    }

    // --- WS2 step 2b: v2 chunked bundle reader tests ---------------------
    // Synthetic bundles only; no database, no network. Helpers build
    // exporter-shape manifests (with correct SHA-256 / counts / min-max ids)
    // so the tests exercise the reader exactly the way the real exporter
    // writes a bundle.

    fn v2_test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("xboard-v2b-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create v2 test bundle dir");
        dir
    }

    fn v2_test_user(id: i64, email: &str, plan_id: i64) -> Value {
        json!({
            "id": id, "invite_user_id": null, "parent_id": null,
            "telegram_id": null, "email": email,
            "password": "$2y$10$syntheticbcryptHashForTestOnly000000000000",
            "password_algo": null, "password_salt": null,
            "balance": 0, "discount": null, "commission_type": 0,
            "commission_rate": null, "commission_auto_check": true,
            "commission_balance": 0, "t": null, "u": 0, "d": 0,
            "transfer_enable": 107374182400_i64, "banned": false,
            "is_admin": false, "is_staff": false,
            "last_login_at": null, "last_login_ip": "1.2.3.4",
            "uuid": format!("550e8400-e29b-41d4-a716-44665544{id:04}"),
            "token": format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaa{id:04}"),
            "group_id": 1, "plan_id": plan_id,
            "speed_limit": null, "device_limit": null, "online_count": 0,
            "remind_expire": true, "remind_traffic": true,
            "expired_at": null, "next_reset_at": null, "last_reset_at": null,
            "reset_count": 0, "remarks": null,
            "created_at": 1700000000, "updated_at": 1700000000
        })
    }

    fn v2_test_order(id: i64, user_id: i64, plan_id: i64, trade_no: &str) -> Value {
        json!({
            "id": id, "invite_user_id": null, "user_id": user_id,
            "plan_id": plan_id, "coupon_id": null, "payment_id": null,
            "type": 1, "period": "monthly", "trade_no": trade_no,
            "callback_no": null, "total_amount": 1000,
            "handling_amount": 0, "discount_amount": 0, "surplus_amount": 0,
            "surplus_credit": 0, "balance_amount": 0,
            "surplus_order_ids": null, "status": 3, "commission_status": 0,
            "commission_balance": 0, "actual_commission_balance": null,
            "paid_at": 1700000100, "created_at": 1700000000,
            "updated_at": 1700000000
        })
    }

    /// Writes one chunk file and returns its manifest `files` entry
    /// (rows / SHA-256 / min-max id, computed the exporter's way).
    fn v2_write_chunk(dir: &Path, kind: &str, name: &str, lines: &[Value]) -> Value {
        let content: String = lines
            .iter()
            .map(|v| serde_json::to_string(v).expect("test record serializes") + "\n")
            .collect();
        fs::write(dir.join(name), &content).expect("write test chunk");
        let mut min_id: Option<i64> = None;
        let mut max_id: Option<i64> = None;
        for v in lines {
            if let Some(id) = v
                .get("id")
                .or_else(|| v.get("source_id"))
                .and_then(Value::as_i64)
            {
                min_id = Some(min_id.map_or(id, |m: i64| m.min(id)));
                max_id = Some(max_id.map_or(id, |m: i64| m.max(id)));
            }
        }
        json!({
            "kind": kind, "path": name, "rows": lines.len(),
            "sha256": sha256_hex(content.as_bytes()),
            "min_id": min_id, "max_id": max_id
        })
    }

    fn v2_bundle_json_counts(n_settings: usize, n_groups: usize, n_plans: usize) -> Value {
        let mut kinds = json!({});
        for (kind, n) in [
            ("settings", n_settings),
            ("server_groups", n_groups),
            ("plans", n_plans),
            ("servers", 0),
        ] {
            kinds[kind] = json!({
                "source": n, "exported": n, "quarantined": 0,
                "dropped_retention": 0, "dropped_other": 0,
                "malformed": 0, "resumed": 0,
                "file": "bundle.json", "rows_in_bundle_json": n
            });
        }
        kinds
    }

    /// The standard synthetic exporter-shape bundle: 3 users across 2
    /// chunks, 3 orders across 2 chunks (order 103 points at deleted plan
    /// 999), 2 quarantined rows. Returns the directory and the manifest
    /// JSON (so a test can tamper with the manifest before writing it).
    fn v2_standard_bundle(name: &str) -> (std::path::PathBuf, Value) {
        let dir = v2_test_dir(name);
        let bundle_json = json!({
            "settings": {"app_name": "TestPanel"},
            "server_groups": [{"id": 1, "name": "Default",
                "created_at": 1700000000, "updated_at": 1700000100}],
            "plans": [{"id": 7, "group_id": 1, "transfer_enable": 100,
                "name": "Pro", "month_price": 990,
                "created_at": 1700000000, "updated_at": 1700000200}],
            "servers": []
        });
        fs::write(
            dir.join("bundle.json"),
            serde_json::to_string_pretty(&bundle_json).unwrap(),
        )
        .unwrap();
        let f_users1 = v2_write_chunk(
            &dir,
            "users",
            "users.000001.jsonl",
            &[
                v2_test_user(50, "alice@example.com", 7),
                v2_test_user(51, "bob@example.com", 7),
            ],
        );
        let f_users2 = v2_write_chunk(
            &dir,
            "users",
            "users.000002.jsonl",
            &[v2_test_user(52, "carol@example.com", 7)],
        );
        let f_orders1 = v2_write_chunk(
            &dir,
            "orders",
            "orders.000001.jsonl",
            &[
                v2_test_order(101, 50, 7, "T101"),
                v2_test_order(102, 51, 7, "T102"),
            ],
        );
        let f_orders2 = v2_write_chunk(
            &dir,
            "orders",
            "orders.000002.jsonl",
            &[v2_test_order(103, 50, 999, "T103")],
        );
        let f_q = v2_write_chunk(
            &dir,
            "quarantine",
            "quarantine.000001.jsonl",
            &[
                json!({"kind": "users", "source_id": 77,
                    "reason": "duplicate_email",
                    "row": {"id": 77, "email": "alice@example.com"}}),
                json!({"kind": "orders", "source_id": 201,
                    "reason": "dangling_user_id",
                    "row": {"id": 201, "user_id": 9999}}),
            ],
        );
        let mut kinds = v2_bundle_json_counts(1, 1, 1);
        kinds["users"] = json!({
            "source": 3, "exported": 3, "quarantined": 1,
            "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
            "resumed": 0,
            "files": ["users.000001.jsonl", "users.000002.jsonl"],
            "min_id": 50, "max_id": 52
        });
        kinds["orders"] = json!({
            "source": 3, "exported": 3, "quarantined": 1,
            "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
            "resumed": 0,
            "files": ["orders.000001.jsonl", "orders.000002.jsonl"],
            "min_id": 101, "max_id": 103
        });
        kinds["tickets"] = json!({
            "source": 0, "exported": 0, "quarantined": 0,
            "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
            "resumed": 0, "files": [], "min_id": null, "max_id": null
        });
        // Round-25 D25-P1-1: the real exporter ALWAYS emits these two
        // drop-kind entries (source rows dropped, exported 0, no
        // files). The standard bundle carries them so every load test
        // runs against the true exporter shape.
        for (kind, source) in [("subscribe_logs", 5), ("subscribe_abuse", 2)] {
            kinds[kind] = json!({
                "source": source, "exported": 0, "quarantined": 0,
                "dropped_retention": 0, "dropped_other": source,
                "malformed": 0, "resumed": 0, "merged": 0,
                "files": [], "min_id": null, "max_id": null
            });
        }
        let manifest = json!({
            "bundle_format_version": 2,
            "tool": "export_mysql.py", "tool_version": "1.0.0",
            "exported_at": "2026-12-07T00:00:00+00:00",
            "source": {"dump_file": "panel-dump.sql", "dump_sha256": "0000000000000000000000000000000000000000000000000000000000000000",
                "dump_bytes": 1, "source_tz": "Asia/Shanghai"},
            "retention": {"mail_log_days": 0, "stat_days": 60,
                "audit_log_days": 90, "load_history_days": 0},
            // R-M10: the exact cutoff epochs the loader must surface on
            // the bundle (export-start-anchored, consumed verbatim by
            // the importer).
            "retention_cutoffs": {"stat_users": 1790000000,
                "stat_servers": 1790000000,
                "admin_audit_logs": 1785000000,
                "machine_load_history": 1797000000,
                "mail_logs": null},
            // R-M6: the manifest must hash bundle.json itself (it is not
            // listed in `files[]`); computed from the file just written.
            "bundle_json_sha256": sha256_hex(
                &fs::read(dir.join("bundle.json")).unwrap()),
            "kinds": kinds,
            "files": [f_users1, f_users2, f_orders1, f_orders2, f_q],
            "quarantine": {"count": 2, "files": ["quarantine.000001.jsonl"],
                "reasons": {"duplicate_email": 1, "dangling_user_id": 1}},
            "warnings": {}, "warning_examples": {}, "extra_counts": {},
            "rewrites": {"coupon_codes": [], "callback_nos": [],
                "trade_nos": [], "user_uuids": [], "user_tokens": []},
            "orphans": {"orders_missing_plan":
                [{"order_id": 103, "missing_plan_id": 999}],
                "orders_missing_user_quarantined": [201]},
            "dropped_tables": {}, "skipped_tables": {},
            "unmapped_tables": {}, "schema_notes": [],
            "resumed_from": null
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        (dir, manifest)
    }

    #[test]
    fn v2_bundle_dir_loads_chunked_and_reports_quarantine() {
        let (dir, _manifest) = v2_standard_bundle("chunked");
        let loaded = load_v2_bundle_dir(&dir).expect("standard bundle loads");
        assert_eq!(loaded.manifest.bundle_format_version, 2);
        // Users merged across 2 chunks, in file order.
        assert_eq!(loaded.bundle.users.len(), 3);
        assert_eq!(
            loaded.bundle.users.iter().map(|u| u.id).collect::<Vec<_>>(),
            vec![Some(50), Some(51), Some(52)]
        );
        assert_eq!(loaded.bundle.settings["app_name"], json!("TestPanel"));
        assert_eq!(loaded.bundle.plans.len(), 1);
        // Orders merged across 2 chunks; the orphan order keeps its
        // deleted plan id here — the sentinel remap is the importer's job
        // (PG test asserts it), the reader must not rewrite it.
        assert_eq!(loaded.bundle.orders.len(), 3);
        let orphan = loaded
            .bundle
            .orders
            .iter()
            .find(|o| o.id == 103)
            .expect("orphan order present");
        assert_eq!(orphan.plan_id, 999);
        assert_eq!(loaded.manifest_orphan_orders, 1);
        // Quarantine rows are reported, never merged into the bundle.
        assert_eq!(loaded.quarantine_rows.len(), 2);
        assert_eq!(loaded.quarantine_by_reason.get("duplicate_email"), Some(&1));
        assert_eq!(
            loaded.quarantine_by_reason.get("dangling_user_id"),
            Some(&1)
        );
        assert!(
            !loaded.bundle.users.iter().any(|u| u.id == Some(77)),
            "quarantined user must not be in the bundle"
        );
        assert!(
            !loaded.bundle.orders.iter().any(|o| o.id == 201),
            "quarantined order must not be in the bundle"
        );
        // Every listed file carried a SHA-256 and matched (5 files) plus
        // bundle.json itself (R-M6: `bundle_json_sha256`); 4 data chunks
        // were read (quarantine excluded).
        assert_eq!(loaded.files_verified, 6);
        assert_eq!(loaded.chunks_loaded, 4);
        // R-M10: the manifest's exact cutoff epochs and export time
        // ride on the bundle for the importer.
        assert_eq!(
            loaded.bundle.retention_cutoffs.get("stat_users"),
            Some(&Some(1_790_000_000))
        );
        assert_eq!(
            loaded.bundle.retention_cutoffs.get("machine_load_history"),
            Some(&Some(1_797_000_000))
        );
        // BJ-L1: an explicit manifest null survives loading as a
        // present keep-all entry, distinct from an absent kind.
        assert_eq!(
            loaded.bundle.retention_cutoffs.get("mail_logs"),
            Some(&None)
        );
        assert_eq!(loaded.bundle.retention_cutoffs.get("stats"), None);
        assert_eq!(
            loaded.bundle.exported_at_epoch,
            Some(
                DateTime::parse_from_rfc3339("2026-12-07T00:00:00+00:00")
                    .unwrap()
                    .timestamp()
            )
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_form_refuses_chunked_bundle() {
        // R-H3: pointing the v1 single-file form at a v2 bundle's
        // bundle.json must fail LOUDLY (it would otherwise import only
        // the small tables and silently drop every user/order).
        let (dir, _manifest) = v2_standard_bundle("v1-guard");
        let bundle_json = dir.join("bundle.json");
        let err = ensure_v1_input_is_not_chunked_bundle(&bundle_json)
            .expect_err("v1 form on a chunked bundle must fail");
        let msg = err.to_string();
        assert!(msg.contains("v2 chunked bundle"), "{msg}");
        assert!(msg.contains("users"), "{msg}");
        assert!(msg.contains(&format!("--input {}", dir.display())), "{msg}");
        // A directory is never a v1 input either.
        let err = ensure_v1_input_is_not_chunked_bundle(&dir)
            .expect_err("v1 form on a directory must fail");
        assert!(err.to_string().contains("目录"), "{}", err.to_string());
        let _ = fs::remove_dir_all(&dir);

        // A standalone v1 bundle.json (no manifest, no chunk files
        // beside it) passes the guard.
        let solo = v2_test_dir("v1-guard-solo");
        fs::write(
            solo.join("bundle.json"),
            r#"{"settings": {"app_name": "Solo"}}"#,
        )
        .unwrap();
        ensure_v1_input_is_not_chunked_bundle(&solo.join("bundle.json"))
            .expect("standalone v1 bundle passes the guard");
        let _ = fs::remove_dir_all(&solo);

        // A v2 bundle whose chunked kinds are all empty (small tables
        // only) also passes: the v1 form imports exactly what is there.
        let (dir, mut manifest) = v2_standard_bundle("v1-guard-empty");
        for kind in ["users", "orders", "tickets"] {
            manifest["kinds"][kind]["exported"] = json!(0);
            manifest["kinds"][kind]["files"] = json!([]);
        }
        manifest["files"] = json!([]);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        for name in [
            "users.000001.jsonl",
            "users.000002.jsonl",
            "orders.000001.jsonl",
            "orders.000002.jsonl",
            "quarantine.000001.jsonl",
        ] {
            let _ = fs::remove_file(dir.join(name));
        }
        ensure_v1_input_is_not_chunked_bundle(&dir.join("bundle.json"))
            .expect("empty chunked kinds pass the guard");
        let _ = fs::remove_dir_all(&dir);

        // A Step 4-shape manifest that NAMES a chunk file for a JSONL
        // kind but carries no count still refuses: the kind's data is
        // outside bundle.json, so the v1 form would drop it. The chunk
        // files are deleted too, so only the manifest declaration
        // remains to trip the guard (no sibling scan to lean on).
        let (dir, mut manifest) = v2_standard_bundle("v1-guard-nocount");
        manifest["kinds"]["users"] = json!({"file": "users.000001.jsonl"});
        manifest["kinds"]["orders"] = json!({"file": "orders.000001.jsonl"});
        manifest["kinds"]["tickets"] = json!({"file": "bundle.json"});
        manifest["files"] = json!([]);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        for name in [
            "users.000001.jsonl",
            "users.000002.jsonl",
            "orders.000001.jsonl",
            "orders.000002.jsonl",
            "quarantine.000001.jsonl",
        ] {
            let _ = fs::remove_file(dir.join(name));
        }
        let err = ensure_v1_input_is_not_chunked_bundle(&dir.join("bundle.json"))
            .expect_err("count-less chunk-file declaration must fail");
        assert!(err.to_string().contains("users"), "{}", err.to_string());
        let _ = fs::remove_dir_all(&dir);

        // A manifest that declares nothing chunked, but a stray chunk
        // file sits beside bundle.json, also refuses (fail closed).
        let solo = v2_test_dir("v1-guard-stray");
        fs::write(
            solo.join("bundle.json"),
            r#"{"settings": {"app_name": "Solo"}}"#,
        )
        .unwrap();
        fs::write(
            solo.join("manifest.json"),
            r#"{"bundle_format_version": 2, "kinds": {}, "files": []}"#,
        )
        .unwrap();
        fs::write(solo.join("users.000001.jsonl"), "{}\n").unwrap();
        let err = ensure_v1_input_is_not_chunked_bundle(&solo.join("bundle.json"))
            .expect_err("stray chunk file beside bundle.json must fail");
        assert!(
            err.to_string().contains("users.000001.jsonl"),
            "{}",
            err.to_string()
        );
        let _ = fs::remove_dir_all(&solo);
    }

    #[test]
    fn round28_manifest_subobjects_abort() {
        // D28-P2-6 (`round28_manifest_subobjects` +
        // `round28_quarantine_reconcile`): declared
        // sub-object garbage, orphan double spelling,
        // quarantine histogram and kinds min/max mismatch
        // abort in the importer like verify.py.
        for (name, patch) in [
            ("r28-warnings", json!({"warnings": {"a": "x"}})),
            ("r28-rewrites", json!({"rewrites": {"bogus": []}})),
            (
                "r28-retention-kind",
                json!({"retention_cutoffs": {"bogus": 1}}),
            ),
            (
                "r28-orphan-double",
                json!({
                    "orphan_plan_orders": [
                        {"order_id": 103, "old_plan_id": 999}
                    ]
                }),
            ),
            (
                "r28-quarantine-reasons",
                json!({
                    "quarantine": {
                        "count": 2,
                        "files": ["quarantine.000001.jsonl"],
                        "reasons": {"duplicate_email": 2}
                    }
                }),
            ),
        ] {
            let (dir, mut manifest) = v2_standard_bundle(name);
            for (k, v) in patch.as_object().unwrap() {
                manifest[k] = v.clone();
            }
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            let err = load_v2_bundle_dir(&dir).expect_err("round28 sub-object garbage must abort");
            assert!(!err.to_string().is_empty(), "{name}");
            let _ = fs::remove_dir_all(&dir);
        }
        // Kinds min/max declaration vs actual chunk rows.
        let (dir, mut manifest) = v2_standard_bundle("r28-kind-minmax");
        manifest["kinds"]["users"]["min_id"] = json!(999);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("kinds min_id mismatch must abort");
        assert!(err.to_string().contains("min_id"), "{err}");
        let _ = fs::remove_dir_all(&dir);
        // settings_meta unknown key / normalized collision.
        for (name, meta) in [
            (
                "r28-meta-unknown",
                json!({"app_name": {"group": "g", "bogus": 1}}),
            ),
            (
                "r28-meta-collision",
                json!({
                    "App_Name": {"group": "a"},
                    "app_name": {"group": "b"}
                }),
            ),
        ] {
            let (dir, mut manifest) = v2_standard_bundle(name);
            let bundle_path = dir.join("bundle.json");
            let mut bundle: Value =
                serde_json::from_slice(&fs::read(&bundle_path).unwrap()).unwrap();
            bundle["settings_meta"] = meta;
            let bundle_text = serde_json::to_string_pretty(&bundle).unwrap();
            fs::write(&bundle_path, &bundle_text).unwrap();
            manifest["bundle_json_sha256"] = json!(sha256_hex(bundle_text.as_bytes()));
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            let err = load_v2_bundle_dir(&dir).expect_err("settings_meta garbage must abort");
            assert!(err.to_string().contains("settings_meta"), "{err}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn round29_declaration_values_email_retention_anchor() {
        // D29-P2-5 declaration value layer (importer mirror).
        for (name, patch) in [
            (
                "r29-rewrites",
                json!({"rewrites": {"trade_nos": [
                    {"id": "x", "old": 1, "new": null}]}}),
            ),
            (
                "r29-warning-obj",
                json!({"warning_examples": {"a": [1, {"x": 1}]}}),
            ),
            (
                "r29-dropped-other",
                json!({"dropped_other_rows": {"users": [
                    {"id": {}, "reason": "r", "name": 3}]}}),
            ),
            (
                "r29-hidden",
                json!({"hidden_plans": [
                    {"id": 1, "name": 2, "reason": 3}]}),
            ),
            (
                "r29-retention-neg",
                json!({"retention": {"stat_users_days": -5}}),
            ),
            (
                "r29-retention-huge",
                json!({"retention": {"audit_log_months": 999999}}),
            ),
            (
                "r29-resumed",
                json!({"resumed_from": {"exported_at": {"x": 1}}}),
            ),
            ("r29-source-sha", json!({"source": {"dump_sha256": "zz"}})),
        ] {
            let (dir, mut manifest) = v2_standard_bundle(name);
            for (k, v) in patch.as_object().unwrap() {
                manifest[k] = v.clone();
            }
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            let err = load_v2_bundle_dir(&dir).expect_err("round29 declaration garbage must abort");
            assert!(!err.to_string().is_empty(), "{name}");
            let _ = fs::remove_dir_all(&dir);
        }
        // D29-P2-1 email domain both-reject + punycode ok.
        for email in [
            "a@m\u{fc}nchen.de",
            "a@%65xample.com",
            "a@ex_ample.com",
            "a@-example.com",
        ] {
            let bundle = LegacyMigrationBundle {
                users: vec![
                    serde_json::from_value(json!({
                        "id": 1, "email": email, "password": "hash"
                    }))
                    .expect("user record"),
                ],
                ..Default::default()
            };
            let err = validate_bundle_uniqueness(&bundle).unwrap_err();
            assert!(format!("{err}").contains("ASCII LDH"), "{err}");
        }
        let bundle = LegacyMigrationBundle {
            users: vec![
                serde_json::from_value(json!({
                    "id": 1, "email": "A@XN--MNCHEN-3YA.DE",
                    "password": "hash"
                }))
                .expect("user record"),
            ],
            ..Default::default()
        };
        assert!(validate_bundle_uniqueness(&bundle).is_ok());
        // D29-P2-4 retention anchor-missing rejects; explicit
        // keep-all null or exported_at anchor passes.
        let stat: LegacyStatUserRecord = serde_json::from_value(json!({
            "id": 1, "user_id": 1, "record_at": 1_700_000_000
        }))
        .expect("stat record");
        let mut bundle = LegacyMigrationBundle {
            stat_users: vec![stat],
            ..Default::default()
        };
        let err = validate_bundle_uniqueness(&bundle).unwrap_err();
        assert!(format!("{err}").contains("exported_at"), "{err}");
        bundle
            .retention_cutoffs
            .insert("stat_users".to_string(), None);
        assert!(validate_bundle_uniqueness(&bundle).is_ok());
        bundle.retention_cutoffs.clear();
        bundle.exported_at_epoch = Some(1_799_000_000);
        assert!(validate_bundle_uniqueness(&bundle).is_ok());
    }

    #[test]
    fn round30_tolerant_declaration_anchor() {
        // D30-P2-3/4 importer mirror: tolerant values and
        // declaration layer-2 abort like verify.
        for (name, patch) in [
            (
                "r30-cutoff-string",
                json!({"retention_cutoffs": {"stat_users": "1799000000"}}),
            ),
            (
                "r30-cutoff-bool",
                json!({"retention_cutoffs": {"stat_users": true}}),
            ),
            ("r30-exported-float", json!({"exported_at": 1799000000.5})),
            (
                "r30-rewrites-dual",
                json!({"rewrites": {"trade_nos": [
                    {"id": 1, "user_id": "x", "old": "a", "new": "b"}]}}),
            ),
            (
                "r30-override-idn",
                json!({"admin_override": {"new_email": "a@ex_ample.com"}}),
            ),
            (
                "r30-decl-nul",
                json!({"warning_examples": {"a": ["x\u{0}y"]}}),
            ),
        ] {
            let (dir, mut manifest) = v2_standard_bundle(name);
            for (k, v) in patch.as_object().unwrap() {
                manifest[k] = v.clone();
            }
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            assert!(load_v2_bundle_dir(&dir).is_err(), "{name} must abort");
            let _ = fs::remove_dir_all(&dir);
        }
        // Anchor beyond chrono representability rejects.
        let mut bundle = LegacyMigrationBundle {
            exported_at_epoch: Some(253_402_300_800),
            ..Default::default()
        };
        assert!(validate_bundle_uniqueness(&bundle).is_err());
        bundle.exported_at_epoch = Some(253_402_300_799);
        assert!(validate_bundle_uniqueness(&bundle).is_ok());
    }

    #[test]
    fn round25_subscribe_empty_declaration_loads_and_data_aborts() {
        // D25-P1-1: exporter-shape bundle (empty subscribe_logs /
        // subscribe_abuse drop declarations, already in the standard
        // bundle) loads end to end through the importer reader.
        let (dir, manifest) = v2_standard_bundle("subscribe-empty");
        assert_eq!(manifest["kinds"]["subscribe_logs"]["exported"], json!(0));
        assert_eq!(manifest["kinds"]["subscribe_abuse"]["files"], json!([]));
        let loaded = load_v2_bundle_dir(&dir).expect("exporter-shape bundle loads");
        assert_eq!(loaded.bundle.users.len(), 3);
        assert_eq!(loaded.bundle.orders.len(), 3);
        let _ = fs::remove_dir_all(&dir);

        // Any data declaration on a subscribe kind still aborts.
        for (name, patch) in [
            ("subscribe-exported", json!({"exported": 3})),
            ("subscribe-count", json!({"count": 1})),
            (
                "subscribe-files",
                json!({"files": ["subscribe_logs.000001.jsonl"]}),
            ),
            ("subscribe-file", json!({"file": "subscribe_abuse.jsonl"})),
        ] {
            let (dir, mut manifest) = v2_standard_bundle(name);
            let kind = if name == "subscribe-file" {
                "subscribe_abuse"
            } else {
                "subscribe_logs"
            };
            for (k, v) in patch.as_object().unwrap() {
                manifest["kinds"][kind][k] = v.clone();
            }
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            let err = load_v2_bundle_dir(&dir).expect_err("subscribe data must abort");
            assert!(err.to_string().contains(kind), "{}", err.to_string());
            let _ = fs::remove_dir_all(&dir);
        }

        // D25-P2-1 importer side: a per-kind file declaration that
        // disagrees with files[] aborts instead of being ignored,
        // and undeclared small-table rows abort.
        let (dir, mut manifest) = v2_standard_bundle("kind-files-disagree");
        manifest["kinds"]["users"]["files"] = json!([
            "users.000001.jsonl",
            "users.000002.jsonl",
            "users.000003.jsonl"
        ]);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("disagreeing kind files must abort");
        assert!(
            err.to_string().contains("users.000003.jsonl"),
            "{}",
            err.to_string()
        );
        let _ = fs::remove_dir_all(&dir);

        let (dir, mut manifest) = v2_standard_bundle("undeclared-small-rows");
        manifest["kinds"].as_object_mut().unwrap().remove("plans");
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("undeclared plans rows must abort");
        assert!(err.to_string().contains("plans"), "{}", err.to_string());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_rejects_missing_hash() {
        // R-M6: a manifest entry without a SHA-256 fails the gate — it
        // is never silently skipped.
        let (dir, mut manifest) = v2_standard_bundle("missing-hash");
        manifest["files"][0]
            .as_object_mut()
            .unwrap()
            .remove("sha256");
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("hash-less file entry must fail");
        assert!(err.to_string().contains("SHA-256"), "{}", err.to_string());
        let _ = fs::remove_dir_all(&dir);

        // Same for bundle.json itself: no `bundle_json_sha256` and no
        // per-kind claim means the gate fails.
        let (dir, mut manifest) = v2_standard_bundle("missing-bundle-hash");
        manifest
            .as_object_mut()
            .unwrap()
            .remove("bundle_json_sha256");
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("hash-less bundle.json must fail");
        let msg = err.to_string();
        assert!(msg.contains("bundle.json"), "{msg}");
        assert!(msg.contains("SHA-256"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn retention_cutoff_prefers_manifest_epochs() {
        // R-M10 precedence: manifest epoch > exported_at-derived >
        // import-time. Fixed timestamps keep the test independent of
        // the wall clock.
        let now = DateTime::parse_from_rfc3339("2026-12-07T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        // 1. Manifest epoch wins verbatim.
        let mut bundle = LegacyMigrationBundle::default();
        bundle
            .retention_cutoffs
            .insert("stat_users".to_string(), Some(1_790_000_000));
        assert_eq!(
            retention_cutoff(&bundle, "stat_users", 2, now)
                .unwrap()
                .timestamp(),
            1_790_000_000
        );
        // 2. No epoch, but exported_at: same 2-calendar-month rule
        // anchored at export time (2026-12-07 minus 2 months =
        // 2026-10-07).
        let bundle = LegacyMigrationBundle {
            exported_at_epoch: Some(now.timestamp()),
            ..Default::default()
        };
        assert_eq!(
            retention_cutoff(&bundle, "stat_users", 2, now)
                .unwrap()
                .timestamp(),
            DateTime::parse_from_rfc3339("2026-10-07T00:00:00+00:00")
                .unwrap()
                .timestamp()
        );
        // 3. Neither: import time (v1 path, old behaviour).
        let bundle = LegacyMigrationBundle::default();
        assert_eq!(
            retention_cutoff(&bundle, "stat_users", 2, now)
                .unwrap()
                .timestamp(),
            DateTime::parse_from_rfc3339("2026-10-07T00:00:00+00:00")
                .unwrap()
                .timestamp()
        );
        // Hours variant: manifest epoch wins; exported_at minus 24h.
        let mut bundle = LegacyMigrationBundle::default();
        bundle
            .retention_cutoffs
            .insert("machine_load_history".to_string(), Some(1_797_000_000));
        assert_eq!(
            retention_cutoff_hours(&bundle, "machine_load_history", 24, now)
                .unwrap()
                .timestamp(),
            1_797_000_000
        );
        let bundle = LegacyMigrationBundle {
            exported_at_epoch: Some(now.timestamp()),
            ..Default::default()
        };
        assert_eq!(
            retention_cutoff_hours(&bundle, "machine_load_history", 24, now)
                .unwrap()
                .timestamp(),
            now.timestamp() - 24 * 3600
        );
    }

    #[test]
    fn stat_retention_cutoffs_keep_server_history_beyond_user_window() {
        // Regression for the first production import: stat_users uses a
        // 7-day exporter window, while stat_servers keeps 2 months.
        // The importer must not apply the former cutoff to the latter.
        let now = DateTime::parse_from_rfc3339("2026-12-11T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let user_cutoff = now.timestamp() - 7 * 86_400;
        let server_cutoff = now.timestamp() - 61 * 86_400;
        let mut bundle = LegacyMigrationBundle::default();
        bundle
            .retention_cutoffs
            .insert("stat_users".to_string(), Some(user_cutoff));
        bundle
            .retention_cutoffs
            .insert("stat_servers".to_string(), Some(server_cutoff));

        let (resolved_user_cutoff, resolved_server_cutoff) = stat_retention_cutoffs(&bundle, now);
        let resolved_user_cutoff = resolved_user_cutoff.unwrap();
        let resolved_server_cutoff = resolved_server_cutoff.unwrap();
        assert_eq!(resolved_user_cutoff.timestamp(), user_cutoff);
        assert_eq!(resolved_server_cutoff.timestamp(), server_cutoff);

        // Rows spanning the full server window (including 30 and 60 days
        // ago) survive the server cutoff, while the 30-day-old user row
        // remains outside its separate 7-day window.
        for age_days in [0, 30, 60] {
            assert!(now.timestamp() - age_days * 86_400 >= resolved_server_cutoff.timestamp());
        }
        assert!(now.timestamp() - 30 * 86_400 < resolved_user_cutoff.timestamp());
    }

    #[test]
    fn explicit_null_retention_cutoffs_mean_keep_all() {
        // BJ-L1: the exporter writes keep-all kinds as explicit null
        // (`--*-days 0`); the importer must honour that instead of
        // deriving the canonical cutoff and skipping exported history.
        // An absent key keeps the exported_at/import-time fallback.
        let now = DateTime::parse_from_rfc3339("2026-12-07T00:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        let mut bundle = LegacyMigrationBundle {
            exported_at_epoch: Some(now.timestamp()),
            ..Default::default()
        };
        for kind in [
            "stat_users",
            "stat_servers",
            "admin_audit_logs",
            "machine_load_history",
        ] {
            bundle.retention_cutoffs.insert(kind.to_string(), None);
        }
        // Every cutoff consumer resolves keep-all, even with an
        // exported_at anchor that would otherwise derive a cutoff.
        let (user_cutoff, server_cutoff) = stat_retention_cutoffs(&bundle, now);
        assert_eq!(user_cutoff, None);
        assert_eq!(server_cutoff, None);
        assert_eq!(retention_cutoff(&bundle, "admin_audit_logs", 3, now), None);
        assert_eq!(
            retention_cutoff_hours(&bundle, "machine_load_history", 24, now),
            None
        );
        // Absent key (old manifest): fallback unchanged.
        assert!(retention_cutoff(&bundle, "stats", 2, now).is_some());
        // Explicit numeric epoch next to a null is unchanged.
        bundle
            .retention_cutoffs
            .insert("stat_users".to_string(), Some(1_790_000_000));
        assert_eq!(
            retention_cutoff(&bundle, "stat_users", 2, now)
                .unwrap()
                .timestamp(),
            1_790_000_000
        );
        assert_eq!(
            retention_cutoff(&bundle, "stat_servers", 2, now),
            None,
            "neighbouring keep-all kind stays keep-all"
        );
    }

    #[test]
    fn sub_calendar_months_uses_shanghai_wall_clock() {
        // Month math is done on the Asia/Shanghai wall clock, not UTC:
        // Shanghai 2026-03-31 02:00 (= UTC 2026-03-30 18:00) minus 1
        // month is Shanghai 2026-02-28 02:00 (= UTC 2026-02-27 18:00).
        // The old UTC-basis code gave 2026-02-28 18:00 UTC (= Shanghai
        // 2026-03-01 02:00) — one day off.
        let dt = DateTime::parse_from_rfc3339("2026-03-30T18:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            sub_calendar_months(dt, 1).timestamp(),
            DateTime::parse_from_rfc3339("2026-02-27T18:00:00+00:00")
                .unwrap()
                .timestamp()
        );
        // Leap year: Shanghai 2024-03-31 02:00 - 1 month = 2024-02-29.
        let dt = DateTime::parse_from_rfc3339("2024-03-30T18:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            sub_calendar_months(dt, 1).timestamp(),
            DateTime::parse_from_rfc3339("2024-02-28T18:00:00+00:00")
                .unwrap()
                .timestamp()
        );
        // Midday is unchanged by the basis (UTC and Shanghai share the
        // day then): Shanghai 2026-03-31 12:00 - 1 month = 2026-02-28.
        let dt = DateTime::parse_from_rfc3339("2026-03-31T04:00:00+00:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            sub_calendar_months(dt, 1).timestamp(),
            DateTime::parse_from_rfc3339("2026-02-28T04:00:00+00:00")
                .unwrap()
                .timestamp()
        );
        // The retention_cutoff fallback path (manifest without explicit
        // cutoffs) uses the same rule: exported at Shanghai 2026-03-31
        // 02:00, stat rule is 2 months, so the cutoff is Shanghai
        // 2026-01-31 02:00 (= UTC 2026-01-30 18:00).
        let bundle = LegacyMigrationBundle {
            exported_at_epoch: Some(
                DateTime::parse_from_rfc3339("2026-03-30T18:00:00+00:00")
                    .unwrap()
                    .timestamp(),
            ),
            ..Default::default()
        };
        assert_eq!(
            retention_cutoff(&bundle, "stat_users", 2, dt)
                .unwrap()
                .timestamp(),
            DateTime::parse_from_rfc3339("2026-01-30T18:00:00+00:00")
                .unwrap()
                .timestamp()
        );
    }

    #[test]
    fn v2_bundle_dir_hash_mismatch_aborts_loudly() {
        let (dir, _manifest) = v2_standard_bundle("hash-mismatch");
        // Tamper with one chunk byte after export (a still-valid JSON
        // value, so parsing succeeds and the manifest hash must catch it).
        let chunk = dir.join("users.000002.jsonl");
        let content = fs::read_to_string(&chunk).unwrap();
        let tampered = content.replace("carol@example.com", "carol@example.org");
        assert_ne!(content, tampered, "tamper must change the file");
        fs::write(&chunk, tampered).unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("tampered chunk must fail");
        let msg = err.to_string();
        assert!(msg.contains("users.000002.jsonl"), "{msg}");
        assert!(msg.contains("SHA-256"), "{msg}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_count_mismatch_aborts_loudly() {
        let (dir, mut manifest) = v2_standard_bundle("count-mismatch");
        manifest["files"][0]["rows"] = json!(99);
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("wrong row count must fail");
        assert!(
            err.to_string().contains("users.000001.jsonl"),
            "{}",
            err.to_string()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_unlisted_chunk_aborts_loudly() {
        let (dir, _manifest) = v2_standard_bundle("stray-chunk");
        // An extra chunk file the manifest never lists could hide rows.
        fs::write(
            dir.join("tickets.000001.jsonl"),
            "{\"id\": 1, \"user_id\": 50, \"subject\": \"stray\", \"created_at\": 1700000000}\n",
        )
        .unwrap();
        let err = load_v2_bundle_dir(&dir).expect_err("stray chunk must fail");
        assert!(
            err.to_string().contains("tickets.000001.jsonl"),
            "{}",
            err.to_string()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_load_is_deterministic() {
        // Loading the same directory twice yields the identical merged
        // bundle: re-import convergence at the reader level (the importer
        // then converges via bundle-authoritative upserts — PG test).
        let (dir, _manifest) = v2_standard_bundle("deterministic");
        let first = load_v2_bundle_dir(&dir).expect("first load");
        let second = load_v2_bundle_dir(&dir).expect("second load");
        assert_eq!(
            serde_json::to_value(&first.bundle).unwrap(),
            serde_json::to_value(&second.bundle).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&first.quarantine_rows).unwrap(),
            serde_json::to_value(&second.quarantine_rows).unwrap()
        );
        assert_eq!(first.files_verified, second.files_verified);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_resumed_manifest_loads_old_and_new_chunks() {
        // Resumed exporter manifest: old chunk files carried over, new
        // chunk appended, cumulative `exported`, `latest_run` for the new
        // run only. The reader reads old + new in order and checks the
        // cumulative totals.
        let dir = v2_test_dir("resumed");
        let bundle_json = json!({
            "settings": {"app_name": "TestPanel"},
            "server_groups": [{"id": 1, "name": "Default",
                "created_at": 1700000000, "updated_at": 1700000100}],
            "plans": [{"id": 7, "group_id": 1, "transfer_enable": 100,
                "name": "Pro", "month_price": 990,
                "created_at": 1700000000, "updated_at": 1700000200}],
            "servers": []
        });
        let bundle_bytes = serde_json::to_string_pretty(&bundle_json).unwrap();
        fs::write(dir.join("bundle.json"), &bundle_bytes).unwrap();
        // R-M6: the manifest must hash bundle.json itself (it is not
        // listed in `files[]`); a manifest without the hash fails the
        // gate, so the resumed fixture carries it like the real
        // exporter does.
        let bundle_sha = sha256_hex(bundle_bytes.as_bytes());
        let f_old = v2_write_chunk(
            &dir,
            "users",
            "users.000001.jsonl",
            &[
                v2_test_user(50, "alice@example.com", 7),
                v2_test_user(51, "bob@example.com", 7),
            ],
        );
        let f_new = v2_write_chunk(
            &dir,
            "users",
            "users.000002.jsonl",
            &[v2_test_user(52, "carol@example.com", 7)],
        );
        let mut kinds = v2_bundle_json_counts(1, 1, 1);
        kinds["users"] = json!({
            // Round-28: exporter latest_run source counts
            // resumed rows too (3 = 1 exported + 2 resumed).
            "source": 3, "exported": 3, "quarantined": 0,
            "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
            "resumed": 2,
            "latest_run": {"source": 3, "exported": 1, "quarantined": 0,
                "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
                "resumed": 2},
            "files": ["users.000001.jsonl", "users.000002.jsonl"],
            "min_id": 50, "max_id": 52
        });
        kinds["orders"] = json!({
            "source": 0, "exported": 0, "quarantined": 0,
            "dropped_retention": 0, "dropped_other": 0, "malformed": 0,
            "resumed": 0, "files": [], "min_id": null, "max_id": null
        });
        let manifest = json!({
            "bundle_format_version": 2,
            "tool": "export_mysql.py", "tool_version": "1.0.0",
            "exported_at": "2026-12-07T00:00:00+00:00",
            "bundle_json_sha256": bundle_sha,
            "kinds": kinds,
            "files": [f_old, f_new],
            "quarantine": {"count": 0, "files": [], "reasons": {}},
            "orphans": {"orders_missing_plan": [],
                "orders_missing_user_quarantined": []},
            "resumed_from": {"exported_at": "2026-12-06T00:00:00+00:00",
                "previous_kinds": {}}
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let loaded = load_v2_bundle_dir(&dir).expect("resumed bundle loads");
        assert_eq!(loaded.bundle.users.len(), 3);
        assert_eq!(
            loaded.bundle.users.iter().map(|u| u.id).collect::<Vec<_>>(),
            vec![Some(50), Some(51), Some(52)]
        );
        assert!(loaded.manifest.resumed_from.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_schema_shape_manifest_loads() {
        // Step 4 schema shape (`manifest.schema.json`): per-kind single
        // `file` + `count` + file `sha256`, `quarantine.{file,count,sha256}`,
        // `orphan_plan_orders`. The reader must accept it even though the
        // real exporter writes the other shape.
        let dir = v2_test_dir("schema-shape");
        let bundle_json = json!({
            "settings": {"app_name": "TestPanel"},
            "server_groups": [{"id": 1, "name": "Default",
                "created_at": 1700000000, "updated_at": 1700000100}],
            "plans": [{"id": 7, "group_id": 1, "transfer_enable": 100,
                "name": "Pro", "month_price": 990,
                "created_at": 1700000000, "updated_at": 1700000200}],
            "servers": []
        });
        let bundle_bytes = serde_json::to_string_pretty(&bundle_json).unwrap();
        fs::write(dir.join("bundle.json"), &bundle_bytes).unwrap();
        let bundle_sha = sha256_hex(bundle_bytes.as_bytes());
        let users_content = [
            v2_test_user(50, "alice@example.com", 7),
            v2_test_user(51, "bob@example.com", 7),
        ]
        .iter()
        .map(|v| serde_json::to_string(v).unwrap() + "\n")
        .collect::<String>();
        fs::write(dir.join("users.jsonl"), &users_content).unwrap();
        let orders_content = [
            v2_test_order(101, 50, 7, "T101"),
            v2_test_order(103, 50, 999, "T103"),
        ]
        .iter()
        .map(|v| serde_json::to_string(v).unwrap() + "\n")
        .collect::<String>();
        fs::write(dir.join("orders.jsonl"), &orders_content).unwrap();
        let q_content = "{\"kind\": \"users\", \"source_id\": 77, \
            \"reason\": \"duplicate_email\", \
            \"row\": {\"id\": 77, \"email\": \"alice@example.com\"}}\n";
        fs::write(dir.join("quarantine.000001.jsonl"), q_content).unwrap();
        let manifest = json!({
            "bundle_format_version": 2,
            "exported_at": 1799000000,
            "source_db": "xboard (synthetic)",
            "exporter": "test (schema shape)",
            "panel_tz": "Asia/Shanghai",
            "kinds": {
                "settings": {"file": "bundle.json", "count": 1,
                    "sha256": bundle_sha, "min_id": null, "max_id": null},
                "server_groups": {"file": "bundle.json", "count": 1,
                    "sha256": bundle_sha, "min_id": 1, "max_id": 1},
                "plans": {"file": "bundle.json", "count": 1,
                    "sha256": bundle_sha, "min_id": 7, "max_id": 7},
                "servers": {"file": "bundle.json", "count": 0,
                    "sha256": bundle_sha, "min_id": null, "max_id": null},
                "users": {"file": "users.jsonl", "count": 2,
                    "sha256": sha256_hex(users_content.as_bytes()),
                    "min_id": 50, "max_id": 51},
                "orders": {"file": "orders.jsonl", "count": 2,
                    "sha256": sha256_hex(orders_content.as_bytes()),
                    "min_id": 101, "max_id": 103}
            },
            "sentinel_plan": {"id": 0, "name": "已删除套餐"},
            "orphan_plan_orders": [{"order_id": 103, "old_plan_id": 999}],
            "hidden_plans": [],
            "dropped": [],
            "retention": {},
            "quarantine": {"file": "quarantine.000001.jsonl", "count": 1,
                "sha256": sha256_hex(q_content.as_bytes())}
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let loaded = load_v2_bundle_dir(&dir).expect("schema-shape bundle loads");
        assert_eq!(loaded.bundle.users.len(), 2);
        assert_eq!(loaded.bundle.orders.len(), 2);
        assert_eq!(loaded.bundle.orders[1].plan_id, 999);
        assert_eq!(loaded.quarantine_rows.len(), 1);
        assert_eq!(loaded.manifest_orphan_orders, 1);
        // bundle.json (1) + users/orders/quarantine files (3).
        assert_eq!(loaded.files_verified, 4);
        assert_eq!(loaded.chunks_loaded, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v2_bundle_dir_loads_step4_fixture() {
        // The Step 4 synthetic fixture (`tools/migrate/fixtures/good/`,
        // schema-shape manifest, un-suffixed `.jsonl` names) must load
        // through the same reader the cutover will use.
        let dir = Path::new("../../tools/migrate/fixtures/good");
        assert!(
            dir.is_dir(),
            "step 4 fixture missing at {} (run from crates/core)",
            dir.display()
        );
        let loaded = load_v2_bundle_dir(dir).expect("step 4 fixture loads");
        assert_eq!(loaded.bundle.settings.len(), 4);
        assert_eq!(loaded.bundle.plans.len(), 3);
        assert_eq!(loaded.bundle.servers.len(), 2);
        assert_eq!(loaded.bundle.users.len(), 3);
        assert_eq!(loaded.bundle.orders.len(), 4);
        assert_eq!(loaded.bundle.stat_users.len(), 2);
        assert_eq!(loaded.manifest_orphan_orders, 1);
        assert_eq!(loaded.quarantine_rows.len(), 0);
        assert_eq!(loaded.chunks_loaded, 3);
        assert_eq!(loaded.files_verified, 4);
    }

    #[test]
    #[ignore]
    fn v2_bundle_dir_loads_real_exporter_output() {
        // End-to-end with the real Step 2 exporter: run
        // `tools/migrate/export_mysql.py` on the synthetic fixtures
        // (v1 kinds + orders) with `--chunk-rows 2`, then load the result
        // with the reader. Ignored by default (spawns python3 + writes to
        // a temp dir); run with `-- --ignored` for the exporter↔reader
        // agreement check.
        let repo = Path::new("../../");
        let script = repo.join("tools/migrate/export_mysql.py");
        assert!(
            script.is_file(),
            "exporter script missing at {}",
            script.display()
        );
        let dir = v2_test_dir("real-exporter");
        let mut sql = String::new();
        for name in ["v1_kinds.sql", "orders.sql"] {
            let fixture = repo.join("tools/migrate/tests/fixtures").join(name);
            sql.push_str(&fs::read_to_string(&fixture).expect("read fixture"));
            sql.push('\n');
        }
        let dump = dir.join("dump.sql");
        fs::write(&dump, sql).unwrap();
        let out = dir.join("bundle");
        let status = std::process::Command::new("python3")
            .arg(&script)
            .arg("--dump")
            .arg(&dump)
            .arg("--out")
            .arg(&out)
            .arg("--chunk-rows")
            .arg("2")
            .arg("--stat-days")
            .arg("0")
            .arg("--audit-log-days")
            .arg("0")
            .arg("--mail-log-days")
            .arg("0")
            .arg("--load-history-days")
            .arg("0")
            .arg("--no-archive")
            .status()
            .expect("run export_mysql.py");
        assert!(status.success(), "exporter failed");
        // Round-25 D25-P1-1: the real manifest always carries the two
        // empty subscribe drop declarations; pin that shape here so
        // the exporter/reader agreement cannot drift unnoticed again.
        let manifest: Value =
            serde_json::from_slice(&fs::read(out.join("manifest.json")).unwrap()).unwrap();
        for kind in ["subscribe_logs", "subscribe_abuse"] {
            assert_eq!(manifest["kinds"][kind]["exported"], json!(0), "{kind}");
            assert_eq!(manifest["kinds"][kind]["files"], json!([]), "{kind}");
        }
        let loaded = load_v2_bundle_dir(&out).expect("reader loads real exporter output");
        assert!(
            !loaded.bundle.users.is_empty(),
            "exporter produced no users"
        );
        assert!(
            !loaded.bundle.orders.is_empty(),
            "exporter produced no orders"
        );
        assert!(loaded.files_verified > 0);
        // --chunk-rows 2 forces multi-chunk output for the larger kinds.
        assert!(loaded.chunks_loaded >= 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migration_files_and_compose_enforce_security_and_length_invariants() {
        let m2 = include_str!("../../../migrations/20261201000002_security_and_constraints.sql");
        assert!(
            m2.contains("LEFT(rec.code, GREATEST(0, 64 - LENGTH(suffix))) || suffix")
                && m2.contains("SELECT 1 FROM v2_coupon WHERE code = candidate AND id <> rec.id"),
            "coupon deduplication migration must probe collision-free codes within VARCHAR(64)"
        );
        assert!(
            m2.contains("LEFT(rec.callback_no, GREATEST(0, 255 - LENGTH(suffix))) || suffix")
                && m2.contains("callback_no = candidate"),
            "callback_no deduplication migration must probe collision-free values within VARCHAR(255)"
        );

        let m8 = include_str!("../../../migrations/20261201000008_manual_paid_flag.sql");
        assert!(m8.contains("ADD COLUMN IF NOT EXISTS manual_paid BOOLEAN NOT NULL DEFAULT FALSE"));

        let m4 = include_str!("../../../migrations/20261201000004_hardening_and_indexes.sql");
        assert!(m4.contains("fk_v2_order_user_id_restrict"));
        assert!(m4.contains("fk_v2_commission_log_user_id_restrict"));
        assert!(m4.contains("fk_v2_commission_log_invite_user_id_restrict"));
        assert!(m4.contains("uq_v2_user_telegram_id"));
        assert!(m4.contains("idx_v2_user_plan_expired"));
        assert!(m4.contains("idx_v2_order_plan_pending_user"));
        assert!(m4.contains("idx_v2_order_paid_effective_at"));
        assert!(m4.contains("v2_traffic_report_dedup"));
        assert!(m4.contains("lease_token"));
    }

    #[test]
    fn round6_sanitize_multiplex_five_forms() {
        // Brutal stripped, mux kept.
        let mut s = json!({"multiplex": {"enabled": true, "protocol": "YAMUX",
            "brutal": {"enabled": true, "up_mbps": 100}}});
        assert!(sanitize_imported_multiplex("vless", &mut s));
        assert_eq!(s["multiplex"]["protocol"], "yamux");
        assert!(s["multiplex"].get("brutal").is_none());
        // Vision disables mux.
        let mut s = json!({"flow": "xtls-rprx-vision",
            "multiplex": {"enabled": true, "padding": true}});
        assert!(sanitize_imported_multiplex("vless", &mut s));
        assert_eq!(s["multiplex"]["enabled"], false);
        assert_eq!(s["multiplex"]["padding"], false);
        // AnyTLS extras removed, max_streams clamped to 1024.
        let mut s = json!({"multiplex": {"enabled": true, "protocol": "yamux",
            "max_connections": 4, "max_streams": 99999, "padding": true}});
        assert!(sanitize_imported_multiplex("anytls", &mut s));
        assert_eq!(s["multiplex"]["max_streams"], 1024);
        assert!(s["multiplex"].get("protocol").is_none());
        // Counts clamped; max_connections XOR streams.
        let mut s = json!({"multiplex": {"enabled": true,
            "max_connections": 99999, "min_streams": 8, "max_streams": 4}});
        assert!(sanitize_imported_multiplex("trojan", &mut s));
        assert_eq!(s["multiplex"]["max_connections"], 1024);
        assert!(s["multiplex"].get("min_streams").is_none());
        // Non-mux failure does not touch healthy mux; shape strip separate.
        let mut s = json!({"listen_ip": "not-an-ip",
            "multiplex": {"enabled": true, "protocol": "yamux", "max_streams": 16}});
        assert!(!sanitize_imported_multiplex("vless", &mut s));
        let mut co = json!({"not": "array"});
        let mut cr = json!([]);
        assert_eq!(
            sanitize_imported_server_shapes("vless", &mut s, &mut co, &mut cr),
            2
        );
        assert!(s.get("listen_ip").is_none());
        assert_eq!(s["multiplex"]["max_streams"], 16);
        assert!(co.is_null());
    }

    #[test]
    fn round11_tls_object_import_by_server_type() {
        // D11-P1-1: hy2/tuic/anytls keep the tls object (known
        // fields cleaned), numeric protocols strip it, object
        // protocols strip the numeric form.
        for ty in ["hysteria", "hysteria2", " Hysteria2 ", "tuic", "anytls"] {
            let mut s = json!({"tls": {"server_name": " sni.example.com ",
                "allow_insecure": "true", "alpn": "h3, h2",
                "ech": {"enabled": 1, "config": "c"}, "custom": 1}});
            let mut co = json!(null);
            let mut cr = json!(null);
            sanitize_imported_server_shapes(ty, &mut s, &mut co, &mut cr);
            assert_eq!(s["tls"]["server_name"], "sni.example.com", "{ty}");
            assert_eq!(s["tls"]["allow_insecure"], true, "{ty}");
            assert_eq!(s["tls"]["alpn"], json!(["h3", "h2"]), "{ty}");
            assert_eq!(s["tls"]["ech"]["enabled"], true, "{ty}");
            assert_eq!(s["tls"]["custom"], 1, "{ty}");
            let mut s2 = json!({"tls": 1});
            sanitize_imported_server_shapes(ty, &mut s2, &mut co, &mut cr);
            assert!(s2.get("tls").is_none(), "{ty} numeric stripped");
        }
        let mut s = json!({"tls": {"server_name": "x"}});
        let mut co = json!(null);
        let mut cr = json!(null);
        assert_eq!(
            sanitize_imported_server_shapes("vless", &mut s, &mut co, &mut cr),
            1
        );
        assert!(s.get("tls").is_none());
        // Dirty known fields stripped, object kept.
        let mut s = json!({"tls": {"server_name": 42, "allow_insecure": "yes",
            "alpn": [1, "h3"], "ech": "nope"}});
        sanitize_imported_server_shapes("hysteria", &mut s, &mut co, &mut cr);
        assert!(s["tls"].get("server_name").is_none());
        assert!(s["tls"].get("allow_insecure").is_none());
        assert_eq!(s["tls"]["alpn"], json!(["h3"]));
        assert!(s["tls"].get("ech").is_none());
    }
}
