pub mod admin;
pub mod admin_ops;
pub mod captcha;
pub mod client;
pub mod coupon;
pub mod device;
pub mod gift_card;
pub mod guest;
pub mod ip_ban;
pub mod mail;
pub mod node_registry;
pub mod order;
pub mod passport;
pub mod payment;
pub mod plan;
pub mod risk;
pub mod server;
pub mod statistical;
pub mod telegram;
pub mod telegram_suite;
pub mod theme;
pub mod ticket;
pub mod ticket_image;
pub mod traffic_reset;
pub mod traffic_reset_admin;
pub mod two_factor;
pub mod update;
pub mod user;

use rand::RngExt;

use crate::models::normalize_email;

/// One-based page containing the last item. Empty lists still have page 1.
pub fn last_page(total: i64, per_page: i64) -> i64 {
    (total.max(1) - 1) / per_page.max(1) + 1
}

/// Replaces both subscription credentials and returns the UUID and node group
/// from the same row version, including when another writer holds its lock.
pub(crate) async fn rotate_user_credentials(
    db: &sqlx::PgPool,
    user_id: i64,
    new_uuid: uuid::Uuid,
    new_token: &str,
) -> Result<Option<(uuid::Uuid, Option<i64>)>, sqlx::Error> {
    sqlx::query_as(
        "WITH prior AS (
             SELECT id, uuid, group_id FROM v2_user WHERE id = $3 FOR UPDATE
         )
         UPDATE v2_user AS u SET uuid = $1, token = $2, updated_at = NOW()
         FROM prior WHERE u.id = prior.id RETURNING prior.uuid, prior.group_id",
    )
    .bind(new_uuid)
    .bind(new_token)
    .bind(user_id)
    .fetch_optional(db)
    .await
}

/// Round-22 A22-P2-1 (`round22_money_graph_lock`): global
/// lock-order scheme for the money graph. The declared row
/// order is coupon -> plan -> group -> order rows (id order)
/// -> recon/attempt -> user rows (id order), and the named
/// paths pre-lock in that order where they can (create:
/// coupon->plan->user; open: coupon->plan->group->orders->
/// user; assign/update_user: plan->group->users). But
/// order-first paths (clawback / cancel / checkout /
/// callback / settle / manual recon) learn their coupon /
/// snapshot-plan / user set only from the order row itself,
/// so no per-path pre-lock ordering can make every edge
/// acyclic -- rounds 19-21 proved that by regenerating a
/// ring one edge over each time. The closing mechanism is
/// therefore serialization: every transaction that locks
/// rows from two or more of {coupon, plan, order, user,
/// ticket} takes this ONE transaction advisory lock first, before
/// any row lock. Participants then cannot deadlock with
/// each other at all (single lock, taken first, released
/// at commit/rollback); row locks inside still provide
/// the correctness/isolation semantics. Money transactions
/// are short and panel-scale, so serializing them is the
/// accepted cost. Paths that lock only one class (traffic
/// commit, check-in credit, device count sync) do not take
/// it and cannot form a ring with a participant: they never
/// wait on a second class while holding the first.
/// Round-23 A23-P2-1 (`round23_money_graph_all_write_paths`):
/// single-statement cascade writes count as multi-class --
/// drop_coupon (RI SET NULL locks referencing orders),
/// drop_plan, drop_server_group, drop_payment, sort_plans
/// (input-order plan locks), passport registration (invite
/// lock + FK key-share on inviter/group/plan), and ticket
/// replies (ticket lock + message FK on user) all take the
/// lock first too. Full write-path rescan in fix-round23.
/// Round-25 A25-P2-1 (`round25_ticket_create_advisory`):
/// ticket create / withdraw-ticket create (user FOR UPDATE,
/// then existing-ticket FOR UPDATE) are the same two-class
/// shape in the opposite order and take the lock first too
/// (participants 39/40 of 75 production tx entries; the
/// remaining non-participants were re-classified entry by
/// entry in round25-auditorA.md -- single-class or
/// user-first aligned).
/// Nested-call rule: a participant must not start another
/// participant transaction before committing/rolling back
/// (open-after-callback starts after commit, and top-up
/// dispatch uses the existing open transaction).
pub(crate) async fn money_graph_lock_round22(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('xboard-money-graph-round22'))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Default email whitelist suffixes (`App\Utils\Dict::EMAIL_WHITELIST_SUFFIX_DEFAULT`).
pub const DEFAULT_EMAIL_WHITELIST_SUFFIXES: &[&str] = &[
    "gmail.com",
    "qq.com",
    "163.com",
    "yahoo.com",
    "sina.com",
    "126.com",
    "outlook.com",
    "yeah.net",
    "foxmail.com",
];

