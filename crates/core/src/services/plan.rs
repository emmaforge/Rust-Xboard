use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{Plan, PlanPeriod, User};
use crate::services::guest::{PlanWithActiveCount, PublicPlanDto, format_public_plan};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Query parameters for `GET /api/v1/user/plan/fetch`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct UserPlanFetchQuery {
    pub id: Option<i64>,
}

/// Response payload for `GET /api/v1/user/plan/fetch` (either single plan or list).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum UserPlanFetchResponse {
    Single(Box<PublicPlanDto>),
    List(Vec<PublicPlanDto>),
}

/// Checks whether a plan has remaining subscriber capacity (`PlanService::hasCapacity`).
pub fn plan_has_capacity(plan: &Plan, active_user_count: i64) -> bool {
    match plan.capacity_limit {
        None => true,
        Some(limit) => i64::from(limit) > active_user_count,
    }
}

/// Aligns with `UserService::isAvailable`: not banned, positive quota, remaining traffic `> 0` (`(u + d) < transfer_enable`), and not expired (`M4`).
pub fn user_is_subscription_available(user: &User, now: DateTime<Utc>) -> bool {
    !user.banned
        && user.transfer_enable > 0
        && user.remaining_traffic() > 0
        && user.expired_at.is_none_or(|exp| exp > now)
}

/// Aligns with `PlanService::isPlanAvailableForUser`.
pub fn is_plan_available_for_user(plan: &Plan, user: &User, active_user_count: i64) -> bool {
    if user.plan_id == Some(plan.id) {
        return plan.renew;
    }
    plan.show && plan.sell && plan_has_capacity(plan, active_user_count)
}

/// Validates whether `user` is permitted to purchase `plan` for `raw_period` (`PlanService::validatePurchase`).
/// Returns the canonical `PlanPeriod` and price in integer cents (`i64`, 分).
pub fn validate_plan_purchase(
    plan: &Plan,
    user: &User,
    raw_period: &str,
    active_user_count: i64,
    now: DateTime<Utc>,
) -> AppResult<(PlanPeriod, i64)> {
    let unavailable = || {
        AppError::business(
            400,
            400,
            "This payment period cannot be purchased, please choose another period",
        )
    };
    let period = PlanPeriod::parse_flexible(raw_period).ok_or_else(unavailable)?;
    let price = plan.price_for_period(period).ok_or_else(unavailable)?;

    if period == PlanPeriod::ResetTraffic {
        // A reset pack is bought precisely when traffic is exhausted, so
        // remaining traffic must NOT gate it (user_is_subscription_available
        // requires remaining > 0 and rejected every depleted user with
        // 400). Require only: not banned, a real quota, not expired, and
        // the reset pack belongs to the user's current plan.
        let reset_eligible =
            !user.banned && user.transfer_enable > 0 && user.expired_at.is_none_or(|exp| exp > now);
        if !reset_eligible || user.plan_id != Some(plan.id) {
            return Err(AppError::business(
                400,
                400,
                "Subscription has expired or no active subscription, unable to purchase Data Reset Package",
            ));
        }
        return Ok((period, price));
    }

    let is_same_plan = user.plan_id == Some(plan.id);
    if !is_same_plan && !plan_has_capacity(plan, active_user_count) {
        return Err(AppError::business(400, 400, "Current product is sold out"));
    }

    // `validatePlanAvailability`: enforce both `show` and `sell` for non-subscribers,
    // while allowing existing active subscribers to renew if `plan.renew` is enabled.
    let unavailable_for_new_purchase = !plan.show || !plan.sell;
    if (!plan.show && !plan.renew) || (unavailable_for_new_purchase && !is_same_plan) {
        return Err(AppError::business(
            400,
            400,
            "This subscription has been sold out, please choose another subscription",
        ));
    }
    if !plan.renew && is_same_plan {
        return Err(AppError::business(
            400,
            400,
            "This subscription cannot be renewed, please change to another subscription",
        ));
    }
    if unavailable_for_new_purchase && plan.renew && !user_is_subscription_available(user, now) {
        return Err(AppError::business(
            400,
            400,
            "This subscription has expired, please change to another subscription",
        ));
    }

    Ok((period, price))
}

