use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use sqlx::types::Json;
use utoipa::ToSchema;

use crate::error::{AppError, AppResult};
use crate::models::{GiftCardCode, GiftCardTemplate, GiftCardUsage, Plan, User};
use crate::services::captcha::parse_decimal_to_bps;
use crate::services::guest::{PublicPlanDto, format_public_plan, plan_transfer_to_bytes};
use crate::services::parse_decimal_str_scaled;
use crate::services::telegram_suite::service::CST;
use crate::services::traffic_reset::{SOURCE_GIFT_CARD, reset_user_traffic_in_tx};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const CARD_TYPE_GENERAL: i16 = 1;
pub const CARD_TYPE_PLAN: i16 = 2;
pub const CARD_TYPE_MYSTERY: i16 = 3;
/// Current-period traffic reset card (admin UI 4th type, "当期流量清零卡").
pub const CARD_TYPE_RESET: i16 = 4;

/// Traffic rewards in gift card templates are denominated in GB (admin UI
/// `tplTrafficGb`, user preview shows "N GB"); the user row stores bytes.
pub const GIFT_TRAFFIC_GB_TO_BYTES: i64 = 1_073_741_824;

/// Upper bound for gift-card day counts (`expire_days`,
/// `plan_validity_days`, `new_user_max_days`). ~100 years: far above any
/// legitimate template, far below the chrono `Duration::days` panic
/// threshold (~95.7M days for `DateTime + Duration`, ~1.06e11 days for
/// `Duration::days` itself) — see AI-L2.
const MAX_GIFT_CARD_VALIDITY_DAYS: i64 = 36_500;

/// Upper bound for gift-card `cooldown_hours`, same ~100-year window
/// as the day cap. An unbounded value reaches the panicking
/// `Duration::hours` / `DateTime + Duration` constructors at the
/// eligibility check (AM-L1, same class as AI-L2).
const MAX_GIFT_CARD_COOLDOWN_HOURS: i64 = MAX_GIFT_CARD_VALIDITY_DAYS * 24;
/// Round-12 A12-P2-3: mystery-pool weight/pool caps. Unbounded
/// weights overflowed the i64 sum in `calculate_actual_rewards`
/// (overflow-checks on) and panicked preview + redeem.
pub const MAX_GIFT_POOL_WEIGHT: i64 = 1_000_000;
pub const MAX_GIFT_POOL_ITEMS: usize = 100;

pub const CODE_STATUS_UNUSED: i16 = 0;
pub const CODE_STATUS_USED: i16 = 1;
pub const CODE_STATUS_EXPIRED: i16 = 2;
pub const CODE_STATUS_DISABLED: i16 = 3;

pub fn card_type_name(card_type: i16) -> &'static str {
    match card_type {
        CARD_TYPE_GENERAL => "通用礼品卡",
        CARD_TYPE_PLAN => "套餐礼品卡",
        CARD_TYPE_MYSTERY => "盲盒礼品卡",
        CARD_TYPE_RESET => "当期流量清零卡",
        _ => "未知类型",
    }
}

pub fn code_status_name(status: i16) -> &'static str {
    match status {
        CODE_STATUS_UNUSED => "未使用",
        CODE_STATUS_USED => "已使用",
        CODE_STATUS_EXPIRED => "已过期",
        CODE_STATUS_DISABLED => "已禁用",
        _ => "未知状态",
    }
}

pub fn card_type_map() -> BTreeMap<i16, String> {
    BTreeMap::from([
        (CARD_TYPE_GENERAL, "通用礼品卡".to_string()),
        (CARD_TYPE_PLAN, "套餐礼品卡".to_string()),
        (CARD_TYPE_MYSTERY, "盲盒礼品卡".to_string()),
        (CARD_TYPE_RESET, "当期流量清零卡".to_string()),
    ])
}