/// Redis cache key builder aligned with `App\Utils\CacheKey::get`.
pub mod cache_keys {
    pub fn email_verify_code(email: &str) -> String {
        format!("EMAIL_VERIFY_CODE_{email}")
    }

    pub fn last_send_email_verify_timestamp(email: &str) -> String {
        format!("LAST_SEND_EMAIL_VERIFY_TIMESTAMP_{email}")
    }

    pub fn temp_token(token: &str) -> String {
        // Round-14 E14-P2-3: one-time tokens are stored under
        // their SHA-256, never plaintext (same口径 as sessions).
        // Tokens issued before this change (TTL <= 300s) are
        // explicitly invalidated and must be re-requested.
        format!("TEMP_TOKEN_{}", crate::crypto::sha256_hex(token))
    }

    /// H01/L04: purpose-bound one-time login token (`magic` | `quick`).
    /// A magic link and a quick-login token live in different
    /// namespaces, so disabling magic-link login can void magic tokens
    /// without touching quick-login (and vice versa).
    pub fn temp_token_purpose(purpose: &str, token: &str) -> String {
        format!("TEMP_TOKEN_{purpose}_{}", crate::crypto::sha256_hex(token))
    }

    /// L04: purpose-bound email verification code (`register` |
    /// `reset` | `general` for legacy senders that name no purpose).
    pub fn email_verify_code_purpose(purpose: &str, email: &str) -> String {
        format!("EMAIL_VERIFY_CODE_{purpose}_{email}")
    }

    pub fn email_verify_attempts_purpose(purpose: &str, email: &str) -> String {
        format!("EMAIL_VERIFY_ATTEMPTS_{purpose}_{email}")
    }

    pub fn last_send_email_verify_purpose(purpose: &str, email: &str) -> String {
        format!("LAST_SEND_EMAIL_VERIFY_TIMESTAMP_{purpose}_{email}")
    }

    pub fn register_ip_rate_limit(ip: &str) -> String {
        format!("REGISTER_IP_RATE_LIMIT_{ip}")
    }

    pub fn last_send_login_with_mail_link(email: &str) -> String {
        format!("LAST_SEND_LOGIN_WITH_MAIL_LINK_TIMESTAMP_{email}")
    }

    pub fn password_error_limit(email: &str) -> String {
        format!("PASSWORD_ERROR_LIMIT_{email}")
    }

    pub fn forget_request_limit(email: &str) -> String {
        format!("FORGET_REQUEST_LIMIT_{email}")
    }

    pub fn email_verify_attempts(email: &str) -> String {
        format!("EMAIL_VERIFY_ATTEMPTS_{email}")
    }

    pub fn login_ip_error_limit(ip: &str) -> String {
        format!("LOGIN_IP_ERROR_LIMIT_{ip}")
    }

    pub fn send_email_ip_limit(ip: &str) -> String {
        format!("SEND_EMAIL_IP_LIMIT_{ip}")
    }

    pub fn mail_link_ip_limit(ip: &str) -> String {
        format!("MAIL_LINK_IP_LIMIT_{ip}")
    }

    pub fn mail_template(name: &str) -> String {
        format!("mail_template:{name}")
    }

    /// Pending 2FA challenge issued after password login (`user_id` value).
    pub fn two_factor_challenge(token: &str) -> String {
        format!("TWO_FACTOR_CHALLENGE_{}", crate::crypto::sha256_hex(token))
    }

    /// Guess counter for one 2FA challenge (same TTL as the challenge).
    pub fn two_factor_challenge_attempts(token: &str) -> String {
        format!(
            "TWO_FACTOR_CHALLENGE_ATTEMPTS_{}",
            crate::crypto::sha256_hex(token)
        )
    }

