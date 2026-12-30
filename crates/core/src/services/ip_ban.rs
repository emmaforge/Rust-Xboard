//! IP brute-force ban (防爆破): probe-path scanning, repeated
//! email/password login failures, and repeated wrong node/machine
//! keys accumulate per-IP counters; reaching the configured
//! threshold bans the IP for a configured duration. Probe/login bans
//! cover the panel backend; a node-key ban covers only the node API
//! (see below), so a misconfigured node cannot lock its egress IP
//! out of the whole panel.
//!
//! Storage is PostgreSQL `v2_ephemeral_kv` (same store as the existing
//! login failure counters), so bans survive restarts and Redis
//! toggling, and expire by TTL — no migration, no cleanup job.
//!
//! Safety rails, by design:
//! - **Default OFF.** Enabling is an explicit admin decision; shared
//!   egress IPs (carrier NAT, office/hotspot uplinks) mean one
//!   attacker's ban can hit innocent users behind the same address.
//! - Loopback / private / link-local resolved IPs are never banned
//!   (LAN admin access, or a proxy misconfiguration collapsing every
//!   client onto one internal address).
//! - An admin-managed whitelist (IP or CIDR, comma/newline separated)
//!   is never banned and never counted — the operator whitelists
//!   their own address before enabling.
//! - Machine callbacks are exempt from probe counting and panel-ban
//!   enforcement: payment notify, Telegram webhook, node server
//!   API/WS, health. Banning a payment gateway's shared egress must
//!   never break crediting. The node API has its own wrong-key
//!   counter instead: 401/403 answers on node paths accumulate, a
//!   successful node request clears the counter (a node with one
//!   stale endpoint but otherwise-correct reporting never bans
//!   itself), and reaching the threshold blocks only node paths for
//!   that IP — payment/TG/panel stay reachable, and the ban shows in
//!   the blacklist log for one-click unban after a token fix.
//! - The IP used is the existing trusted-proxy real-client-IP
//!   resolution (`resolve_real_client_ip`): `CF-Connecting-IP` /
//!   `X-Forwarded-For` are only honoured behind trusted proxies, so a
//!   direct client cannot forge a victim's IP to get them banned.

use std::net::IpAddr;

use crate::security::IpCidr;
use crate::settings::SettingService;

pub const IP_BAN_ENABLE_KEY: &str = "ip_ban_enable";
pub const IP_BAN_PROBE_THRESHOLD_KEY: &str = "ip_ban_probe_threshold";
pub const IP_BAN_LOGIN_THRESHOLD_KEY: &str = "ip_ban_login_threshold";
pub const IP_BAN_NODE_KEY_THRESHOLD_KEY: &str = "ip_ban_node_key_threshold";
pub const IP_BAN_WINDOW_MINUTES_KEY: &str = "ip_ban_window_minutes";
pub const IP_BAN_MINUTES_KEY: &str = "ip_ban_minutes";
pub const IP_BAN_WHITELIST_KEY: &str = "ip_ban_whitelist";

pub const DEFAULT_PROBE_THRESHOLD: i64 = 30;
pub const DEFAULT_LOGIN_THRESHOLD: i64 = 20;
pub const DEFAULT_NODE_KEY_THRESHOLD: i64 = 30;
pub const DEFAULT_WINDOW_MINUTES: i64 = 10;
pub const DEFAULT_BAN_MINUTES: i64 = 60;

#[derive(Debug, Clone)]
pub struct IpBanConfig {
    pub enabled: bool,
    pub probe_threshold: i64,
    pub login_threshold: i64,
    pub node_key_threshold: i64,
    pub window_minutes: i64,
    pub ban_minutes: i64,
    pub whitelist: Vec<IpCidr>,
}

impl Default for IpBanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            probe_threshold: DEFAULT_PROBE_THRESHOLD,
            login_threshold: DEFAULT_LOGIN_THRESHOLD,
            node_key_threshold: DEFAULT_NODE_KEY_THRESHOLD,
            window_minutes: DEFAULT_WINDOW_MINUTES,
            ban_minutes: DEFAULT_BAN_MINUTES,
            whitelist: Vec::new(),
        }
    }
}

