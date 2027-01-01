use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::types::Json;

/// Canonical subscription billing periods (`App\Models\Plan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPeriod {
    Monthly,
    Quarterly,
    HalfYearly,
    Yearly,
    TwoYearly,
    ThreeYearly,
    Onetime,
    ResetTraffic,
}

impl PlanPeriod {
    pub fn as_key(&self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Quarterly => "quarterly",
            Self::HalfYearly => "half_yearly",
            Self::Yearly => "yearly",
            Self::TwoYearly => "two_yearly",
            Self::ThreeYearly => "three_yearly",
            Self::Onetime => "onetime",
            Self::ResetTraffic => "reset_traffic",
        }
    }

    /// Maps canonical period key back to legacy V2Board price column name (`OrderResource` / `CouponResource`).
    pub fn as_legacy_key(&self) -> &'static str {
        match self {
            Self::Monthly => "month_price",
            Self::Quarterly => "quarter_price",
            Self::HalfYearly => "half_year_price",
            Self::Yearly => "year_price",
            Self::TwoYearly => "two_year_price",
            Self::ThreeYearly => "three_year_price",
            Self::Onetime => "onetime_price",
            Self::ResetTraffic => "reset_price",
        }
    }

    /// Subscription period duration in calendar months (`STR_TO_TIME` in `OrderService.php`).
    pub fn months(&self) -> Option<u32> {
        match self {
            Self::Monthly => Some(1),
            Self::Quarterly => Some(3),
            Self::HalfYearly => Some(6),
            Self::Yearly => Some(12),
            Self::TwoYearly => Some(24),
            Self::ThreeYearly => Some(36),
            Self::Onetime | Self::ResetTraffic => None,
        }
    }

    /// Maps both modern period keys and legacy V2Board price column names.
    pub fn parse_flexible(raw: &str) -> Option<Self> {
        match raw.trim() {
            "monthly" | "month_price" => Some(Self::Monthly),
            "quarterly" | "quarter_price" => Some(Self::Quarterly),
            "half_yearly" | "half_year_price" => Some(Self::HalfYearly),
            "yearly" | "year_price" => Some(Self::Yearly),
            "two_yearly" | "two_year_price" => Some(Self::TwoYearly),
            "three_yearly" | "three_year_price" => Some(Self::ThreeYearly),
            "onetime" | "onetime_price" => Some(Self::Onetime),
            "reset_traffic" | "reset_price" => Some(Self::ResetTraffic),
            _ => None,
        }
    }

    /// Validity duration in days (`None` for lifetime/reset packages).
    pub fn duration_days(&self) -> Option<i64> {
        match self {
            Self::Monthly => Some(30),
            Self::Quarterly => Some(90),
            Self::HalfYearly => Some(180),
            Self::Yearly => Some(365),
            Self::TwoYearly => Some(730),
            Self::ThreeYearly => Some(1095),
            Self::Onetime | Self::ResetTraffic => None,
        }
    }
}

/// Subscription plan mapped to `v2_plan`.
/// `transfer_enable` is in `i64` bytes; `prices` stores period -> `i64` cents (分).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Plan {
    pub id: i64,
    pub group_id: Option<i64>,
    pub transfer_enable: i64,
    pub name: String,
    pub prices: Json<BTreeMap<String, i64>>,
    pub sell: bool,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub show: bool,
    pub sort: Option<i32>,
    pub renew: bool,
    pub content: Option<String>,
    pub tags: Json<Vec<String>>,
    pub reset_traffic_method: Option<i16>,
    pub capacity_limit: Option<i32>,
    /// Persistent "force sync on save" switch: when true, saving this plan
    /// re-syncs all current holders (group, traffic cap, speed limit,
    /// device limit). Previously a one-shot request flag; stored on the
    /// plan since migration `20261208000011`.
    #[serde(default)]
    pub force_update: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Plan {
    /// Price for a period in cents. The price map is keyed by legacy
    /// V2Board column names in the DB (`month_price`, …) — the seed and
    /// the MySQL migration both write those — so fall back to the legacy
    /// key when the canonical key (`monthly`, …) is absent. Canonical
    /// wins when both are present. Zero is explicitly free; negative or
    /// absent prices are unavailable.
    pub fn price_for_period(&self, period: PlanPeriod) -> Option<i64> {
        self.prices
            .get(period.as_key())
            .or_else(|| self.prices.get(period.as_legacy_key()))
            .copied()
            .filter(|&p| p >= 0)
    }
}