    /// Per-user 2FA guess budget across parallel challenges.
    pub fn two_factor_user_attempts(user_id: i64) -> String {
        format!("TWO_FACTOR_USER_ATTEMPTS_{user_id}")
    }

    pub fn schedule_last_check_at() -> &'static str {
        "SCHEDULE_LAST_CHECK_AT"
    }

    pub fn last_send_email_remind_traffic(user_id: i64) -> String {
        format!("LAST_SEND_EMAIL_REMIND_TRAFFIC_{user_id}")
    }

    pub fn server_last_check_at(server_type: &str, server_id: i64) -> String {
        format!(
            "SERVER_{}_LAST_CHECK_AT_{server_id}",
            server_type.to_ascii_uppercase()
        )
    }
}

/// Validates strict email syntax and `<= 64` char normalized length (`email:strict|max:64`).
pub fn validate_and_normalize_email(raw: &str) -> Option<String> {
    let normalized = normalize_email(raw);
    if normalized.is_empty() || normalized.chars().count() > 64 {
        return None;
    }
    let (local, domain) = normalized.rsplit_once('@')?;
    if local.is_empty()
        || domain.len() < 3
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || local.chars().any(char::is_whitespace)
        || domain.chars().any(char::is_whitespace)
    {
        return None;
    }
    // Verify domain parses cleanly as a valid DNS host (rejecting IP literals or malformed labels)
    match url::Host::parse(domain) {
        Ok(url::Host::Domain(d)) if d.contains('.') => Some(normalized),
        _ => None,
    }
}

/// Normalizes a domain suffix via IDNA UTS-46 ASCII (`App\Utils\Helper::emailSuffixVerify`).
pub fn normalize_domain_suffix(domain: &str) -> String {
    let trimmed = domain.trim().trim_start_matches('@');
    match url::Host::parse(trimmed) {
        Ok(url::Host::Domain(ascii)) => ascii.to_ascii_lowercase(),
        _ => trimmed.to_lowercase(),
    }
}

/// Checks whether `email`'s domain matches any suffix in `allowed_suffixes`.
pub fn verify_email_suffix(email: &str, allowed_suffixes: &[String]) -> bool {
    let Some((_, domain)) = email.trim().rsplit_once('@') else {
        return false;
    };
    if domain.is_empty() {
        return false;
    }
    let normalized_target = normalize_domain_suffix(domain);
    allowed_suffixes
        .iter()
        .map(|s| normalize_domain_suffix(s))
        .any(|allowed| !allowed.is_empty() && allowed == normalized_target)
}

/// Generates a cryptographically random 32-character lowercase hex string (`Helper::guid(false)`).
pub fn random_hex_32() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill(&mut bytes);
    hex::encode(bytes)
}

/// Generates a cryptographically random 6-digit numeric verification code (`100000..=999999`).
pub fn random_six_digit_code() -> String {
    let code: u32 = rand::rng().random_range(100_000..=999_999);
    code.to_string()
}

/// Generates a cryptographically random alphanumeric string (`Helper::randomChar`).
pub fn random_alphanum(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

/// Generates an uppercase alphanumeric string (`A-Z0-9`) for gift card codes.
pub fn random_upper_alphanum(len: usize) -> String {
    const CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut rng = rand::rng();
    (0..len)
        .map(|_| {
            let idx = rng.random_range(0..CHARSET.len());
            CHARSET[idx] as char
        })
        .collect()
}

/// Parses a yuan value (`serde_json::Value` number or string like `19.9`, `"19.90"`, `20`) into exact
/// integer cents (`i64`) without floating-point arithmetic.
pub fn parse_yuan_value_to_cents(val: &serde_json::Value) -> Option<i64> {
    parse_decimal_value_scaled(val, 2)
}

fn parse_decimal_value_scaled(val: &serde_json::Value, scale: u32) -> Option<i64> {
    match val {
        serde_json::Value::String(s) => parse_decimal_str_scaled(s, scale),
        serde_json::Value::Number(n) => parse_decimal_str_scaled(&n.to_string(), scale),
        _ => None,
    }
}

/// Rounds a decimal to `scale` places, ties away from zero. Payment receipts
/// use the stricter `payments::parse_major_to_cents` instead.
pub fn parse_decimal_str_scaled(raw: &str, scale: u32) -> Option<i64> {
    let raw = raw.trim();
    let (negative, digits) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }

    let keep = fraction.len().min(scale as usize);
    let (kept, rest) = fraction.as_bytes().split_at(keep);
    let mut value = 0_u64;
    for digit in whole.bytes().chain(kept.iter().copied()) {
        if !digit.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(digit - b'0'))?;
    }
    if !rest.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if value != 0 && keep < scale as usize {
        value = value.checked_mul(10_u64.checked_pow(scale - keep as u32)?)?;
    }
    if rest.first().is_some_and(|&d| d >= b'5') {
        value = value.checked_add(1)?;
    }
    let value = i128::from(value);
    i64::try_from(if negative { -value } else { value }).ok()
}

