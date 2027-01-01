use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;

/// Order entity mapped to `v2_order`. All monetary fields are in `i64` cents (分).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Order {
    pub id: i64,
    pub invite_user_id: Option<i64>,
    pub user_id: i64,
    pub plan_id: i64,
    pub coupon_id: Option<i64>,
    pub payment_id: Option<i64>,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub order_type: i16,
    pub period: String,
    pub trade_no: String,
    pub callback_no: Option<String>,
    #[sqlx(default)]
    #[serde(default)]
    pub manual_paid: bool,
    pub total_amount: i64,
    pub handling_amount: Option<i64>,
    pub discount_amount: Option<i64>,
    pub surplus_amount: Option<i64>,
    pub surplus_credit: Option<i64>,
    pub balance_amount: Option<i64>,
    pub surplus_order_ids: Option<Json<Vec<i64>>>,
    pub status: i16,
    pub commission_status: i16,
    pub commission_balance: i64,
    pub actual_commission_balance: Option<i64>,
    pub paid_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Order {
    pub const STATUS_PENDING: i16 = 0;
    pub const STATUS_PROCESSING: i16 = 1;
    pub const STATUS_CANCELLED: i16 = 2;
    pub const STATUS_COMPLETED: i16 = 3;
    pub const STATUS_DISCOUNTED: i16 = 4;

    pub const TYPE_NEW_PURCHASE: i16 = 1;
    pub const TYPE_RENEWAL: i16 = 2;
    pub const TYPE_UPGRADE: i16 = 3;
    pub const TYPE_RESET_TRAFFIC: i16 = 4;
    /// Balance top-up: plan-less order (`plan_id = 0`, `period = "topup"`).
    /// Settlement credits `total_amount` to `user.balance` and must never
    /// open plan entitlements (see `PgOrderStore::open_topup_order_inner`).
    pub const TYPE_TOPUP: i16 = 5;

    /// Order-row amount in cents, including its stored channel fee.
    /// A matching checkout attempt still takes precedence during settlement.
    pub fn amount_with_handling(&self) -> i64 {
        self.total_amount
            .saturating_add(self.handling_amount.unwrap_or(0))
    }
}

/// Payment gateway configuration mapped to `v2_payment`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Payment {
    pub id: i64,
    pub uuid: String,
    pub payment: String,
    pub name: String,
    pub icon: Option<String>,
    #[serde(skip_serializing)]
    pub config: Json<serde_json::Value>,
    pub notify_domain: Option<String>,
    pub handling_fee_fixed: Option<i64>,
    pub handling_fee_percent_bps: Option<i32>,
    pub enable: bool,
    pub sort: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Discount coupon mapped to `v2_coupon`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Coupon {
    pub id: i64,
    pub code: String,
    pub name: String,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub coupon_type: i16,
    pub value: i64,
    pub show: bool,
    pub limit_use: Option<i32>,
    pub limit_use_with_user: Option<i32>,
    pub limit_plan_ids: Option<Json<Vec<i64>>>,
    pub limit_period: Option<Json<Vec<String>>>,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// User invitation code mapped to `v2_invite_code`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct InviteCode {
    pub id: i64,
    pub user_id: i64,
    pub code: String,
    pub status: bool,
    pub pv: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Commission payout record mapped to `v2_commission_log`. Amounts in `i64` cents (分).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct CommissionLog {
    pub id: i64,
    pub invite_user_id: i64,
    pub user_id: i64,
    pub trade_no: String,
    pub order_amount: i64,
    pub get_amount: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Gift card template mapped to `v2_gift_card_template`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct GiftCardTemplate {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub card_type: i16,
    pub status: bool,
    pub conditions: Option<Json<serde_json::Value>>,
    pub rewards: Json<serde_json::Value>,
    pub limits: Option<Json<serde_json::Value>>,
    pub special_config: Option<Json<serde_json::Value>>,
    pub icon: Option<String>,
    pub background_image: Option<String>,
    pub theme_color: String,
    pub sort: i32,
    pub admin_id: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Gift card redemption code mapped to `v2_gift_card_code`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct GiftCardCode {
    pub id: i64,
    pub template_id: i64,
    pub code: String,
    pub batch_id: Option<String>,
    pub status: i16,
    pub user_id: Option<i64>,
    pub used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub actual_rewards: Option<Json<serde_json::Value>>,
    pub usage_count: i32,
    pub max_usage: i32,
    pub metadata: Option<Json<serde_json::Value>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Gift card redemption audit record mapped to `v2_gift_card_usage`.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct GiftCardUsage {
    pub id: i64,
    pub code_id: i64,
    pub template_id: i64,
    pub user_id: i64,
    pub invite_user_id: Option<i64>,
    pub rewards_given: Json<serde_json::Value>,
    pub invite_rewards: Option<Json<serde_json::Value>>,
    pub user_level_at_use: Option<i32>,
    pub plan_id_at_use: Option<i64>,
    pub multiplier_bps: i32,
    pub ip_address: Option<String>,
    pub user_agent: Option<String>,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
}
