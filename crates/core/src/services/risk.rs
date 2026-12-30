//! Subscription Risk Control — faithful port of the original Xboard
//! plugin `subscription_risk_control` v1.0.1
//! (`~/workspace/subscription-risk-control-ref/SubscriptionRiskControl/`).
//!
//! Sources ported here:
//! - `config.json` — the 16 settings and their defaults (see
//!   [`SubscribeRiskConfig::default`]).
//! - `Support/RiskEvaluator.php` — [`decide_subscribe_risk`] (pure) plus
//!   the transactional evaluation in
//!   [`ClientStore::evaluate_subscribe_risk`](super::client::ClientStore::evaluate_subscribe_risk).
//! - `Support/BurnService.php` — [`burn_rotate_if_expired`],
//!   [`burn_arm_after_success`], [`burn_cancel`], [`burn_list_due`],
//!   [`burn_is_rotated`].
//! - `Support/ClientIp.php` — NOT re-implemented: the fork already resolves
//!   the real client IP once in the API layer
//!   ([`resolve_subscribe_client_ip`](crate::security::resolve_subscribe_client_ip),
//!   shared with SubscriptionGuard) and hands it to the evaluator. See the
//!   deviation list in the task report.
//!
//! Evaluation semantics (original `RiskEvaluator::decide`, in order):
//! 1. Admin/staff exclusion (handled by the caller before the transaction;
//!    the original hook returns early, so no event is written).
//! 2. UA blacklist — deny → 403 (`ua_blacklist`); `alert_only` records the
//!    alert reason and continues.
//! 3. Fixed blocks (`v2_subscription_risk_blocks`): an unexpired `ip_limit`
//!    / `rate_limit` block denies with `retry_after` (remaining seconds).
//! 4. IP limit — counts distinct IPs among `decision='allow'` rows in the
//!    window; an already-seen IP never triggers; an unseen IP triggers at
//!    `>= max_unique_ips`. `ip_block_seconds = 0` is the sliding window
//!    (only over-limit NEW IPs are blocked); `> 0` writes a block row and
//!    denies ALL pulls for the user until it expires (repeat triggers
//!    never extend it; after expiry the window restarts empty).
//! 5. Rate limit — `allow` rows in the window `>= max_pulls` denies with
//!    429; sliding `retry_after` is `oldest + window - now` (min 1s).
//! 6. Otherwise allow. EVERY evaluated pull writes one event row
//!    (`decision` allow/deny); a missing IP yields reason `unknown_ip`.
//! 7. Fault tolerance: any evaluation error fails OPEN (allow +
//!    `evaluation_error`, no event row) — a broken risk table must never
//!    cut off every subscriber. One user's pulls are serialised by a
//!    `SELECT ... FOR UPDATE` lock on the `v2_user` row.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use crate::error::AppResult;
use crate::services::random_hex_32;
use crate::settings::SettingService;

// =============================================================================
// Configuration (config.json — all 16 keys, defaults copied verbatim)
// =============================================================================

/// Settings keys for risk control (prefix `subscribe_risk_`, field names
/// as in the original `config.json`).
pub const SUBSCRIBE_RISK_SETTING_KEYS: [&str; 16] = [
    "subscribe_risk_ip_limit_enabled",
    "subscribe_risk_max_unique_ips",
    "subscribe_risk_ip_window_seconds",
    "subscribe_risk_ip_block_seconds",
    "subscribe_risk_ip_action",
    "subscribe_risk_rate_enabled",
    "subscribe_risk_max_pulls",
    "subscribe_risk_rate_window_seconds",
    "subscribe_risk_rate_block_seconds",
    "subscribe_risk_rate_action",
    "subscribe_risk_ua_blacklist_enabled",
    "subscribe_risk_ua_blacklist",
    "subscribe_risk_ua_action",
    "subscribe_risk_burn_enabled",
    "subscribe_risk_burn_delay_seconds",
    "subscribe_risk_exclude_admin",
];

/// Risk-control reason codes stored in `v2_subscription_risk_events.reason`.
pub const SUBSCRIBE_RISK_REASON_OK: &str = "ok";
pub const SUBSCRIBE_RISK_REASON_UNKNOWN_IP: &str = "unknown_ip";
pub const SUBSCRIBE_RISK_REASON_EXCLUDED_ADMIN: &str = "excluded_admin";
pub const SUBSCRIBE_RISK_REASON_UA_BLACKLIST: &str = "ua_blacklist";
pub const SUBSCRIBE_RISK_REASON_IP_LIMIT: &str = "ip_limit";
pub const SUBSCRIBE_RISK_REASON_RATE_LIMIT: &str = "rate_limit";
pub const SUBSCRIBE_RISK_REASON_EVALUATION_ERROR: &str = "evaluation_error";
pub const SUBSCRIBE_RISK_REASON_SUBSCRIPTION_FAILED: &str = "subscription_failed";