/// Default withdraw methods (`App\Utils\Dict::WITHDRAW_METHOD_WHITELIST_DEFAULT`).
pub const DEFAULT_WITHDRAW_METHODS: &[&str] = &["支付宝", "USDT", "Paypal"];

#[cfg(test)]
mod decimal_tests {
    use super::{parse_decimal_str_scaled as scaled, parse_yuan_value_to_cents as yuan};
    use crate::payments::parse_major_to_cents;
    use serde_json::json;

    #[test]
    fn rejects_invalid_decimals_including_repeated_signs() {
        for s in [
            "", ".", "+", "-", "1.250x", "1.0.1", "1e2", "--1.25", "+-1", "++1", "-+1",
        ] {
            assert_eq!(yuan(&json!(s)), None, "{s}");
        }
        for v in [json!(null), json!(false), json!([]), json!({})] {
            assert_eq!(yuan(&v), None);
        }
    }

    #[test]
    fn decimal_rounding_and_receipt_precision_stay_distinct() {
        assert_eq!(yuan(&json!(19.9)), Some(1990));
        assert_eq!(yuan(&json!(" +19.995 ")), Some(2000));
        assert_eq!(yuan(&json!("-.005")), Some(-1));
        assert_eq!(scaled("1.", 4), Some(10000));
        assert_eq!(scaled(".5", 0), Some(1));
        assert_eq!(scaled("-1.499", 0), Some(-1));
        assert_eq!(scaled("0.00005", 4), Some(1));
        assert!(parse_major_to_cents("19.995").is_err());
        assert_eq!(parse_major_to_cents("19.9900").unwrap(), 1999);
        assert_eq!(scaled("92233720368547758.074", 2), Some(i64::MAX));
        assert_eq!(scaled("92233720368547758.075", 2), None);
        assert_eq!(scaled("-92233720368547758.075", 2), Some(i64::MIN));
        assert_eq!(scaled("-92233720368547758.085", 2), None);
    }

    #[test]
    fn decimal_scale_overflow_is_checked() {
        assert_eq!(scaled("1", 39), None);
        assert_eq!(scaled("1", u32::MAX), None);
    }
}

#[cfg(test)]
mod cache_key_tests_round14 {
    use super::cache_keys;

    #[test]
    fn hashed_token_keys_round14() {
        // E14-P2-3: no plaintext token in any KV key; distinct
        // purposes stay distinct; attempts key differs from the
        // challenge key for the same token.
        let token = "0123456789abcdef0123456789abcdef";
        for key in [
            cache_keys::temp_token(token),
            cache_keys::temp_token_purpose("magic", token),
            cache_keys::temp_token_purpose("quick", token),
            cache_keys::two_factor_challenge(token),
            cache_keys::two_factor_challenge_attempts(token),
        ] {
            assert!(!key.contains(token), "{key}");
            assert!(key.contains(&crate::crypto::sha256_hex(token)), "{key}");
        }
        assert_ne!(
            cache_keys::temp_token_purpose("magic", token),
            cache_keys::temp_token_purpose("quick", token)
        );
        assert_ne!(
            cache_keys::two_factor_challenge(token),
            cache_keys::two_factor_challenge_attempts(token)
        );
    }
}