impl IpBanConfig {
    /// Loads + clamps config. Any settings read failure yields the
    /// disabled default: a broken settings store must fail open for
    /// availability, never ban everyone.
    pub async fn load(settings: &SettingService) -> Self {
        let enabled = settings
            .get_bool(IP_BAN_ENABLE_KEY, false)
            .await
            .unwrap_or(false);
        if !enabled {
            return Self::default();
        }
        let probe_threshold = settings
            .get_i64(IP_BAN_PROBE_THRESHOLD_KEY, DEFAULT_PROBE_THRESHOLD)
            .await
            .unwrap_or(DEFAULT_PROBE_THRESHOLD)
            .clamp(1, 10_000);
        let login_threshold = settings
            .get_i64(IP_BAN_LOGIN_THRESHOLD_KEY, DEFAULT_LOGIN_THRESHOLD)
            .await
            .unwrap_or(DEFAULT_LOGIN_THRESHOLD)
            .clamp(1, 10_000);
        let node_key_threshold = settings
            .get_i64(IP_BAN_NODE_KEY_THRESHOLD_KEY, DEFAULT_NODE_KEY_THRESHOLD)
            .await
            .unwrap_or(DEFAULT_NODE_KEY_THRESHOLD)
            .clamp(1, 10_000);
        let window_minutes = settings
            .get_i64(IP_BAN_WINDOW_MINUTES_KEY, DEFAULT_WINDOW_MINUTES)
            .await
            .unwrap_or(DEFAULT_WINDOW_MINUTES)
            .clamp(1, 1_440);
        let ban_minutes = settings
            .get_i64(IP_BAN_MINUTES_KEY, DEFAULT_BAN_MINUTES)
            .await
            .unwrap_or(DEFAULT_BAN_MINUTES)
            .clamp(1, 43_200);
        let whitelist_raw = settings
            .get_string(IP_BAN_WHITELIST_KEY, "")
            .await
            .unwrap_or_default();
        Self {
            enabled,
            probe_threshold,
            login_threshold,
            node_key_threshold,
            window_minutes,
            ban_minutes,
            whitelist: parse_whitelist(&whitelist_raw),
        }
    }

    pub fn window_ttl_secs(&self) -> u64 {
        u64::try_from(self.window_minutes.saturating_mul(60)).unwrap_or(600)
    }

    pub fn ban_ttl_secs(&self) -> u64 {
        u64::try_from(self.ban_minutes.saturating_mul(60)).unwrap_or(3600)
    }
}

pub fn parse_whitelist(raw: &str) -> Vec<IpCidr> {
    raw.split([',', '\n', ';'])
        .filter_map(IpCidr::parse)
        .collect()
}

/// Cache keys (`v2_ephemeral_kv`). The ban key's TTL *is* the ban
/// duration; deleting it (admin/DB) lifts the ban immediately.
/// Normalizes an IP for counting/banning: IPv6 addresses aggregate
/// to their /64 prefix (a single host routinely owns a whole /64 and
/// can rotate addresses inside it per request, which would otherwise
/// reset every counter); IPv4 stays exact. Unparseable input passes
/// through unchanged (exempt checks reject it before counting).
pub fn normalize_ip_for_ban(ip: &str) -> String {
    match ip.trim().parse::<IpAddr>() {
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let masked = u128::from(v6) & (!0u128 << 64);
                format!("{}/64", std::net::Ipv6Addr::from(masked))
            }
        },
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Err(_) => ip.trim().to_string(),
    }
}

pub fn ban_key(ip: &str) -> String {
    format!("IP_BAN_{}", normalize_ip_for_ban(ip))
}

pub fn probe_count_key(ip: &str) -> String {
    format!("IP_BAN_PROBE_COUNT_{}", normalize_ip_for_ban(ip))
}

pub fn login_fail_count_key(ip: &str) -> String {
    format!("IP_BAN_LOGIN_FAIL_COUNT_{}", normalize_ip_for_ban(ip))
}

pub fn node_key_fail_count_key(ip: &str) -> String {
    format!("IP_BAN_NODE_KEY_FAIL_COUNT_{}", normalize_ip_for_ban(ip))
}