/// Block rules stored in `v2_subscription_risk_blocks.rule`.
pub const SUBSCRIBE_RISK_BLOCK_IP_LIMIT: &str = "ip_limit";
pub const SUBSCRIBE_RISK_BLOCK_RATE_LIMIT: &str = "rate_limit";

/// Risk-control configuration. M36 (standing decision): anti-sharing
/// defaults to `alert_only` — the IP limit still evaluates and records
/// (600s window, 3 distinct IPs) but never denies until an admin
/// explicitly selects `deny`; rate limit / UA blacklist / burn are OFF.
/// A settings read failure therefore also falls back to alert-only,
/// never to deny.
#[derive(Debug, Clone, PartialEq)]
pub struct SubscribeRiskConfig {
    pub ip_limit_enabled: bool,
    pub max_unique_ips: i64,
    pub ip_window_seconds: i64,
    pub ip_block_seconds: i64,
    /// `deny` (403) or `alert_only` (record only).
    pub ip_action: String,
    pub rate_enabled: bool,
    pub max_pulls: i64,
    pub rate_window_seconds: i64,
    pub rate_block_seconds: i64,
    /// `deny` (429 + Retry-After) or `alert_only`.
    pub rate_action: String,
    pub ua_blacklist_enabled: bool,
    /// Raw textarea content (one keyword per line; `#` lines are comments).
    pub ua_blacklist: String,
    /// `deny` (403) or `alert_only`.
    pub ua_action: String,
    pub burn_enabled: bool,
    pub burn_delay_seconds: i64,
    pub exclude_admin: bool,
}

impl Default for SubscribeRiskConfig {
    fn default() -> Self {
        Self {
            ip_limit_enabled: true,
            max_unique_ips: 3,
            ip_window_seconds: 600,
            ip_block_seconds: 0,
            ip_action: "alert_only".to_string(),
            rate_enabled: false,
            max_pulls: 10,
            rate_window_seconds: 86400,
            rate_block_seconds: 0,
            rate_action: "alert_only".to_string(),
            ua_blacklist_enabled: false,
            ua_blacklist: String::new(),
            ua_action: "alert_only".to_string(),
            burn_enabled: false,
            burn_delay_seconds: 3600,
            exclude_admin: true,
        }
    }
}

impl SubscribeRiskConfig {
    /// Clamp a value into `[min, max]` (original `boundedInt`); an
    /// out-of-range value is clamped, never rejected.
    pub fn bounded(value: i64, min: i64, max: i64) -> i64 {
        value.clamp(min, max)
    }

    /// Normalises an action value: only an explicit `deny` denies;
    /// anything else (including typos / legacy empty values) is
    /// `alert_only` (M36 — a typo'd config must never start cutting
    /// subscribers off; denying is an explicit admin choice).
    pub fn normalise_action(value: &str) -> String {
        if value.trim().eq_ignore_ascii_case("deny") {
            "deny".to_string()
        } else {
            "alert_only".to_string()
        }
    }
}

