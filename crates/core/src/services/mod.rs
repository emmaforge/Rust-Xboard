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
        format!("TEMP_TOKEN_{token}")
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
        format!("TWO_FACTOR_CHALLENGE_{token}")
    }

    /// Guess counter for one 2FA challenge (same TTL as the challenge).
    pub fn two_factor_challenge_attempts(token: &str) -> String {
        format!("TWO_FACTOR_CHALLENGE_ATTEMPTS_{token}")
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
    let raw = match val {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    parse_decimal_str_scaled(&raw, 2)
}

/// Parses a decimal string with exact scaling (`10^scale`) using integer math (`scale=2` for cents,
/// `scale=4` for basis points, `scale=2` for percentage bps where `1.5%` -> `150` bps).
pub fn parse_decimal_str_scaled(raw: &str, scale: u32) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (neg, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let factor = 10_i128.pow(scale);
    let (whole_str, frac_str) = match unsigned.split_once('.') {
        Some((w, f)) => (w, f),
        None => (unsigned, ""),
    };
    if whole_str.is_empty() && frac_str.is_empty() {
        return None;
    }
    let whole: i128 = if whole_str.is_empty() {
        0
    } else {
        whole_str.parse().ok()?
    };
    let mut frac_digits = String::with_capacity(scale as usize);
    let mut extra_digit = None;
    for (idx, ch) in frac_str.chars().enumerate() {
        if !ch.is_ascii_digit() {
            return None;
        }
        if idx < scale as usize {
            frac_digits.push(ch);
        } else if idx == scale as usize {
            extra_digit = ch.to_digit(10);
        }
    }
    while frac_digits.len() < scale as usize {
        frac_digits.push('0');
    }
    let mut frac: i128 = if frac_digits.is_empty() {
        0
    } else {
        frac_digits.parse().ok()?
    };
    if extra_digit.is_some_and(|d| d >= 5) {
        frac += 1;
    }
    let mut total = whole.checked_mul(factor)?.checked_add(frac)?;
    if neg {
        total = -total;
    }
    i64::try_from(total).ok()
}

/// Default withdraw methods (`App\Utils\Dict::WITHDRAW_METHOD_WHITELIST_DEFAULT`).
pub const DEFAULT_WITHDRAW_METHODS: &[&str] = &["支付宝", "USDT", "Paypal"];
