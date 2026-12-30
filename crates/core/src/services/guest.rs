use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use utoipa::ToSchema;

use crate::error::AppResult;
use crate::models::{Plan, PlanPeriod};
use crate::services::DEFAULT_EMAIL_WHITELIST_SUFFIXES;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const BYTES_PER_GB: i64 = 1_073_741_824;

/// Email whitelist field in `/api/v1/guest/comm/config`:
/// returns `0` when disabled, or `["gmail.com", ...]` when enabled (`Guest\CommController@config`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum EmailWhitelistField {
    Disabled(u8),
    Enabled(Vec<String>),
}

/// Public site configuration returned by `GET /api/v1/guest/comm/config`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GuestCommConfig {
    pub tos_url: Option<String>,
    pub is_email_verify: u8,
    /// Whether passwordless mail-link login is enabled
    /// (`login_with_mail_link_enable`); the login page hides the
    /// mail-link tab when 0 instead of offering a dead end.
    pub is_login_with_mail_link: u8,
    pub is_invite_force: u8,
    pub email_whitelist_suffix: EmailWhitelistField,
    pub is_captcha: u8,
    /// Whether the ADMIN login page must solve a challenge. True when the
    /// backend will require a token for an admin login: the uniform user
    /// gate (`captcha_enable`) or the admin-only layer (effective
    /// `admin_captcha_enable`). The admin page reuses the same provider
    /// config (`captcha_type` + site keys) as the user login.
    pub is_admin_captcha: u8,
    pub captcha_type: String,
    pub recaptcha_site_key: Option<String>,
    pub recaptcha_v3_site_key: Option<String>,
    pub turnstile_site_key: Option<String>,
    pub app_description: Option<String>,
    /// Site name from the admin "站点基础" `app_name` setting (default
    /// "XBoard"). The login page brand + footer read this; without it the
    /// frontend had no way to follow a renamed site.
    pub app_name: String,
    /// Login-page background image URL from the admin "站点基础"
    /// `frontend_background_url` setting (an http(s) image link from the
    /// admin's own image host). Empty/absent means no photo — the login
    /// page keeps only its gradient.
    pub frontend_background_url: Option<String>,
    /// Mobile login-page background image URL from the admin "站点基础"
    /// `frontend_background_url_mobile` setting. Same http(s) rule.
    /// Empty/absent means "use the PC URL"; when both are empty the
    /// login page keeps only its gradient.
    pub frontend_background_url_mobile: Option<String>,
    pub logo: Option<String>,
    /// Backward-compatibility alias for `is_captcha`
    pub is_recaptcha: u8,
}

/// Capacity display field in `PlanResource`: integer remaining/limit, `"Sold out"`, or `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub enum CapacityLimitDisplay {
    Available(i32),
    SoldOut(String),
}

