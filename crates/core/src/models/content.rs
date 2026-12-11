use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;

/// Key-value dynamic setting row mapped to `v2_settings`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SettingRow {
    pub id: i64,
    pub group: Option<String>,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub setting_type: Option<String>,
    pub name: String,
    pub value: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Announcement entity mapped to `v2_notice`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Notice {
    pub id: i64,
    pub sort: Option<i32>,
    pub title: String,
    pub content: String,
    pub show: bool,
    pub img_url: Option<String>,
    pub tags: Json<Vec<String>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Knowledge base article mapped to `v2_knowledge`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Knowledge {
    pub id: i64,
    pub language: String,
    pub category: String,
    pub title: String,
    pub body: String,
    pub sort: Option<i32>,
    pub show: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Support ticket mapped to `v2_ticket`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Ticket {
    pub id: i64,
    pub user_id: i64,
    pub subject: String,
    pub level: i16,
    pub status: i16,
    pub reply_status: i16,
    pub last_reply_user_id: Option<i64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Support ticket message mapped to `v2_ticket_message`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct TicketMessage {
    pub id: i64,
    pub user_id: i64,
    pub ticket_id: i64,
    pub message: String,
    /// Relative `/uploads/ticket/...` URLs attached to this message
    /// (JSONB array; empty when the message has no images).
    pub images: sqlx::types::Json<Vec<String>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Customizable email template mapped to `v2_mail_templates`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MailTemplate {
    pub id: i64,
    pub name: String,
    pub subject: String,
    pub content: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Email delivery log mapped to `v2_mail_log`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MailLog {
    pub id: i64,
    pub email: String,
    pub subject: String,
    pub template_name: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Client subscription rule template mapped to `v2_subscribe_templates`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SubscribeTemplate {
    pub id: i64,
    pub name: String,
    pub content: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Built-in plugin/driver configuration row mapped to `v2_plugins`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Plugin {
    pub id: i64,
    pub name: String,
    pub code: String,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub plugin_type: String,
    pub version: String,
    /// Manifest description (WS4 Phase 0 migration); `None` for rows
    /// created before the migration ran.
    pub description: Option<String>,
    /// Manifest author (WS4 Phase 0 migration).
    pub author: Option<String>,
    pub is_enabled: bool,
    /// Core builtins can never be deleted (original `Plugin::PROTECTED_PLUGINS`).
    pub is_protected: bool,
    /// Plugin origin: `'builtin'` for compile-time plugins (Phase 0).
    /// A future dynamic loader would use a different value.
    pub source: String,
    pub config: Option<Json<serde_json::Value>>,
    pub installed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Admin operation audit record mapped to `v2_admin_audit_log`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AdminAuditLog {
    pub id: i64,
    pub admin_id: i64,
    pub action: String,
    pub method: String,
    pub uri: String,
    pub request_data: Option<Json<serde_json::Value>>,
    pub ip: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Daily/monthly operational summary mapped to `v2_stat`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Stat {
    pub id: i64,
    pub record_at: DateTime<Utc>,
    pub record_type: String,
    pub order_count: i32,
    pub order_total: i64,
    pub commission_count: i32,
    pub commission_total: i64,
    pub paid_count: i32,
    pub paid_total: i64,
    pub register_count: i32,
    pub invite_count: i32,
    pub transfer_used_total: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Daily/monthly per-user traffic stat mapped to `v2_stat_user`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StatUser {
    pub id: i64,
    pub user_id: i64,
    pub server_rate_bps: i64,
    pub u: i64,
    pub d: i64,
    pub record_type: String,
    pub record_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Daily/monthly per-node traffic stat mapped to `v2_stat_server`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct StatServer {
    pub id: i64,
    pub server_id: i64,
    pub server_type: String,
    pub u: i64,
    pub d: i64,
    pub record_type: String,
    pub record_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// User quota reset history mapped to `v2_traffic_reset_logs`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct TrafficResetLog {
    pub id: i64,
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
    pub metadata: Option<Json<serde_json::Value>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Managed machine load history mapped to `v2_server_machine_load_history`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ServerMachineLoadHistory {
    pub id: i64,
    pub machine_id: i64,
    pub cpu_bps: i32,
    pub mem_total: i64,
    pub mem_used: i64,
    pub disk_total: i64,
    pub disk_used: i64,
    pub net_in_speed: Option<i64>,
    pub net_out_speed: Option<i64>,
    pub recorded_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}