/// Loads the risk config from settings. Never fails: any read error falls
/// back to defaults, so a settings outage can never break subscription
/// fetches. Numeric values are clamped to the original's ranges.
pub async fn load_subscribe_risk_config(settings: &SettingService) -> SubscribeRiskConfig {
    let defaults = SubscribeRiskConfig::default();
    let mut cfg = defaults.clone();
    if let Ok(v) = settings
        .get_bool("subscribe_risk_ip_limit_enabled", defaults.ip_limit_enabled)
        .await
    {
        cfg.ip_limit_enabled = v;
    }
    if let Ok(v) = settings
        .get_i64("subscribe_risk_max_unique_ips", defaults.max_unique_ips)
        .await
    {
        cfg.max_unique_ips = SubscribeRiskConfig::bounded(v, 1, 100);
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_risk_ip_window_seconds",
            defaults.ip_window_seconds,
        )
        .await
    {
        cfg.ip_window_seconds = SubscribeRiskConfig::bounded(v, 60, 604800);
    }
    if let Ok(v) = settings
        .get_i64("subscribe_risk_ip_block_seconds", defaults.ip_block_seconds)
        .await
    {
        cfg.ip_block_seconds = SubscribeRiskConfig::bounded(v, 0, 2592000);
    }
    if let Ok(v) = settings
        .get_string("subscribe_risk_ip_action", &defaults.ip_action)
        .await
    {
        cfg.ip_action = SubscribeRiskConfig::normalise_action(&v);
    }
    if let Ok(v) = settings
        .get_bool("subscribe_risk_rate_enabled", defaults.rate_enabled)
        .await
    {
        cfg.rate_enabled = v;
    }
    if let Ok(v) = settings
        .get_i64("subscribe_risk_max_pulls", defaults.max_pulls)
        .await
    {
        cfg.max_pulls = SubscribeRiskConfig::bounded(v, 1, 10000);
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_risk_rate_window_seconds",
            defaults.rate_window_seconds,
        )
        .await
    {
        cfg.rate_window_seconds = SubscribeRiskConfig::bounded(v, 60, 2592000);
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_risk_rate_block_seconds",
            defaults.rate_block_seconds,
        )
        .await
    {
        cfg.rate_block_seconds = SubscribeRiskConfig::bounded(v, 0, 2592000);
    }
    if let Ok(v) = settings
        .get_string("subscribe_risk_rate_action", &defaults.rate_action)
        .await
    {
        cfg.rate_action = SubscribeRiskConfig::normalise_action(&v);
    }
    if let Ok(v) = settings
        .get_bool(
            "subscribe_risk_ua_blacklist_enabled",
            defaults.ua_blacklist_enabled,
        )
        .await
    {
        cfg.ua_blacklist_enabled = v;
    }
    if let Ok(v) = settings.get_opt_string("subscribe_risk_ua_blacklist").await {
        cfg.ua_blacklist = v.unwrap_or_default();
    }
    if let Ok(v) = settings
        .get_string("subscribe_risk_ua_action", &defaults.ua_action)
        .await
    {
        cfg.ua_action = SubscribeRiskConfig::normalise_action(&v);
    }
    if let Ok(v) = settings
        .get_bool("subscribe_risk_burn_enabled", defaults.burn_enabled)
        .await
    {
        cfg.burn_enabled = v;
    }
    if let Ok(v) = settings
        .get_i64(
            "subscribe_risk_burn_delay_seconds",
            defaults.burn_delay_seconds,
        )
        .await
    {
        cfg.burn_delay_seconds = SubscribeRiskConfig::bounded(v, 1, 2592000);
    }
    if let Ok(v) = settings
        .get_bool("subscribe_risk_exclude_admin", defaults.exclude_admin)
        .await
    {
        cfg.exclude_admin = v;
    }
    cfg
}

// =============================================================================
// UA blacklist matching (original `matchesUserAgent`)
// =============================================================================

/// Case-insensitive substring match of `ua` against the raw blacklist
/// text. Splits on CR/LF/comma runs, takes the first 50 entries, skips
/// empty lines and `#` comment lines, truncates each keyword to 120
/// chars. No regex support. An empty UA or empty list never matches.
pub fn subscribe_ua_matches_blacklist(ua: &str, raw_patterns: &str) -> bool {
    if ua.is_empty() || raw_patterns.is_empty() {
        return false;
    }
    let raw = truncate_to_bytes(raw_patterns, 8192);
    let lower_ua = ua.to_lowercase();
    // Original: at most the first 50 entries (lines incl. blanks/comments).
    for part in raw.split([',', '\r', '\n']).take(50) {
        let pattern = part.trim();
        if pattern.is_empty() || pattern.starts_with('#') {
            continue;
        }
        let needle: String = pattern.chars().take(120).collect();
        if lower_ua.contains(&needle.to_lowercase()) {
            return true;
        }
    }
    false
}

/// Truncates `value` to at most `max_bytes` bytes, on a UTF-8 char
/// boundary (mirrors PHP `substr($raw, 0, 8192)` without splitting a
/// multi-byte character).
fn truncate_to_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Truncates `value` to at most `max_chars` chars (mirrors PHP
/// `mb_strcut($value, 0, $bytes, 'UTF-8')` for the UA storage cap).
pub fn truncate_ua(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        return value.to_string();
    }
    value.chars().take(max_chars).collect()
}

/// SHA-256 hex of a subscription token (original `BurnService::hash`).
/// Only the hash is ever stored — never the token itself.
pub fn sha256_hex(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

// =============================================================================
// Pure decision (original `RiskEvaluator::decide`)
// =============================================================================

/// Whether the evaluated pull is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskDecisionKind {
    Allow,
    Deny,
}

