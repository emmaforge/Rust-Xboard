use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Coupon, PlanPeriod};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Request payload for `POST /api/v1/user/coupon/check`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct CouponCheckRequest {
    pub code: String,
    pub plan_id: Option<i64>,
    pub period: Option<String>,
}

/// Response DTO aligned 1:1 with `App\Http\Resources\CouponResource`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CouponDto {
    pub id: i64,
    pub code: String,
    pub name: String,
    #[serde(rename = "type")]
    pub coupon_type: i16,
    pub value: i64,
    pub show: bool,
    pub limit_use: Option<i32>,
    pub limit_use_with_user: Option<i32>,
    pub limit_plan_ids: Option<Vec<String>>,
    pub limit_period: Option<Vec<String>>,
    pub started_at: i64,
    pub ended_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<&Coupon> for CouponDto {
    fn from(c: &Coupon) -> Self {
        let limit_plan_ids = c
            .limit_plan_ids
            .as_ref()
            .filter(|ids| !ids.0.is_empty())
            .map(|ids| ids.0.iter().map(ToString::to_string).collect());

        let limit_period = c
            .limit_period
            .as_ref()
            .filter(|ps| !ps.0.is_empty())
            .map(|ps| {
                ps.0.iter()
                    .map(|raw| {
                        PlanPeriod::parse_flexible(raw)
                            .map(|p| p.as_legacy_key().to_string())
                            .unwrap_or_else(|| raw.clone())
                    })
                    .collect()
            });

        Self {
            id: c.id,
            code: c.code.clone(),
            name: c.name.clone(),
            coupon_type: c.coupon_type,
            value: c.value,
            show: c.show,
            limit_use: c.limit_use,
            limit_use_with_user: c.limit_use_with_user,
            limit_plan_ids,
            limit_period,
            started_at: c.started_at.timestamp(),
            ended_at: c.ended_at.timestamp(),
            created_at: c.created_at.timestamp(),
            updated_at: c.updated_at.timestamp(),
        }
    }
}

/// Validates all coupon business rules (`CouponService::check`).
pub fn validate_coupon_rules(
    coupon: &Coupon,
    plan_id: Option<i64>,
    raw_period: Option<&str>,
    user_used_count: i64,
    now: DateTime<Utc>,
) -> AppResult<()> {
    if !coupon.show {
        return Err(AppError::business(400, 400, "Invalid coupon"));
    }
    if let Some(remaining) = coupon.limit_use
        && remaining <= 0
    {
        return Err(AppError::business(
            400,
            400,
            "This coupon is no longer available",
        ));
    }
    if now < coupon.started_at {
        return Err(AppError::business(
            400,
            400,
            "This coupon has not yet started",
        ));
    }
    if now > coupon.ended_at {
        return Err(AppError::business(400, 400, "This coupon has expired"));
    }

    if let (Some(allowed_plans), Some(pid)) = (&coupon.limit_plan_ids, plan_id)
        && !allowed_plans.0.is_empty()
        && !allowed_plans.0.contains(&pid)
    {
        return Err(AppError::business(
            400,
            400,
            "The coupon code cannot be used for this subscription",
        ));
    }

    if let (Some(allowed_periods), Some(raw_p)) = (&coupon.limit_period, raw_period)
        && !allowed_periods.0.is_empty()
        && !raw_p.trim().is_empty()
    {
        let normalized = PlanPeriod::parse_flexible(raw_p)
            .map(|p| p.as_key())
            .unwrap_or(raw_p);
        let matched = allowed_periods.0.iter().any(|allowed| {
            let norm_allowed = PlanPeriod::parse_flexible(allowed)
                .map(|p| p.as_key())
                .unwrap_or(allowed.as_str());
            norm_allowed == normalized
        });
        if !matched {
            return Err(AppError::business(
                400,
                400,
                "The coupon code cannot be used for this period",
            ));
        }
    }

    if let Some(per_user_limit) = coupon.limit_use_with_user
        && user_used_count >= i64::from(per_user_limit)
    {
        return Err(AppError::business(
            400,
            400,
            format!("The coupon can only be used {per_user_limit} per person"),
        ));
    }

    Ok(())
}

/// Computes coupon discount in integer cents (`i64`, 分) using zero floating-point math.
/// - `coupon_type = 1`: fixed amount discount (`coupon.value` cents)
/// - `coupon_type = 2`: percentage discount (`(base * pct + 50) / 100`)
pub fn compute_coupon_discount(coupon: &Coupon, base_amount: i64) -> i64 {
    if base_amount <= 0 || coupon.value <= 0 {
        return 0;
    }
    let raw = match coupon.coupon_type {
        1 => coupon.value,
        2 => ((i128::from(base_amount) * i128::from(coupon.value) + 50) / 100) as i64,
        _ => 0,
    };
    raw.clamp(0, base_amount)
}

/// Store abstraction for coupon validation queries.
pub trait CouponStore: Send + Sync {
    fn find_coupon_by_code(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Coupon>>>;
    fn count_user_coupon_usage(
        &self,
        coupon_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<i64>>;
}

/// Production PostgreSQL `CouponStore`.
pub struct PgCouponStore {
    db: PgPool,
}

impl PgCouponStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl CouponStore for PgCouponStore {
    fn find_coupon_by_code(&self, code: &str) -> BoxFuture<'_, AppResult<Option<Coupon>>> {
        let code = code.to_string();
        Box::pin(async move {
            let row: Option<Coupon> =
                sqlx::query_as("SELECT * FROM v2_coupon WHERE code = $1 LIMIT 1")
                    .bind(&code)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(row)
        })
    }

    fn count_user_coupon_usage(
        &self,
        coupon_id: i64,
        user_id: i64,
    ) -> BoxFuture<'_, AppResult<i64>> {
        Box::pin(async move {
            let count: i64 = sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::bigint
                FROM v2_order
                WHERE coupon_id = $1
                  AND user_id = $2
                  AND status NOT IN (0, 2, 5) AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = v2_order.id)
                "#,
            )
            .bind(coupon_id)
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;
            Ok(count)
        })
    }
}

/// Coupon check & preview service (`App\Services\CouponService`).
#[derive(Clone)]
pub struct CouponService {
    store: Arc<dyn CouponStore>,
}

impl CouponService {
    pub fn new(store: Arc<dyn CouponStore>) -> Self {
        Self { store }
    }

    pub fn from_pg(db: PgPool) -> Self {
        Self::new(Arc::new(PgCouponStore::new(db)))
    }

    /// Implements `V1\User\CouponController@check`.
    pub async fn check(&self, user_id: i64, req: &CouponCheckRequest) -> AppResult<CouponDto> {
        let code = req.code.trim();
        if code.is_empty() {
            return Err(AppError::validation("Coupon cannot be empty"));
        }
        let coupon = self
            .store
            .find_coupon_by_code(code)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "Invalid coupon"))?;

        let used_count = if coupon.limit_use_with_user.is_some() {
            self.store
                .count_user_coupon_usage(coupon.id, user_id)
                .await?
        } else {
            0
        };

        validate_coupon_rules(
            &coupon,
            req.plan_id,
            req.period.as_deref(),
            used_count,
            Utc::now(),
        )?;

        Ok(CouponDto::from(&coupon))
    }
}