/// Node-API-only ban key: separate from the panel-wide [`ban_key`]
/// so a wrong-key ban never blocks panel/payment/TG traffic from
/// the same egress IP.
pub fn node_key_ban_key(ip: &str) -> String {
    format!("IP_BAN_NODE_KEY_{}", normalize_ip_for_ban(ip))
}

/// Node server API / WS paths — the only paths the node-key counter
/// counts and the node-key ban enforces on.
pub fn is_node_path(path: &str) -> bool {
    path.starts_with("/api/v1/server/") || path.starts_with("/api/v2/server/") || path == "/ws"
}

/// Whether a finished node-path response is a wrong-key failure:
/// node/machine auth answers 401 (wrong/missing token), 403
/// (disabled machine), or 422 — the legacy validation shape for a
/// wrong global `server_token` / missing token / bad node_id on node
/// paths (H02: counted without changing the 422 wire semantics).
/// 400s (missing machine_id etc.), 404s (unknown endpoint) and 429s
/// never count — they are not key guessing.
pub fn is_node_key_failure(path: &str, status: u16) -> bool {
    is_node_path(path) && (status == 401 || status == 403 || status == 422)
}

/// Whether a finished node-path response proves a correct key and
/// clears the wrong-key counter (2xx, 304 config-not-modified).
/// H02: 101 is NOT success — WS auth happens before upgrade now, and
/// a bare upgrade must never clear the counter (it used to, so WS
/// key guessing reset its own count on every attempt).
pub fn is_node_key_success(path: &str, status: u16) -> bool {
    is_node_path(path) && ((200..300).contains(&status) || status == 304)
}

/// IPs that must never be banned or counted: unparseable, loopback,
/// private, link-local, unspecified, multicast, and whitelisted.
pub fn is_exempt_ip(ip_str: &str, whitelist: &[IpCidr]) -> bool {
    let Ok(ip) = ip_str.trim().parse::<IpAddr>() else {
        return true;
    };
    let canonical = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    };
    let non_public = match canonical {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                // CGNAT shared space: one ban would hit every
                // subscriber behind the carrier NAT.
                || (o[0] == 100 && (64..128).contains(&o[1]))
                // Documentation / benchmarking / reserved: never a
                // real client address.
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240
        }
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                // Documentation 2001:db8::/32, benchmarking
                // 2001:2::/48, discard-only 100::/64.
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                || (seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0)
        }
    };
    if non_public {
        return true;
    }
    whitelist.iter().any(|cidr| cidr.contains(canonical))
}

/// Machine-callback paths exempt from counting and enforcement.
pub fn is_exempt_path(path: &str) -> bool {
    path == "/api/v1/health"
        || path.starts_with("/api/v1/guest/payment/notify/")
        || path == "/api/v1/guest/telegram/webhook"
        || path.starts_with("/api/v1/server/")
        || path.starts_with("/api/v2/server/")
        || path == "/ws"
}

/// Well-known scanner probe paths (served the SPA shell or a 404 by
/// the fallback; either way no legitimate panel client requests them).
const SCANNER_PATH_PREFIXES: &[&str] = &[
    "/.env",
    "/.git",
    "/wp-admin",
    "/wp-login",
    "/wp-content",
    "/wp-includes",
    "/phpmyadmin",
    "/pma",
    "/admin.php",
    "/actuator",
    "/cgi-bin",
    "/vendor/phpunit",
    "/.aws",
    "/config.php",
    "/xmlrpc.php",
    "/solr",
    "/jenkins",
    "/manager/html",
];

/// Legitimate first segments under `/api/v2/` besides the admin
/// secure path itself. A 404 inside one of these namespaces is an
/// ordinary client/API mismatch (e.g. an old client calling a
/// removed endpoint), never admin-path guessing, so it must not
/// count toward a ban. (`server` is already exempt as a machine
/// callback; listed here so the namespace set stays complete if the
/// exemption ever changes.)
const LEGIT_V2_NAMESPACES: &[&str] = &["passport", "client", "user", "server"];