// =============================================================================
// DTOs (with utoipa OpenAPI schemas)
// =============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema)]
pub struct GiftCardCodeRequest {
    pub code: String,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardHistoryQuery {
    pub page: Option<i64>,
    pub per_page: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct GiftCardDetailQuery {
    pub id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardTemplateSummaryDto {
    pub name: String,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub card_type: i16,
    pub type_name: String,
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_image: Option<String>,
    pub theme_color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardCodeInfoDto {
    pub code: String,
    pub template: GiftCardTemplateSummaryDto,
    pub status: i16,
    pub status_name: String,
    pub expires_at: Option<i64>,
    pub usage_count: i32,
    pub max_usage: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_info: Option<Box<PublicPlanDto>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardCheckResponse {
    pub code_info: GiftCardCodeInfoDto,
    pub reward_preview: Value,
    pub can_redeem: bool,
    pub reason: Option<String>,
    /// Human-readable template conditions (empty = no restriction), so the
    /// user sees the requirements before redeeming.
    #[serde(default)]
    pub conditions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardRedeemResponse {
    pub message: String,
    pub rewards: Value,
    pub invite_rewards: Option<Value>,
    pub template_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardHistoryItemDto {
    pub id: i64,
    pub code: String,
    pub template_name: String,
    pub template_type: i16,
    pub template_type_name: String,
    pub rewards_given: Value,
    pub invite_rewards: Option<Value>,
    pub multiplier_applied: Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardPaginationDto {
    pub current_page: i64,
    pub last_page: i64,
    pub per_page: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardHistoryResponse {
    pub data: Vec<GiftCardHistoryItemDto>,
    pub pagination: GiftCardPaginationDto,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardInviteUserBriefDto {
    pub id: i64,
    pub email: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardUsageDetailDto {
    pub id: i64,
    pub code: String,
    pub template: GiftCardTemplateSummaryDto,
    pub rewards_given: Value,
    pub invite_rewards: Option<Value>,
    pub invite_user: Option<GiftCardInviteUserBriefDto>,
    pub user_level_at_use: Option<i32>,
    pub plan_id_at_use: Option<i64>,
    pub multiplier_applied: Value,
    pub notes: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct GiftCardTypesResponse {
    pub types: BTreeMap<i16, String>,
}

// =============================================================================
// Pure Eligibility, Festival Bonus & Reward Calculation Helpers
// =============================================================================

pub fn is_code_available(code: &GiftCardCode, now: DateTime<Utc>) -> bool {
    if code.status == CODE_STATUS_EXPIRED || code.status == CODE_STATUS_DISABLED {
        return false;
    }
    if let Some(exp) = code.expires_at
        && exp < now
    {
        return false;
    }
    code.usage_count < code.max_usage
}

pub fn validate_code_and_template_active(
    template: &GiftCardTemplate,
    code: &GiftCardCode,
    now: DateTime<Utc>,
) -> AppResult<()> {
    if !template.status {
        return Err(AppError::business(400, 400, "该礼品卡类型已停用"));
    }
    if !is_code_available(code, now) {
        return Err(AppError::business(
            400,
            400,
            format!("兑换码不可用：{}", code_status_name(code.status)),
        ));
    }
    Ok(())
}

/// Converts a traffic reward denominated in GB (template unit) to bytes
/// (user-row unit). Saturates instead of overflowing on absurd values.
pub fn gift_traffic_gb_to_bytes(gb: i64) -> i64 {
    gb.saturating_mul(GIFT_TRAFFIC_GB_TO_BYTES)
}

/// Converts a fractional-GB traffic reward to bytes, rounded to the
/// nearest byte. `Value::as_i64` returns `None` for JSON floats, so a
/// `transfer_enable` of `2.5` read through `as_i64` would be silently
/// dropped to 0 on redeem (O-M5) — every GB→bytes conversion must go
/// through this `f64` path instead.
pub fn gift_traffic_gb_value_to_bytes(v: &Value) -> Option<i64> {
    let gb = v.as_f64()?;
    if !gb.is_finite() {
        return None;
    }
    Some(gift_traffic_gb_to_bytes_f64(gb))
}

/// Fractional-GB → bytes with saturation on absurd values.
pub fn gift_traffic_gb_to_bytes_f64(gb: f64) -> i64 {
    if !gb.is_finite() {
        return 0;
    }
    let bytes = (gb * GIFT_TRAFFIC_GB_TO_BYTES as f64).round();
    if bytes >= i64::MAX as f64 {
        i64::MAX
    } else if bytes <= i64::MIN as f64 {
        i64::MIN
    } else {
        bytes as i64
    }
}

/// Reads an integer-valued reward that may have been stored as a JSON
/// float (e.g. a festival-scaled `transfer_enable`, or bytes written
/// back as `2.0`): `as_i64` alone returns `None` for floats, so use
/// this wherever a reward already converted to bytes is re-read.
pub fn reward_value_as_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64))
}

/// Validity days for a plan grant. The admin UI writes the validity under
/// `expire_days` ("有效天数"); the original/legacy key is `plan_validity_days`.
/// Accept either (legacy key wins when both are present and positive) so a
/// trial card created from the admin UI actually gets an expiry.
pub fn plan_grant_validity_days(rewards: &Value) -> i64 {
    rewards
        .get("plan_validity_days")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .or_else(|| rewards.get("expire_days").and_then(Value::as_i64))
        .unwrap_or(0)
}

/// Whether the granted rewards include a plan (the card binds a new subscription).
pub fn rewards_grant_plan(rewards: &Value) -> bool {
    rewards
        .get("plan_id")
        .and_then(Value::as_i64)
        .is_some_and(|v| v > 0)
}

/// Whether the granted rewards are only usable with a currently valid
/// subscription (traffic top-up / traffic reset). A card that itself grants
/// a plan is exempt: the plan it binds is the subscription.
pub fn rewards_require_active_plan(rewards: &Value) -> bool {
    if rewards_grant_plan(rewards) {
        return false;
    }
    let Some(obj) = rewards.as_object() else {
        return false;
    };
    let has_traffic = obj
        .get("transfer_enable")
        .and_then(Value::as_f64)
        .is_some_and(|v| v > 0.0);
    let has_reset = obj
        .get("reset_package")
        .and_then(gift_bool_value)
        .unwrap_or(false)
        || obj
            .get("reset_traffic")
            .and_then(gift_bool_value)
            .unwrap_or(false);
    has_traffic || has_reset
}

/// Whether the granted rewards need an existing plan record at all
/// (expiry extension only, original parity: extending a subscription
/// renews it from now, so an expired plan is acceptable here).
pub fn rewards_require_any_plan(rewards: &Value) -> bool {
    if rewards_grant_plan(rewards) {
        return false;
    }
    rewards
        .get("expire_days")
        .and_then(Value::as_i64)
        .is_some_and(|v| v > 0)
}

/// Extra user facts the eligibility check needs beyond the user row itself.
/// Built by the store layer (SQL counts) or the test harness (in-memory).
#[derive(Debug, Clone, Default)]
pub struct GiftCardEligibilityContext {
    /// Whether the user has any completed order (paid user).
    pub has_completed_order: bool,
    /// How many times this user already used this template.
    pub user_usage_count: i64,
    /// When this user last used this template.
    pub last_usage_at: Option<DateTime<Utc>>,
    /// How many users this user invited (invitees).
    pub invitee_count: i64,
    /// How many times this template has been redeemed in total.
    pub template_usage_count: i64,
}

/// Known `conditions` keys for gift card templates. Unknown keys are
/// rejected at create/update time so a typo never silently becomes "no limit".
pub const GIFT_CONDITION_KEYS: &[&str] = &[
    "group_ids",
    "plan_ids",
    "allowed_plans",
    "require_active_plan",
    "require_no_active_plan",
    "registered_after",
    "registered_before",
    "min_account_age_days",
    "max_account_age_days",
    "min_balance",
    "max_balance",
    "min_used_traffic_gb",
    "max_used_traffic_gb",
    "min_traffic_used_ratio",
    "min_invitees",
    "new_user_only",
    "new_user_max_days",
    "paid_user_only",
    "require_invite",
];

/// Known `limits` keys for gift card templates.
pub const GIFT_LIMIT_KEYS: &[&str] = &["max_use_per_user", "cooldown_hours", "max_total_uses"];

/// Known `special_config` keys for gift card templates.
pub const GIFT_SPECIAL_CONFIG_KEYS: &[&str] =
    &["start_time", "end_time", "festival_bonus", "random_rewards"];

/// Known `rewards` keys for gift card templates.
pub const GIFT_REWARD_KEYS: &[&str] = &[
    "balance",
    "transfer_enable",
    "expire_days",
    "plan_validity_days",
    "plan_id",
    "reset_package",
    "reset_traffic",
    "device_limit",
    "invite_reward_rate",
];

/// Integer-typed keys across template conditions/rewards/limits/
/// special_config (incl. mystery-pool entries). Float-typed keys
/// (`transfer_enable` GB, `invite_reward_rate`, `festival_bonus`,
/// traffic-GB conditions, ratio) are deliberately absent.
const GIFT_INTEGER_KEYS: &[&str] = &[
    "balance",
    "expire_days",
    "plan_validity_days",
    "plan_id",
    "device_limit",
    "registered_after",
    "registered_before",
    "min_account_age_days",
    "max_account_age_days",
    "min_balance",
    "max_balance",
    "min_invitees",
    "new_user_max_days",
    "max_use_per_user",
    "cooldown_hours",
    "max_total_uses",
    "start_time",
    "end_time",
    "weight",
];
const GIFT_ID_LIST_KEYS: &[&str] = &["group_ids", "plan_ids", "allowed_plans"];
const GIFT_INTEGER_REWARD_KEYS: &[&str] = &[
    "balance",
    "expire_days",
    "plan_validity_days",
    "plan_id",
    "device_limit",
];

fn normalize_integer_float(value: &mut Value, key: &str) -> Result<(), String> {
    // Round-9 A9-P2-3: imported string integers become numbers so
    // limits enforce; unparseable strings are rejected by name.
    if let Value::String(s) = value.clone() {
        return match s.trim().parse::<i64>() {
            Ok(n) => {
                *value = json!(n);
                Ok(())
            }
            Err(_) => Err(format!("{key} 须为整数，实际为 {value}")),
        };
    }
    if value.as_i64().is_some() {
        return Ok(());
    }
    if !value.is_number() {
        return Err(format!("{key} 须为整数，实际为 {value}"));
    }
    let f = value.as_f64().unwrap_or(f64::NAN);
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f < 9.223372036854776e18 {
        *value = json!(f as i64);
        Ok(())
    } else {
        Err(format!("{key} 须为整数，实际为 {value}"))
    }
}

fn normalize_integer_floats_inner(value: &mut Value) -> Result<(), String> {
    match value {
        Value::Object(obj) => {
            for (k, v) in obj.iter_mut() {
                if GIFT_INTEGER_KEYS.contains(&k.as_str()) {
                    normalize_integer_float(v, k)?;
                } else if GIFT_ID_LIST_KEYS.contains(&k.as_str()) {
                    if let Some(arr) = v.as_array_mut() {
                        for item in arr.iter_mut() {
                            normalize_integer_float(item, k)?;
                        }
                    }
                } else {
                    normalize_integer_floats_inner(v)?;
                }
            }
            Ok(())
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                normalize_integer_floats_inner(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Importer (A): normalize integer-valued floats (`10.0` -> `10`) in a
/// template JSON field; reject true fractions naming the key. Legacy
/// string-encoded JSON is handled by the caller before this.
pub fn normalize_gift_card_integer_floats(value: &mut Value) -> Result<(), String> {
    normalize_integer_floats_inner(value)
}

/// Redemption guard (B): refuse actual rewards whose integer-typed keys
/// are non-integer JSON numbers (incl. `10.0`, which `as_i64` reads as
/// absent -> silently grants 0). Called before any mutation in the
/// redeem transaction, so the code is not consumed.
pub fn validate_redeemable_rewards(actual: &Value) -> Result<(), String> {
    let Some(obj) = actual.as_object() else {
        return Err("奖励内容须为对象".to_string());
    };
    // Round-7 A7-P1-1 redeem defense: legacy/imported templates can
    // carry plan_id with no validity. Granting it would bind the
    // plan with no expiry (lifetime for a new user, swallowed for
    // an expired one). Refuse before any mutation; code unconsumed.
    if rewards_grant_plan(actual) && plan_grant_validity_days(actual) <= 0 {
        return Err("礼品卡套餐有效期配置异常，无法兑换".to_string());
    }
    // Round-9 A9-P2-3: string-typed reward values read as absent on
    // the grant path (grant 0, code consumed) -- refuse, unconsumed.
    for key in GIFT_INTEGER_REWARD_KEYS {
        if let Some(v) = obj.get(*key)
            && v.as_i64().is_none()
        {
            return Err(format!("礼品卡奖励 {key} 配置异常，无法兑换"));
        }
    }
    if let Some(v) = obj.get("transfer_enable")
        && v.as_f64().is_none_or(|f| !f.is_finite() || f <= 0.0)
    {
        return Err("礼品卡奖励 transfer_enable 配置异常，无法兑换".to_string());
    }
    // Round-10 A10-P2-3 + round-11 A11-P2-2: negative/zero
    // rewards silently granted 0 (expire/device filtered by
    // `> 0` on the grant path) while consuming the code;
    // refuse unconsumed instead. All integer reward keys.
    if obj
        .get("balance")
        .and_then(Value::as_i64)
        .is_some_and(|v| v < 0)
    {
        return Err("礼品卡奖励 balance 配置异常，无法兑换".to_string());
    }
    for key in [
        "expire_days",
        "plan_validity_days",
        "device_limit",
        "plan_id",
    ] {
        if obj.get(key).and_then(Value::as_i64).is_some_and(|v| v <= 0) {
            return Err(format!("礼品卡奖励 {key} 配置异常，无法兑换"));
        }
    }
    if obj
        .get("device_limit")
        .and_then(Value::as_i64)
        .is_some_and(|v| v > i64::from(i32::MAX))
    {
        return Err("礼品卡奖励 device_limit 配置异常，无法兑换".to_string());
    }
    for key in ["expire_days", "plan_validity_days"] {
        if obj
            .get(key)
            .and_then(Value::as_i64)
            .is_some_and(|v| v > MAX_GIFT_CARD_VALIDITY_DAYS)
        {
            return Err(format!("礼品卡奖励 {key} 配置异常，无法兑换"));
        }
    }
    for key in ["reset_package", "reset_traffic"] {
        if let Some(v) = obj.get(key)
            && gift_bool_value(v).is_none()
        {
            return Err(format!("礼品卡奖励 {key} 配置异常，无法兑换"));
        }
    }
    if let Some(v) = obj.get("invite_reward_rate")
        && parse_invite_reward_rate_bps(actual).is_none()
        && !matches!(v, Value::Number(_))
    {
        return Err("礼品卡奖励 invite_reward_rate 配置异常，无法兑换".to_string());
    }
    Ok(())
}

fn cond_int(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    // Round-9 A9-P2-3: legacy/imported string integers ("1") must
    // still ENFORCE at eligibility, not fail open. Save-time
    // validation rejects the string form for new templates.
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn require_number(obj: &Map<String, Value>, key: &str, prefix: &str) -> Result<(), String> {
    if let Some(v) = obj.get(key)
        && v.as_f64().is_none_or(|f| !f.is_finite())
    {
        return Err(format!("{prefix}{key} 须为数字"));
    }
    Ok(())
}

/// R-L1: `Value::as_i64` returns `None` for JSON floats, so a non-integer
/// number silently skips every `cond_int` range check and is later read as
/// "absent" — a fractional reward grants 0 on redeem, a fractional limit
/// enforces nothing. Integer-valued keys must reject non-integer JSON
/// numbers loudly at validation instead. Only numbers are rejected here;
/// a non-number value keeps the previous (ignored) behaviour. Note that
/// even an integer-valued float such as `10.0` is rejected: the grant path
/// reads it through `as_i64` too, so it would also be granted as 0.
fn require_integer(obj: &Map<String, Value>, key: &str, prefix: &str) -> Result<(), String> {
    // Round-9 A9-P2-3: strings/bools/null are rejected too -- they
    // read as absent at redeem and silently disable limits.
    if let Some(v) = obj.get(key)
        && v.as_i64().is_none()
    {
        return Err(format!("{prefix}{key} 须为整数"));
    }
    Ok(())
}

fn cond_num(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    // Round-8 A8-P2-5: string-typed numbers ("10") are parsed by
    // the redeem path, so validation must see them too -- reading
    // only JSON numbers let "10" skip the 0..=1 rate check.
    match obj.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Round-10 A10-P2-3: legacy/imported bool shapes ("true"/"false",
/// 1/0) must enforce/grant like real bools instead of fail-open.
/// Unparseable shapes return None (validators reject them).
pub fn gift_bool_value(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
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

fn cond_bool(obj: &Map<String, Value>, key: &str) -> bool {
    obj.get(key).and_then(gift_bool_value).unwrap_or(false)
}

fn cond_id_list(obj: &Map<String, Value>, key: &str) -> Vec<i64> {
    // Round-10 A10-P2-3: string ids (["1"]) enforce too; dropping
    // them emptied the list = unrestricted.
    obj.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| match v {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn validate_id_list(obj: &Map<String, Value>, key: &str) -> Result<(), String> {
    let Some(arr) = obj.get(key) else {
        return Ok(());
    };
    let Some(arr) = arr.as_array() else {
        return Err(format!("{key} 须为 ID 数组"));
    };
    if arr.is_empty() || arr.len() > 100 {
        return Err(format!("{key} 须包含 1 到 100 个 ID"));
    }
    if arr.iter().any(|v| v.as_i64().is_none_or(|n| n <= 0)) {
        return Err(format!("{key} 须为正整数 ID"));
    }
    Ok(())
}

fn validate_int_range(
    obj: &Map<String, Value>,
    min_key: &str,
    max_key: &str,
    min_allowed: i64,
    label: &str,
) -> Result<(), String> {
    let min = cond_int(obj, min_key);
    let max = cond_int(obj, max_key);
    if let Some(v) = min
        && v < min_allowed
    {
        return Err(format!("{label}下限不能小于 {min_allowed}"));
    }
    if let Some(v) = max
        && v < min_allowed
    {
        return Err(format!("{label}上限不能小于 {min_allowed}"));
    }
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return Err(format!("{label}下限不能大于上限"));
    }
    Ok(())
}

fn validate_num_range(
    obj: &Map<String, Value>,
    min_key: &str,
    max_key: &str,
    min_allowed: f64,
    label: &str,
) -> Result<(), String> {
    let min = cond_num(obj, min_key);
    let max = cond_num(obj, max_key);
    if let Some(v) = min
        && v < min_allowed
    {
        return Err(format!("{label}下限不能小于 {min_allowed}"));
    }
    if let Some(v) = max
        && v < min_allowed
    {
        return Err(format!("{label}上限不能小于 {min_allowed}"));
    }
    if let (Some(lo), Some(hi)) = (min, max)
        && lo > hi
    {
        return Err(format!("{label}下限不能大于上限"));
    }
    Ok(())
}

/// Validates a template `conditions` object (shape + ranges + contradictions).
/// `None` (no conditions) is valid and means "no restriction".
pub fn validate_gift_card_conditions(conditions: Option<&Value>) -> Result<(), String> {
    let Some(v) = conditions else {
        return Ok(());
    };
    let Some(obj) = v.as_object() else {
        return Err("筛选条件须为对象".to_string());
    };
    for key in obj.keys() {
        if !GIFT_CONDITION_KEYS.contains(&key.as_str()) {
            return Err(format!("未知的筛选条件: {key}"));
        }
    }
    for key in [
        "registered_after",
        "registered_before",
        "min_account_age_days",
        "max_account_age_days",
        "min_balance",
        "max_balance",
        "min_invitees",
        "new_user_max_days",
    ] {
        // R-L1 sibling: a float here used to skip the range checks below
        // and then be ignored by the eligibility check as well (fail-open).
        require_integer(obj, key, "")?;
    }
    for key in ["group_ids", "plan_ids", "allowed_plans"] {
        validate_id_list(obj, key)?;
    }
    for key in [
        "min_used_traffic_gb",
        "max_used_traffic_gb",
        "min_traffic_used_ratio",
    ] {
        require_number(obj, key, "")?;
    }
    for key in [
        "require_active_plan",
        "require_no_active_plan",
        "new_user_only",
        "paid_user_only",
        "require_invite",
    ] {
        if let Some(v) = obj.get(key)
            && !v.is_boolean()
        {
            return Err(format!("{key} 须为 true/false"));
        }
    }
    if cond_bool(obj, "require_active_plan") && cond_bool(obj, "require_no_active_plan") {
        return Err("不能同时要求有有效套餐和无有效套餐".to_string());
    }
    if let (Some(after), Some(before)) = (
        cond_int(obj, "registered_after"),
        cond_int(obj, "registered_before"),
    ) && after >= before
    {
        return Err("注册时间下限须早于上限".to_string());
    }
    validate_int_range(
        obj,
        "min_account_age_days",
        "max_account_age_days",
        0,
        "账号年龄",
    )?;
    validate_int_range(obj, "min_balance", "max_balance", 0, "余额")?;
    validate_num_range(
        obj,
        "min_used_traffic_gb",
        "max_used_traffic_gb",
        0.0,
        "已用流量",
    )?;
    if let Some(r) = cond_num(obj, "min_traffic_used_ratio")
        && !(0.0..=1.0).contains(&r)
    {
        return Err("流量使用比例须在 0 到 1 之间".to_string());
    }
    if let Some(v) = cond_int(obj, "min_invitees")
        && v < 1
    {
        return Err("邀请人数下限须至少为 1".to_string());
    }
    if let Some(v) = cond_int(obj, "new_user_max_days")
        && v < 1
    {
        return Err("新用户天数须至少为 1".to_string());
    }
    // AI-L2: cap the day count — an unbounded value reaches the panicking
    // `Duration::days` constructor at eligibility check time.
    if let Some(v) = cond_int(obj, "new_user_max_days")
        && v > MAX_GIFT_CARD_VALIDITY_DAYS
    {
        return Err(format!(
            "新用户天数须不超过 {MAX_GIFT_CARD_VALIDITY_DAYS} 天"
        ));
    }
    Ok(())
}

/// Validates a template `limits` object.
pub fn validate_gift_card_limits(limits: Option<&Value>) -> Result<(), String> {
    let Some(v) = limits else {
        return Ok(());
    };
    let Some(obj) = v.as_object() else {
        return Err("限制须为对象".to_string());
    };
    for key in obj.keys() {
        if !GIFT_LIMIT_KEYS.contains(&key.as_str()) {
            return Err(format!("未知的限制项: {key}"));
        }
    }
    for key in ["max_use_per_user", "cooldown_hours", "max_total_uses"] {
        // R-L1 sibling: a float limit used to pass validation and then
        // enforce nothing at redeem (`as_i64` → `None` → no cap).
        require_integer(obj, key, "")?;
    }
    if let Some(v) = cond_int(obj, "max_use_per_user")
        && v < 1
    {
        return Err("每人可兑换次数须至少为 1".to_string());
    }
    if let Some(v) = cond_int(obj, "cooldown_hours")
        && v < 0
    {
        return Err("兑换冷却时间不能为负数".to_string());
    }
    // AM-L1: cap the cooldown — an unbounded value reaches the
    // panicking `Duration::hours` / `DateTime + Duration`
    // constructors at the eligibility check (same class as AI-L2).
    if let Some(v) = cond_int(obj, "cooldown_hours")
        && v > MAX_GIFT_CARD_COOLDOWN_HOURS
    {
        return Err(format!(
            "兑换冷却时间须不超过 {MAX_GIFT_CARD_COOLDOWN_HOURS} 小时"
        ));
    }
    if let Some(v) = cond_int(obj, "max_total_uses")
        && v < 1
    {
        return Err("总量上限须至少为 1".to_string());
    }
    Ok(())
}

fn validate_reward_entry(obj: &Map<String, Value>, what: &str) -> Result<(), String> {
    validate_reward_entry_inner(obj, what, false)
}

/// `allow_weight` is set only for mystery-pool entries, whose `weight`
/// is pool metadata, not a reward. R1/P0-11 (F-H2): the pool path used
/// to pass the whole entry (weight included) to the plain validator,
/// so every legal pool was rejected as "未知奖励项: weight" and blind-box
/// templates could not be created or updated at all.
fn validate_reward_entry_inner(
    obj: &Map<String, Value>,
    what: &str,
    allow_weight: bool,
) -> Result<(), String> {
    for key in obj.keys() {
        if allow_weight && key == "weight" {
            continue;
        }
        if !GIFT_REWARD_KEYS.contains(&key.as_str()) {
            return Err(format!("{what}含未知奖励项: {key}"));
        }
    }
    // R-L1: reject non-integer values for the integer reward keys. A float
    // such as `balance: 10.5` used to pass validation silently (`as_i64`
    // returns `None`, so the checks below were skipped) and then grant 0
    // on redeem while the code was consumed. `transfer_enable` (GB) and
    // `invite_reward_rate` (ratio) legitimately accept floats and are
    // deliberately NOT in this list.
    for key in [
        "balance",
        "expire_days",
        "plan_validity_days",
        "plan_id",
        "device_limit",
    ] {
        require_integer(obj, key, what)?;
    }
    // Round-10 A10-P2-3: reset flags are bool-typed; a string
    // "true" saved/imported silently never reset at redeem.
    for key in ["reset_package", "reset_traffic"] {
        if let Some(v) = obj.get(key)
            && !v.is_boolean()
        {
            return Err(format!("{what}{key} 须为 true/false"));
        }
    }
    if let Some(v) = cond_int(obj, "balance")
        && v < 0
    {
        return Err(format!("{what}余额奖励不能为负数"));
    }
    require_number(obj, "transfer_enable", what)?;
    if let Some(v) = obj.get("invite_reward_rate")
        && cond_num(obj, "invite_reward_rate").is_none()
        && !matches!(v, Value::Number(_))
    {
        return Err(format!("{what}invite_reward_rate 须为数字"));
    }
    if let Some(v) = cond_num(obj, "transfer_enable")
        && v <= 0.0
    {
        return Err(format!("{what}流量奖励须大于 0"));
    }
    if let Some(v) = cond_int(obj, "expire_days")
        && v <= 0
    {
        return Err(format!("{what}有效天数须大于 0"));
    }
    // AI-L2: cap the day count — an unbounded value reaches the panicking
    // `Duration::days` / `DateTime + Duration` constructors at redeem.
    if let Some(v) = cond_int(obj, "expire_days")
        && v > MAX_GIFT_CARD_VALIDITY_DAYS
    {
        return Err(format!(
            "{what}有效天数须不超过 {MAX_GIFT_CARD_VALIDITY_DAYS} 天"
        ));
    }
    if let Some(v) = cond_int(obj, "plan_validity_days")
        && v <= 0
    {
        return Err(format!("{what}有效天数须大于 0"));
    }
    if let Some(v) = cond_int(obj, "plan_validity_days")
        && v > MAX_GIFT_CARD_VALIDITY_DAYS
    {
        return Err(format!(
            "{what}有效天数须不超过 {MAX_GIFT_CARD_VALIDITY_DAYS} 天"
        ));
    }
    if let Some(v) = cond_int(obj, "plan_id")
        && v <= 0
    {
        return Err(format!("{what}套餐 ID 须大于 0"));
    }
    // Round-7 A7-P1-1: a plan grant without validity days used to
    // save fine (only explicit <=0 was rejected) and then made a
    // new user lifetime / swallowed the card for an expired user.
    // Any entry carrying plan_id (plan card, mystery base, pool
    // item) must carry expire_days or plan_validity_days > 0.
    if cond_int(obj, "plan_id").is_some_and(|v| v > 0) {
        let validity = cond_int(obj, "plan_validity_days")
            .filter(|v| *v > 0)
            .or_else(|| cond_int(obj, "expire_days"))
            .unwrap_or(0);
        if validity <= 0 {
            return Err(format!("{what}套餐奖励须设置大于 0 的有效天数"));
        }
    }
    if let Some(v) = cond_int(obj, "device_limit")
        && v <= 0
    {
        return Err(format!("{what}设备数须大于 0"));
    }
    // AI-L1: `device_limit` is stored as i32 — a value above `i32::MAX`
    // would wrap negative in the `dev as i32` cast at redeem.
    if let Some(v) = cond_int(obj, "device_limit")
        && v > i64::from(i32::MAX)
    {
        return Err(format!("{what}设备数须不超过 {}", i32::MAX));
    }
    if let Some(v) = cond_num(obj, "invite_reward_rate")
        && !(0.0..=1.0).contains(&v)
    {
        return Err(format!("{what}邀请奖励比例须在 0 到 1 之间"));
    }
    Ok(())
}

/// Validates a template `special_config` object (festival window + mystery pool).
pub fn validate_gift_card_special_config(special: Option<&Value>) -> Result<(), String> {
    let Some(v) = special else {
        return Ok(());
    };
    let Some(obj) = v.as_object() else {
        return Err("特殊配置须为对象".to_string());
    };
    for key in obj.keys() {
        if !GIFT_SPECIAL_CONFIG_KEYS.contains(&key.as_str()) {
            return Err(format!("未知的特殊配置项: {key}"));
        }
    }
    // R-L1 sibling: a float window bound used to pass validation and then
    // be ignored by the festival-window check (`as_i64` → `None`).
    for key in ["start_time", "end_time"] {
        require_integer(obj, key, "")?;
    }
    if let (Some(start), Some(end)) = (cond_int(obj, "start_time"), cond_int(obj, "end_time"))
        && start >= end
    {
        return Err("节日加成开始时间须早于结束时间".to_string());
    }
    if obj.contains_key("festival_bonus") && cond_num(obj, "festival_bonus").is_none() {
        return Err("festival_bonus 须为数字".to_string());
    }
    if let Some(v) = cond_num(obj, "festival_bonus")
        && !(1.0..=10.0).contains(&v)
    {
        return Err("节日加成倍数须在 1 到 10 之间".to_string());
    }
    if let Some(pool) = obj.get("random_rewards") {
        let Some(pool) = pool.as_array() else {
            return Err("盲盒奖池须为数组".to_string());
        };
        if pool.is_empty() {
            return Err("盲盒奖池不能为空".to_string());
        }
        if pool.len() > MAX_GIFT_POOL_ITEMS {
            return Err(format!("盲盒奖池最多 {MAX_GIFT_POOL_ITEMS} 项"));
        }
        for (i, item) in pool.iter().enumerate() {
            let Some(item) = item.as_object() else {
                return Err(format!("盲盒奖池第 {} 项须为对象", i + 1));
            };
            require_integer(item, "weight", "")?;
            let w = item.get("weight").and_then(Value::as_i64).unwrap_or(0);
            if w <= 0 || w > MAX_GIFT_POOL_WEIGHT {
                return Err(format!(
                    "盲盒奖池第 {} 项权重须在 1 到 {MAX_GIFT_POOL_WEIGHT} 之间",
                    i + 1
                ));
            }
            validate_reward_entry_inner(item, &format!("盲盒奖池第 {} 项", i + 1), true)?;
        }
    }
    Ok(())
}

/// Validates the `rewards` of a template for its card type.
/// `special_config` is needed because mystery cards may carry their rewards
/// in the `random_rewards` pool instead of the base `rewards`.
pub fn validate_gift_card_rewards(
    card_type: i16,
    rewards: &Value,
    special_config: Option<&Value>,
) -> Result<(), String> {
    let Some(obj) = rewards.as_object() else {
        return Err("奖励内容须为对象".to_string());
    };
    validate_reward_entry(obj, "奖励内容")?;
    let has_pool = special_config
        .and_then(|v| v.as_object())
        .and_then(|o| o.get("random_rewards"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    match card_type {
        CARD_TYPE_GENERAL => {
            if cond_int(obj, "balance").is_none_or(|v| v <= 0) {
                return Err("余额卡须设置大于 0 的余额奖励".to_string());
            }
        }
        CARD_TYPE_PLAN => {
            if cond_int(obj, "plan_id").is_none_or(|v| v <= 0) {
                return Err("套餐卡须选择套餐".to_string());
            }
        }
        CARD_TYPE_MYSTERY => {
            let has_traffic = cond_num(obj, "transfer_enable").is_some_and(|v| v > 0.0);
            let has_balance = cond_int(obj, "balance").is_some_and(|v| v > 0);
            let has_plan = cond_int(obj, "plan_id").is_some_and(|v| v > 0);
            let has_expire = cond_int(obj, "expire_days").is_some_and(|v| v > 0);
            if !has_traffic && !has_balance && !has_plan && !has_expire && !has_pool {
                return Err("盲盒卡须设置基础奖励或盲盒奖池".to_string());
            }
        }
        CARD_TYPE_RESET => {
            if !cond_bool(obj, "reset_traffic") && !cond_bool(obj, "reset_package") {
                return Err("清零卡须开启流量清零".to_string());
            }
        }
        _ => return Err("无效的礼品卡类型".to_string()),
    }
    Ok(())
}

/// Human-readable lines describing a template's `conditions`, for the user
/// to see before redeeming (shown on the check preview). Empty = no restriction.
pub fn gift_card_condition_lines(conditions: Option<&Value>) -> Vec<String> {
    let Some(obj) = conditions.and_then(Value::as_object) else {
        return vec![];
    };
    let mut lines = vec![];
    if !cond_id_list(obj, "group_ids").is_empty() {
        lines.push("仅限指定权限组兑换".to_string());
    }
    let plan_ids = cond_id_list(obj, "plan_ids");
    let allowed = cond_id_list(obj, "allowed_plans");
    if !plan_ids.is_empty() || !allowed.is_empty() {
        lines.push("仅限指定套餐兑换".to_string());
    }
    if cond_bool(obj, "require_active_plan") {
        lines.push("需要拥有有效订阅套餐".to_string());
    }
    if cond_bool(obj, "require_no_active_plan") {
        lines.push("仅限无有效订阅的用户兑换".to_string());
    }
    if let Some(after) = cond_int(obj, "registered_after") {
        lines.push(format!(
            "仅限 {} 之后注册的用户兑换",
            format_unix_date(after)
        ));
    }
    if let Some(before) = cond_int(obj, "registered_before") {
        lines.push(format!(
            "仅限 {} 之前注册的用户兑换",
            format_unix_date(before)
        ));
    }
    if let Some(v) = cond_int(obj, "min_account_age_days") {
        lines.push(format!("账号年龄需满 {v} 天"));
    }
    if let Some(v) = cond_int(obj, "max_account_age_days") {
        lines.push(format!("账号年龄不超过 {v} 天"));
    }
    if let Some(v) = cond_int(obj, "min_balance") {
        lines.push(format!("余额需满 ¥{}", cents_to_yuan(v)));
    }
    if let Some(v) = cond_int(obj, "max_balance") {
        lines.push(format!("余额不超过 ¥{}", cents_to_yuan(v)));
    }
    if let Some(v) = cond_num(obj, "min_used_traffic_gb") {
        lines.push(format!("已用流量需满 {} GB", format_gb(v)));
    }
    if let Some(v) = cond_num(obj, "max_used_traffic_gb") {
        lines.push(format!("已用流量不超过 {} GB", format_gb(v)));
    }
    if let Some(v) = cond_num(obj, "min_traffic_used_ratio") {
        lines.push(format!("流量使用比例需达到 {}%", (v * 100.0).round()));
    }
    if let Some(v) = cond_int(obj, "min_invitees") {
        lines.push(format!("需邀请至少 {v} 人"));
    }
    if cond_bool(obj, "new_user_only") {
        let days = cond_int(obj, "new_user_max_days").unwrap_or(7);
        lines.push(format!("仅限新用户（注册 {days} 天内）兑换"));
    }
    if cond_bool(obj, "paid_user_only") {
        lines.push("仅限已付费用户兑换".to_string());
    }
    if cond_bool(obj, "require_invite") {
        lines.push("仅限受邀用户兑换".to_string());
    }
    lines
}

/// Formats a unix timestamp as a Shanghai calendar date for display
/// (gift-card eligibility rules show "仅限 YYYY-MM-DD 之后/之前注册").
fn format_unix_date(ts: i64) -> String {
    DateTime::from_timestamp(ts, 0)
        .map(|d| d.with_timezone(&CST).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn cents_to_yuan(cents: i64) -> String {
    if cents % 100 == 0 {
        format!("{}", cents / 100)
    } else {
        format!("{:.2}", cents as f64 / 100.0)
    }
}

fn format_gb(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Round-11 A11-P2-2: redeem-time shape gate for stored dirty
/// templates (pre-round-10 imports / direct DB rows that were
/// already enabled). Eligibility readers fail open on
/// unparseable shapes (`paid_user_only: "yes"` -> false,
/// `group_ids: "1"` -> unrestricted, `max_use_per_user: 1.5`
/// -> no cap, mixed ID lists drop bad elements). Any present
/// key that cannot be parsed in redeem semantics refuses the
/// redeem (code unconsumed) instead of silently not enforcing.
/// Parseable legacy shapes ("true", ["1"], "1") still enforce
/// and pass, matching round-10.
/// Round-13 A13-P2-3: one pool-shape gate for both pool
/// locations (special_config and the legacy rewards fallback).
fn validate_redeemable_pool(pool: &Value) -> Result<(), String> {
    let Some(pool) = pool.as_array() else {
        return Err("pool".to_string());
    };
    if pool.is_empty() || pool.len() > MAX_GIFT_POOL_ITEMS {
        return Err("pool".to_string());
    }
    for item in pool {
        let Some(entry) = item.as_object() else {
            return Err("pool".to_string());
        };
        if entry
            .get("weight")
            .and_then(Value::as_i64)
            .is_none_or(|w| w <= 0 || w > MAX_GIFT_POOL_WEIGHT)
        {
            return Err("pool".to_string());
        }
        for key in entry.keys() {
            if key != "weight" && !GIFT_REWARD_KEYS.contains(&key.as_str()) {
                return Err("pool".to_string());
            }
        }
        validate_redeemable_rewards(item)?;
    }
    Ok(())
}

pub fn validate_redeemable_template_shape(template: &GiftCardTemplate) -> Result<(), String> {
    let bad = |what: &str| format!("礼品卡{what}配置异常，无法兑换");
    if let Some(conds) = &template.conditions {
        let Some(obj) = conds.0.as_object() else {
            return Err(bad("筛选条件"));
        };
        for key in obj.keys() {
            if !GIFT_CONDITION_KEYS.contains(&key.as_str()) {
                return Err(bad("筛选条件"));
            }
        }
        for key in [
            "require_active_plan",
            "require_no_active_plan",
            "new_user_only",
            "paid_user_only",
            "require_invite",
        ] {
            if let Some(v) = obj.get(key)
                && gift_bool_value(v).is_none()
            {
                return Err(bad("筛选条件"));
            }
        }
        for key in GIFT_ID_LIST_KEYS {
            if let Some(v) = obj.get(*key) {
                let Some(arr) = v.as_array() else {
                    return Err(bad("筛选条件"));
                };
                if arr.is_empty() || arr.len() > 100 {
                    return Err(bad("筛选条件"));
                }
                for item in arr {
                    let parsed = match item {
                        Value::Number(n) => n.as_i64(),
                        Value::String(s) => s.trim().parse::<i64>().ok(),
                        _ => None,
                    };
                    if parsed.is_none_or(|n| n <= 0) {
                        return Err(bad("筛选条件"));
                    }
                }
            }
        }
        for key in [
            "registered_after",
            "registered_before",
            "min_account_age_days",
            "max_account_age_days",
            "min_balance",
            "max_balance",
            "min_invitees",
            "new_user_max_days",
        ] {
            if obj.contains_key(key) && cond_int(obj, key).is_none() {
                return Err(bad("筛选条件"));
            }
        }
        for key in [
            "min_used_traffic_gb",
            "max_used_traffic_gb",
            "min_traffic_used_ratio",
        ] {
            if obj.contains_key(key) && cond_num(obj, key).is_none_or(|f| !f.is_finite()) {
                return Err(bad("筛选条件"));
            }
        }
        // A附带②: mirror the save-side ranges, not just parseability.
        let int_pair_bad = |lo: &str, hi: &str| {
            cond_int(obj, lo).is_some_and(|v| v < 0)
                || cond_int(obj, hi).is_some_and(|v| v < 0)
                || matches!((cond_int(obj, lo), cond_int(obj, hi)), (Some(a), Some(b)) if a > b)
        };
        if int_pair_bad("min_account_age_days", "max_account_age_days")
            || int_pair_bad("min_balance", "max_balance")
            || matches!(
                (cond_int(obj, "registered_after"), cond_int(obj, "registered_before")),
                (Some(a), Some(b)) if a >= b
            )
            || cond_num(obj, "min_used_traffic_gb").is_some_and(|v| v < 0.0)
            || cond_num(obj, "max_used_traffic_gb").is_some_and(|v| v < 0.0)
            || matches!(
                (cond_num(obj, "min_used_traffic_gb"), cond_num(obj, "max_used_traffic_gb")),
                (Some(a), Some(b)) if a > b
            )
            || cond_num(obj, "min_traffic_used_ratio").is_some_and(|v| !(0.0..=1.0).contains(&v))
            || cond_int(obj, "min_invitees").is_some_and(|v| v < 1)
            || cond_int(obj, "new_user_max_days")
                .is_some_and(|v| !(1..=MAX_GIFT_CARD_VALIDITY_DAYS).contains(&v))
            || (cond_bool(obj, "require_active_plan") && cond_bool(obj, "require_no_active_plan"))
        {
            return Err(bad("筛选条件"));
        }
    }
    if let Some(limits) = &template.limits {
        let Some(obj) = limits.0.as_object() else {
            return Err(bad("限制"));
        };
        for key in obj.keys() {
            if !GIFT_LIMIT_KEYS.contains(&key.as_str()) {
                return Err(bad("限制"));
            }
        }
        for key in GIFT_LIMIT_KEYS {
            if obj.contains_key(*key) && cond_int(obj, key).is_none() {
                return Err(bad("限制"));
            }
        }
        if cond_int(obj, "max_use_per_user").is_some_and(|v| v < 1)
            || cond_int(obj, "max_total_uses").is_some_and(|v| v < 1)
            || cond_int(obj, "cooldown_hours")
                .is_some_and(|v| !(0..=MAX_GIFT_CARD_COOLDOWN_HOURS).contains(&v))
        {
            return Err(bad("限制"));
        }
    }
    if let Some(special) = &template.special_config {
        let Some(obj) = special.0.as_object() else {
            return Err(bad("特殊配置"));
        };
        for key in obj.keys() {
            if !GIFT_SPECIAL_CONFIG_KEYS.contains(&key.as_str()) {
                return Err(bad("特殊配置"));
            }
        }
        for key in ["start_time", "end_time"] {
            if obj.contains_key(key) && cond_int(obj, key).is_none() {
                return Err(bad("特殊配置"));
            }
        }
        if obj.contains_key("festival_bonus")
            && cond_num(obj, "festival_bonus")
                .is_none_or(|f| !f.is_finite() || !(1.0..=10.0).contains(&f))
        {
            return Err(bad("特殊配置"));
        }
        if matches!(
            (cond_int(obj, "start_time"), cond_int(obj, "end_time")),
            (Some(a), Some(b)) if a >= b
        ) {
            return Err(bad("特殊配置"));
        }
        if let Some(pool) = obj.get("random_rewards") {
            validate_redeemable_pool(pool).map_err(|_| bad("特殊配置"))?;
        }
    }
    // Base rewards: known keys only, redeemable values. (An
    // empty base is legal for mystery-pool cards.)
    let Some(rewards) = template.rewards.0.as_object() else {
        return Err(bad("奖励"));
    };
    for key in rewards.keys() {
        if key != "random_rewards" && !GIFT_REWARD_KEYS.contains(&key.as_str()) {
            return Err(bad("奖励"));
        }
    }
    // Round-13 A13-P2-3: the legacy rewards.random_rewards pool
    // calculate_actual_rewards still draws from gets the SAME
    // shape gate as the special_config pool (weight/pool caps,
    // entry keys, redeemable values). Before this, dirty legacy
    // entries were silently skipped or refused only when drawn,
    // so preview and redeem diverged by lottery. Kept (not
    // deleted) because live-template dependence on the legacy
    // location is unconfirmed; valid legacy pools still draw.
    if let Some(pool) = rewards.get("random_rewards") {
        validate_redeemable_pool(pool).map_err(|_| bad("奖励"))?;
    }
    if !rewards.is_empty() {
        validate_redeemable_rewards(&template.rewards.0)?;
    }
    Ok(())
}

/// Evaluates user eligibility (`GiftCardTemplate::checkUserConditions` + `checkUsageLimit`).
/// Every condition is ANDed; an absent/empty condition means "no restriction".
/// Each failure returns a specific reason (shown to the user), not a generic one.
pub fn check_gift_card_eligibility(
    template: &GiftCardTemplate,
    user: &User,
    ctx: &GiftCardEligibilityContext,
    now: DateTime<Utc>,
) -> (bool, Option<String>) {
    // Banned accounts cannot redeem anything (defense in depth: the auth
    // layer normally blocks them, but a token issued before the ban must
    // not help, and the redeem transaction reads the live row).
    if user.banned {
        return (false, Some("您的账号已被封禁，无法兑换礼品卡".to_string()));
    }
    // Round-11 A11-P2-2: dirty stored template shapes refuse
    // here (check preview + redeem share this path), code
    // unconsumed, instead of fail-open eligibility.
    if let Err(reason) = validate_redeemable_template_shape(template) {
        return (false, Some(reason));
    }

    if template.card_type == CARD_TYPE_PLAN && user.is_active(now) {
        return (false, Some("您不满足此礼品卡的使用条件".to_string()));
    }

    // Plan-dependent rewards need a currently valid subscription. The old
    // code only checked this for GENERAL cards and only tested that a
    // plan_id existed, so traffic top-up cards (type 3 in the admin UI)
    // could be redeemed by users with no plan or an expired plan.
    let rewards = &template.rewards.0;
    if rewards_require_active_plan(rewards) && !user.is_active(now) {
        return (false, Some("此礼品卡需要您拥有有效的订阅套餐".to_string()));
    }
    // Expiry extension only needs an existing plan record (original parity).
    if rewards_require_any_plan(rewards) && user.plan_id.is_none() {
        return (false, Some("您不满足此礼品卡的使用条件".to_string()));
    }

    // Fine-grained template conditions (all ANDed; absent/empty = unlimited).
    // Each failure returns its own reason so the user sees exactly which
    // requirement they miss.
    if let Some(ref conds) = template.conditions
        && let Some(obj) = conds.0.as_object()
    {
        // Permission groups: the user's plan group must be listed.
        let groups = cond_id_list(obj, "group_ids");
        if !groups.is_empty() && user.group_id.is_none_or(|g| !groups.contains(&g)) {
            return (false, Some("此礼品卡仅限指定权限组兑换".to_string()));
        }

        // Current plan: `plan_ids` (new) or legacy `allowed_plans`. Unlike the
        // old code, a plan-less user fails here: "specified plan" implies
        // having one.
        let mut plans = cond_id_list(obj, "plan_ids");
        plans.extend(cond_id_list(obj, "allowed_plans"));
        if !plans.is_empty() && user.plan_id.is_none_or(|p| !plans.contains(&p)) {
            return (false, Some("此礼品卡仅限指定套餐兑换".to_string()));
        }

        // Plan validity as a condition (the traffic-top-up rule from the
        // reward-based fallback can also be expressed this way, but the
        // fallback stays for templates without conditions — no regression).
        if cond_bool(obj, "require_active_plan") && !user.is_active(now) {
            return (false, Some("此礼品卡需要您拥有有效的订阅套餐".to_string()));
        }
        if cond_bool(obj, "require_no_active_plan") && user.is_active(now) {
            return (false, Some("此礼品卡仅限无有效订阅的用户兑换".to_string()));
        }

        // Registration time window (absolute unix seconds).
        if let Some(after) = cond_int(obj, "registered_after")
            && user.created_at.timestamp() < after
        {
            return (
                false,
                Some("此礼品卡仅限指定时间段内注册的用户兑换".to_string()),
            );
        }
        if let Some(before) = cond_int(obj, "registered_before")
            && user.created_at.timestamp() >= before
        {
            return (
                false,
                Some("此礼品卡仅限指定时间段内注册的用户兑换".to_string()),
            );
        }

        // Account age (relative to now, in days).
        let age_days = (now - user.created_at).num_days();
        if let Some(min) = cond_int(obj, "min_account_age_days")
            && age_days < min
        {
            return (false, Some(format!("此礼品卡要求账号年龄满 {min} 天")));
        }
        if let Some(max) = cond_int(obj, "max_account_age_days")
            && age_days > max
        {
            return (false, Some(format!("此礼品卡要求账号年龄不超过 {max} 天")));
        }

        // Balance range (cents).
        if let Some(min) = cond_int(obj, "min_balance")
            && user.balance < min
        {
            return (false, Some("您的余额不符合此礼品卡的要求".to_string()));
        }
        if let Some(max) = cond_int(obj, "max_balance")
            && user.balance > max
        {
            return (false, Some("您的余额不符合此礼品卡的要求".to_string()));
        }

        // Traffic usage: total used bytes (u + d) in GB, and used/quota ratio.
        let used_bytes = user.u.saturating_add(user.d);
        let used_gb = used_bytes as f64 / GIFT_TRAFFIC_GB_TO_BYTES as f64;
        if let Some(min) = cond_num(obj, "min_used_traffic_gb")
            && used_gb < min
        {
            return (
                false,
                Some("您的流量使用情况不符合此礼品卡的要求".to_string()),
            );
        }
        if let Some(max) = cond_num(obj, "max_used_traffic_gb")
            && used_gb > max
        {
            return (
                false,
                Some("您的流量使用情况不符合此礼品卡的要求".to_string()),
            );
        }
        if let Some(min_ratio) = cond_num(obj, "min_traffic_used_ratio") {
            let ratio = if user.transfer_enable > 0 {
                used_bytes as f64 / user.transfer_enable as f64
            } else if used_bytes > 0 {
                f64::INFINITY
            } else {
                0.0
            };
            if ratio < min_ratio {
                return (
                    false,
                    Some("您的流量使用情况不符合此礼品卡的要求".to_string()),
                );
            }
        }

        // Invitees.
        if let Some(min) = cond_int(obj, "min_invitees")
            && ctx.invitee_count < min
        {
            return (
                false,
                Some(format!(
                    "邀请人数不足，无法兑换此礼品卡（需要邀请至少 {min} 人）"
                )),
            );
        }

        // New user (registered within N days).
        if cond_bool(obj, "new_user_only") {
            let max_days = cond_int(obj, "new_user_max_days").unwrap_or(7);
            // AI-L2: checked arithmetic — a legacy template can carry an
            // absurd `new_user_max_days` (the migration importer bypasses
            // validation); `Duration::days` panics out of range and
            // `DateTime - Duration` panics on underflow. An
            // unrepresentable window means every real user counts as new.
            let window_start = Duration::try_days(max_days)
                .and_then(|d| now.checked_sub_signed(d))
                .unwrap_or(DateTime::<Utc>::MIN_UTC);
            if user.created_at < window_start {
                return (false, Some("此礼品卡仅限新用户兑换".to_string()));
            }
        }

        if cond_bool(obj, "paid_user_only") && !ctx.has_completed_order {
            return (false, Some("此礼品卡仅限已付费用户兑换".to_string()));
        }

        if cond_bool(obj, "require_invite") && user.invite_user_id.is_none() {
            return (false, Some("此礼品卡仅限受邀用户兑换".to_string()));
        }
    }

    if let Some(ref limits) = template.limits
        && let Some(obj) = limits.0.as_object()
    {
        if let Some(max_use) = cond_int(obj, "max_use_per_user")
            && ctx.user_usage_count >= max_use
        {
            return (false, Some("您已达到此礼品卡的使用限制".to_string()));
        }
        if let Some(max_total) = cond_int(obj, "max_total_uses")
            && ctx.template_usage_count >= max_total
        {
            return (false, Some("此礼品卡已被兑完".to_string()));
        }
        if let Some(cooldown_hours) = cond_int(obj, "cooldown_hours")
            && let Some(last) = ctx.last_usage_at
        {
            // AM-L1: checked arithmetic — a legacy template (the
            // migration importer bypasses validation) can carry an
            // absurd `cooldown_hours`; `Duration::hours` panics out
            // of range and `DateTime + Duration` panics on overflow.
            // An unrepresentable cooldown end means the cooldown
            // cannot have expired, so it is treated as still active
            // (fail-closed) rather than panicking.
            let cooling_down = match Duration::try_hours(cooldown_hours)
                .and_then(|d| last.checked_add_signed(d))
            {
                Some(until) => now < until,
                None => true,
            };
            if cooling_down {
                return (false, Some("您已达到此礼品卡的使用限制".to_string()));
            }
        }
    }

    (true, None)
}

/// Computes festival multiplier in basis points (`10000` = `1.00x`) without floating-point drift.
pub fn compute_festival_bonus_bps(template: &GiftCardTemplate, now: DateTime<Utc>) -> i32 {
    let Some(ref special) = template.special_config else {
        return 10_000;
    };
    let Some(obj) = special.0.as_object() else {
        return 10_000;
    };
    let Some(start) = obj.get("start_time").and_then(Value::as_i64) else {
        return 10_000;
    };
    let Some(end) = obj.get("end_time").and_then(Value::as_i64) else {
        return 10_000;
    };
    let ts = now.timestamp();
    if ts < start || ts > end {
        return 10_000;
    }
    // Round-8 A8-P2-5: redeem-side cap too (legacy/imported rows):
    // bonus never exceeds 10x, never negative.
    let bps = match obj.get("festival_bonus") {
        Some(Value::Number(n)) => parse_decimal_to_bps(&n.to_string(), 10_000),
        Some(Value::String(s)) => parse_decimal_to_bps(s, 10_000),
        _ => 10_000,
    };
    bps.clamp(0, 100_000) as i32
}

/// Formats basis points (`10000` = `1.0`) cleanly as JSON number for `multiplier_applied`.
pub fn format_bps_as_json(bps: i32) -> Value {
    let whole = bps / 10_000;
    let frac = (bps % 10_000).abs();
    if frac == 0 {
        Value::from(whole)
    } else {
        let s = format!("{whole}.{frac:04}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string();
        serde_json::from_str::<Value>(&s).unwrap_or_else(|_| Value::from(whole))
    }
}

/// Calculates actual rewards (mystery box weighted draw + festival bonus in integer bps).
pub fn calculate_actual_rewards(template: &GiftCardTemplate, now: DateTime<Utc>) -> (Value, i32) {
    let mut actual = template.rewards.0.as_object().cloned().unwrap_or_default();

    // O-M1: the blind-box pool lives in `template.special_config`
    // (`random_rewards`, written + validated there by the admin UI),
    // NOT in `template.rewards` — the old read here never found a pool,
    // so every mystery card paid only its base reward. `rewards` is
    // kept as a legacy fallback only.
    let pool_items: Option<Vec<Value>> = template
        .special_config
        .as_ref()
        .and_then(|s| s.0.get("random_rewards"))
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| {
            actual
                .get("random_rewards")
                .and_then(Value::as_array)
                .cloned()
        });

    if template.card_type == CARD_TYPE_MYSTERY
        && let Some(items) = pool_items
    {
        // A12-P2-3 belt-and-braces: i128 sum so even a legacy pool
        // past the caps cannot panic; pick in i128 space.
        let total_weight: i128 = items
            .iter()
            .filter_map(|item| item.get("weight").and_then(Value::as_i64))
            .filter(|&w| w > 0)
            .map(i128::from)
            .sum();
        if total_weight > 0 {
            let pick: i128 = rand::rng().random_range(1..=total_weight);
            let mut acc: i128 = 0;
            for item in &items {
                let w = item.get("weight").and_then(Value::as_i64).unwrap_or(0);
                if w <= 0 {
                    continue;
                }
                acc += i128::from(w);
                if pick <= acc {
                    if let Some(obj) = item.as_object() {
                        for (k, v) in obj {
                            if k != "weight" {
                                actual.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    break;
                }
            }
        }
    }

    // The pool definition itself is not a reward: never leak
    // random_rewards into preview/usage actual_rewards.
    actual.remove("random_rewards");

    let bonus_bps = compute_festival_bonus_bps(template, now);
    if bonus_bps > 10_000 {
        let scalable_keys = [
            "balance",
            "transfer_enable",
            "device_limit",
            "expire_days",
            "plan_validity_days",
        ];
        for key in scalable_keys {
            // O-M5: `transfer_enable` is GB and may be fractional (2.5);
            // `as_i64` would return None for the float and skip the
            // scaling entirely, so scale it on the f64 path and keep the
            // (possibly fractional) GB value for the GB→bytes conversion.
            if key == "transfer_enable" {
                if let Some(gb) = actual.get(key).and_then(Value::as_f64)
                    && gb > 0.0
                {
                    let scaled = gb * f64::from(bonus_bps) / 10_000.0;
                    actual.insert(key.to_string(), json!(scaled));
                }
                continue;
            }
            if let Some(v) = actual.get(key).and_then(Value::as_i64)
                && v > 0
            {
                // Saturating, never wrapping (A8-P2-5); validity
                // stays inside the redeemable cap.
                let mut scaled = i64::try_from((i128::from(v) * i128::from(bonus_bps)) / 10_000)
                    .unwrap_or(i64::MAX);
                if matches!(key, "expire_days" | "plan_validity_days") {
                    scaled = scaled.min(MAX_GIFT_CARD_VALIDITY_DAYS);
                }
                actual.insert(key.to_string(), json!(scaled));
            }
        }
    }

    (Value::Object(actual), bonus_bps)
}

/// Parses `invite_reward_rate` (e.g. `0.2` or `"0.2"`) into basis points (`2000` = `20%`).
pub fn parse_invite_reward_rate_bps(rewards: &Value) -> Option<i64> {
    let val = rewards.get("invite_reward_rate")?;
    let bps = match val {
        Value::Number(n) => parse_decimal_str_scaled(&n.to_string(), 4),
        Value::String(s) => parse_decimal_str_scaled(s, 4),
        _ => None,
    }?;
    // Round-8 A8-P2-5: redeem-side cap 100% (legacy/imported rows
    // with rate > 1 must not amplify inviter rewards).
    Some(bps.clamp(0, 10_000))
}

pub fn mask_gift_code(code: &str) -> String {
    let prefix: String = code.chars().take(8).collect();
    format!("{prefix}****")
}

pub fn mask_email_short(email: &str) -> String {
    let prefix: String = email.chars().take(3).collect();
    format!("{prefix}***@***")
}

// =============================================================================
// Store Trait & PostgreSQL Implementation (`SELECT ... FOR UPDATE`)
// =============================================================================

pub struct GiftCardCheckSnapshot {
    pub code: GiftCardCode,
    pub template: GiftCardTemplate,
    pub user: User,
    pub has_completed_order: bool,
    pub user_usage_count: i64,
    pub last_usage_at: Option<DateTime<Utc>>,
    pub invitee_count: i64,
    pub template_usage_count: i64,
    pub reward_plan: Option<Plan>,
}

pub struct GiftCardUsageRow {
    pub usage: GiftCardUsage,
    pub code: Option<GiftCardCode>,
    pub template: Option<GiftCardTemplate>,
    pub invite_user: Option<User>,
}

pub trait GiftCardStore: Send + Sync {
    fn load_check_snapshot(
        &self,
        user_id: i64,
        code: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardCheckSnapshot>>;

    fn redeem_tx(
        &self,
        user_id: i64,
        code: String,
        ip_address: Option<String>,
        user_agent: Option<String>,
        system_reset_method: i16,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<GiftCardRedeemResponse>>;

    fn list_user_history(
        &self,
        user_id: i64,
        page: i64,
        per_page: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageRow>, i64)>>;

    fn find_user_usage_detail(
        &self,
        user_id: i64,
        usage_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<GiftCardUsageRow>>>;
}

/// Production PostgreSQL `GiftCardStore` with strict `SELECT ... FOR UPDATE` row locking.
pub struct PgGiftCardStore {
    db: PgPool,
}

impl PgGiftCardStore {
    pub fn new(db: PgPool) -> Self {
        Self { db }
    }
}

/// Round-20 A20-P2-2 (`round20_gift_invite_recheck`): one redeem
/// attempt; `Ok(None)` = retry (the invite relation moved under
/// the pre-read, so the usage INSERT / invite reward would write
/// an inviter row never locked in id order), `Ok(Some(x))` =
/// final. Code/template locks are re-taken per attempt; nothing
/// is written before the recheck point.
#[allow(clippy::too_many_arguments)]
async fn redeem_once_round20(
    db: &PgPool,
    user_id: i64,
    code_str: &str,
    ip_address: Option<String>,
    user_agent: Option<String>,
    system_reset_method: i16,
    now: DateTime<Utc>,
) -> AppResult<Option<GiftCardRedeemResponse>> {
    let mut tx = db.begin().await?;
    // Round-22 A22-P2-1 (`round22_money_graph_lock`):
    crate::services::money_graph_lock_round22(&mut tx).await?;

    // Global lock order: v2_gift_card_code -> v2_gift_card_template -> v2_user (ordered by id ASC)
    let code: GiftCardCode =
        sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE code = $1 FOR UPDATE")
            .bind(code_str)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "兑换码不存在"))?;

    let template: GiftCardTemplate =
        sqlx::query_as("SELECT * FROM v2_gift_card_template WHERE id = $1 FOR UPDATE")
            .bind(code.template_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| AppError::business(400, 400, "该礼品卡类型不存在"))?;

    // Round-19 A19-P2-1 (`round19_gift_plan_key_share`):
    // the plan grant UPDATE writes user.plan_id (and
    // group_id), whose FK checks take FOR KEY SHARE on
    // the plan/group rows. Taking those KEY SHARE
    // locks AFTER the user FOR UPDATE locks formed a
    // ring with assign/create/open (plan FOR UPDATE ->
    // user). Pre-lock every candidate grant plan (base
    // rewards + mystery pool) and its group in id
    // order BEFORE any user lock, aligning with the
    // global plan -> user order. KEY SHARE is
    // compatible with other KEY SHARE holders
    // (clawback) and blocks only FOR UPDATE.
    {
        let mut candidate_plan_ids: Vec<i64> = Vec::new();
        if let Some(pid) = template.rewards.0.get("plan_id").and_then(Value::as_i64) {
            candidate_plan_ids.push(pid);
        }
        for pool in [
            template
                .special_config
                .as_ref()
                .and_then(|c| c.0.get("random_rewards"))
                .and_then(Value::as_array),
            template
                .rewards
                .0
                .get("random_rewards")
                .and_then(Value::as_array),
        ]
        .into_iter()
        .flatten()
        {
            for item in pool {
                if let Some(pid) = item.get("plan_id").and_then(Value::as_i64) {
                    candidate_plan_ids.push(pid);
                }
            }
        }
        candidate_plan_ids.sort_unstable();
        candidate_plan_ids.dedup();
        let mut candidate_group_ids: Vec<i64> = Vec::new();
        for pid in candidate_plan_ids {
            let group_id: Option<Option<i64>> =
                sqlx::query_scalar("SELECT group_id FROM v2_plan WHERE id = $1 FOR KEY SHARE")
                    .bind(pid)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(Some(gid)) = group_id {
                candidate_group_ids.push(gid);
            }
        }
        candidate_group_ids.sort_unstable();
        candidate_group_ids.dedup();
        for gid in candidate_group_ids {
            let _: Option<i64> =
                sqlx::query_scalar("SELECT id FROM v2_server_group WHERE id = $1 FOR KEY SHARE")
                    .bind(gid)
                    .fetch_optional(&mut *tx)
                    .await?;
        }
    }

    // Round-6 V3 (A6-L7): pre-lock redeemer + inviter in
    // id order -- mutual inviters redeeming concurrently
    // otherwise deadlock (each holds self, wants other).
    let inviter_id: Option<i64> =
        sqlx::query_scalar("SELECT invite_user_id FROM v2_user WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let mut lock_ids = vec![user_id];
    if let Some(inv) = inviter_id
        && inv != user_id
    {
        lock_ids.push(inv);
    }
    lock_ids.sort_unstable();
    for lid in lock_ids {
        let _: Option<i64> = sqlx::query_scalar("SELECT id FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(lid)
            .fetch_optional(&mut *tx)
            .await?;
    }
    let mut user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::business(400, 400, "用户信息未提供"))?;
    if user.invite_user_id != inviter_id {
        // Round-20 A20-P2-2 (`round20_gift_invite_recheck`):
        // invite relation moved under the pre-read (admin edit
        // between pre-read and user lock). The usage INSERT and
        // invite reward would write/lock a new inviter never
        // taken in id order -- retry the whole transaction
        // before any write.
        tx.rollback().await?;
        return Ok(None);
    }

    validate_code_and_template_active(&template, &code, now)?;

    let has_completed_order: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v2_order o WHERE o.user_id = $1 AND o.status IN (3, 4) \
         AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id))",
    )
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;

    let user_usage_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE template_id = $1 AND user_id = $2",
    )
    .bind(template.id)
    .bind(user.id)
    .fetch_one(&mut *tx)
    .await?;

    let last_usage_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        r#"
        SELECT created_at FROM v2_gift_card_usage
        WHERE template_id = $1 AND user_id = $2
        ORDER BY created_at DESC LIMIT 1
        "#,
    )
    .bind(template.id)
    .bind(user.id)
    .fetch_optional(&mut *tx)
    .await?;

    let invitee_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::bigint FROM v2_user WHERE invite_user_id = $1")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;

    let template_usage_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE template_id = $1",
    )
    .bind(template.id)
    .fetch_one(&mut *tx)
    .await?;

    let (can_redeem, reason) = check_gift_card_eligibility(
        &template,
        &user,
        &GiftCardEligibilityContext {
            has_completed_order,
            user_usage_count,
            last_usage_at,
            invitee_count,
            template_usage_count,
        },
        now,
    );
    if !can_redeem {
        return Err(AppError::business(
            400,
            400,
            reason.unwrap_or_else(|| "您不满足此礼品卡的使用条件".to_string()),
        ));
    }

    let (mut actual_rewards, multiplier_bps) = calculate_actual_rewards(&template, now);

    // B guard: a legacy/imported float reward would grant 0 while
    // consuming the code. Refuse before any mutation.
    validate_redeemable_rewards(&actual_rewards).map_err(|e| AppError::business(400, 400, e))?;

    // Re-validate against the ACTUAL rewards: a mystery-box draw can
    // add plan-dependent rewards that the template-level check above
    // never saw (e.g. a drawn traffic top-up for a plan-less user).
    if rewards_require_active_plan(&actual_rewards) && !user.is_active(now) {
        return Err(AppError::business(
            400,
            400,
            "此礼品卡需要您拥有有效的订阅套餐",
        ));
    }
    if rewards_require_any_plan(&actual_rewards) && user.plan_id.is_none() {
        return Err(AppError::business(400, 400, "您不满足此礼品卡的使用条件"));
    }

    // Traffic rewards are denominated in GB in templates; the user
    // row stores bytes. Convert once here so the credited amount,
    // the inviter share and the stored record all agree (the check
    // preview intentionally stays in GB for display).
    if let Some(bytes) = actual_rewards
        .get("transfer_enable")
        .and_then(gift_traffic_gb_value_to_bytes)
    {
        actual_rewards["transfer_enable"] = json!(bytes);
    }

    // Apply rewards to user.
    //
    // Audit pass 2 M-4 (#10): the plan grant MUST come first so it
    // sets the base `transfer_enable`/`device_limit` and the
    // additive rewards below apply on top. Previously the additives
    // ran first and the plan grant overwrote them with the plan's
    // base values, silently dropping the card's traffic/device bonus
    // whenever a plan was granted on the same card.
    // R2/P1-1: balance reward repays balance_debt first.
    let mut balance_debt: i64 =
        sqlx::query_scalar("SELECT balance_debt FROM v2_user WHERE id = $1")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    if let Some(bal) = actual_rewards.get("balance").and_then(Value::as_i64)
        && bal > 0
    {
        (user.balance, balance_debt) =
            crate::services::order::credit_balance_math(user.balance, balance_debt, bal);
    }
    // Audit pass 2 M-3 (#9): a lifetime user (`expired_at` NULL) must
    // never be written an expiry. Capture lifetime state BEFORE the
    // plan grant mutates the row.
    // Round-7 A7-P1-1: a NEW user (no plan, no expiry) is
    // not lifetime -- treating expired_at NULL alone as
    // lifetime skipped writing the granted expiry entirely.
    let was_lifetime = user.plan_id.is_some() && user.expired_at.is_none();
    let pre_grant_plan_id = user.plan_id;
    if let Some(plan_id) = actual_rewards.get("plan_id").and_then(Value::as_i64) {
        let maybe_plan: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
            .bind(plan_id)
            .fetch_optional(&mut *tx)
            .await?;
        // A plan grant that points at a missing plan must fail
        // loudly: silently succeeding while binding nothing is
        // exactly the "redeem succeeded but no subscription" bug.
        let Some(plan) = maybe_plan else {
            return Err(AppError::business(400, 400, "礼品卡套餐不存在，无法兑换"));
        };
        user.plan_id = Some(plan.id);
        user.group_id = plan.group_id;
        user.transfer_enable = plan_transfer_to_bytes(plan.transfer_enable);
        user.speed_limit = plan.speed_limit;
        user.device_limit = plan.device_limit;
        let validity_days = plan_grant_validity_days(&actual_rewards);
        // #9 (defensive): an already-lifetime user keeps lifetime —
        // a plan grant must not convert lifetime into N days.
        if validity_days > 0 && !was_lifetime {
            let base = user.expired_at.unwrap_or(now).max(now);
            // AI-L2: checked arithmetic — a legacy template (the
            // migration importer bypasses validation) can carry an
            // absurd day count; `Duration::days` and `DateTime +
            // Duration` both panic out of range instead of
            // erroring, so fail the redeem loudly instead.
            let delta = Duration::try_days(validity_days)
                .ok_or_else(|| AppError::business(400, 400, "礼品卡有效期超出范围，无法兑换"))?;
            let new_expiry = base
                .checked_add_signed(delta)
                .ok_or_else(|| AppError::business(400, 400, "礼品卡有效期超出范围，无法兑换"))?;
            user.expired_at = Some(new_expiry);
        }
    } else if let Some(days) = actual_rewards.get("expire_days").and_then(Value::as_i64)
        && days > 0
    {
        // #9: a lifetime user skips this branch entirely — writing
        // `now + days` would irreversibly destroy lifetime with no
        // record of the old value.
        if user.expired_at.is_some() {
            let base = user.expired_at.unwrap_or(now).max(now);
            // AI-L2: checked arithmetic, same as the plan-grant
            // branch above — fail loudly instead of panicking.
            let delta = Duration::try_days(days)
                .ok_or_else(|| AppError::business(400, 400, "礼品卡有效期超出范围，无法兑换"))?;
            let new_expiry = base
                .checked_add_signed(delta)
                .ok_or_else(|| AppError::business(400, 400, "礼品卡有效期超出范围，无法兑换"))?;
            user.expired_at = Some(new_expiry);
        }
    }
    if let Some(tf) = actual_rewards
        .get("transfer_enable")
        .and_then(reward_value_as_i64)
        && tf > 0
    {
        user.transfer_enable = user.transfer_enable.saturating_add(tf);
    }
    if let Some(dev) = actual_rewards.get("device_limit").and_then(Value::as_i64)
        && dev > 0
    {
        // AI-L1: checked conversion — `dev as i32` wraps above
        // `i32::MAX` and `saturating_add` would then *reduce* the
        // user's limit. A legacy template can carry such a value
        // (the importer bypasses validation), so fail loudly.
        let add = i32::try_from(dev)
            .map_err(|_| AppError::business(400, 400, "礼品卡设备数奖励超出范围，无法兑换"))?;
        user.device_limit = Some(user.device_limit.unwrap_or(0).saturating_add(add));
    }
    let wants_reset = actual_rewards
        .get("reset_package")
        .and_then(gift_bool_value)
        .unwrap_or(false)
        || actual_rewards
            .get("reset_traffic")
            .and_then(gift_bool_value)
            .unwrap_or(false);
    // The reset uses the PRE-grant plan (unchanged behavior — the
    // reset timing follows the subscription the traffic belongs to).
    if wants_reset && let Some(curr_pid) = pre_grant_plan_id {
        let curr_plan: Option<Plan> = sqlx::query_as("SELECT * FROM v2_plan WHERE id = $1")
            .bind(curr_pid)
            .fetch_optional(&mut *tx)
            .await?;
        reset_user_traffic_in_tx(
            &mut tx,
            &mut user,
            curr_plan.as_ref(),
            system_reset_method,
            SOURCE_GIFT_CARD,
            now,
        )
        .await?;
    }

    let user_level_at_use: Option<i32> = if let Some(pid) = user.plan_id {
        sqlx::query_scalar("SELECT sort FROM v2_plan WHERE id = $1")
            .bind(pid)
            .fetch_optional(&mut *tx)
            .await?
            .flatten()
    } else {
        None
    };

    sqlx::query(
        r#"
        UPDATE v2_user
        SET balance = $1,
            balance_debt = $2,
            u = $3,
            d = $4,
            transfer_enable = $5,
            plan_id = $6,
            group_id = $7,
            expired_at = $8,
            speed_limit = $9,
            device_limit = $10,
            next_reset_at = $11,
            last_reset_at = $12,
            reset_count = $13,
            updated_at = $14
        WHERE id = $15
        "#,
    )
    .bind(user.balance)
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
    .bind(user.last_reset_at)
    .bind(user.reset_count)
    .bind(now)
    .bind(user.id)
    .execute(&mut *tx)
    .await?;

    // Optional invite rewards for inviter (avoid self-deadlock if invite_user_id == user.id)
    let mut invite_rewards: Option<Value> = None;
    if let Some(inviter_id) = user.invite_user_id
        && inviter_id != user.id
        && let Some(rate_bps) = parse_invite_reward_rate_bps(&actual_rewards)
        && rate_bps > 0
    {
        let maybe_inviter: Option<User> =
            sqlx::query_as("SELECT * FROM v2_user WHERE id = $1 FOR UPDATE")
                .bind(inviter_id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(mut inviter) = maybe_inviter {
            let mut inv_map = Map::new();
            let mut inviter_balance_debt: i64 =
                sqlx::query_scalar("SELECT balance_debt FROM v2_user WHERE id = $1")
                    .bind(inviter.id)
                    .fetch_one(&mut *tx)
                    .await?;
            if let Some(bal) = actual_rewards.get("balance").and_then(Value::as_i64)
                && bal > 0
            {
                let inv_bal = ((i128::from(bal) * i128::from(rate_bps)) / 10_000) as i64;
                if inv_bal > 0 {
                    // R2/P1-1: inviter reward repays debt first.
                    let inv_debt: i64 =
                        sqlx::query_scalar("SELECT balance_debt FROM v2_user WHERE id = $1")
                            .bind(inviter.id)
                            .fetch_one(&mut *tx)
                            .await?;
                    let (nb, nd) = crate::services::order::credit_balance_math(
                        inviter.balance,
                        inv_debt,
                        inv_bal,
                    );
                    inviter.balance = nb;
                    inviter_balance_debt = nd;
                    inv_map.insert("balance".to_string(), json!(inv_bal));
                }
            }
            if let Some(tf) = actual_rewards
                .get("transfer_enable")
                .and_then(reward_value_as_i64)
                && tf > 0
            {
                let inv_tf = ((i128::from(tf) * i128::from(rate_bps)) / 10_000) as i64;
                if inv_tf > 0 {
                    inviter.transfer_enable = inviter.transfer_enable.saturating_add(inv_tf);
                    inv_map.insert("transfer_enable".to_string(), json!(inv_tf));
                }
            }
            if !inv_map.is_empty() {
                sqlx::query(
                    r#"
                    UPDATE v2_user
                    SET balance = $1, balance_debt = $2,
                        transfer_enable = $3, updated_at = $4
                    WHERE id = $5
                    "#,
                )
                .bind(inviter.balance)
                .bind(inviter_balance_debt)
                .bind(inviter.transfer_enable)
                .bind(now)
                .bind(inviter.id)
                .execute(&mut *tx)
                .await?;
                invite_rewards = Some(Value::Object(inv_map));
            }
        }
    }

    let actual_rewards_for_code = if template.card_type == CARD_TYPE_MYSTERY {
        Some(Json(actual_rewards.clone()))
    } else {
        code.actual_rewards.clone()
    };

    let code_upd = sqlx::query(
        r#"
        UPDATE v2_gift_card_code
        SET status = $1,
            user_id = $2,
            used_at = $3,
            usage_count = usage_count + 1,
            actual_rewards = $4,
            updated_at = $3
        WHERE id = $5 AND usage_count < max_usage
        "#,
    )
    .bind(CODE_STATUS_USED)
    .bind(user.id)
    .bind(now)
    .bind(actual_rewards_for_code)
    .bind(code.id)
    .execute(&mut *tx)
    .await?;

    if code_upd.rows_affected() != 1 {
        return Err(AppError::business(400, 400, "兑换码不可用：已使用"));
    }

    sqlx::query(
        r#"
        INSERT INTO v2_gift_card_usage (
            code_id, template_id, user_id, invite_user_id,
            rewards_given, invite_rewards, user_level_at_use,
            plan_id_at_use, multiplier_bps, ip_address, user_agent, notes, created_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, NULL, $12)
        "#,
    )
    .bind(code.id)
    .bind(template.id)
    .bind(user.id)
    .bind(user.invite_user_id)
    .bind(Json(actual_rewards.clone()))
    .bind(invite_rewards.clone().map(Json))
    .bind(user_level_at_use)
    .bind(user.plan_id)
    .bind(multiplier_bps)
    .bind(ip_address.as_deref())
    .bind(user_agent.as_deref())
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(Some(GiftCardRedeemResponse {
        message: "兑换成功！".to_string(),
        rewards: actual_rewards,
        invite_rewards,
        template_name: template.name,
    }))
}

impl GiftCardStore for PgGiftCardStore {
    fn load_check_snapshot(
        &self,
        user_id: i64,
        code_str: &str,
    ) -> BoxFuture<'_, AppResult<GiftCardCheckSnapshot>> {
        let code_str = code_str.to_string();
        Box::pin(async move {
            let code: GiftCardCode =
                sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE code = $1")
                    .bind(&code_str)
                    .fetch_optional(&self.db)
                    .await?
                    .ok_or_else(|| AppError::business(400, 400, "兑换码不存在"))?;

            let template: GiftCardTemplate =
                sqlx::query_as("SELECT * FROM v2_gift_card_template WHERE id = $1")
                    .bind(code.template_id)
                    .fetch_optional(&self.db)
                    .await?
                    .ok_or_else(|| AppError::business(400, 400, "该礼品卡类型不存在"))?;

            let user: User = sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                .bind(user_id)
                .fetch_optional(&self.db)
                .await?
                .ok_or_else(|| AppError::business(400, 400, "用户信息未提供"))?;

            let has_completed_order: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM v2_order o WHERE o.user_id = $1 AND o.status IN (3, 4) \
                 AND NOT EXISTS (SELECT 1 FROM v2_order_clawback c WHERE c.order_id = o.id))",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let user_usage_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE template_id = $1 AND user_id = $2",
            )
            .bind(template.id)
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let last_usage_at: Option<DateTime<Utc>> = sqlx::query_scalar(
                r#"
                SELECT created_at FROM v2_gift_card_usage
                WHERE template_id = $1 AND user_id = $2
                ORDER BY created_at DESC LIMIT 1
                "#,
            )
            .bind(template.id)
            .bind(user_id)
            .fetch_optional(&self.db)
            .await?;

            let invitee_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_user WHERE invite_user_id = $1",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let template_usage_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE template_id = $1",
            )
            .bind(template.id)
            .fetch_one(&self.db)
            .await?;

            let reward_plan = if template.card_type == CARD_TYPE_PLAN
                && let Some(pid) = template.rewards.0.get("plan_id").and_then(Value::as_i64)
            {
                sqlx::query_as::<_, Plan>("SELECT * FROM v2_plan WHERE id = $1")
                    .bind(pid)
                    .fetch_optional(&self.db)
                    .await?
            } else {
                None
            };

            Ok(GiftCardCheckSnapshot {
                code,
                template,
                user,
                has_completed_order,
                user_usage_count,
                last_usage_at,
                invitee_count,
                template_usage_count,
                reward_plan,
            })
        })
    }

    fn redeem_tx(
        &self,
        user_id: i64,
        code_str: String,
        ip_address: Option<String>,
        user_agent: Option<String>,
        system_reset_method: i16,
        now: DateTime<Utc>,
    ) -> BoxFuture<'_, AppResult<GiftCardRedeemResponse>> {
        let db = self.db.clone();
        Box::pin(async move {
            // Round-20 A20-P2-2: bounded whole-transaction retry
            // when the invite relation moves under the pre-read.
            for _ in 0..5 {
                if let Some(done) = redeem_once_round20(
                    &db,
                    user_id,
                    &code_str,
                    ip_address.clone(),
                    user_agent.clone(),
                    system_reset_method,
                    now,
                )
                .await?
                {
                    return Ok(done);
                }
            }
            Err(AppError::business(400, 400, "邀请关系刚变更，请重试"))
        })
    }

    fn list_user_history(
        &self,
        user_id: i64,
        page: i64,
        per_page: i64,
    ) -> BoxFuture<'_, AppResult<(Vec<GiftCardUsageRow>, i64)>> {
        Box::pin(async move {
            let total: i64 = sqlx::query_scalar(
                "SELECT COUNT(*)::bigint FROM v2_gift_card_usage WHERE user_id = $1",
            )
            .bind(user_id)
            .fetch_one(&self.db)
            .await?;

            let safe_per_page = per_page.clamp(1, 200);
            let offset = page.max(1).saturating_sub(1).saturating_mul(safe_per_page);
            let usages: Vec<GiftCardUsage> = sqlx::query_as(
                r#"
                SELECT * FROM v2_gift_card_usage
                WHERE user_id = $1
                ORDER BY created_at DESC, id DESC
                LIMIT $2 OFFSET $3
                "#,
            )
            .bind(user_id)
            .bind(safe_per_page)
            .bind(offset)
            .fetch_all(&self.db)
            .await?;

            if usages.is_empty() {
                return Ok((Vec::new(), total));
            }

            let mut code_ids: Vec<i64> = usages.iter().map(|u| u.code_id).collect();
            code_ids.sort_unstable();
            code_ids.dedup();
            let codes: Vec<GiftCardCode> =
                sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE id = ANY($1)")
                    .bind(&code_ids)
                    .fetch_all(&self.db)
                    .await?;
            let code_map: std::collections::HashMap<i64, GiftCardCode> =
                codes.into_iter().map(|c| (c.id, c)).collect();

            let mut template_ids: Vec<i64> = usages.iter().map(|u| u.template_id).collect();
            template_ids.sort_unstable();
            template_ids.dedup();
            let templates: Vec<GiftCardTemplate> =
                sqlx::query_as("SELECT * FROM v2_gift_card_template WHERE id = ANY($1)")
                    .bind(&template_ids)
                    .fetch_all(&self.db)
                    .await?;
            let template_map: std::collections::HashMap<i64, GiftCardTemplate> =
                templates.into_iter().map(|t| (t.id, t)).collect();

            let mut out = Vec::with_capacity(usages.len());
            for usage in usages {
                let code = code_map.get(&usage.code_id).cloned();
                let template = template_map.get(&usage.template_id).cloned();
                out.push(GiftCardUsageRow {
                    usage,
                    code,
                    template,
                    invite_user: None,
                });
            }
            Ok((out, total))
        })
    }

    fn find_user_usage_detail(
        &self,
        user_id: i64,
        usage_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<GiftCardUsageRow>>> {
        Box::pin(async move {
            let Some(usage): Option<GiftCardUsage> =
                sqlx::query_as("SELECT * FROM v2_gift_card_usage WHERE user_id = $1 AND id = $2")
                    .bind(user_id)
                    .bind(usage_id)
                    .fetch_optional(&self.db)
                    .await?
            else {
                return Ok(None);
            };

            let code: Option<GiftCardCode> =
                sqlx::query_as("SELECT * FROM v2_gift_card_code WHERE id = $1")
                    .bind(usage.code_id)
                    .fetch_optional(&self.db)
                    .await?;
            let template: Option<GiftCardTemplate> =
                sqlx::query_as("SELECT * FROM v2_gift_card_template WHERE id = $1")
                    .bind(usage.template_id)
                    .fetch_optional(&self.db)
                    .await?;
            let invite_user: Option<User> = if let Some(inv_id) = usage.invite_user_id {
                sqlx::query_as("SELECT * FROM v2_user WHERE id = $1")
                    .bind(inv_id)
                    .fetch_optional(&self.db)
                    .await?
            } else {
                None
            };

            Ok(Some(GiftCardUsageRow {
                usage,
                code,
                template,
                invite_user,
            }))
        })
    }
}

// =============================================================================
// GiftCardService
// =============================================================================

#[derive(Clone)]
pub struct GiftCardService {
    settings: SettingService,
    store: Arc<dyn GiftCardStore>,
}

impl GiftCardService {
    pub fn new(settings: SettingService, store: Arc<dyn GiftCardStore>) -> Self {
        Self { settings, store }
    }

    pub fn from_pg(db: PgPool, settings: SettingService) -> Self {
        Self::new(settings, Arc::new(PgGiftCardStore::new(db)))
    }

    /// Implements `V1\User\GiftCardController@check`.
    pub async fn check(&self, user_id: i64, raw_code: &str) -> AppResult<GiftCardCheckResponse> {
        let code = raw_code.trim();
        if code.is_empty() {
            return Err(AppError::validation("请输入兑换码"));
        }
        let now = Utc::now();
        let snap = self.store.load_check_snapshot(user_id, code).await?;
        validate_code_and_template_active(&snap.template, &snap.code, now)?;

        let (can_redeem, reason) = check_gift_card_eligibility(
            &snap.template,
            &snap.user,
            &GiftCardEligibilityContext {
                has_completed_order: snap.has_completed_order,
                user_usage_count: snap.user_usage_count,
                last_usage_at: snap.last_usage_at,
                invitee_count: snap.invitee_count,
                template_usage_count: snap.template_usage_count,
            },
            now,
        );
        let (reward_preview, _) = calculate_actual_rewards(&snap.template, now);
        let conditions = gift_card_condition_lines(snap.template.conditions.as_ref().map(|c| &c.0));
        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;

        let code_info = GiftCardCodeInfoDto {
            code: snap.code.code,
            template: GiftCardTemplateSummaryDto {
                name: snap.template.name,
                description: snap.template.description,
                card_type: snap.template.card_type,
                type_name: card_type_name(snap.template.card_type).to_string(),
                icon: snap.template.icon,
                background_image: snap.template.background_image,
                theme_color: snap.template.theme_color,
            },
            status: snap.code.status,
            status_name: code_status_name(snap.code.status).to_string(),
            expires_at: snap.code.expires_at.map(|t| t.timestamp()),
            usage_count: snap.code.usage_count,
            max_usage: snap.code.max_usage,
            plan_info: snap
                .reward_plan
                .as_ref()
                .map(|p| Box::new(format_public_plan(p, system_reset))),
        };

        Ok(GiftCardCheckResponse {
            code_info,
            reward_preview,
            can_redeem,
            reason,
            conditions,
        })
    }

    /// Implements `V1\User\GiftCardController@redeem`.
    pub async fn redeem(
        &self,
        user_id: i64,
        raw_code: &str,
        ip_address: Option<String>,
        user_agent: Option<String>,
    ) -> AppResult<GiftCardRedeemResponse> {
        let code = raw_code.trim();
        let len = code.chars().count();
        if !(8..=32).contains(&len) {
            return Err(AppError::validation(if len < 8 {
                "兑换码长度不能少于8位"
            } else {
                "兑换码长度不能超过32位"
            }));
        }
        let system_reset = self.settings.get_i64("reset_traffic_method", 1).await? as i16;
        self.store
            .redeem_tx(
                user_id,
                code.to_string(),
                ip_address,
                user_agent,
                system_reset,
                Utc::now(),
            )
            .await
    }

    /// Implements `V1\User\GiftCardController@history`.
    pub async fn history(
        &self,
        user_id: i64,
        page: i64,
        per_page: i64,
    ) -> AppResult<GiftCardHistoryResponse> {
        let safe_page = page.max(1);
        let safe_per_page = per_page.clamp(1, 100);
        let (rows, total) = self
            .store
            .list_user_history(user_id, safe_page, safe_per_page)
            .await?;

        let data = rows
            .into_iter()
            .map(|r| {
                let tmpl_type = r.template.as_ref().map(|t| t.card_type).unwrap_or(0);
                GiftCardHistoryItemDto {
                    id: r.usage.id,
                    code: r
                        .code
                        .as_ref()
                        .map(|c| mask_gift_code(&c.code))
                        .unwrap_or_default(),
                    template_name: r
                        .template
                        .as_ref()
                        .map(|t| t.name.clone())
                        .unwrap_or_default(),
                    template_type: tmpl_type,
                    template_type_name: card_type_name(tmpl_type).to_string(),
                    rewards_given: r.usage.rewards_given.0,
                    invite_rewards: r.usage.invite_rewards.map(|j| j.0),
                    multiplier_applied: format_bps_as_json(r.usage.multiplier_bps),
                    created_at: r.usage.created_at.timestamp(),
                }
            })
            .collect();

        let last_page = ((total + safe_per_page - 1) / safe_per_page).max(1);
        Ok(GiftCardHistoryResponse {
            data,
            pagination: GiftCardPaginationDto {
                current_page: safe_page,
                last_page,
                per_page: safe_per_page,
                total,
            },
        })
    }

    /// Implements `V1\User\GiftCardController@detail`.
    pub async fn detail(&self, user_id: i64, usage_id: i64) -> AppResult<GiftCardUsageDetailDto> {
        let row = self
            .store
            .find_user_usage_detail(user_id, usage_id)
            .await?
            .ok_or_else(|| AppError::NotFound("记录不存在".to_string()))?;

        let tmpl = row.template.as_ref();
        let tmpl_type = tmpl.map(|t| t.card_type).unwrap_or(0);

        Ok(GiftCardUsageDetailDto {
            id: row.usage.id,
            code: row.code.map(|c| c.code).unwrap_or_default(),
            template: GiftCardTemplateSummaryDto {
                name: tmpl.map(|t| t.name.clone()).unwrap_or_default(),
                description: tmpl.and_then(|t| t.description.clone()),
                card_type: tmpl_type,
                type_name: card_type_name(tmpl_type).to_string(),
                icon: tmpl.and_then(|t| t.icon.clone()),
                background_image: None,
                theme_color: tmpl
                    .map(|t| t.theme_color.clone())
                    .unwrap_or_else(|| "#1890ff".to_string()),
            },
            rewards_given: row.usage.rewards_given.0,
            invite_rewards: row.usage.invite_rewards.map(|j| j.0),
            invite_user: row.invite_user.map(|u| GiftCardInviteUserBriefDto {
                id: u.id,
                email: mask_email_short(&u.email),
            }),
            user_level_at_use: row.usage.user_level_at_use,
            plan_id_at_use: row.usage.plan_id_at_use,
            multiplier_applied: format_bps_as_json(row.usage.multiplier_bps),
            notes: row.usage.notes,
            created_at: row.usage.created_at.timestamp(),
        })
    }

    /// Implements `V1\User\GiftCardController@types`.
    pub fn types(&self) -> GiftCardTypesResponse {
        GiftCardTypesResponse {
            types: card_type_map(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    fn test_user() -> User {
        User {
            id: 7,
            invite_user_id: None,
            parent_id: None,
            telegram_id: None,
            email: "user@example.com".to_string(),
            password: "x".to_string(),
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
            uuid: uuid::Uuid::new_v4(),
            group_id: None,
            plan_id: None,
            speed_limit: None,
            device_limit: None,
            online_count: 0,
            last_online_at: None,
            remind_expire: false,
            remind_traffic: false,
            token: "tok".to_string(),
            expired_at: None,
            next_reset_at: None,
            last_reset_at: None,
            reset_count: 0,
            remarks: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn test_template(card_type: i16, rewards: Value) -> GiftCardTemplate {
        GiftCardTemplate {
            id: 1,
            name: "test".to_string(),
            description: None,
            card_type,
            status: true,
            conditions: None,
            rewards: Json(rewards),
            limits: None,
            special_config: None,
            icon: None,
            background_image: None,
            theme_color: "#1890ff".to_string(),
            sort: 1,
            admin_id: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn mystery_weight_caps_round12() {
        // A12-P2-3: save validator + shape gate cap weight/pool;
        // calculation survives legacy overflow weights.
        let pool = json!({"random_rewards": [
            {"weight": i64::MAX, "balance": 1},
            {"weight": i64::MAX, "balance": 2}
        ]});
        assert!(validate_gift_card_special_config(Some(&pool)).is_err());
        let mut tpl = test_template(CARD_TYPE_MYSTERY, json!({}));
        tpl.special_config = Some(Json(pool));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        // i128 sum: no panic even bypassing the gates.
        let (rewards, _) = calculate_actual_rewards(&tpl, Utc::now());
        assert!(rewards.get("balance").is_some());
        let ok_pool = json!({"random_rewards": [{"weight": 1_000_000, "balance": 1}]});
        assert!(validate_gift_card_special_config(Some(&ok_pool)).is_ok());
        // A附带②: shape ranges mirror save ranges.
        let mut tpl = test_template(CARD_TYPE_GENERAL, json!({"balance": 100}));
        tpl.conditions = Some(Json(json!({"min_invitees": 0})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.conditions = Some(Json(json!({"min_traffic_used_ratio": 2.0})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.conditions = None;
        tpl.special_config = Some(Json(json!({"festival_bonus": 99.0})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
    }

    #[test]
    fn legacy_rewards_pool_shape_gate_round13() {
        // A13-P2-3: rewards.random_rewards gets the special-pool
        // gate; a valid legacy pool still draws and the pool key
        // does not leak into actual rewards.
        for dirty in [
            json!({"random_rewards": [{"weight": 0, "balance": 1}]}),
            json!({"random_rewards": [{"weight": "1", "balance": 1}]}),
            json!({"random_rewards": [{"weight": 1, "balance": -5}]}),
            json!({"random_rewards": [{"weight": 1, "bogus": 1}]}),
            json!({"random_rewards": []}),
            json!({"random_rewards": {"weight": 1}}),
        ] {
            let tpl = test_template(CARD_TYPE_MYSTERY, dirty);
            assert!(validate_redeemable_template_shape(&tpl).is_err());
        }
        let tpl = test_template(
            CARD_TYPE_MYSTERY,
            json!({"balance": 10,
                   "random_rewards": [{"weight": 1, "balance": 99}]}),
        );
        assert!(validate_redeemable_template_shape(&tpl).is_ok());
        let (actual, _) = calculate_actual_rewards(&tpl, Utc::now());
        assert_eq!(actual["balance"], 99);
        assert!(actual.get("random_rewards").is_none());
    }

    #[test]
    fn redeemable_template_shape_dirty_legacy_round11() {
        // A11-P2-2: unparseable present keys refuse; parseable
        // legacy shapes pass.
        let mut tpl = test_template(CARD_TYPE_GENERAL, json!({"balance": 100}));
        assert!(validate_redeemable_template_shape(&tpl).is_ok());
        tpl.conditions = Some(Json(json!({"paid_user_only": "yes"})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.conditions = Some(Json(json!({"paid_user_only": "true"})));
        assert!(validate_redeemable_template_shape(&tpl).is_ok());
        tpl.conditions = Some(Json(json!({"group_ids": "1"})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.conditions = Some(Json(json!({"group_ids": ["1", "x"]})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.conditions = Some(Json(json!({"group_ids": ["1", 2]})));
        assert!(validate_redeemable_template_shape(&tpl).is_ok());
        tpl.conditions = None;
        tpl.limits = Some(Json(json!({"max_use_per_user": 1.5})));
        assert!(validate_redeemable_template_shape(&tpl).is_err());
        tpl.limits = Some(Json(json!({"max_use_per_user": "1"})));
        assert!(validate_redeemable_template_shape(&tpl).is_ok());
        tpl.limits = None;
        // Negative expire/device no longer silently grant 0.
        assert!(validate_redeemable_rewards(&json!({"balance": 100, "expire_days": -30})).is_err());
        assert!(validate_redeemable_rewards(&json!({"balance": 100, "device_limit": -1})).is_err());
        assert!(validate_redeemable_rewards(&json!({"balance": 100, "expire_days": 30})).is_ok());
    }

    fn eligible(
        template: &GiftCardTemplate,
        user: &User,
        now: DateTime<Utc>,
    ) -> (bool, Option<String>) {
        eligible_ctx(template, user, &GiftCardEligibilityContext::default(), now)
    }

    fn eligible_ctx(
        template: &GiftCardTemplate,
        user: &User,
        ctx: &GiftCardEligibilityContext,
        now: DateTime<Utc>,
    ) -> (bool, Option<String>) {
        check_gift_card_eligibility(template, user, ctx, now)
    }

    fn cond_template(card_type: i16, rewards: Value, conditions: Value) -> GiftCardTemplate {
        let mut t = test_template(card_type, rewards);
        t.conditions = Some(Json(conditions));
        t
    }

    fn limits_template(card_type: i16, rewards: Value, limits: Value) -> GiftCardTemplate {
        let mut t = test_template(card_type, rewards);
        t.limits = Some(Json(limits));
        t
    }

    #[test]
    fn traffic_top_up_requires_active_plan() {
        let now = Utc::now();
        let traffic = test_template(CARD_TYPE_MYSTERY, json!({"transfer_enable": 10}));

        // No plan at all -> reject (the live gap: type-3 cards skipped the check).
        let user = test_user();
        let (ok, reason) = eligible(&traffic, &user, now);
        assert!(!ok, "no-plan user must not redeem a traffic top-up");
        assert!(reason.unwrap().contains("有效"));

        // Expired plan -> reject (plan_id present but expired).
        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now - ChronoDuration::days(5));
        let (ok, _) = eligible(&traffic, &user, now);
        assert!(!ok, "expired-plan user must not redeem a traffic top-up");

        // Active plan -> pass.
        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, _) = eligible(&traffic, &user, now);
        assert!(ok, "active-plan user must redeem a traffic top-up");

        // Long-term plan (NULL expiry) -> pass.
        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = None;
        let (ok, _) = eligible(&traffic, &user, now);
        assert!(ok, "permanent-plan user must redeem a traffic top-up");
    }

    #[test]
    fn banned_user_cannot_redeem_anything() {
        let now = Utc::now();
        let balance = test_template(CARD_TYPE_GENERAL, json!({"balance": 1000}));
        let mut user = test_user();
        user.banned = true;
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, reason) = eligible(&balance, &user, now);
        assert!(!ok, "banned user must not redeem even a balance card");
        assert!(reason.unwrap().contains("封禁"));
    }

    #[test]
    fn plan_trial_card_rules() {
        let now = Utc::now();
        let trial = test_template(CARD_TYPE_PLAN, json!({"plan_id": 10, "expire_days": 30}));

        // No plan -> pass (the trial binds a new subscription).
        let user = test_user();
        let (ok, _) = eligible(&trial, &user, now);
        assert!(ok, "plan-less user must redeem a trial card");

        // Already active -> reject.
        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, _) = eligible(&trial, &user, now);
        assert!(!ok, "active-plan user must not redeem a trial card");
    }

    #[test]
    fn expire_days_extension_needs_a_plan_record() {
        let now = Utc::now();
        let ext = test_template(CARD_TYPE_GENERAL, json!({"expire_days": 30}));

        // No plan at all -> reject (nothing to extend).
        let user = test_user();
        let (ok, _) = eligible(&ext, &user, now);
        assert!(!ok, "plan-less user must not redeem an extension-only card");

        // Expired plan -> pass (extension renews from now, original parity).
        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now - ChronoDuration::days(5));
        let (ok, _) = eligible(&ext, &user, now);
        assert!(ok, "expired-plan user may extend via gift card");
    }

    #[test]
    fn balance_card_needs_no_plan() {
        let now = Utc::now();
        let balance = test_template(CARD_TYPE_GENERAL, json!({"balance": 1000}));
        let user = test_user();
        let (ok, _) = eligible(&balance, &user, now);
        assert!(ok, "balance card must redeem for a plan-less user");
    }

    #[test]
    fn plan_grant_validity_days_accepts_both_keys() {
        assert_eq!(
            plan_grant_validity_days(&json!({"plan_id": 10, "expire_days": 30})),
            30,
            "admin UI writes expire_days"
        );
        assert_eq!(
            plan_grant_validity_days(&json!({"plan_id": 10, "plan_validity_days": 7})),
            7,
            "legacy key still works"
        );
        assert_eq!(
            plan_grant_validity_days(
                &json!({"plan_id": 10, "plan_validity_days": 7, "expire_days": 30})
            ),
            7,
            "legacy key wins when both present"
        );
        assert_eq!(
            plan_grant_validity_days(&json!({"plan_id": 10})),
            0,
            "no validity key means no expiry change"
        );
    }

    #[test]
    fn traffic_gb_converts_to_bytes() {
        assert_eq!(gift_traffic_gb_to_bytes(10), 10 * 1_073_741_824);
        assert_eq!(gift_traffic_gb_to_bytes(0), 0);
    }

    #[test]
    fn reset_card_requires_active_plan() {
        let now = Utc::now();
        let reset = test_template(CARD_TYPE_RESET, json!({"reset_traffic": true}));

        let user = test_user();
        let (ok, _) = eligible(&reset, &user, now);
        assert!(!ok, "plan-less user must not redeem a traffic reset card");

        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, _) = eligible(&reset, &user, now);
        assert!(ok, "active-plan user must redeem a traffic reset card");
    }

    #[test]
    fn conditions_group_and_plan() {
        let now = Utc::now();
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"group_ids": [1, 2], "plan_ids": [10]}),
        );

        // Wrong group -> specific reason.
        let mut user = test_user();
        user.group_id = Some(3);
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("权限组"));

        // Right group, wrong plan -> specific reason.
        let mut user = test_user();
        user.group_id = Some(1);
        user.plan_id = Some(20);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("套餐"));

        // Plan-less user fails plan_ids (old allowed_plans skipped them).
        let mut user = test_user();
        user.group_id = Some(1);
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(!ok, "plan-less user must fail a plan_ids condition");

        // Both match -> pass.
        let mut user = test_user();
        user.group_id = Some(2);
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(ok);

        // Legacy allowed_plans behaves the same.
        let legacy = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"allowed_plans": [10]}),
        );
        let user = test_user();
        let (ok, _) = eligible(&legacy, &user, now);
        assert!(!ok, "legacy allowed_plans must also reject plan-less users");
    }

    #[test]
    fn conditions_require_active_or_no_plan() {
        let now = Utc::now();
        let need_active = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"require_active_plan": true}),
        );
        let need_none = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"require_no_active_plan": true}),
        );

        let user = test_user();
        let (ok, reason) = eligible(&need_active, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("有效"));

        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now - ChronoDuration::days(1));
        let (ok, _) = eligible(&need_active, &user, now);
        assert!(!ok, "expired plan is not an active plan");

        let mut user = test_user();
        user.plan_id = Some(10);
        user.expired_at = Some(now + ChronoDuration::days(30));
        let (ok, _) = eligible(&need_active, &user, now);
        assert!(ok);
        let (ok, reason) = eligible(&need_none, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("无有效订阅"));

        let user = test_user();
        let (ok, _) = eligible(&need_none, &user, now);
        assert!(ok, "plan-less user passes require_no_active_plan");
    }

    #[test]
    fn conditions_registration_and_age() {
        let now = Utc::now();
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({
                "registered_after": (now - ChronoDuration::days(100)).timestamp(),
                "registered_before": (now - ChronoDuration::days(10)).timestamp(),
                "min_account_age_days": 30,
                "max_account_age_days": 90,
            }),
        );

        // Registered 50 days ago: inside window, age 50 -> pass.
        let mut user = test_user();
        user.created_at = now - ChronoDuration::days(50);
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(ok);

        // Registered 5 days ago: after `registered_before` and age < 30 -> fail.
        let mut user = test_user();
        user.created_at = now - ChronoDuration::days(5);
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.is_some());

        // Registered 120 days ago: before window and age > 90 -> fail.
        let mut user = test_user();
        user.created_at = now - ChronoDuration::days(120);
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(!ok);
    }

    #[test]
    fn conditions_balance_and_traffic() {
        let now = Utc::now();
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({
                "min_balance": 500,
                "max_balance": 5000,
                "min_used_traffic_gb": 10,
                "max_used_traffic_gb": 100,
                "min_traffic_used_ratio": 0.5,
            }),
        );

        // balance 1000, used 50 GB of 100 GB quota (ratio 0.5) -> pass.
        let mut user = test_user();
        user.balance = 1000;
        user.u = 20 * GIFT_TRAFFIC_GB_TO_BYTES;
        user.d = 30 * GIFT_TRAFFIC_GB_TO_BYTES;
        user.transfer_enable = 100 * GIFT_TRAFFIC_GB_TO_BYTES;
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(ok);

        // Balance too low.
        let mut user = test_user();
        user.balance = 100;
        user.u = 50 * GIFT_TRAFFIC_GB_TO_BYTES;
        user.transfer_enable = 100 * GIFT_TRAFFIC_GB_TO_BYTES;
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("余额"));

        // Used traffic below minimum.
        let mut user = test_user();
        user.balance = 1000;
        user.u = 5 * GIFT_TRAFFIC_GB_TO_BYTES;
        user.transfer_enable = 100 * GIFT_TRAFFIC_GB_TO_BYTES;
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("流量"));

        // Used ratio below minimum (10 GB used of 100 GB quota = 0.1).
        let mut user = test_user();
        user.balance = 1000;
        user.u = 10 * GIFT_TRAFFIC_GB_TO_BYTES;
        user.transfer_enable = 100 * GIFT_TRAFFIC_GB_TO_BYTES;
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(!ok, "ratio 0.1 must fail min 0.5");
    }

    #[test]
    fn conditions_invitees_new_and_paid() {
        let now = Utc::now();
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"min_invitees": 2, "new_user_only": true, "new_user_max_days": 7}),
        );

        // Old user with 2 invitees -> fails new_user_only.
        let mut user = test_user();
        user.created_at = now - ChronoDuration::days(30);
        let ctx = GiftCardEligibilityContext {
            invitee_count: 2,
            ..Default::default()
        };
        let (ok, reason) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("新用户"));

        // New user with 1 invitee -> fails min_invitees with a count.
        let user = test_user();
        let ctx = GiftCardEligibilityContext {
            invitee_count: 1,
            ..Default::default()
        };
        let (ok, reason) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("邀请人数"));

        // New user with 2 invitees -> pass.
        let user = test_user();
        let ctx = GiftCardEligibilityContext {
            invitee_count: 2,
            ..Default::default()
        };
        let (ok, _) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(ok);

        // paid_user_only / require_invite with specific reasons.
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"paid_user_only": true, "require_invite": true}),
        );
        let user = test_user();
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("付费"));
        let ctx = GiftCardEligibilityContext {
            has_completed_order: true,
            ..Default::default()
        };
        let (ok, reason) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("受邀"));
        let mut user = test_user();
        user.invite_user_id = Some(99);
        let (ok, _) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(ok);
    }

    #[test]
    fn conditions_and_combination_reports_first_failure() {
        let now = Utc::now();
        // Group passes, balance fails -> the balance reason is reported.
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"group_ids": [1], "min_balance": 5000}),
        );
        let mut user = test_user();
        user.group_id = Some(1);
        user.balance = 0;
        let (ok, reason) = eligible(&tpl, &user, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("余额"));

        // Empty conditions = no restriction.
        let tpl = cond_template(CARD_TYPE_GENERAL, json!({"balance": 1000}), json!({}));
        let user = test_user();
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(ok);
    }

    #[test]
    fn limits_max_total_uses() {
        let now = Utc::now();
        let tpl = limits_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"max_total_uses": 2}),
        );
        let user = test_user();
        let ctx = GiftCardEligibilityContext {
            template_usage_count: 1,
            ..Default::default()
        };
        let (ok, _) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(ok);
        let ctx = GiftCardEligibilityContext {
            template_usage_count: 2,
            ..Default::default()
        };
        let (ok, reason) = eligible_ctx(&tpl, &user, &ctx, now);
        assert!(!ok);
        assert!(reason.unwrap().contains("兑完"));
    }

    #[test]
    fn validate_conditions_rejects_bad_shapes() {
        assert!(validate_gift_card_conditions(None).is_ok());
        assert!(validate_gift_card_conditions(Some(&json!({}))).is_ok());
        assert!(validate_gift_card_conditions(Some(&json!({"group_ids": [1, 2]}))).is_ok());
        assert!(validate_gift_card_conditions(Some(&json!({"unknown_key": true}))).is_err());
        assert!(validate_gift_card_conditions(Some(&json!({"group_ids": []}))).is_err());
        assert!(validate_gift_card_conditions(Some(&json!({"group_ids": [0]}))).is_err());
        assert!(validate_gift_card_conditions(Some(&json!({"group_ids": "1"}))).is_err());
        assert!(
            validate_gift_card_conditions(Some(&json!({"min_balance": 100, "max_balance": 50})))
                .is_err()
        );
        assert!(
            validate_gift_card_conditions(Some(
                &json!({"require_active_plan": true, "require_no_active_plan": true})
            ))
            .is_err()
        );
        assert!(
            validate_gift_card_conditions(Some(&json!({"min_traffic_used_ratio": 1.5}))).is_err()
        );
        assert!(validate_gift_card_conditions(Some(&json!({"min_invitees": 0}))).is_err());
        assert!(
            validate_gift_card_conditions(Some(
                &json!({"registered_after": 200, "registered_before": 100})
            ))
            .is_err()
        );
    }

    #[test]
    fn validate_rewards_and_limits() {
        assert!(
            validate_gift_card_rewards(CARD_TYPE_GENERAL, &json!({"balance": 1000}), None).is_ok()
        );
        assert!(
            validate_gift_card_rewards(CARD_TYPE_GENERAL, &json!({"balance": 0}), None).is_err()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_PLAN,
                &json!({"plan_id": 10, "expire_days": 30}),
                None
            )
            .is_ok()
        );
        assert!(
            validate_gift_card_rewards(CARD_TYPE_PLAN, &json!({"expire_days": 30}), None).is_err()
        );
        assert!(
            validate_gift_card_rewards(CARD_TYPE_MYSTERY, &json!({"transfer_enable": 10}), None)
                .is_ok()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_MYSTERY,
                &json!({}),
                Some(&json!({"random_rewards": [{"weight": 1, "balance": 100}]}))
            )
            .is_ok()
        );
        assert!(validate_gift_card_rewards(CARD_TYPE_MYSTERY, &json!({}), None).is_err());
        assert!(
            validate_gift_card_rewards(CARD_TYPE_RESET, &json!({"reset_traffic": true}), None)
                .is_ok()
        );
        assert!(validate_gift_card_rewards(CARD_TYPE_RESET, &json!({}), None).is_err());
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 100, "bogus": 1}),
                None
            )
            .is_err()
        );

        assert!(validate_gift_card_limits(Some(&json!({"max_total_uses": 5}))).is_ok());
        assert!(validate_gift_card_limits(Some(&json!({"max_total_uses": 0}))).is_err());
        assert!(validate_gift_card_limits(Some(&json!({"nope": 1}))).is_err());
        assert!(
            validate_gift_card_special_config(Some(
                &json!({"start_time": 100, "end_time": 200, "festival_bonus": 2})
            ))
            .is_ok()
        );
        assert!(
            validate_gift_card_special_config(Some(&json!({"start_time": 200, "end_time": 100})))
                .is_err()
        );
        assert!(
            validate_gift_card_special_config(Some(
                &json!({"random_rewards": [{"weight": 0, "balance": 1}]})
            ))
            .is_err()
        );
        // R1/P0-11 regression: a legal pool (weight + reward) must pass
        // special_config validation — it was rejected as unknown key.
        assert!(
            validate_gift_card_special_config(Some(&json!({
                "random_rewards": [
                    {"weight": 1, "balance": 100},
                    {"weight": 3, "transfer_enable": 2.5}
                ]
            })))
            .is_ok()
        );
        // Unknown keys in a pool entry are still rejected, and `weight`
        // in base rewards (not a pool) is still an unknown reward key.
        assert!(
            validate_gift_card_special_config(Some(
                &json!({"random_rewards": [{"weight": 1, "bogus": 1}]})
            ))
            .is_err()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 100, "weight": 1}),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn ai_l1_ai_l2_day_and_device_limits_are_bounded() {
        // AI-L1: a device_limit above i32::MAX must be rejected — the
        // redeem-site `dev as i32` cast used to wrap it negative and
        // *reduce* the user's limit via saturating_add. (GENERAL cards
        // require a positive balance reward, so the bound is pinned
        // alongside one.)
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 1000, "device_limit": 3_000_000_000i64}),
                None
            )
            .is_err()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 1000, "device_limit": i64::from(i32::MAX)}),
                None
            )
            .is_ok()
        );
        // AI-L2: unbounded day counts must be rejected — they reach the
        // panicking `Duration::days` / `DateTime + Duration` constructors
        // at redeem (and the eligibility check for new_user_max_days).
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 1000, "expire_days": 36_501}),
                None
            )
            .is_err()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_PLAN,
                &json!({"plan_id": 10, "plan_validity_days": 36_501}),
                None
            )
            .is_err()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 1000, "expire_days": 36_500}),
                None
            )
            .is_ok()
        );
        assert!(
            validate_gift_card_conditions(Some(&json!({"new_user_max_days": 36_501}))).is_err()
        );
        assert!(validate_gift_card_conditions(Some(&json!({"new_user_max_days": 36_500}))).is_ok());
    }

    #[test]
    fn plan_grant_without_validity_rejected_save_and_redeem() {
        // A7-P1-1: missing key (not just explicit <=0) must reject.
        assert!(validate_gift_card_rewards(CARD_TYPE_PLAN, &json!({"plan_id": 10}), None).is_err());
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_PLAN,
                &json!({"plan_id": 10, "expire_days": 30}),
                None
            )
            .is_ok()
        );
        assert!(
            validate_gift_card_special_config(Some(
                &json!({"random_rewards": [{"weight": 1, "plan_id": 10}]})
            ))
            .is_err()
        );
        assert!(validate_redeemable_rewards(&json!({"plan_id": 10})).is_err());
        assert!(
            validate_redeemable_rewards(&json!({"plan_id": 10, "plan_validity_days": 30})).is_ok()
        );
    }

    #[test]
    fn ai_l2_huge_new_user_max_days_does_not_panic() {
        // A legacy template (the migration importer bypasses validation)
        // can carry an absurd `new_user_max_days`; the eligibility check
        // must not panic on `Duration::days` / `DateTime - Duration`.
        // Round-12 A附带②: the shape gate now mirrors the save
        // range, so this legacy value fail-closes (code not
        // consumed, admin fixes the template) instead of counting
        // every user as new -- still no panic.
        let now = Utc::now();
        let tpl = cond_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"new_user_only": true, "new_user_max_days": 365_000_000i64}),
        );
        let user = test_user();
        let (ok, _) = eligible(&tpl, &user, now);
        assert!(!ok);
    }

    #[test]
    fn am_l1_cooldown_hours_is_bounded() {
        // AM-L1: an unbounded `cooldown_hours` reaches the panicking
        // `Duration::hours` / `DateTime + Duration` constructors at
        // the eligibility check (same class as AI-L2).
        assert!(
            validate_gift_card_limits(Some(
                &json!({"cooldown_hours": MAX_GIFT_CARD_COOLDOWN_HOURS + 1})
            ))
            .is_err()
        );
        assert!(
            validate_gift_card_limits(Some(
                &json!({"cooldown_hours": MAX_GIFT_CARD_COOLDOWN_HOURS})
            ))
            .is_ok()
        );
        assert!(validate_gift_card_limits(Some(&json!({"cooldown_hours": -1}))).is_err());
    }

    #[test]
    fn am_l1_huge_cooldown_hours_does_not_panic() {
        // A legacy template (the migration importer bypasses validation)
        // can carry an absurd `cooldown_hours`; the eligibility check
        // must not panic on `Duration::hours` / `DateTime + Duration`,
        // and the unrepresentable cooldown is treated as still active
        // (fail-closed) rather than expired.
        let now = Utc::now();
        let tpl = limits_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"cooldown_hours": 10_000_000_000i64}),
        );
        let ctx = GiftCardEligibilityContext {
            last_usage_at: Some(now - ChronoDuration::hours(1)),
            ..Default::default()
        };
        let (ok, _) = eligible_ctx(&tpl, &test_user(), &ctx, now);
        assert!(!ok, "absurd cooldown must still be active, not panic");
        // A normal cooldown that already expired still allows redeem.
        let tpl2 = limits_template(
            CARD_TYPE_GENERAL,
            json!({"balance": 1000}),
            json!({"cooldown_hours": 1}),
        );
        let (ok, _) = eligible_ctx(&tpl2, &test_user(), &ctx, now);
        assert!(ok);
    }

    #[test]
    fn fractional_integer_rewards_are_rejected_not_zeroed() {
        // R-L1: `Value::as_i64` returns `None` for JSON floats, so a
        // fractional reward used to pass validation and then grant 0 on
        // redeem while the code was consumed. Non-integer values for the
        // integer reward keys must fail loudly at validation instead.
        for (card_type, rewards) in [
            (CARD_TYPE_GENERAL, json!({"balance": 10.5})),
            // Even an integer-valued float is rejected: the grant path
            // reads it through `as_i64` too, so it would also grant 0.
            (CARD_TYPE_GENERAL, json!({"balance": 10.0})),
            (CARD_TYPE_PLAN, json!({"plan_id": 1, "expire_days": 7.5})),
            (
                CARD_TYPE_PLAN,
                json!({"plan_id": 1, "plan_validity_days": 30.5}),
            ),
            (CARD_TYPE_PLAN, json!({"plan_id": 1, "device_limit": 1.5})),
            (CARD_TYPE_PLAN, json!({"plan_id": 1.5, "expire_days": 30})),
        ] {
            assert!(
                validate_gift_card_rewards(card_type, &rewards, None).is_err(),
                "{rewards} must be rejected"
            );
        }
        // Fractional value inside a blind-box pool entry is rejected too
        // (pool items are validated via `validate_gift_card_special_config`).
        assert!(
            validate_gift_card_special_config(Some(
                &json!({"random_rewards": [{"weight": 1, "balance": 10.5}]})
            ))
            .is_err()
        );
        // Float-legit keys still accept fractions (O-M5 traffic, invite rate).
        assert!(
            validate_gift_card_rewards(CARD_TYPE_MYSTERY, &json!({"transfer_enable": 2.5}), None)
                .is_ok()
        );
        assert!(
            validate_gift_card_rewards(
                CARD_TYPE_GENERAL,
                &json!({"balance": 100, "invite_reward_rate": 0.2}),
                None
            )
            .is_ok()
        );
        // Same silent-skip class in conditions / limits / special_config:
        // a float limit used to pass validation and then enforce nothing.
        assert!(validate_gift_card_conditions(Some(&json!({"min_balance": 10.5}))).is_err());
        assert!(validate_gift_card_conditions(Some(&json!({"min_invitees": 1.5}))).is_err());
        assert!(validate_gift_card_conditions(Some(&json!({"registered_after": 123.5}))).is_err());
        assert!(validate_gift_card_limits(Some(&json!({"max_total_uses": 1.5}))).is_err());
        assert!(validate_gift_card_limits(Some(&json!({"cooldown_hours": 0.5}))).is_err());
        assert!(
            validate_gift_card_special_config(Some(&json!({"start_time": 100.5, "end_time": 200})))
                .is_err()
        );
        // Integer values still pass everywhere.
        assert!(validate_gift_card_conditions(Some(&json!({"min_balance": 10}))).is_ok());
        assert!(validate_gift_card_limits(Some(&json!({"max_total_uses": 5}))).is_ok());
    }

    #[test]
    fn mystery_draw_reads_pool_from_special_config() {
        let now = Utc::now();
        // Pool in special_config (the admin UI location) with a single
        // item: the draw must come from the pool, not the base reward.
        let mut tpl = test_template(CARD_TYPE_MYSTERY, json!({"transfer_enable": 1}));
        tpl.special_config = Some(Json(
            json!({"random_rewards": [{"weight": 1, "balance": 777}]}),
        ));
        let (actual, _) = calculate_actual_rewards(&tpl, now);
        assert_eq!(actual.get("balance").and_then(Value::as_i64), Some(777));
        // A fractional-GB pool item survives the draw as a float (O-M5:
        // the redeem path then converts it to bytes instead of dropping it).
        let mut tpl2 = test_template(CARD_TYPE_MYSTERY, json!({"transfer_enable": 1}));
        tpl2.special_config = Some(Json(
            json!({"random_rewards": [{"weight": 1, "transfer_enable": 2.5}]}),
        ));
        let (actual2, _) = calculate_actual_rewards(&tpl2, now);
        assert_eq!(
            actual2.get("transfer_enable").and_then(Value::as_f64),
            Some(2.5)
        );
        // Legacy fallback: a pool inside `rewards` still draws.
        let tpl3 = test_template(
            CARD_TYPE_MYSTERY,
            json!({"transfer_enable": 1, "random_rewards": [{"weight": 1, "balance": 555}]}),
        );
        let (actual3, _) = calculate_actual_rewards(&tpl3, now);
        assert_eq!(actual3.get("balance").and_then(Value::as_i64), Some(555));
        // No pool anywhere: base reward only.
        let tpl4 = test_template(CARD_TYPE_MYSTERY, json!({"transfer_enable": 1}));
        let (actual4, _) = calculate_actual_rewards(&tpl4, now);
        assert_eq!(
            actual4.get("transfer_enable").and_then(Value::as_f64),
            Some(1.0)
        );
    }

    #[test]
    fn fractional_gb_reward_converts_to_bytes_and_scales() {
        assert_eq!(
            gift_traffic_gb_value_to_bytes(&json!(2.5)),
            Some(2_684_354_560)
        );
        assert_eq!(
            gift_traffic_gb_value_to_bytes(&json!(10)),
            Some(10 * 1_073_741_824)
        );
        assert_eq!(gift_traffic_gb_value_to_bytes(&json!("2.5")), None);
        assert_eq!(gift_traffic_gb_to_bytes_f64(2.5), 2_684_354_560);
        assert_eq!(reward_value_as_i64(&json!(2.0)), Some(2));
        assert_eq!(reward_value_as_i64(&json!(5)), Some(5));
        // A fractional traffic reward needs an active plan (O-M5 site).
        assert!(rewards_require_active_plan(
            &json!({"transfer_enable": 2.5})
        ));
        assert!(!rewards_require_active_plan(
            &json!({"transfer_enable": 0.0})
        ));
        // Festival 2x on a 2.5 GB reward scales the GB value instead of
        // dropping it (the old as_i64 scaling skipped floats entirely).
        let now = Utc::now();
        let mut tpl = test_template(CARD_TYPE_GENERAL, json!({"transfer_enable": 2.5}));
        tpl.special_config = Some(Json(json!({
            "start_time": now.timestamp() - 3600,
            "end_time": now.timestamp() + 3600,
            "festival_bonus": 2
        })));
        let (actual, bps) = calculate_actual_rewards(&tpl, now);
        assert_eq!(bps, 20_000);
        assert_eq!(
            actual.get("transfer_enable").and_then(Value::as_f64),
            Some(5.0)
        );
        assert_eq!(
            gift_traffic_gb_value_to_bytes(actual.get("transfer_enable").unwrap()),
            Some(5 * 1_073_741_824)
        );
    }

    #[test]
    fn condition_lines_describe_rules() {
        let lines = gift_card_condition_lines(Some(&json!({
            "group_ids": [1],
            "plan_ids": [10],
            "require_active_plan": true,
            "min_account_age_days": 30,
            "min_balance": 500,
            "min_used_traffic_gb": 10,
            "min_invitees": 2,
            "new_user_only": true,
        })));
        assert_eq!(lines.len(), 8);
        assert!(lines.iter().any(|l| l.contains("权限组")));
        assert!(lines.iter().any(|l| l.contains("套餐")));
        assert!(lines.iter().any(|l| l.contains("有效订阅")));
        assert!(lines.iter().any(|l| l.contains("30 天")));
        assert!(lines.iter().any(|l| l.contains("¥5")));
        assert!(lines.iter().any(|l| l.contains("10 GB")));
        assert!(lines.iter().any(|l| l.contains("邀请至少 2 人")));
        assert!(lines.iter().any(|l| l.contains("新用户")));
        assert!(gift_card_condition_lines(None).is_empty());
        assert!(gift_card_condition_lines(Some(&json!({}))).is_empty());
    }
    #[test]
    fn import_normalizes_integer_floats() {
        let mut v = json!({"balance": 10.0, "transfer_enable": 2.5,
            "random_rewards": [{"weight": 1.0, "expire_days": 30.0}],
            "group_ids": [1.0, 2]});
        normalize_gift_card_integer_floats(&mut v).unwrap();
        assert_eq!(v["balance"], json!(10));
        assert_eq!(v["transfer_enable"], json!(2.5));
        assert_eq!(v["random_rewards"][0]["weight"], json!(1));
        assert_eq!(v["random_rewards"][0]["expire_days"], json!(30));
        assert_eq!(v["group_ids"], json!([1, 2]));
    }

    #[test]
    fn import_rejects_fraction_naming_key() {
        let mut v = json!({"balance": 10.5});
        let e = normalize_gift_card_integer_floats(&mut v).unwrap_err();
        assert!(e.contains("balance"), "{e}");
    }

    #[test]
    fn redeem_guard_refuses_float_rewards() {
        assert!(validate_redeemable_rewards(&json!({"balance": 10.0})).is_err());
        assert!(validate_redeemable_rewards(&json!({"balance": 10.5})).is_err());
        assert!(validate_redeemable_rewards(&json!({"plan_id": 1.0})).is_err());
    }

    #[test]
    fn redeem_guard_allows_normal_rewards() {
        assert!(
            validate_redeemable_rewards(
                &json!({"balance": 1000, "transfer_enable": 2.5, "expire_days": 30})
            )
            .is_ok()
        );
        let mut v = json!({"balance": 1000});
        normalize_gift_card_integer_floats(&mut v).unwrap();
        assert_eq!(v["balance"], json!(1000));
    }
}