/// Data store for `PlanService`.
pub trait PlanStore: Send + Sync {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>>;
    fn find_plan_with_active_count(
        &self,
        plan_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PlanWithActiveCount>>>;
    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>>;
}

/// Count current holders and distinct reservations not already covered by a membership.
/// Writes supply their policy timestamp. Read-only lookups use the database clock.
pub(super) async fn occupied_seats<'e>(
    db: impl sqlx::PgExecutor<'e>,
    plan_id: i64,
    now: Option<DateTime<Utc>>,
) -> AppResult<i64> {
    sqlx::query_scalar(
        r#"
            SELECT (
                (
                    SELECT COUNT(*)::bigint
                    FROM v2_user u
                    WHERE u.plan_id = $1
                      AND (u.expired_at IS NULL OR u.expired_at >= COALESCE($2, NOW()))
                ) + (
                    SELECT COUNT(DISTINCT o.user_id)::bigint
                    FROM v2_order o
                    WHERE o.plan_id = $1
                      AND o.status IN (0, 1)
                      AND NOT EXISTS (
                          SELECT 1 FROM v2_user u2
                          WHERE u2.id = o.user_id
                            AND u2.plan_id = $1
                            AND (u2.expired_at IS NULL OR u2.expired_at >= COALESCE($2, NOW()))
                      )
                )
            )::bigint
            "#,
    )
    .bind(plan_id)
    .bind(now)
    .fetch_one(db)
    .await
    .map_err(Into::into)
}

/// Production PostgreSQL `PlanStore`.
pub struct PgPlanStore {
    db: PgPool,
}