/// Legitimate top-level segments on the backend host: user-portal SPA
/// routes, static/theme/upload prefixes and well-known files. The
/// admin console itself lives at `/{secure_path}`, so any other
/// top-level segment is a secure-path guess (`/admin`, `/backend`,
/// ...) even though the SPA fallback answers it with the shell (200).
const LEGIT_TOP_SEGMENTS: &[&str] = &[
    "api",
    "assets",
    "theme",
    "uploads",
    "ws",
    "s",
    ".well-known",
    "login",
    "register",
    "forgot-password",
    "dashboard",
    "plans",
    "orders",
    "tickets",
    "invites",
    "knowledge",
    "profile",
    "topup",
    "gift-cards",
    "nodes",
    "content",
];

/// Whether a finished request counts as backend admin-path probing.
/// Deliberately narrow — the target is guessing the admin secure
/// path, not general API misuse:
/// - `404` on `/api/v2/{segment}/...` where `{segment}` is neither a
///   legitimate v2 namespace ([`LEGIT_V2_NAMESPACES`]) nor the real
///   configured `secure_path` — i.e. a wrong-secure-path guess. A
///   404 under the *correct* secure path (stale admin frontend,
///   typo'd sub-route) does not count, and neither do ordinary
///   user/guest/client API 404s under `/api/v1/` or the legit v2
///   namespaces, so old clients cannot get their users banned.
/// - scanner-signature paths regardless of status (the SPA fallback
///   answers some with the shell, which must not hide the probe; no
///   legitimate panel client ever requests them).
/// - unknown top-level segments (`/admin`, `/backend`, ...) on
///   200/404: the admin console lives at `/{secure_path}`, so these
///   are secure-path guesses; the SPA shell answering 200 must not
///   hide them. Legitimate user routes/static prefixes
///   ([`LEGIT_TOP_SEGMENTS`]), dotted file names (favicon etc.), the
///   real secure path, and caller-supplied `extra_exempt_segments`
///   (theme entry segment from `app_url`, custom subscribe path)
///   never count.
///
/// `secure_path` is compared in constant time so the counting
/// decision cannot become a timing oracle for the secret segment.
pub fn is_probe(
    path: &str,
    status: u16,
    secure_path: &str,
    extra_exempt_segments: &[&str],
) -> bool {
    if is_exempt_path(path) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if SCANNER_PATH_PREFIXES.iter().any(|p| {
        lower == *p || lower.starts_with(&format!("{p}/")) || lower.starts_with(&format!("{p}."))
    }) {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/api/v2/") {
        if status != 404 {
            return false;
        }
        let segment = rest.split('/').next().unwrap_or("");
        if segment.is_empty() || LEGIT_V2_NAMESPACES.contains(&segment) {
            return false;
        }
        // M40: unresolved secure path (settings read failure) must
        // not turn the real entry into a probe — fail closed on
        // counting, not on the admin.
        if secure_path.is_empty() {
            return false;
        }
        return !crate::crypto::constant_time_eq_str(segment, secure_path);
    }
    if path == "/api" || path.starts_with("/api/") {
        return false;
    }
    // Unknown top-level segment = admin secure-path guess. Only
    // 200 (SPA shell) / 404 count; 403/5xx etc. never do.
    if status != 200 && status != 404 {
        return false;
    }
    let segment = path.trim_start_matches('/').split('/').next().unwrap_or("");
    if segment.is_empty() || segment.contains('.') || LEGIT_TOP_SEGMENTS.contains(&segment) {
        return false;
    }
    // M40: exempt entries may be multi-segment paths (custom
    // subscribe path `a/b`, app_url entry `x/y`): match the whole
    // path prefix, not just the first segment — otherwise every
    // legitimate pull under a multi-segment subscribe path counted
    // as probing and banned the puller.
    let trimmed_path = path.trim_matches('/');
    for exempt in extra_exempt_segments {
        let exempt = exempt.trim_matches('/');
        if !exempt.is_empty()
            && (trimmed_path == exempt
                || trimmed_path
                    .strip_prefix(exempt)
                    .is_some_and(|rest| rest.starts_with('/')))
        {
            return false;
        }
    }
    // M40: unresolved secure path => do not count (see v2 branch).
    if secure_path.is_empty() {
        return false;
    }
    !crate::crypto::constant_time_eq_str(segment, secure_path)
}