/// Public subscription plan DTO aligned 1:1 with `App\Http\Resources\PlanResource`.
/// All `*_price` fields are integer cents (`i64`, 分).
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PublicPlanDto {
    pub id: i64,
    pub group_id: Option<i64>,
    pub name: String,
    pub tags: Vec<String>,
    pub content: String,
    pub month_price: Option<i64>,
    pub quarter_price: Option<i64>,
    pub half_year_price: Option<i64>,
    pub year_price: Option<i64>,
    pub two_year_price: Option<i64>,
    pub three_year_price: Option<i64>,
    pub onetime_price: Option<i64>,
    pub reset_price: Option<i64>,
    pub capacity_limit: Option<CapacityLimitDisplay>,
    /// L20: remaining slots (limit − active subscribers) when known;
    /// `capacity_limit` above is the TOTAL limit (legacy shape).
    pub capacity_remaining: Option<i64>,
    /// Traffic quota in GB integer (NOT bytes; round-5 U5 — the
    /// frontend rendered this as bytes and showed "100 B" for a
    /// 100 GB plan). Dashboard subscription transfer_enable IS
    /// bytes; the two must not be unified.
    pub transfer_enable: i64,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    pub show: bool,
    pub sell: bool,
    pub renew: bool,
    pub reset_traffic_method: Option<i16>,
    pub sort: Option<i32>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Plan together with its current active subscriber count (fetched in a single SQL query).
#[derive(Debug, Clone)]
pub struct PlanWithActiveCount {
    pub plan: Plan,
    pub active_users: i64,
}

/// Data access trait for `GuestService` plan listing.
pub trait GuestPlanStore: Send + Sync {
    fn list_visible_sellable_plans(&self) -> BoxFuture<'_, AppResult<Vec<PlanWithActiveCount>>>;
}

/// Production PostgreSQL implementation that avoids N+1 capacity count queries.
pub struct PgGuestPlanStore {
    db: PgPool,
}

impl PgGuestPlanStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

impl GuestPlanStore for PgGuestPlanStore {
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
                SELECT plan_id, COUNT(*)::bigint AS cnt
                FROM v2_user
                WHERE plan_id IS NOT NULL
                  AND (expired_at IS NULL OR expired_at >= NOW())
                GROUP BY plan_id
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

/// Parses `email_whitelist_suffix` setting (JSON array or comma-delimited string) or falls back to default.
pub async fn get_email_whitelist_suffixes(settings: &SettingService) -> AppResult<Vec<String>> {
    match settings.get("email_whitelist_suffix").await? {
        Some(Value::Array(arr)) => {
            let list: Vec<String> = arr
                .into_iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect();
            if list.is_empty() {
                Ok(DEFAULT_EMAIL_WHITELIST_SUFFIXES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect())
            } else {
                Ok(list)
            }
        }
        Some(Value::String(csv)) if !csv.trim().is_empty() => Ok(csv
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()),
        _ => Ok(DEFAULT_EMAIL_WHITELIST_SUFFIXES
            .iter()
            .map(|s| (*s).to_string())
            .collect()),
    }
}

/// Converts stored `v2_plan.transfer_enable` into bytes cleanly (accepting either raw bytes >= 1 GiB
/// or legacy integer GB values when `0 < val < 1_048_576`).
pub fn plan_transfer_to_bytes(stored: i64) -> i64 {
    if stored <= 0 {
        0
    } else if stored < 1_048_576 {
        stored.saturating_mul(BYTES_PER_GB)
    } else {
        stored
    }
}

/// Converts stored `v2_plan.transfer_enable` into GB integer for `PlanResource` display.
pub fn plan_transfer_to_display_gb(stored: i64) -> i64 {
    if stored >= BYTES_PER_GB {
        stored / BYTES_PER_GB
    } else {
        stored.max(0)
    }
}

/// Public guest configuration and plan preview service.
#[derive(Clone)]
pub struct GuestService {
    settings: SettingService,
    plan_store: Arc<dyn GuestPlanStore>,
    plan_cache: Option<Cache<i16, Vec<PublicPlanDto>>>,
}

impl GuestService {
    pub fn new(settings: SettingService, plan_store: Arc<dyn GuestPlanStore>) -> Self {
        Self {
            settings,
            plan_store,
            plan_cache: None,
        }
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        let plan_cache = Cache::builder()
            .max_capacity(8)
            .time_to_live(Duration::from_secs(5))
            .build();
        Self {
            settings,
            plan_store: Arc::new(PgGuestPlanStore::new(db)),
            plan_cache: Some(plan_cache),
        }
    }

    /// Implements `Guest\CommController@config`.
    pub async fn get_comm_config(&self) -> AppResult<GuestCommConfig> {
        let is_email_verify = u8::from(self.settings.get_bool("email_verify", false).await?);
        let is_login_with_mail_link = u8::from(
            self.settings
                .get_bool("login_with_mail_link_enable", false)
                .await?,
        );
        let is_invite_force = u8::from(self.settings.get_bool("invite_force", false).await?);
        let whitelist_enabled = self
            .settings
            .get_bool("email_whitelist_enable", false)
            .await?;
        let email_whitelist_suffix = if whitelist_enabled {
            EmailWhitelistField::Enabled(get_email_whitelist_suffixes(&self.settings).await?)
        } else {
            EmailWhitelistField::Disabled(0)
        };

        let user_captcha = self.settings.get_bool("captcha_enable", false).await?;
        let is_captcha = u8::from(user_captcha);
        // The admin page must render its widget whenever the backend will
        // require a token for an admin login: the uniform user gate, or
        // the admin-only layer (effective admin switch). Otherwise an
        // admin login would fail with a bare captcha error and no widget
        // to solve.
        let is_admin_captcha =
            u8::from(user_captcha || self.settings.admin_captcha_enabled().await?);
        let captcha_type = self
            .settings
            .get_string("captcha_type", "recaptcha")
            .await?;

        Ok(GuestCommConfig {
            tos_url: self.settings.get_opt_string("tos_url").await?,
            is_email_verify,
            is_login_with_mail_link,
            is_invite_force,
            email_whitelist_suffix,
            is_captcha,
            is_admin_captcha,
            captcha_type,
            recaptcha_site_key: self.settings.get_opt_string("recaptcha_site_key").await?,
            recaptcha_v3_site_key: self
                .settings
                .get_opt_string("recaptcha_v3_site_key")
                .await?,
            turnstile_site_key: self.settings.get_opt_string("turnstile_site_key").await?,
            app_description: self.settings.get_opt_string("app_description").await?,
            app_name: self.settings.get_string("app_name", "XBoard").await?,
            frontend_background_url: self
                .settings
                .get_opt_string("frontend_background_url")
                .await?,
            frontend_background_url_mobile: self
                .settings
                .get_opt_string("frontend_background_url_mobile")
                .await?,
            logo: self.settings.get_opt_string("logo").await?,
            is_recaptcha: is_captcha,
        })
    }

    /// Implements `Guest\PlanController@fetch` + `PlanService::getAvailablePlans` + `PlanResource`.
    pub async fn fetch_available_plans(&self) -> AppResult<Vec<PublicPlanDto>> {
        let system_reset_method = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        if let Some(ref cache) = self.plan_cache
            && let Some(cached) = cache.get(&system_reset_method).await
        {
            return Ok(cached);
        }

        let candidates = self.plan_store.list_visible_sellable_plans().await?;

        let mut out = Vec::with_capacity(candidates.len());
        for PlanWithActiveCount { plan, active_users } in candidates {
            // `PlanService::hasCapacity`: unlimited when `capacity_limit` is `None`; otherwise must have remaining slots
            if let Some(limit) = plan.capacity_limit
                && i64::from(limit) - active_users <= 0
            {
                continue;
            }
            out.push(format_public_plan_with_active(
                &plan,
                system_reset_method,
                Some(active_users),
            ));
        }

        if let Some(ref cache) = self.plan_cache {
            cache.insert(system_reset_method, out.clone()).await;
        }

        Ok(out)
    }
}

fn reset_method_label(method: Option<i16>, system_default: i16) -> &'static str {
    let resolved = method.unwrap_or(system_default);
    match resolved {
        0 => "First Day of Month",
        1 => "Monthly",
        2 => "Never",
        3 => "First Day of Year",
        4 => "Yearly",
        // Round-30 C30-P2-4 (`round30_reset_daily`).
        5 => "Daily",
        _ => "Monthly",
    }
}

pub fn format_public_plan(plan: &Plan, system_reset_method: i16) -> PublicPlanDto {
    format_public_plan_with_active(plan, system_reset_method, None)
}

pub fn format_public_plan_with_active(
    plan: &Plan,
    system_reset_method: i16,
    active_users: Option<i64>,
) -> PublicPlanDto {
    let display_gb = plan_transfer_to_display_gb(plan.transfer_enable);
    let speed_str = plan
        .speed_limit
        .map(|s| s.to_string())
        .unwrap_or_else(|| "No Limit".to_string());
    let device_str = plan
        .device_limit
        .map(|d| d.to_string())
        .unwrap_or_else(|| "No Limit".to_string());
    let reset_str = reset_method_label(plan.reset_traffic_method, system_reset_method);

    let raw_content = plan.content.as_deref().unwrap_or("");
    let content = raw_content
        .replace("{{transfer}}", &display_gb.to_string())
        .replace("{{speed}}", &speed_str)
        .replace("{{devices}}", &device_str)
        .replace("{{reset_method}}", reset_str);

    let capacity_limit = plan.capacity_limit.map(|limit| {
        if limit <= 0 {
            CapacityLimitDisplay::SoldOut("Sold out".to_string())
        } else {
            CapacityLimitDisplay::Available(limit)
        }
    });

    PublicPlanDto {
        id: plan.id,
        group_id: plan.group_id,
        name: plan.name.clone(),
        tags: plan.tags.0.clone(),
        content,
        month_price: plan.price_for_period(PlanPeriod::Monthly),
        quarter_price: plan.price_for_period(PlanPeriod::Quarterly),
        half_year_price: plan.price_for_period(PlanPeriod::HalfYearly),
        year_price: plan.price_for_period(PlanPeriod::Yearly),
        two_year_price: plan.price_for_period(PlanPeriod::TwoYearly),
        three_year_price: plan.price_for_period(PlanPeriod::ThreeYearly),
        onetime_price: plan.price_for_period(PlanPeriod::Onetime),
        reset_price: plan.price_for_period(PlanPeriod::ResetTraffic),
        capacity_limit,
        capacity_remaining: match (plan.capacity_limit, active_users) {
            (Some(limit), Some(active)) => Some((i64::from(limit) - active).max(0)),
            _ => None,
        },
        transfer_enable: display_gb,
        speed_limit: plan.speed_limit,
        device_limit: plan.device_limit,
        show: plan.show,
        sell: plan.sell,
        renew: plan.renew,
        reset_traffic_method: plan.reset_traffic_method,
        sort: plan.sort,
        created_at: plan.created_at.timestamp(),
        updated_at: plan.updated_at.timestamp(),
    }
}