impl PgPlanStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl PlanStore for PgPlanStore {
    fn find_user_by_id(&self, user_id: i64) -> BoxFuture<'_, AppResult<Option<User>>> {
        Box::pin(async move {
            let row: Option<User> = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(row)
        })
    }

    fn find_plan_with_active_count(
        &self,
        plan_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<PlanWithActiveCount>>> {
        Box::pin(async move {
            let Some(plan): Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
                .bind(plan_id)
                .fetch_optional(&self.db)
                .await?
            else {
                return Ok(None);
            };
            let active_users = occupied_seats(&self.db, plan.id, None).await?;

            Ok(Some(PlanWithActiveCount { plan, active_users }))
        })
    }

    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>> {
        Box::pin(async move {
            let plans: Vec<Plan> = sqlx::query_as(
                r#"
                SELECT * FROM v2_plan
                WHERE show = TRUE AND sell = TRUE
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .fetch_all(&self.db)
            .await?;

            if plans.is_empty() {
                return Ok(Vec::new());
            }

            let counts: Vec<(i64, i64)> = sqlx::query_as(
                r#"
                WITH active AS (
                    SELECT plan_id, COUNT(*)::bigint AS cnt
                    FROM v2_user
                    WHERE plan_id IS NOT NULL
                      AND (expired_at IS NULL OR expired_at >= NOW())
                    GROUP BY plan_id
                ),
                reserved AS (
                    SELECT o.plan_id, COUNT(DISTINCT o.user_id)::bigint AS cnt
                    FROM v2_order o
                    WHERE o.status IN (0, 1)
                      AND NOT EXISTS (
                          SELECT 1 FROM v2_user u
                          WHERE u.id = o.user_id
                            AND u.plan_id = o.plan_id
                            AND (u.expired_at IS NULL OR u.expired_at >= NOW())
                      )
                    GROUP BY o.plan_id
                )
                SELECT COALESCE(a.plan_id, r.plan_id) AS plan_id,
                       (COALESCE(a.cnt, 0) + COALESCE(r.cnt, 0))::bigint AS total_cnt
                FROM active a
                FULL OUTER JOIN reserved r ON r.plan_id = a.plan_id
                "#,
            )
            .fetch_all(&self.db)
            .await?;

            let count_map: std::collections::HashMap<i64, i64> = counts.into_iter().collect();
            Ok(plans
                .into_iter()
                .map(|plan| {
                    let active_users = count_map.get(&plan.id).copied().unwrap_or(0);
                    PlanWithActiveCount { plan, active_users }
                })
                .collect())
        })
    }
}

/// User-facing subscription plan catalog & eligibility service (`App\Services\PlanService`).
#[derive(Clone)]
pub struct PlanService {
    settings: SettingService,
    store: Arc<dyn PlanStore>,
}

impl PlanService {
    pub fn new(settings: SettingService, store: Arc<dyn PlanStore>) -> Self {
        Self { settings, store }
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        Self::new(settings, Arc::new(PgPlanStore::new(db)))
    }

    /// Implements `V1\User\PlanController@fetch`.
    pub async fn fetch_for_user(
        &self,
        user_id: i64,
        plan_id: Option<i64>,
    ) -> AppResult<UserPlanFetchResponse> {
        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        if let Some(pid) = plan_id {
            let user = self
                .store
                .find_user_by_id(user_id)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "The user does not exist"))?;
            let PlanWithActiveCount { plan, active_users } = self
                .store
                .find_plan_with_active_count(pid)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "Subscription plan does not exist"))?;
            if !is_plan_available_for_user(&plan, &user, active_users) {
                return Err(AppError::business(
                    400,
                    400,
                    "Subscription plan does not exist",
                ));
            }
            return Ok(UserPlanFetchResponse::Single(Box::new(format_public_plan(
                &plan,
                system_reset,
            ))));
        }

        let candidates = self.store.list_visible_sellable_plans().await?;
        let mut out = Vec::with_capacity(candidates.len());
        for PlanWithActiveCount { plan, active_users } in candidates {
            if plan_has_capacity(&plan, active_users) {
                out.push(format_public_plan(&plan, system_reset));
            }
        }
        Ok(UserPlanFetchResponse::List(out))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Duration;
    use sqlx::types::Json;
    use uuid::Uuid;

    use super::*;

    fn sample_plan(show: bool, sell: bool, renew: bool) -> Plan {
        let now = Utc::now();
        Plan {
            id: 7,
            group_id: Some(1),
            transfer_enable: 100,
            name: "Pro".into(),
            prices: Json(BTreeMap::from([("monthly".to_string(), 1999_i64)])),
            sell,
            speed_limit: None,
            device_limit: None,
            show,
            sort: Some(1),
            renew,
            content: None,
            tags: Json(vec![]),
            reset_traffic_method: None,
            capacity_limit: None,
            force_update: false,
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_user(plan_id: Option<i64>, expired_at: Option<DateTime<Utc>>) -> User {
        let now = Utc::now();
        User {
            id: 10,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "buyer@example.com".into(),
            password: "hash".into(),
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
            transfer_enable: 100 * 1_073_741_824,
            banned: false,
            is_admin: false,
            is_staff: false,
            last_login_at: None,
            last_login_ip: None,
            uuid: Uuid::new_v4(),
            group_id: Some(1),
            plan_id,
            speed_limit: None,
            device_limit: None,
            online_count: 0,
            last_online_at: None,
            remind_expire: true,
            remind_traffic: true,
            token: "0123456789abcdef0123456789abcdef".into(),
            expired_at,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn validate_plan_purchase_enforces_sell_false_for_new_buyers_but_allows_active_renewal() {
        let now = Utc::now();
        let stopped_plan = sample_plan(true, false, true);

        // New buyer MUST be rejected when `sell = false`, even if `show = true`!
        let new_user = sample_user(None, None);
        assert!(
            validate_plan_purchase(&stopped_plan, &new_user, "month_price", 0, now).is_err(),
            "new buyer must not purchase a plan with sell=false"
        );

        // Active existing subscriber CAN renew when `sell = false, renew = true`.
        let active_existing = sample_user(Some(7), Some(now + Duration::days(10)));
        assert!(
            validate_plan_purchase(&stopped_plan, &active_existing, "month_price", 0, now).is_ok(),
            "active existing subscriber should still renew when renew=true"
        );

        // Expired existing subscriber CANNOT re-enter a stopped-selling plan.
        let expired_existing = sample_user(Some(7), Some(now - Duration::days(1)));
        assert!(
            validate_plan_purchase(&stopped_plan, &expired_existing, "month_price", 0, now)
                .is_err(),
            "expired subscriber must not renew a sell=false plan"
        );
    }

    #[test]
    fn validate_plan_purchase_accepts_legacy_price_keys() {
        // Staging regression: the seed and the MySQL migration store
        // prices under legacy keys (`month_price`, …), but the lookup
        // used only the canonical key (`monthly`), so every plan order
        // — web shop and Bot /renew alike — failed with "This payment
        // period cannot be purchased" and the shop showed null prices.
        let now = Utc::now();
        let mut legacy_plan = sample_plan(true, true, true);
        legacy_plan.prices = Json(BTreeMap::from([
            ("month_price".to_string(), 2990_i64),
            ("quarter_price".to_string(), 7990_i64),
            ("year_price".to_string(), 29900_i64),
        ]));
        assert_eq!(
            legacy_plan.price_for_period(PlanPeriod::Monthly),
            Some(2990)
        );
        assert_eq!(
            legacy_plan.price_for_period(PlanPeriod::Quarterly),
            Some(7990)
        );
        let new_user = sample_user(None, None);
        let (period, price) = validate_plan_purchase(&legacy_plan, &new_user, "monthly", 0, now)
            .expect("legacy-keyed plan must be purchasable");
        assert_eq!(period, PlanPeriod::Monthly);
        assert_eq!(price, 2990);
        // Canonical key still wins when both are present.
        let mut both_plan = sample_plan(true, true, true);
        both_plan.prices = Json(BTreeMap::from([
            ("monthly".to_string(), 1999_i64),
            ("month_price".to_string(), 2990_i64),
        ]));
        assert_eq!(both_plan.price_for_period(PlanPeriod::Monthly), Some(1999));
    }

    #[test]
    fn public_prices_and_checkout_agree_on_zero_missing_and_negative_periods() {
        let mut plan = sample_plan(true, true, true);
        let user = sample_user(None, None);
        let now = Utc::now();
        for (canonical, legacy, expected) in [
            (Some(0), Some(999), Some(0)),
            (None, Some(0), Some(0)),
            (Some(499), Some(0), Some(499)),
            (Some(-1), Some(0), None),
            (None, Some(-1), None),
            (None, None, None),
        ] {
            plan.prices.0.clear();
            for (name, value) in [("monthly", canonical), ("month_price", legacy)] {
                if let Some(price) = value {
                    plan.prices.0.insert(name.to_owned(), price);
                }
            }
            assert_eq!(format_public_plan(&plan, 1).month_price, expected);
            for period in ["monthly", "month_price"] {
                let result = validate_plan_purchase(&plan, &user, period, 0, now);
                assert_eq!(result.ok(), expected.map(|p| (PlanPeriod::Monthly, p)));
            }
        }
        plan.prices.0.insert("reset_price".into(), 0);
        assert!(validate_plan_purchase(&plan, &user, "reset_price", 0, now).is_err());
        let subscriber = sample_user(Some(plan.id), None);
        assert_eq!(
            validate_plan_purchase(&plan, &subscriber, "reset_traffic", 0, now).unwrap(),
            (PlanPeriod::ResetTraffic, 0)
        );
    }

    #[test]
    fn validate_plan_purchase_allows_reset_pack_when_traffic_depleted() {
        // Regression: reset pack purchase was gated on
        // user_is_subscription_available (remaining traffic > 0), so the
        // users who need a reset most — traffic exhausted — got 400.
        let now = Utc::now();
        let mut plan = sample_plan(true, true, true);
        plan.prices = Json(BTreeMap::from([
            ("monthly".to_string(), 800_i64),
            ("reset_traffic".to_string(), 800_i64),
        ]));
        let mut depleted = sample_user(Some(7), Some(now + Duration::days(30)));
        depleted.d = depleted.transfer_enable + 1;
        assert_eq!(depleted.remaining_traffic(), 0);
        let (period, price) = validate_plan_purchase(&plan, &depleted, "reset_price", 0, now)
            .expect("depleted subscriber must be able to buy a reset pack");
        assert_eq!(period, PlanPeriod::ResetTraffic);
        assert_eq!(price, 800);
        // Expired or other-plan users still cannot.
        let expired = sample_user(Some(7), Some(now - Duration::days(1)));
        assert!(validate_plan_purchase(&plan, &expired, "reset_price", 0, now).is_err());
        let other_plan = sample_user(Some(9), Some(now + Duration::days(30)));
        assert!(validate_plan_purchase(&plan, &other_plan, "reset_price", 0, now).is_err());
    }
}