/// Pre-fetched inputs for [`decide_subscribe_risk`]. The window starts are
/// already adjusted: when a (now expired) fixed block exists and the rule
/// is in deny mode with a positive duration, the window starts at the
/// block's `blocked_until` (the original restarts counting from an empty
/// window after a block expires).
#[derive(Debug, Clone, Default)]
pub struct RiskDecideInputs {
    /// `blocked_until` of the `ip_limit` block row, if one exists.
    pub ip_block_until: Option<i64>,
    /// `blocked_until` of the `rate_limit` block row, if one exists.
    pub rate_block_until: Option<i64>,
    /// Distinct IPs among `decision='allow'` rows in the IP window
    /// (NULL IPs excluded, as in the original).
    pub ip_distinct: i64,
    /// Whether the current IP already appears in an `allow` row in the
    /// IP window.
    pub ip_seen: bool,
    /// `allow` rows in the rate window (NULL-IP rows included).
    pub rate_count: i64,
    /// Earliest `created_at` among the `allow` rows in the rate window.
    pub rate_oldest: Option<i64>,
    /// Rate window in seconds (for the sliding `retry_after`).
    pub rate_window_seconds: i64,
}

/// Outcome of [`decide_subscribe_risk`]. `save_block` is `Some((rule,
/// until))` when the decision must persist a fixed block row.
#[derive(Debug, Clone)]
pub struct RiskDecision {
    pub decision: RiskDecisionKind,
    pub reason: &'static str,
    pub retry_after: Option<i64>,
    pub blocked_until: Option<i64>,
    pub save_block: Option<(&'static str, i64)>,
}

fn deny(
    reason: &'static str,
    retry_after: Option<i64>,
    blocked_until: Option<i64>,
    save_block: Option<(&'static str, i64)>,
) -> RiskDecision {
    RiskDecision {
        decision: RiskDecisionKind::Deny,
        reason,
        retry_after,
        blocked_until,
        save_block,
    }
}

fn allow(reason: &'static str) -> RiskDecision {
    RiskDecision {
        decision: RiskDecisionKind::Allow,
        reason,
        retry_after: None,
        blocked_until: None,
        save_block: None,
    }
}

/// Pure port of `RiskEvaluator::decide`. `ip` is `None` when no usable
/// public IP could be resolved (the IP rule is then skipped, but UA and
/// rate rules still apply). Admin exclusion is handled by the caller
/// before the transaction (the original hook returns early, writing no
/// event), so it is not part of this function.
pub fn decide_subscribe_risk(
    cfg: &SubscribeRiskConfig,
    ip: Option<&str>,
    ua: &str,
    now: i64,
    inputs: &RiskDecideInputs,
) -> RiskDecision {
    let mut alert_reason: Option<&'static str> = None;

    // 2. UA blacklist.
    if cfg.ua_blacklist_enabled && subscribe_ua_matches_blacklist(ua, &cfg.ua_blacklist) {
        if cfg.ua_action == "deny" {
            return deny(SUBSCRIBE_RISK_REASON_UA_BLACKLIST, None, None, None);
        }
        alert_reason = Some(SUBSCRIBE_RISK_REASON_UA_BLACKLIST);
    }

    // 3. Fixed blocks (deny mode + positive duration only; an expired or
    // disabled rule's block is not enforced).
    let ip_deny = cfg.ip_limit_enabled && cfg.ip_action == "deny";
    let ip_duration = cfg.ip_block_seconds;
    if ip_deny
        && ip_duration > 0
        && let Some(until) = inputs.ip_block_until
        && until > now
    {
        return deny(
            SUBSCRIBE_RISK_REASON_IP_LIMIT,
            Some(until - now),
            Some(until),
            None,
        );
    }
    let rate_deny = cfg.rate_enabled && cfg.rate_action == "deny";
    let rate_duration = cfg.rate_block_seconds;
    if rate_deny
        && rate_duration > 0
        && let Some(until) = inputs.rate_block_until
        && until > now
    {
        return deny(
            SUBSCRIBE_RISK_REASON_RATE_LIMIT,
            Some(until - now),
            Some(until),
            None,
        );
    }

    // 4. IP limit (skipped when the IP is unknown).
    if let Some(current_ip) = ip
        && cfg.ip_limit_enabled
        && !inputs.ip_seen
        && inputs.ip_distinct >= cfg.max_unique_ips
    {
        let _ = current_ip;
        if cfg.ip_action == "deny" {
            if ip_duration > 0 {
                let until = now + ip_duration;
                return deny(
                    SUBSCRIBE_RISK_REASON_IP_LIMIT,
                    Some(ip_duration),
                    Some(until),
                    Some((SUBSCRIBE_RISK_BLOCK_IP_LIMIT, until)),
                );
            }
            return deny(SUBSCRIBE_RISK_REASON_IP_LIMIT, None, None, None);
        }
        if alert_reason.is_none() {
            alert_reason = Some(SUBSCRIBE_RISK_REASON_IP_LIMIT);
        }
    }

    // 5. Rate limit.
    if cfg.rate_enabled && inputs.rate_count >= cfg.max_pulls {
        if cfg.rate_action == "deny" {
            if rate_duration > 0 {
                let until = now + rate_duration;
                return deny(
                    SUBSCRIBE_RISK_REASON_RATE_LIMIT,
                    Some(rate_duration),
                    Some(until),
                    Some((SUBSCRIBE_RISK_BLOCK_RATE_LIMIT, until)),
                );
            }
            let oldest = inputs.rate_oldest.unwrap_or(now);
            let retry_after = (oldest + inputs.rate_window_seconds - now).max(1);
            return deny(
                SUBSCRIBE_RISK_REASON_RATE_LIMIT,
                Some(retry_after),
                None,
                None,
            );
        }
        if alert_reason.is_none() {
            alert_reason = Some(SUBSCRIBE_RISK_REASON_RATE_LIMIT);
        }
    }

    // 6. Allow.
    allow(alert_reason.unwrap_or_else(|| {
        if ip.is_none() {
            SUBSCRIBE_RISK_REASON_UNKNOWN_IP
        } else {
            SUBSCRIBE_RISK_REASON_OK
        }
    }))
}

/// Input for one transactional risk evaluation.
#[derive(Debug, Clone)]
pub struct RiskEvaluationInput {
    pub user_id: i64,
    pub ip: Option<String>,
    /// Raw User-Agent (truncated to 2048 chars for matching, 512 for
    /// storage, as in the original).
    pub user_agent: String,
    pub config: SubscribeRiskConfig,
    pub now: DateTime<Utc>,
}

/// Result of one transactional risk evaluation.
#[derive(Debug, Clone)]
pub struct RiskEvaluation {
    /// Resolved client IP (same value the event row carries).
    pub ip: Option<String>,
    pub decision: RiskDecisionKind,
    pub reason: &'static str,
    pub retry_after: Option<i64>,
    pub blocked_until: Option<i64>,
    /// `v2_subscription_risk_events.id` of the inserted event row — the
    /// caller finalises it after the subscription response is known.
    pub event_id: i64,
}

// =============================================================================
// Burn service (original `Support/BurnService.php`)
// =============================================================================

/// Return `true` when this request authenticated with a token that is no
/// longer current, or when its armed token has just expired and rotated
/// (original `rotateIfExpired`). The caller 403s the request with
/// "订阅链接已失效，请重新获取" when this returns `true`.
///
/// A manual token reset cancels the old countdown (hash mismatch → the
/// burn row is marked cancelled, no error) — never an error.
pub async fn burn_rotate_if_expired(
    db: &PgPool,
    user_id: i64,
    expected_token_hash: &str,
    now: DateTime<Utc>,
) -> AppResult<bool> {
    let now_s = now.timestamp();
    let mut tx = db.begin().await?;
    let current_token: Option<Option<String>> =
        sqlx::query_scalar("SELECT token FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(current_token) = current_token else {
        tx.rollback().await?;
        return Ok(true);
    };
    let current_token = current_token.unwrap_or_default();
    if sha256_hex(&current_token) != expected_token_hash {
        // Token is no longer current (manual reset / already rotated):
        // cancel the armed countdown if it belongs to this token, then
        // report expiry so the stale link is rejected.
        sqlx::query(
            r#"
            UPDATE v2_subscription_risk_burns SET cancelled_at = $2
            WHERE user_id = $1 AND rotated_at IS NULL AND cancelled_at IS NULL
              AND token_hash = $3
            "#,
        )
        .bind(user_id)
        .bind(now_s)
        .bind(expected_token_hash)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(true);
    }

    #[derive(sqlx::FromRow)]
    struct BurnRow {
        token_hash: String,
        rotated_at: Option<i64>,
        cancelled_at: Option<i64>,
        expires_at: i64,
    }
    let burn: Option<BurnRow> = sqlx::query_as(
        r#"
        SELECT token_hash, rotated_at, cancelled_at, expires_at
        FROM v2_subscription_risk_burns WHERE user_id = $1 FOR UPDATE
        "#,
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(burn) = burn else {
        tx.commit().await?;
        return Ok(false);
    };
    if burn.rotated_at.is_some() || burn.cancelled_at.is_some() {
        tx.commit().await?;
        return Ok(false);
    }
    if burn.token_hash != expected_token_hash {
        sqlx::query("UPDATE v2_subscription_risk_burns SET cancelled_at = $2 WHERE user_id = $1")
            .bind(user_id)
            .bind(now_s)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(false);
    }
    if burn.expires_at > now_s {
        tx.commit().await?;
        return Ok(false);
    }

    sqlx::query("UPDATE v2_user SET token = $2 WHERE id = $1")
        .bind(user_id)
        .bind(random_hex_32())
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE v2_subscription_risk_burns SET rotated_at = $2 WHERE user_id = $1")
        .bind(user_id)
        .bind(now_s)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Arm only after the first nonempty successful subscription response
/// (original `armAfterSuccess`). Repeated pulls never extend or restart
/// the same countdown; a different token replaces the row.
pub async fn burn_arm_after_success(
    db: &PgPool,
    user_id: i64,
    expected_token_hash: &str,
    delay_seconds: i64,
    now: DateTime<Utc>,
) -> AppResult<()> {
    let delay_seconds = delay_seconds.clamp(1, 2592000);
    let now_s = now.timestamp();
    let mut tx = db.begin().await?;
    let current_token: Option<Option<String>> =
        sqlx::query_scalar("SELECT token FROM v2_user WHERE id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(current_token) = current_token else {
        tx.rollback().await?;
        return Ok(());
    };
    if sha256_hex(&current_token.unwrap_or_default()) != expected_token_hash {
        tx.rollback().await?;
        return Ok(());
    }
    let existing: Option<(String, Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT token_hash, rotated_at, cancelled_at FROM v2_subscription_risk_burns WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((hash, rotated_at, cancelled_at)) = &existing
        && hash == expected_token_hash
        && rotated_at.is_none()
        && cancelled_at.is_none()
    {
        // Repeated pulls never extend or restart the same countdown.
        // L35: a *cancelled* countdown for the same token re-arms on
        // the next successful pull (cancel is not a permanent opt-out
        // for that token); the upsert below clears cancelled_at.
        tx.commit().await?;
        return Ok(());
    }
    sqlx::query(
        r#"
        INSERT INTO v2_subscription_risk_burns
            (user_id, token_hash, first_success_at, expires_at, rotated_at, cancelled_at)
        VALUES ($1, $2, $3, $4, NULL, NULL)
        ON CONFLICT (user_id) DO UPDATE SET
            token_hash = EXCLUDED.token_hash,
            first_success_at = EXCLUDED.first_success_at,
            expires_at = EXCLUDED.expires_at,
            rotated_at = NULL,
            cancelled_at = NULL
        "#,
    )
    .bind(user_id)
    .bind(expected_token_hash)
    .bind(now_s)
    .bind(now_s + delay_seconds)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Rotate a bounded batch of due countdowns (original `rotateDue`, max
/// 500 per run; later scheduler runs handle any remainder). Returns the
/// number of tokens actually rotated.
pub async fn burn_rotate_due(db: &PgPool, now: DateTime<Utc>) -> AppResult<u64> {
    let due = burn_list_due(db, now).await?;
    let mut rotated = 0_u64;
    for (user_id, token_hash) in due {
        match burn_rotate_if_expired(db, user_id, &token_hash, now).await {
            Ok(true) => {
                if burn_is_rotated(db, user_id).await.unwrap_or(false) {
                    rotated += 1;
                }
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(user_id, error = %err, "Burn-after-reading rotate failed");
            }
        }
    }
    Ok(rotated)
}

/// Due burns for [`burn_rotate_due`]: armed, unrotated, uncancelled,
/// expired, oldest user first, at most 500.
pub async fn burn_list_due(db: &PgPool, now: DateTime<Utc>) -> AppResult<Vec<(i64, String)>> {
    let rows: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT user_id, token_hash FROM v2_subscription_risk_burns
        WHERE rotated_at IS NULL AND cancelled_at IS NULL AND expires_at <= $1
        ORDER BY user_id ASC
        LIMIT 500
        "#,
    )
    .bind(now.timestamp())
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Whether the user's burn row has been rotated.
pub async fn burn_is_rotated(db: &PgPool, user_id: i64) -> AppResult<bool> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM v2_subscription_risk_burns WHERE user_id = $1 AND rotated_at IS NOT NULL)",
    )
    .bind(user_id)
    .fetch_one(db)
    .await?;
    Ok(exists)
}

/// Cancel a pending countdown without changing the subscription token
/// (original `cancel`). Returns `false` when there is nothing pending.
pub async fn burn_cancel(db: &PgPool, user_id: i64, now: DateTime<Utc>) -> AppResult<bool> {
    let res = sqlx::query(
        r#"
        UPDATE v2_subscription_risk_burns SET cancelled_at = $2
        WHERE user_id = $1 AND rotated_at IS NULL AND cancelled_at IS NULL
        "#,
    )
    .bind(user_id)
    .bind(now.timestamp())
    .execute(db)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Finalises one allow event after the subscription response is known
/// (original `BurnResponseMiddleware::finalizeEvent`): a successful
/// response records its HTTP status; a failed response flips the row to
/// `decision='failed'`, `reason='subscription_failed'`.
pub async fn finalize_risk_event(
    db: &PgPool,
    event_id: i64,
    successful: bool,
    response_status: i64,
) -> AppResult<()> {
    if successful {
        sqlx::query("UPDATE v2_subscription_risk_events SET response_status = $2 WHERE id = $1")
            .bind(event_id)
            .bind(response_status as i32)
            .execute(db)
            .await?;
    } else {
        sqlx::query(
            r#"
            UPDATE v2_subscription_risk_events
            SET decision = 'failed', reason = 'subscription_failed', response_status = $2
            WHERE id = $1
            "#,
        )
        .bind(event_id)
        .bind(response_status as i32)
        .execute(db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SubscribeRiskConfig {
        // Deny-path decision tests opt into deny explicitly; the
        // production default is alert_only (M36).
        SubscribeRiskConfig {
            ip_action: "deny".to_string(),
            rate_action: "deny".to_string(),
            ua_action: "deny".to_string(),
            ..SubscribeRiskConfig::default()
        }
    }

    fn inputs() -> RiskDecideInputs {
        RiskDecideInputs {
            rate_window_seconds: 86400,
            ..Default::default()
        }
    }

    #[test]
    fn risk_config_defaults_match_original_plugin() {
        let c = SubscribeRiskConfig::default();
        assert!(c.ip_limit_enabled);
        assert_eq!(c.max_unique_ips, 3);
        assert_eq!(c.ip_window_seconds, 600);
        assert_eq!(c.ip_block_seconds, 0);
        assert_eq!(c.ip_action, "alert_only");
        assert!(!c.rate_enabled);
        assert_eq!(c.max_pulls, 10);
        assert_eq!(c.rate_window_seconds, 86400);
        assert_eq!(c.rate_block_seconds, 0);
        assert_eq!(c.rate_action, "alert_only");
        assert!(!c.ua_blacklist_enabled);
        assert!(c.ua_blacklist.is_empty());
        assert_eq!(c.ua_action, "alert_only");
        assert!(!c.burn_enabled);
        assert_eq!(c.burn_delay_seconds, 3600);
        assert!(c.exclude_admin);
    }

    #[test]
    fn risk_bounded_int_clamps_to_original_ranges() {
        assert_eq!(SubscribeRiskConfig::bounded(0, 1, 100), 1);
        assert_eq!(SubscribeRiskConfig::bounded(101, 1, 100), 100);
        assert_eq!(SubscribeRiskConfig::bounded(50, 1, 100), 50);
        assert_eq!(
            SubscribeRiskConfig::normalise_action("alert_only"),
            "alert_only"
        );
        assert_eq!(SubscribeRiskConfig::normalise_action("deny"), "deny");
        assert_eq!(SubscribeRiskConfig::normalise_action("typo"), "alert_only");
    }

    #[test]
    fn risk_ua_matching_is_substring_case_insensitive_with_comments() {
        let raw = "# comment line\nbadbot, python-requests\n\ncurl";
        assert!(subscribe_ua_matches_blacklist("BadBot/1.0", raw));
        assert!(subscribe_ua_matches_blacklist(
            "x python-requests/2.31",
            raw
        ));
        assert!(subscribe_ua_matches_blacklist("CURL/8.0", raw));
        assert!(!subscribe_ua_matches_blacklist("ClashMeta/1.18.0", raw));
        assert!(!subscribe_ua_matches_blacklist("", raw));
        assert!(!subscribe_ua_matches_blacklist("BadBot", ""));
        // `#` lines never match, even when the UA contains the text.
        assert!(!subscribe_ua_matches_blacklist(
            "# comment line",
            "# comment line"
        ));
    }

    #[test]
    fn risk_ua_matching_caps_at_fifty_entries() {
        // 51 keywords; the 51st must never match.
        let raw = (1..=51)
            .map(|i| format!("kw{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(subscribe_ua_matches_blacklist("kw01", &raw));
        assert!(subscribe_ua_matches_blacklist("kw50", &raw));
        assert!(!subscribe_ua_matches_blacklist("kw51", &raw));
    }

    #[test]
    fn risk_sha256_hex_matches_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(sha256_hex("abc").len(), 64);
    }

    #[test]
    fn risk_decide_ip_limit_blocks_fourth_new_ip_only() {
        let c = cfg();
        let now = 1_700_000_000;
        // 2 distinct IPs seen, cap 3 -> a new IP is allowed.
        let mut inp = inputs();
        inp.ip_distinct = 2;
        let d = decide_subscribe_risk(&c, Some("203.0.113.3"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_OK);
        // 3 distinct IPs seen, new IP -> deny 403, sliding mode: no block row.
        inp.ip_distinct = 3;
        let d = decide_subscribe_risk(&c, Some("203.0.113.4"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_IP_LIMIT);
        assert_eq!(d.retry_after, None);
        assert_eq!(d.blocked_until, None);
        assert!(d.save_block.is_none());
        // Same 3rd IP again -> allowed (already seen).
        inp.ip_seen = true;
        let d = decide_subscribe_risk(&c, Some("203.0.113.3"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
    }

    #[test]
    fn risk_decide_ip_limit_fixed_block_denies_all_until_expiry() {
        let mut c = cfg();
        c.ip_block_seconds = 3600;
        let now = 1_700_000_000;
        // First trigger writes a block row: deny with retry_after = duration.
        let mut inp = inputs();
        inp.ip_distinct = 3;
        let d = decide_subscribe_risk(&c, Some("203.0.113.4"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.retry_after, Some(3600));
        assert_eq!(d.blocked_until, Some(now + 3600));
        assert_eq!(
            d.save_block,
            Some((SUBSCRIBE_RISK_BLOCK_IP_LIMIT, now + 3600))
        );
        // While the block is active, even a seen IP is denied.
        inp.ip_block_until = Some(now + 3600);
        inp.ip_seen = true;
        inp.ip_distinct = 1;
        let d = decide_subscribe_risk(&c, Some("203.0.113.1"), "ClashMeta/1.0", now + 60, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.retry_after, Some(3540));
        // After expiry the block no longer denies (window restarts empty).
        let d = decide_subscribe_risk(&c, Some("203.0.113.1"), "ClashMeta/1.0", now + 3601, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
    }

    #[test]
    fn risk_decide_rate_limit_sliding_retry_after_uses_oldest() {
        let mut c = cfg();
        c.rate_enabled = true;
        let now = 1_700_000_000;
        let mut inp = inputs();
        inp.rate_count = 10;
        inp.rate_oldest = Some(now - 100);
        let d = decide_subscribe_risk(&c, Some("203.0.113.1"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_RATE_LIMIT);
        // oldest + window - now = (now-100) + 86400 - now = 86300.
        assert_eq!(d.retry_after, Some(86300));
        // 9 pulls -> allowed.
        inp.rate_count = 9;
        let d = decide_subscribe_risk(&c, Some("203.0.113.1"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
    }

    #[test]
    fn risk_decide_unknown_ip_skips_ip_rule_but_not_rate() {
        let mut c = cfg();
        c.rate_enabled = true;
        let now = 1_700_000_000;
        let mut inp = inputs();
        inp.ip_distinct = 99;
        inp.rate_count = 10;
        inp.rate_oldest = Some(now - 10);
        let d = decide_subscribe_risk(&c, None, "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_RATE_LIMIT);
        inp.rate_count = 0;
        let d = decide_subscribe_risk(&c, None, "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_UNKNOWN_IP);
    }

    #[test]
    fn risk_decide_alert_only_never_denies_but_records_reason() {
        let mut c = cfg();
        c.ip_action = "alert_only".to_string();
        let now = 1_700_000_000;
        let mut inp = inputs();
        inp.ip_distinct = 3;
        let d = decide_subscribe_risk(&c, Some("203.0.113.9"), "ClashMeta/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_IP_LIMIT);
        assert!(d.save_block.is_none());
    }

    #[test]
    fn risk_decide_ua_alert_only_continues_to_ip_check() {
        let mut c = cfg();
        c.ua_blacklist_enabled = true;
        c.ua_blacklist = "badbot".to_string();
        c.ua_action = "alert_only".to_string();
        let now = 1_700_000_000;
        let mut inp = inputs();
        inp.ip_distinct = 3;
        // UA alert recorded, but the IP deny still fires.
        let d = decide_subscribe_risk(&c, Some("203.0.113.9"), "BadBot/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Deny);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_IP_LIMIT);
        // Without the IP trigger, the UA alert reason survives as allow.
        inp.ip_distinct = 1;
        let d = decide_subscribe_risk(&c, Some("203.0.113.9"), "BadBot/1.0", now, &inp);
        assert_eq!(d.decision, RiskDecisionKind::Allow);
        assert_eq!(d.reason, SUBSCRIBE_RISK_REASON_UA_BLACKLIST);
    }
}