/// Ban trigger reasons stored in the ban record.
pub const BAN_REASON_PROBE: &str = "probe";
pub const BAN_REASON_LOGIN: &str = "login";
pub const BAN_REASON_NODE_KEY: &str = "node_key";
pub const BAN_REASON_MANUAL: &str = "manual";

/// Metadata stored as the ban key's value (JSON). Legacy bans written
/// before the blacklist log existed hold a bare `"probe"` / `"login"`
/// string; [`decode_ban_record`] still reads those.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BanRecord {
    /// `probe` | `login` | `node_key` | `manual`
    pub reason: String,
    /// Trigger count inside the window (0 for manual bans).
    #[serde(default)]
    pub count: i64,
    /// Counting window in minutes at trigger time (0 for manual).
    #[serde(default)]
    pub window_minutes: i64,
    /// Admin note (manual bans only).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Unix seconds when the ban was created (0 = unknown, legacy).
    #[serde(default)]
    pub banned_at: i64,
}

impl BanRecord {
    pub fn new(reason: &str, count: i64, window_minutes: i64, note: &str) -> Self {
        Self {
            reason: reason.to_string(),
            count,
            window_minutes,
            note: note.to_string(),
            banned_at: now_epoch_secs(),
        }
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| self.reason.clone())
    }
}

pub fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

/// Reads a ban key value: JSON metadata, or the legacy bare reason.
pub fn decode_ban_record(raw: &str) -> BanRecord {
    if let Ok(rec) = serde_json::from_str::<BanRecord>(raw) {
        return rec;
    }
    BanRecord {
        reason: match raw {
            BAN_REASON_LOGIN => BAN_REASON_LOGIN.to_string(),
            BAN_REASON_NODE_KEY => BAN_REASON_NODE_KEY.to_string(),
            BAN_REASON_MANUAL => BAN_REASON_MANUAL.to_string(),
            _ => BAN_REASON_PROBE.to_string(),
        },
        count: 0,
        window_minutes: 0,
        note: String::new(),
        banned_at: 0,
    }
}

/// One row of the admin blacklist log.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BanListEntry {
    /// Normalized IP (IPv6 shown as its /64 prefix).
    pub ip: String,
    pub reason: String,
    pub count: i64,
    pub window_minutes: i64,
    pub note: String,
    /// Unix seconds; 0 for legacy bans without metadata.
    pub banned_at: i64,
    /// Unix seconds when the ban expires.
    pub expires_at: i64,
}

/// Validates a manual-ban target. Returns the normalized IP string.
/// Rejects unparseable input and exempt addresses (private/loopback/
/// whitelisted can never be banned, manual or automatic — banning a
/// shared internal address would lock out the whole panel).
pub fn validate_manual_ban_ip(raw: &str, whitelist: &[IpCidr]) -> Result<String, &'static str> {
    let ip = raw.trim();
    if ip.parse::<IpAddr>().is_err() {
        return Err("invalid IP address");
    }
    if is_exempt_ip(ip, whitelist) {
        return Err("private, loopback or whitelisted IPs cannot be banned");
    }
    Ok(normalize_ip_for_ban(ip))
}

/// Lists currently-banned IPs from `v2_ephemeral_kv`, newest first.
/// Counter keys share the `IP_BAN_` prefix and are excluded.
pub async fn list_bans(
    pool: &sqlx::PgPool,
    limit: i64,
) -> crate::error::AppResult<Vec<BanListEntry>> {
    let rows: Vec<(String, String, f64)> = sqlx::query_as(
        "SELECT key, value, EXTRACT(EPOCH FROM expires_at)::float8 \
         FROM v2_ephemeral_kv \
         WHERE substr(key, 1, 7) = 'IP_BAN_' \
           AND substr(key, 1, 18) <> 'IP_BAN_PROBE_COUNT' \
           AND substr(key, 1, 23) <> 'IP_BAN_LOGIN_FAIL_COUNT' \
           AND substr(key, 1, 27) <> 'IP_BAN_NODE_KEY_FAIL_COUNT_' \
           AND expires_at > NOW() \
         ORDER BY expires_at DESC LIMIT $1",
    )
    .bind(limit.clamp(1, 1000))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(key, value, expires)| {
            let rec = decode_ban_record(&value);
            BanListEntry {
                ip: key
                    .strip_prefix("IP_BAN_NODE_KEY_")
                    .unwrap_or_else(|| key.trim_start_matches("IP_BAN_"))
                    .to_string(),
                reason: rec.reason,
                count: rec.count,
                window_minutes: rec.window_minutes,
                note: rec.note,
                banned_at: rec.banned_at,
                expires_at: expires as i64,
            }
        })
        .collect())
}

