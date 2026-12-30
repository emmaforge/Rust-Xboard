use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;
use uuid::Uuid;

/// Core user entity mapped to `v2_user`.
/// Monetary values (`balance`, `commission_balance`) are in `i64` cents (分).
/// Traffic values (`u`, `d`, `transfer_enable`) are in `i64` bytes (字节).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct User {
    pub id: i64,
    pub invite_user_id: Option<i64>,
    pub parent_id: Option<i64>,
    pub telegram_id: Option<i64>,
    pub email: String,
    #[serde(skip_serializing)]
    pub password: String,
    #[serde(skip_serializing)]
    pub password_algo: Option<String>,
    #[serde(skip_serializing)]
    pub password_salt: Option<String>,
    pub balance: i64,
    pub discount: Option<i32>,
    pub commission_type: i16,
    pub commission_rate: Option<i32>,
    pub commission_auto_check: bool,
    pub commission_balance: i64,
    #[sqlx(default)]
    pub commission_debt: i64,
    #[sqlx(default)]
    pub balance_debt: i64,
    pub t: Option<DateTime<Utc>>,
    pub u: i64,
    pub d: i64,
    pub transfer_enable: i64,
    pub banned: bool,
    pub is_admin: bool,
    pub is_staff: bool,
    pub last_login_at: Option<DateTime<Utc>>,
    pub last_login_ip: Option<String>,
    pub uuid: Uuid,
    pub group_id: Option<i64>,
    pub plan_id: Option<i64>,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub online_count: i32,
    pub last_online_at: Option<DateTime<Utc>>,
    pub remind_expire: bool,
    pub remind_traffic: bool,
    #[serde(skip_serializing)]
    pub token: String,
    pub expired_at: Option<DateTime<Utc>>,
    pub next_reset_at: Option<DateTime<Utc>>,
    pub last_reset_at: Option<DateTime<Utc>>,
    pub reset_count: i32,
    pub remarks: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Default for User {
    fn default() -> Self {
        Self {
            id: 0,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: String::new(),
            password: String::new(),
            password_algo: None,
            password_salt: None,
            balance: 0,
            discount: None,
            commission_type: 0,
            commission_rate: None,
            commission_auto_check: false,
            commission_balance: 0,
            commission_debt: 0,
            balance_debt: 0,
            t: None,
            u: 0,
            d: 0,
            transfer_enable: 0,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Uuid::nil(),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: 0,
            last_online_at: None,
            remind_expire: false,
            remind_traffic: false,
            token: String::new(),
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }
}

impl User {
    pub const COMMISSION_TYPE_SYSTEM: i16 = 0;
    pub const COMMISSION_TYPE_PERIOD: i16 = 1;
    pub const COMMISSION_TYPE_ONETIME: i16 = 2;

    /// Total uploaded + downloaded bytes with saturating arithmetic.
    pub fn total_used_traffic(&self) -> i64 {
        self.u.saturating_add(self.d)
    }

    /// Remaining quota in bytes (`>= 0`).
    pub fn remaining_traffic(&self) -> i64 {
        self.transfer_enable
            .saturating_sub(self.total_used_traffic())
            .max(0)
    }

    /// Aligns with `App\Models\User::isActive()`.
    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        !self.banned && self.plan_id.is_some() && self.expired_at.is_none_or(|exp| exp > now)
    }

    /// Aligns with `App\Models\User::isAvailable()`.
    pub fn is_available(&self, now: DateTime<Utc>) -> bool {
        self.is_active(now) && self.remaining_traffic() > 0
    }
}

/// Sanctum-compatible stateful session token mapped to `personal_access_tokens`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PersonalAccessToken {
    pub id: i64,
    pub tokenable_type: String,
    pub tokenable_id: i64,
    pub name: String,
    #[serde(skip_serializing)]
    pub token: String,
    pub abilities: Json<Vec<String>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    /// Client IP the session was created from (login), if recorded.
    /// NULL for sessions created before the 20261208 migration.
    pub ip_address: Option<String>,
    /// Raw User-Agent the session was created with, if recorded.
    /// NULL for sessions created before the 20261208 migration.
    pub user_agent: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Canonicalizes an email address consistently for storage, lookup, and Redis keys:
/// trims whitespace, lowercases the local part, and normalizes the domain via IDNA UTS-46 ASCII
/// (`App\Models\User::normalizeEmail`).
pub fn normalize_email(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.rsplit_once('@') {
        Some((local, domain)) => {
            let normalized_domain = match url::Host::parse(domain.trim()) {
                Ok(url::Host::Domain(ascii_domain)) => ascii_domain.to_ascii_lowercase(),
                _ => domain.trim().to_lowercase(),
            };
            format!("{}@{}", local.to_lowercase(), normalized_domain)
        }
        None => trimmed.to_lowercase(),
    }
}