/// Manually bans an IP for `minutes` with an admin note.
pub async fn manual_ban(
    pool: &sqlx::PgPool,
    normalized_ip: &str,
    minutes: i64,
    note: &str,
) -> crate::error::AppResult<()> {
    let rec = BanRecord::new(BAN_REASON_MANUAL, 0, 0, note);
    let ttl = u64::try_from(minutes.clamp(1, 43_200).saturating_mul(60)).unwrap_or(3600);
    crate::db::pg_kv_set(pool, &ban_key(normalized_ip), &rec.encode(), ttl).await
}

/// Lifts a ban and clears its counters so the IP is not instantly
/// re-banned by a stale in-window count. Returns whether a ban existed.
pub async fn unban(pool: &sqlx::PgPool, normalized_ip: &str) -> crate::error::AppResult<bool> {
    let existed = crate::db::pg_kv_get(pool, &ban_key(normalized_ip))
        .await?
        .is_some()
        || crate::db::pg_kv_get(pool, &node_key_ban_key(normalized_ip))
            .await?
            .is_some();
    crate::db::pg_kv_del(pool, &ban_key(normalized_ip)).await?;
    crate::db::pg_kv_del(pool, &node_key_ban_key(normalized_ip)).await?;
    crate::db::pg_kv_del(pool, &probe_count_key(normalized_ip)).await?;
    crate::db::pg_kv_del(pool, &login_fail_count_key(normalized_ip)).await?;
    crate::db::pg_kv_del(pool, &node_key_fail_count_key(normalized_ip)).await?;
    Ok(existed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_detection_covers_secure_path_guessing_and_scanners() {
        let sp = "s3cr3t-admin-path";
        // Wrong admin secure path guesses count.
        assert!(is_probe("/api/v2/admin/config/fetch", 404, sp, &["app"]));
        assert!(is_probe("/api/v2/guess123/user/fetch", 404, sp, &["app"]));
        assert!(is_probe("/api/v2/guess123", 404, sp, &["app"]));
        // Scanner signatures count even when SPA shell answers 200.
        assert!(is_probe("/.env", 200, sp, &["app"]));
        assert!(is_probe("/wp-login.php", 200, sp, &["app"]));
        assert!(is_probe("/phpmyadmin/index.php", 404, sp, &["app"]));
        // Ordinary user/client API 404s must NOT count: old clients
        // calling removed endpoints are not path guessing.
        assert!(!is_probe("/api/v1/nope", 404, sp, &["app"]));
        assert!(!is_probe(
            "/api/v1/user/removed-endpoint",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe("/api/v1/guest/plan/fetch", 404, sp, &["app"]));
        assert!(!is_probe(
            "/api/v2/user/removed-endpoint",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe(
            "/api/v2/passport/auth/removed",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe("/api/v2/client/app/removed", 404, sp, &["app"]));
        // 404 under the CORRECT secure path (stale admin frontend /
        // typo'd sub-route) does not count either.
        assert!(!is_probe(
            "/api/v2/s3cr3t-admin-path/nope",
            404,
            sp,
            &["app"]
        ));
        // Non-404 wrong-path answers and plain page 404s don't count.
        assert!(!is_probe("/api/v2/guess123/user/fetch", 200, sp, &["app"]));
        assert!(!is_probe("/api/v2/guess123/user/fetch", 403, sp, &["app"]));
        assert!(!is_probe("/api/v1/user/info", 200, sp, &["app"]));
        assert!(!is_probe("/api/v1/passport/auth/login", 400, sp, &["app"]));
        assert!(!is_probe("/app/", 404, sp, &["app"]));
        assert!(!is_probe("/", 404, sp, &["app"]));
        assert!(!is_probe("/api/v2/", 404, sp, &["app"]));
        // Machine callbacks never count, even on 404.
        assert!(!is_probe(
            "/api/v1/guest/payment/notify/epay/abc",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe(
            "/api/v1/guest/telegram/webhook",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe(
            "/api/v1/server/UniProxy/config",
            404,
            sp,
            &["app"]
        ));
        assert!(!is_probe("/api/v2/server/ws", 404, sp, &["app"]));
        assert!(!is_probe("/api/v1/health", 404, sp, &["app"]));
        // Top-level secure-path guesses count even though the SPA
        // shell answers 200.
        assert!(is_probe("/admin", 200, sp, &["app"]));
        assert!(is_probe("/backend", 200, sp, &["app"]));
        assert!(is_probe("/wp-admin", 200, sp, &["app"]));
        assert!(is_probe("/guess123", 404, sp, &["app"]));
        // Legit top-level routes/static/theme entry/secure path don't.
        assert!(!is_probe("/login", 200, sp, &["app"]));
        assert!(!is_probe("/dashboard", 200, sp, &["app"]));
        assert!(!is_probe("/assets/index-abc.js", 404, sp, &["app"]));
        assert!(!is_probe("/uploads/ticket/x.png", 404, sp, &["app"]));
        assert!(!is_probe("/favicon.ico", 200, sp, &["app"]));
        assert!(!is_probe("/app/", 200, sp, &["app"]));
        assert!(!is_probe("/s3cr3t-admin-path", 200, sp, &["app"]));
        assert!(!is_probe("/admin", 403, sp, &["app"]));
    }

    #[test]
    fn probe_unresolved_secure_path_never_counts_and_multi_segment_exempt() {
        // M40: settings failure => secure_path "" => real entry must
        // not count as probe (admin self-ban).
        assert!(!is_probe("/api/v2/realentry/config/fetch", 404, "", &[]));
        assert!(!is_probe("/realentry", 200, "", &[]));
        // Scanner signatures still count.
        assert!(is_probe("/.env", 200, "", &[]));
        // M40: multi-segment subscribe path exempt as a whole prefix.
        assert!(!is_probe(
            "/sub/path/0123456789abcdef0123456789abcdef",
            200,
            "s3cr3t",
            &["sub/path"]
        ));
        assert!(!is_probe("/sub/path", 404, "s3cr3t", &["sub/path"]));
        // A merely similar prefix is still a guess.
        assert!(is_probe("/sub/pathx", 200, "s3cr3t", &["sub/path"]));
        assert!(is_probe("/sub", 200, "s3cr3t", &["sub/path"]));
    }

    #[test]
    fn exempt_ips_cover_private_loopback_and_whitelist() {
        let wl = parse_whitelist("203.0.113.7, 198.51.100.0/24\n2001:db8::1");
        assert!(is_exempt_ip("127.0.0.1", &wl));
        assert!(is_exempt_ip("192.168.1.5", &wl));
        assert!(is_exempt_ip("10.0.0.9", &wl));
        assert!(is_exempt_ip("::1", &wl));
        assert!(is_exempt_ip("fd00::1", &wl));
        assert!(is_exempt_ip("not-an-ip", &wl));
        assert!(is_exempt_ip("203.0.113.7", &wl));
        assert!(is_exempt_ip("198.51.100.42", &wl));
        assert!(is_exempt_ip("2001:db8::1", &wl));
        assert!(!is_exempt_ip("203.0.113.8", &wl));
        assert!(!is_exempt_ip("198.51.101.1", &wl));
        // IPv4-mapped IPv6 of a whitelisted v4 is still exempt.
        assert!(is_exempt_ip("::ffff:203.0.113.7", &wl));
    }

    #[test]
    fn ipv6_aggregates_to_slash64_against_rotation() {
        assert_eq!(
            probe_count_key("2606:54c1:1:cd8::5e0:20"),
            probe_count_key("2606:54c1:1:cd8:ffff::1")
        );
        assert_ne!(
            probe_count_key("2606:54c1:1:cd8::1"),
            probe_count_key("2606:54c1:1:daa::1")
        );
        assert_eq!(ban_key("203.0.113.7"), "IP_BAN_203.0.113.7");
        assert_eq!(ban_key("::ffff:203.0.113.7"), "IP_BAN_203.0.113.7");
    }

    #[test]
    fn defaults_are_disabled_and_conservative() {
        let cfg = IpBanConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.probe_threshold, 30);
        assert_eq!(cfg.login_threshold, 20);
        assert_eq!(cfg.node_key_threshold, 30);
        assert_eq!(cfg.ban_minutes, 60);
    }
    #[test]
    fn node_key_failure_and_success_classification() {
        // Wrong-key answers on node paths count.
        assert!(is_node_key_failure("/api/v2/server/config", 403));
        assert!(is_node_key_failure("/api/v1/server/UniProxy/alive", 401));
        assert!(is_node_key_failure("/api/v2/server/machine/nodes", 403));
        assert!(is_node_key_failure("/ws", 401));
        // Non-auth statuses never count: missing-param validation,
        // unknown endpoint, rate limit, server error.
        assert!(!is_node_key_failure("/api/v2/server/machine/nodes", 400));
        // H02: wrong global token answers 422 on node paths and counts.
        assert!(is_node_key_failure("/api/v2/server/config", 422));
        assert!(is_node_key_failure("/ws", 422));
        assert!(!is_node_key_failure("/api/v2/server/nope", 404));
        assert!(!is_node_key_failure("/api/v2/server/config", 429));
        assert!(!is_node_key_failure("/api/v2/server/config", 500));
        // Auth failures off node paths are not node-key failures.
        assert!(!is_node_key_failure("/api/v1/passport/auth/login", 401));
        assert!(!is_node_key_failure("/api/v1/guest/payment/notify/x", 403));
        // Success shapes clear the counter; failures do not.
        assert!(is_node_key_success("/api/v2/server/report", 200));
        assert!(is_node_key_success("/api/v2/server/config", 304));
        assert!(
            !is_node_key_success("/ws", 101),
            "H02: 101 must not clear the counter"
        );
        assert!(!is_node_key_success("/api/v2/server/config", 403));
        assert!(!is_node_key_success("/api/v1/user/info", 200));
        // Ban/count keys are distinct from the panel ban and each other.
        assert_eq!(
            node_key_ban_key("203.0.113.7"),
            "IP_BAN_NODE_KEY_203.0.113.7"
        );
        assert_ne!(node_key_ban_key("203.0.113.7"), ban_key("203.0.113.7"));
        assert_ne!(
            node_key_fail_count_key("203.0.113.7"),
            node_key_ban_key("203.0.113.7")
        );
    }

    #[test]
    fn ban_record_roundtrip_and_legacy_decode() {
        let rec = BanRecord::new(BAN_REASON_PROBE, 30, 10, "");
        let decoded = decode_ban_record(&rec.encode());
        assert_eq!(decoded.reason, "probe");
        assert_eq!(decoded.count, 30);
        assert_eq!(decoded.window_minutes, 10);
        assert!(decoded.banned_at > 0);
        // Legacy bare-reason values still read.
        assert_eq!(decode_ban_record("login").reason, "login");
        assert_eq!(decode_ban_record("node_key").reason, "node_key");
        assert_eq!(decode_ban_record("probe").reason, "probe");
        assert_eq!(decode_ban_record("garbage").reason, "probe");
    }

    #[test]
    fn manual_ban_ip_validation() {
        let wl = parse_whitelist("203.0.113.7");
        assert_eq!(
            validate_manual_ban_ip("198.51.100.9", &wl).unwrap(),
            "198.51.100.9"
        );
        assert!(validate_manual_ban_ip("not-an-ip", &wl).is_err());
        assert!(validate_manual_ban_ip("192.168.1.1", &wl).is_err());
        assert!(validate_manual_ban_ip("127.0.0.1", &wl).is_err());
        assert!(validate_manual_ban_ip("203.0.113.7", &wl).is_err());
        // IPv6 manual ban aggregates to /64 like automatic bans.
        assert_eq!(
            validate_manual_ban_ip("2606:54c1:1:cd8::5", &wl).unwrap(),
            "2606:54c1:1:cd8::/64"
        );
    }
}
