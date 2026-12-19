use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::{DateTime, Timelike, Utc};
use md5::{Digest, Md5};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha1::Sha1;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::models::{Server, ServerMachine, ServerRoute};
use crate::redis_pool::RuntimeRedisCache;
use crate::services::captcha::parse_decimal_to_bps;
use crate::services::device::DeviceStateService;
use crate::services::node_registry::NodeRegistry;
use crate::services::statistical::start_of_day_cst;
use crate::services::telegram_suite::service::CST;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// Wire DTOs for UniProxy & ServerV2 / Machine Endpoints
// =============================================================================

/// Admin setting toggling fast traffic-exhaustion cutoff (immediate
/// `sync.user.delta` removal push after a traffic report + the
/// `near_quota` user-sync hint). Default enabled; when `"0"`, report
/// handling and user-sync payloads are byte-identical to the legacy
/// behavior (removal only via the periodic `check:traffic-exceeded`
/// job / node user pull).
pub const FAST_CUTOFF_ENABLE_KEY: &str = "fast_cutoff_enable";

/// Remaining-quota percentage at or below which a user is flagged
/// `near_quota` in node user sync so nodes can shorten their traffic
/// reporting interval before the quota is exhausted.
pub const NEAR_QUOTA_THRESHOLD_PERCENT: i128 = 5;

/// Whether an available user's remaining quota is at or below
/// [`NEAR_QUOTA_THRESHOLD_PERCENT`]% of `transfer_enable` (exactly
/// 5% remaining counts as near).
/// Users with no quota (`transfer_enable <= 0`) or already at/over
/// quota are not "near" — they are cutoff, not available. `i128`
/// arithmetic keeps the percentage comparison exact at i64 extremes.
pub fn is_near_quota(u: i64, d: i64, transfer_enable: i64) -> bool {
    if transfer_enable <= 0 {
        return false;
    }
    let used = i128::from(u) + i128::from(d);
    let total = i128::from(transfer_enable);
    let remaining = total - used;
    remaining > 0 && remaining * 100 <= total * NEAR_QUOTA_THRESHOLD_PERCENT
}

/// Whether a user must no longer be served by nodes — the exact
/// negation of the `fetch_available_users` availability predicate
/// (banned, no quota, quota exhausted, or expired). Used by the
/// admin-edit cutoff hook; the traffic-report path evaluates the
/// same predicate in SQL (`find_cutoff_users`).
pub fn user_is_cutoff(
    banned: bool,
    u: i64,
    d: i64,
    transfer_enable: i64,
    expired_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    banned
        || transfer_enable <= 0
        || i128::from(u) + i128::from(d) >= i128::from(transfer_enable)
        || expired_at.is_some_and(|exp| exp < now)
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// User entry returned by `GET /UniProxy/user` and WS `sync.users`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeAvailableUser {
    pub id: i64,
    pub uuid: Uuid,
    pub speed_limit: Option<i32>,
    pub device_limit: Option<i32>,
    /// Fast-cutoff hint: remaining quota at or below
    /// [`NEAR_QUOTA_THRESHOLD_PERCENT`]% — nodes may shorten their
    /// reporting interval for this user. Omitted from the wire when
    /// `false` (including whenever `fast_cutoff_enable` is off), so
    /// legacy payloads stay byte-identical and old nodes simply
    /// ignore the unknown field when present.
    #[serde(default, skip_serializing_if = "is_false")]
    pub near_quota: bool,
}

/// A user who must be removed from nodes immediately (quota
/// exhausted / expired / banned), with the permission group whose
/// nodes serve them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutoffUser {
    pub id: i64,
    pub uuid: Uuid,
    pub group_id: i64,
}

/// An available user whose remaining quota is at or below
/// [`NEAR_QUOTA_THRESHOLD_PERCENT`]% (see [`is_near_quota`]), with
/// the permission group whose nodes serve them. After a traffic
/// report the panel proactively pushes a `sync.user.delta`
/// `refresh` for these users so nodes re-pull user sync (and pick
/// up the `near_quota` hint) immediately instead of at their next
/// periodic pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearQuotaUser {
    pub id: i64,
    pub uuid: Uuid,
    pub group_id: i64,
}

/// Route entry embedded in `build_node_config` when `node.route_ids` is non-empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRouteItem {
    pub id: i64,
    #[serde(rename = "match")]
    pub matches: Vec<String>,
    pub action: String,
    pub action_value: Option<String>,
}

/// Summary of a node bound to a managed machine (`POST /api/v2/server/machine/nodes`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineNodeBrief {
    pub id: i64,
    #[serde(rename = "type")]
    pub server_type: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryStat {
    pub total: i64,
    pub used: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetSpeedStat {
    pub in_speed: Option<f64>,
    pub out_speed: Option<f64>,
}

/// Payload of `POST /UniProxy/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeStatusReport {
    pub cpu: f64,
    pub mem: MemoryStat,
    pub swap: MemoryStat,
    pub disk: MemoryStat,
    pub kernel_status: Option<Value>,
}

/// Payload of `POST /api/v2/server/machine/status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MachineStatusReport {
    pub cpu: f64,
    pub mem: MemoryStat,
    #[serde(default)]
    pub swap: MemoryStat,
    #[serde(default)]
    pub disk: MemoryStat,
    pub net: Option<NetSpeedStat>,
}

/// Merged payload of `POST /api/v2/server/report`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NodeMergedReport {
    /// Optional client-supplied idempotency key for transactional traffic batch deduplication.
    #[serde(default)]
    pub batch_id: Option<String>,
    pub traffic: Option<BTreeMap<String, [i64; 2]>>,
    pub alive: Option<BTreeMap<String, Vec<String>>>,
    pub online: Option<BTreeMap<String, i64>>,
    pub status: Option<NodeStatusReport>,
    pub metrics: Option<Map<String, Value>>,
}

/// Validates a `NodeStatusReport` upfront before any traffic or state mutation commits.
pub fn validate_node_status_report(status: &NodeStatusReport) -> AppResult<()> {
    if !status.cpu.is_finite()
        || !(0.0..=100.0).contains(&status.cpu)
        || status.mem.total < 0
        || status.mem.used < 0
        || status.swap.total < 0
        || status.swap.used < 0
        || status.disk.total < 0
        || status.disk.used < 0
    {
        return Err(AppError::validation("Invalid server status values"));
    }
    Ok(())
}
/// Safe per-direction ceiling (`4.5e18` bytes ≈ 4,500 PB) so `u + d <= 9e18 < i64::MAX`
/// and accumulated traffic columns never overflow PostgreSQL `BIGINT` arithmetic.
pub const MAX_ACCUMULATED_TRAFFIC_BYTES: i64 = 4_500_000_000_000_000_000;

/// Normalizes an optional traffic report idempotency/batch key (trimmed, <= 128 chars).
pub fn normalize_traffic_batch_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(128).collect();
    Some(truncated)
}

// =============================================================================
// Pure Key Derivation, Rate Math & 11-Protocol Node Config Builder
// =============================================================================

/// Exact byte-level match for `App\Utils\Helper::getServerKey($timestamp, $length)`:
/// computes lowercase hex MD5 of `timestamp`, slices the first `length` ASCII hex bytes,
/// and encodes with standard Base64.
pub fn derive_server_key(created_at_timestamp: i64, length: usize) -> String {
    let md5_hex = hex::encode(Md5::digest(created_at_timestamp.to_string().as_bytes()));
    let end = length.min(md5_hex.len());
    BASE64_STD.encode(&md5_hex.as_bytes()[..end])
}

/// Multiplies raw reported bytes by `rate_bps` (`10000` = `1.00x`) using `i128` integer math.
pub fn apply_rate_bps(raw_bytes: i64, rate_bps: i64) -> i64 {
    if raw_bytes <= 0 || rate_bps <= 0 {
        return 0;
    }
    let scaled = (i128::from(raw_bytes) * i128::from(rate_bps)) / 10_000;
    i64::try_from(scaled).unwrap_or(i64::MAX)
}

/// CST (Asia/Shanghai) midnight of the CST calendar day containing `now`,
/// returned as a UTC timestamp. Traffic ingestion buckets (`v2_stat_user` /
/// `v2_stat_server` daily rows, `record_at`) use this so a bucket matches
/// the dashboard "今日" window and the original PHP Xboard's Shanghai-day
/// bucketing: traffic reported at 02:00 Beijing belongs to the current CST
/// day, not to the previous UTC day.
pub fn traffic_day_start(now: DateTime<Utc>) -> DateTime<Utc> {
    start_of_day_cst(now)
}

/// Resolves the active traffic multiplier in basis points (`10000` = `1.00x`) at `now`,
/// checking `rate_time_ranges` (`[{"start":"00:00","end":"08:00","rate":0.5}]`) when enabled.
/// The range is matched against Beijing (Asia/Shanghai) wall-clock, like the
/// original PHP (`Server::getCurrentRate` uses `now()->format('H:i')` in
/// `config/app.php` timezone Asia/Shanghai) — NOT UTC wall-clock (O-M3).
/// Note: a range with start > end (e.g. 22:00–02:00) never matches, in both
/// the original and here — that PHP-parity quirk is intentionally left alone.
pub fn resolve_effective_rate_bps(node: &Server, now: DateTime<Utc>) -> i64 {
    if !node.rate_time_enable {
        return node.rate_bps.max(0);
    }

    let now_cst = now.with_timezone(&CST);
    let hhmm = format!("{:02}:{:02}", now_cst.hour(), now_cst.minute());
    if let Some(ref ranges_json) = node.rate_time_ranges
        && let Some(arr) = ranges_json.0.as_array()
    {
        for item in arr {
            let start = item.get("start").and_then(Value::as_str).unwrap_or("");
            let end = item.get("end").and_then(Value::as_str).unwrap_or("");
            if !start.is_empty()
                && !end.is_empty()
                && hhmm.as_str() >= start
                && hhmm.as_str() <= end
                && let Some(rate_val) = item.get("rate")
            {
                let rate_str = match rate_val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                return i64::from(parse_decimal_to_bps(&rate_str, 10_000));
            }
        }
    }

    node.rate_bps.max(0)
}

fn non_empty_value(val: Option<&Value>) -> Value {
    match val {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Array(a)) if a.is_empty() => Value::Null,
        Some(Value::Object(o)) if o.is_empty() => Value::Null,
        Some(other) => other.clone(),
    }
}

fn non_empty_object(val: Option<&Value>) -> Value {
    match val {
        Some(Value::Object(o)) if !o.is_empty() => Value::Object(o.clone()),
        _ => Value::Null,
    }
}

/// Normalizes VLESS `flow` for server-side UniProxy inbound configs.
/// Xray-core v26.x VLESS inbounds only accept `"xtls-rprx-vision"` or `""` and reject
/// client-only suffixes such as `"-udp443"`.
pub fn normalize_vless_server_flow(val: Option<&Value>) -> Value {
    let Some(raw) = val.and_then(Value::as_str).map(str::trim) else {
        return Value::Null;
    };
    if raw.is_empty() {
        return Value::Null;
    }
    match raw {
        "xtls-rprx-vision-udp443" => Value::String("xtls-rprx-vision".to_string()),
        other => Value::String(other.to_string()),
    }
}

/// Selects how `tls_settings.dest` is formatted in REALITY node configs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RealityDestFormat {
    /// `V2bX` / legacy `UniProxy` V1 wire format: host-only `dest` (preserving `[ipv6]` brackets)
    /// plus string `server_port`, because `V2bX` always concatenates `dest + ":" + server_port`.
    SplitHostAndPort,
    /// `Xboard-Node` V2 / WebSocket wire format: combined `dest` (`host:port` / `[ipv6]:port`)
    /// plus string `server_port`, because `Xboard-Node v1.13` Xray builder reads `tls_settings.dest`
    /// directly and falls back to `server_name:443` when `dest` is omitted.
    CombinedHostPort,
}

impl RealityDestFormat {
    fn cache_discriminant(self) -> u8 {
        match self {
            Self::SplitHostAndPort => 0,
            Self::CombinedHostPort => 1,
        }
    }
}

fn format_reality_host(raw_host: &str) -> String {
    let trimmed = raw_host.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        return trimmed.to_string();
    }
    if trimmed.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Splits a REALITY target into `(host_with_ipv6_brackets, Option<port>)`.
/// Preserves `[...]` around IPv6 addresses so downstream `fmt.Sprintf("%s:%s", dest, port)`
/// in `V2bX` and `dest` in `Xboard-Node` remain valid IPv6 socket addresses.
fn split_host_and_port(raw: &str) -> (String, Option<u16>) {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('[')
        && let Some((host_inside, after)) = rest.split_once(']')
    {
        let bracketed = format!("[{}]", host_inside.trim());
        if let Some(port_str) = after.strip_prefix(':')
            && let Ok(port) = port_str.parse::<u16>()
            && port > 0
        {
            return (bracketed, Some(port));
        }
        return (bracketed, None);
    }
    if let Some((host, port_str)) = s.rsplit_once(':')
        && !host.contains(':')
        && !host.is_empty()
        && let Ok(port) = port_str.parse::<u16>()
        && port > 0
    {
        return (host.trim().to_string(), Some(port));
    }
    (format_reality_host(s), None)
}

/// Parses an Xray VLESS `decryption` string (`mlkem768x25519plus.<mode>.<ticket>.[<padding>.]<private_key>`)
/// into the structured `("mlkem768x25519plus", encryption_settings)` pair expected by `V2bX`.
fn parse_vless_v2bx_encryption(decryption: &str) -> Option<(String, Value)> {
    let parts: Vec<&str> = decryption.trim().split('.').collect();
    if parts.len() < 4 || parts[0] != "mlkem768x25519plus" {
        return None;
    }
    let mode = parts[1];
    let ticket = parts[2];
    let private_key = parts[parts.len() - 1];
    if mode.is_empty() || ticket.is_empty() || private_key.is_empty() {
        return None;
    }
    let server_padding = if parts.len() > 4 {
        parts[3..parts.len() - 1].join(".")
    } else {
        String::new()
    };
    Some((
        "mlkem768x25519plus".to_string(),
        json!({
            "mode": mode,
            "ticket": ticket,
            "server_padding": server_padding,
            "private_key": private_key,
        }),
    ))
}

fn build_uniproxy_reality_settings(val: Option<&Value>, dest_format: RealityDestFormat) -> Value {
    let Some(Value::Object(map)) = val else {
        return Value::Null;
    };
    let mut out = map.clone();
    if !out
        .get("mldsa65Seed")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        && let Some(seed) = out
            .get("mldsa65_seed")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    {
        out.insert("mldsa65Seed".to_string(), Value::String(seed));
    }

    let explicit_port = out
        .get("server_port")
        .map(|v| json_int(Some(v), 0))
        .filter(|&p| (1..=65535).contains(&p));
    let mut resolved_port = explicit_port.unwrap_or(443);

    let server_name = out
        .get("server_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let mut resolved_dest_host: Option<String> = None;
    if let Some(dest_raw) = out
        .get("dest")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
    {
        let trimmed = dest_raw.trim();
        if !trimmed.is_empty() {
            let (dest_host, dest_port) = split_host_and_port(trimmed);
            // An explicit `:port` embedded inside `dest` (e.g. legacy `"example.com:8443"`
            // re-saved with UI default `server_port: 443`) must not be silently overwritten.
            if let Some(p) = dest_port {
                resolved_port = i64::from(p);
            }
            if !dest_host.is_empty() {
                resolved_dest_host = Some(dest_host);
            }
        }
    }

    match dest_format {
        RealityDestFormat::SplitHostAndPort => {
            // `V2bX` concatenates `dest + ":" + server_port` (defaulting `dest` to `server_name`).
            // Keep `dest` host-only with IPv6 `[...]` brackets preserved. Only omit `dest` when
            // `server_name` matches the target host AND is NOT a bare IPv6 literal (otherwise
            // `V2bX` would fall back to `server_name + ":" + server_port` without `[...]` brackets).
            let server_name_is_bare_ipv6 = server_name
                .as_deref()
                .is_some_and(|sn| sn.parse::<std::net::Ipv6Addr>().is_ok());
            match resolved_dest_host {
                Some(ref host)
                    if !server_name_is_bare_ipv6
                        && server_name.as_deref().is_some_and(|sn| {
                            strip_ipv6_brackets(sn).eq_ignore_ascii_case(strip_ipv6_brackets(host))
                        }) =>
                {
                    out.remove("dest");
                }
                Some(host) => {
                    out.insert("dest".to_string(), Value::String(host));
                }
                None => {
                    if server_name_is_bare_ipv6 && let Some(sn) = server_name.as_deref() {
                        out.insert("dest".to_string(), Value::String(format_reality_host(sn)));
                    } else {
                        out.remove("dest");
                    }
                }
            }
        }
        RealityDestFormat::CombinedHostPort => {
            // `Xboard-Node v1.13` reads `tls_settings.dest` directly for Xray and ignores
            // `server_port` (hardcoding `:443` if `dest` is missing). Always emit `host:port`
            // (with `[ipv6]:port` brackets) so non-443 ports and IPv6 targets are preserved.
            let target_host =
                resolved_dest_host.or_else(|| server_name.as_deref().map(format_reality_host));
            if let Some(host) = target_host {
                out.insert(
                    "dest".to_string(),
                    Value::String(format!("{host}:{resolved_port}")),
                );
            } else {
                out.remove("dest");
            }
        }
    }

    out.insert(
        "server_port".to_string(),
        Value::String(resolved_port.to_string()),
    );

    // `V2bX` unmarshals `TlsSettings.Xver` with `json:"xver,string"` (uint64 encoded as JSON string).
    if let Some(xver_val) = out.get("xver").cloned() {
        let parsed_xver = match &xver_val {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        };
        if let Some(v) = parsed_xver {
            out.insert("xver".to_string(), Value::String(v.to_string()));
        } else {
            out.remove("xver");
        }
    }

    Value::Object(out)
}

fn json_int(val: Option<&Value>, default: i64) -> i64 {
    match val {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => default,
    }
}

fn json_bool(val: Option<&Value>, default: bool) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|v| v != 0).unwrap_or(default),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => true,
            "0" | "false" | "no" | "" => false,
            _ => default,
        },
        _ => default,
    }
}

fn default_anytls_padding_scheme() -> Value {
    json!([
        "stop=8",
        "0=30-30",
        "1=100-400",
        "2=400-500,c,500-1000,c,500-1000,c,500-1000,c,500-1000",
        "3=9-9,500-1000",
        "4=500-1000",
        "5=500-1000",
        "6=500-1000",
        "7=500-1000"
    ])
}

/// Pure function building the exact `UniProxy` node configuration JSON object
/// across all 11 supported protocols (`App\Services\ServerService::buildNodeConfig`).
/// Defaults to [`RealityDestFormat::CombinedHostPort`] (`Xboard-Node` / V2 / WS compatible);
/// call [`build_node_config_json_with_format`] with [`RealityDestFormat::SplitHostAndPort`]
/// for `V2bX` V1 HTTP endpoints.
pub fn build_node_config_json(node: &Server, routes: &[NodeRouteItem]) -> Map<String, Value> {
    build_node_config_json_with_format(node, routes, RealityDestFormat::CombinedHostPort)
}

/// Pure function building the `UniProxy` node configuration JSON object with an explicit
/// [`RealityDestFormat`] for `tls_settings.dest`.
pub fn build_node_config_json_with_format(
    node: &Server,
    routes: &[NodeRouteItem],
    reality_dest_format: RealityDestFormat,
) -> Map<String, Value> {
    let ps = &node.protocol_settings.0;
    let node_type = node.server_type.as_str();

    let mut cfg = Map::new();
    cfg.insert("protocol".to_string(), json!(node_type));
    cfg.insert("listen_ip".to_string(), json!("0.0.0.0"));
    cfg.insert("server_port".to_string(), json!(node.server_port));
    let network = match ps
        .get("network")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(net) => Value::String(net.to_string()),
        None if matches!(node_type, "vmess" | "vless" | "trojan") => {
            Value::String("tcp".to_string())
        }
        None => ps.get("network").cloned().unwrap_or(Value::Null),
    };
    cfg.insert("network".to_string(), network);
    let mut network_settings = non_empty_value(ps.get("network_settings"));
    if let Value::Object(ref mut ns_map) = network_settings
        && let Some(extra_val) = ns_map.get("extra")
        && !matches!(extra_val, Value::Object(m) if !m.is_empty())
    {
        ns_map.remove("extra");
    }
    cfg.insert("networkSettings".to_string(), network_settings);
    let finalmask = non_empty_object(ps.get("finalmask"));
    if !finalmask.is_null() {
        cfg.insert("finalmask".to_string(), finalmask);
    }

    match node_type {
        "shadowsocks" => {
            let cipher = ps.get("cipher").and_then(Value::as_str);
            let server_key = match cipher {
                Some("2022-blake3-aes-128-gcm") => {
                    Value::String(derive_server_key(node.created_at.timestamp(), 16))
                }
                Some("2022-blake3-aes-256-gcm" | "2022-blake3-chacha20-poly1305") => {
                    Value::String(derive_server_key(node.created_at.timestamp(), 32))
                }
                _ => Value::Null,
            };
            cfg.insert(
                "cipher".to_string(),
                ps.get("cipher").cloned().unwrap_or(Value::Null),
            );
            cfg.insert(
                "plugin".to_string(),
                ps.get("plugin").cloned().unwrap_or(Value::Null),
            );
            cfg.insert(
                "plugin_opts".to_string(),
                ps.get("plugin_opts").cloned().unwrap_or(Value::Null),
            );
            cfg.insert("server_key".to_string(), server_key);
        }
        "vmess" => {
            let tls = json_int(ps.get("tls"), 0);
            let tls_settings = if tls == 1 {
                ps.get("tls_settings").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            cfg.insert("tls".to_string(), json!(tls));
            cfg.insert("tls_settings".to_string(), tls_settings);
            cfg.insert(
                "multiplex".to_string(),
                ps.get("multiplex").cloned().unwrap_or(Value::Null),
            );
        }
        "trojan" => {
            let tls = json_int(ps.get("tls"), 1);
            let sni = if tls == 2 {
                ps.pointer("/reality_settings/server_name")
                    .or_else(|| ps.pointer("/tls_settings/server_name"))
                    .or_else(|| ps.get("server_name"))
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                ps.pointer("/tls_settings/server_name")
                    .or_else(|| ps.get("server_name"))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let tls_settings = if tls == 2 {
                build_uniproxy_reality_settings(ps.get("reality_settings"), reality_dest_format)
            } else {
                ps.get("tls_settings").cloned().unwrap_or(Value::Null)
            };
            cfg.insert("host".to_string(), json!(node.host));
            cfg.insert("server_name".to_string(), sni);
            cfg.insert(
                "multiplex".to_string(),
                ps.get("multiplex").cloned().unwrap_or(Value::Null),
            );
            cfg.insert("tls".to_string(), json!(tls));
            cfg.insert("tls_settings".to_string(), tls_settings);
        }
        "vless" => {
            let tls = json_int(ps.get("tls"), 0);
            let decryption_str = if json_bool(ps.pointer("/encryption/enabled"), false) {
                ps.pointer("/encryption/decryption")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
            } else {
                None
            };
            let decryption = decryption_str
                .as_deref()
                .map(|s| Value::String(s.to_string()))
                .unwrap_or(Value::Null);
            let tls_settings = match tls {
                2 => {
                    build_uniproxy_reality_settings(ps.get("reality_settings"), reality_dest_format)
                }
                1 => ps.get("tls_settings").cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            cfg.insert("tls".to_string(), json!(tls));
            cfg.insert(
                "flow".to_string(),
                normalize_vless_server_flow(ps.get("flow")),
            );
            cfg.insert("decryption".to_string(), decryption);
            if let Some(ref dec_str) = decryption_str
                && let Some((enc_method, enc_settings)) = parse_vless_v2bx_encryption(dec_str)
            {
                cfg.insert("encryption".to_string(), Value::String(enc_method));
                cfg.insert("encryption_settings".to_string(), enc_settings);
            }
            cfg.insert("tls_settings".to_string(), tls_settings);
            cfg.insert(
                "multiplex".to_string(),
                ps.get("multiplex").cloned().unwrap_or(Value::Null),
            );
        }
        "hysteria" => {
            let version = json_int(ps.get("version"), 2);
            let tls_obj = ps.get("tls").cloned().unwrap_or(Value::Null);
            let server_name = ps
                .pointer("/tls/server_name")
                .cloned()
                .unwrap_or(Value::Null);
            let up_mbps = json_int(ps.pointer("/bandwidth/up"), 0);
            let down_mbps = json_int(ps.pointer("/bandwidth/down"), 0);

            cfg.insert("version".to_string(), json!(version));
            cfg.insert("host".to_string(), json!(node.host));
            cfg.insert("server_name".to_string(), server_name);
            cfg.insert("tls_settings".to_string(), tls_obj);
            cfg.insert("up_mbps".to_string(), json!(up_mbps));
            cfg.insert("down_mbps".to_string(), json!(down_mbps));

            match version {
                1 => {
                    cfg.insert(
                        "obfs".to_string(),
                        ps.pointer("/obfs/password").cloned().unwrap_or(Value::Null),
                    );
                }
                2 => {
                    let obfs_open = json_bool(ps.pointer("/obfs/open"), false);
                    let obfs_type = if obfs_open {
                        ps.pointer("/obfs/type")
                            .cloned()
                            .unwrap_or_else(|| json!("salamander"))
                    } else {
                        Value::Null
                    };
                    cfg.insert("obfs".to_string(), obfs_type);
                    cfg.insert(
                        "obfs-password".to_string(),
                        ps.pointer("/obfs/password").cloned().unwrap_or(Value::Null),
                    );
                    let ignore_client_bw = json_bool(
                        ps.get("ignore_client_bandwidth")
                            .or_else(|| ps.pointer("/bandwidth/ignore_client_bandwidth")),
                        false,
                    );
                    cfg.insert(
                        "ignore_client_bandwidth".to_string(),
                        json!(ignore_client_bw),
                    );
                }
                _ => {}
            }
        }
        "tuic" => {
            let version = json_int(ps.get("version"), 5);
            let congestion = ps
                .get("congestion_control")
                .cloned()
                .unwrap_or_else(|| json!("cubic"));
            cfg.insert("version".to_string(), json!(version));
            cfg.insert(
                "server_name".to_string(),
                ps.pointer("/tls/server_name")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            cfg.insert("congestion_control".to_string(), congestion);
            cfg.insert(
                "tls_settings".to_string(),
                ps.get("tls").cloned().unwrap_or(Value::Null),
            );
            cfg.insert("auth_timeout".to_string(), json!("3s"));
            cfg.insert("zero_rtt_handshake".to_string(), json!(false));
            cfg.insert("heartbeat".to_string(), json!("3s"));
        }
        "anytls" => {
            let padding = ps
                .get("padding_scheme")
                .cloned()
                .unwrap_or_else(default_anytls_padding_scheme);
            cfg.insert(
                "server_name".to_string(),
                ps.pointer("/tls/server_name")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            cfg.insert(
                "tls_settings".to_string(),
                ps.get("tls").cloned().unwrap_or(Value::Null),
            );
            cfg.insert("padding_scheme".to_string(), padding);
        }
        "socks" | "naive" | "http" => {
            let tls = json_int(ps.get("tls"), 0);
            cfg.insert("tls".to_string(), json!(tls));
            cfg.insert(
                "tls_settings".to_string(),
                ps.get("tls_settings").cloned().unwrap_or(Value::Null),
            );
        }
        "mieru" => {
            let transport = ps.get("transport").cloned().unwrap_or_else(|| json!("TCP"));
            let pattern = ps
                .get("traffic_pattern")
                .cloned()
                .unwrap_or_else(|| json!(""));
            cfg.insert("transport".to_string(), transport);
            cfg.insert("traffic_pattern".to_string(), pattern);
        }
        _ => return Map::new(),
    }

    if !routes.is_empty() {
        cfg.insert("routes".to_string(), json!(routes));
    }

    if let Some(ref custom_out) = node.custom_outbounds
        && !custom_out.0.is_null()
        && custom_out.0.as_array().is_none_or(|a| !a.is_empty())
    {
        cfg.insert("custom_outbounds".to_string(), custom_out.0.clone());
    }

    if let Some(ref custom_rt) = node.custom_routes
        && !custom_rt.0.is_null()
        && custom_rt.0.as_array().is_none_or(|a| !a.is_empty())
    {
        cfg.insert("custom_routes".to_string(), custom_rt.0.clone());
    }

    if let Some(ref cert) = node.cert_config
        && let Value::Object(mut cert_map) = cert.0.clone()
        && !cert_map.is_empty()
    {
        // Normalize `"mode"` -> `"cert_mode"` (`ServerService.php` lines 387-390)
        if let Some(mode_val) = cert_map.remove("mode") {
            cert_map.entry("cert_mode".to_string()).or_insert(mode_val);
        }
        let cert_mode = cert_map
            .get("cert_mode")
            .and_then(Value::as_str)
            .unwrap_or("");
        if cert_mode != "none" {
            cfg.insert("cert_config".to_string(), Value::Object(cert_map));
        }
    }

    cfg
}

/// Extracts integer group IDs from `v2_server.group_ids` (supporting both `[1, 2]` and `["1", "2"]`).
pub fn extract_server_group_ids(node: &Server) -> Vec<i64> {
    node.group_ids
        .0
        .iter()
        .filter_map(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .collect()
}

// =============================================================================
// Node Persistence & Cache Store Abstraction
// =============================================================================

/// Computed traffic delta item ready for atomic batch persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserTrafficDelta {
    pub user_id: i64,
    pub raw_u: i64,
    pub raw_d: i64,
    pub charged_u: i64,
    pub charged_d: i64,
}

pub trait ServerNodeStore: Send + Sync {
    fn find_server_by_id(&self, node_id: i64) -> BoxFuture<'_, AppResult<Option<Server>>>;

    /// Batch-loads servers by IDs (used to scope WS device sync broadcasts without N+1 queries).
    fn find_servers_by_ids(&self, node_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let ids = node_ids.to_vec();
        Box::pin(async move {
            let mut out = Vec::with_capacity(ids.len());
            for nid in ids {
                if let Some(srv) = self.find_server_by_id(nid).await? {
                    out.push(srv);
                }
            }
            Ok(out)
        })
    }

    fn list_servers_by_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>>;
    fn list_machine_nodes(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>>;
    fn authenticate_machine<'a>(
        &'a self,
        machine_id: i64,
        token: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<ServerMachine>>>;

    fn fetch_routes(&self, route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>>;
    fn fetch_available_users(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NodeAvailableUser>>>;

    /// Batch-loads available user IDs grouped by `group_id` in one query so WS device sync
    /// broadcasts avoid serial per-group queries.
    fn fetch_available_user_ids_by_groups(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<HashMap<i64, Vec<i64>>>> {
        let gids = group_ids.to_vec();
        Box::pin(async move {
            let mut out = HashMap::with_capacity(gids.len());
            for gid in gids {
                let users = self.fetch_available_users(&[gid]).await?;
                out.insert(gid, users.into_iter().map(|u| u.id).collect());
            }
            Ok(out)
        })
    }

    /// Filters candidate `user_ids` to those belonging to `group_ids`.
    /// Empty `group_ids` or `user_ids` MUST always return an empty list (fail-closed).
    fn filter_user_ids_in_groups(
        &self,
        group_ids: &[i64],
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let gids = group_ids.to_vec();
        let uids: std::collections::HashSet<i64> = user_ids.iter().copied().collect();
        Box::pin(async move {
            if gids.is_empty() || uids.is_empty() {
                return Ok(Vec::new());
            }
            let avail = self.fetch_available_users(&gids).await?;
            Ok(avail
                .into_iter()
                .map(|u| u.id)
                .filter(|id| uids.contains(id))
                .collect())
        })
    }

    /// Fast cutoff: of `user_ids`, those belonging to `group_ids` who
    /// must be removed from nodes right now (banned / no quota /
    /// quota exhausted / expired — see [`user_is_cutoff`]).
    /// Fail-closed: empty `group_ids` or `user_ids` returns empty, so
    /// a node can only trigger removal checks for its own permission
    /// groups. The default returns empty (legacy behavior: removal
    /// via the periodic check job only); production overrides it.
    fn find_cutoff_users(
        &self,
        _user_ids: &[i64],
        _group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<CutoffUser>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Near-quota refresh: of `user_ids`, those belonging to
    /// `group_ids` who are still available (not cutoff) but whose
    /// remaining quota is at or below
    /// [`NEAR_QUOTA_THRESHOLD_PERCENT`]% (see [`is_near_quota`]).
    /// Fail-closed: empty `group_ids` or `user_ids` returns empty.
    /// The default filters `fetch_available_users` per group (the
    /// store-level `near_quota` hint is always computed; only the
    /// service layer strips it when `fast_cutoff_enable` is off);
    /// production overrides it with a targeted SQL query.
    fn find_near_quota_users(
        &self,
        user_ids: &[i64],
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NearQuotaUser>>> {
        let uids: std::collections::HashSet<i64> = user_ids.iter().copied().collect();
        let gids = group_ids.to_vec();
        Box::pin(async move {
            if uids.is_empty() || gids.is_empty() {
                return Ok(Vec::new());
            }
            let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
            let mut out = Vec::new();
            for gid in gids {
                for user in self.fetch_available_users(&[gid]).await? {
                    if user.near_quota && uids.contains(&user.id) && seen.insert(user.id) {
                        out.push(NearQuotaUser {
                            id: user.id,
                            uuid: user.uuid,
                            group_id: gid,
                        });
                    }
                }
            }
            Ok(out)
        })
    }

    /// Enabled server IDs serving each of `group_ids`, as
    /// `(server_id, group_id)` pairs (a server serving several of
    /// the groups appears once per group). Mirrors the periodic
    /// check job's `find_servers_for_group` (enabled nodes only).
    fn list_server_ids_for_groups(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<(i64, i64)>>> {
        let gids = group_ids.to_vec();
        Box::pin(async move {
            let mut out = Vec::new();
            for gid in gids {
                for srv in self.list_servers_by_group(gid).await? {
                    if srv.enabled.unwrap_or(true) {
                        out.push((srv.id, gid));
                    }
                }
            }
            Ok(out)
        })
    }

    /// Single-transaction batch traffic update (`v2_user` + `v2_stat_user` + `v2_server` + `v2_stat_server`)
    /// with strict node permission-group isolation and optional transactional `batch_id` deduplication.
    /// Returns `Ok(true)` when newly applied, `Ok(false)` when skipped (duplicate batch or empty group).
    #[allow(clippy::too_many_arguments)]
    fn commit_traffic_batch<'a>(
        &'a self,
        node: &'a Server,
        rate_bps: i64,
        raw_total_u: i64,
        raw_total_d: i64,
        deltas: &'a [UserTrafficDelta],
        day_start_utc: DateTime<Utc>,
        batch_id: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<bool>>;

    fn set_cache_json<'a>(
        &'a self,
        key: &'a str,
        val: &'a Value,
        ttl_secs: u64,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Batch-writes multiple `(key, json_value, ttl_secs)` entries via Redis pipeline.
    fn set_cache_json_batch(
        &self,
        entries: &[(String, Value, u64)],
    ) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            for (k, v, ttl) in &owned {
                self.set_cache_json(k, v, *ttl).await?;
            }
            Ok(())
        })
    }

    fn save_machine_status<'a>(
        &'a self,
        machine_id: i64,
        load_status: &'a Value,
        cpu_bps: i32,
        report: &'a MachineStatusReport,
    ) -> BoxFuture<'a, AppResult<()>>;
}

/// Production PostgreSQL (`UNNEST` batch TX) + optional Redis read-cache implementation of `ServerNodeStore`.
pub struct PgRedisServerNodeStore {
    db: PgPool,
    redis: RuntimeRedisCache,
}

#[derive(Default)]
struct ServerRuntimePatch {
    server_type: Option<String>,
    last_check_at: Option<i64>,
    last_push_at: Option<i64>,
    online_user_count: Option<i32>,
    load_status: Option<Value>,
    last_load_at: Option<i64>,
    metrics: Option<Value>,
    ws_alive_ttl_secs: Option<i64>,
}

impl PgRedisServerNodeStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        Self { db, redis }
    }

    fn parse_runtime_entry(
        patches: &mut BTreeMap<i64, ServerRuntimePatch>,
        key: &str,
        val: &Value,
        ttl_secs: u64,
    ) {
        if let Some(id_str) = key.strip_prefix("node_ws_alive:")
            && let Ok(nid) = id_str.parse::<i64>()
        {
            let p = patches.entry(nid).or_default();
            p.ws_alive_ttl_secs = Some(i64::try_from(ttl_secs.max(1)).unwrap_or(86_400));
            return;
        }
        let Some(rest) = key.strip_prefix("SERVER_") else {
            return;
        };
        for (marker, kind) in [
            ("_LAST_CHECK_AT_", "check"),
            ("_LAST_PUSH_AT_", "push"),
            ("_ONLINE_USER_", "online"),
            ("_LOAD_STATUS_", "load"),
            ("_LAST_LOAD_AT_", "load_at"),
            ("_METRICS_", "metrics"),
        ] {
            if let Some((stype, id_str)) = rest.rsplit_once(marker)
                && let Ok(nid) = id_str.parse::<i64>()
            {
                let p = patches.entry(nid).or_default();
                if p.server_type.is_none() && !stype.is_empty() {
                    p.server_type = Some(stype.to_ascii_lowercase());
                }
                match kind {
                    "check" => p.last_check_at = val.as_i64(),
                    "push" => p.last_push_at = val.as_i64(),
                    "online" => {
                        p.online_user_count = val.as_i64().map(|v| i32::try_from(v).unwrap_or(0));
                    }
                    "load" => p.load_status = Some(val.clone()),
                    "load_at" => p.last_load_at = val.as_i64(),
                    "metrics" => p.metrics = Some(val.clone()),
                    _ => {}
                }
                return;
            }
        }
    }

    async fn flush_runtime_patches(
        &self,
        patches: BTreeMap<i64, ServerRuntimePatch>,
    ) -> AppResult<()> {
        if patches.is_empty() {
            return Ok(());
        }
        let n = patches.len();
        let mut sids = Vec::with_capacity(n);
        let mut stypes: Vec<String> = Vec::with_capacity(n);
        let mut checks: Vec<Option<i64>> = Vec::with_capacity(n);
        let mut pushes: Vec<Option<i64>> = Vec::with_capacity(n);
        let mut onlines: Vec<Option<i32>> = Vec::with_capacity(n);
        let mut loads: Vec<Option<Value>> = Vec::with_capacity(n);
        let mut load_ats: Vec<Option<i64>> = Vec::with_capacity(n);
        let mut metrics_list: Vec<Option<Value>> = Vec::with_capacity(n);
        let mut ws_ttls: Vec<Option<f64>> = Vec::with_capacity(n);

        for (sid, p) in patches {
            sids.push(sid);
            stypes.push(p.server_type.unwrap_or_default());
            checks.push(p.last_check_at);
            pushes.push(p.last_push_at);
            onlines.push(p.online_user_count);
            loads.push(p.load_status);
            load_ats.push(p.last_load_at);
            metrics_list.push(p.metrics);
            ws_ttls.push(p.ws_alive_ttl_secs.map(|s| s as f64));
        }

        sqlx::query(
            r#"
            INSERT INTO v2_server_runtime_state (
                server_id, server_type, last_check_at, last_push_at, online_user_count,
                load_status, last_load_at, metrics, ws_alive_until, updated_at
            )
            SELECT
                u.sid,
                u.stype,
                u.chk,
                u.psh,
                u.onl,
                u.ld,
                u.ld_at,
                u.met,
                CASE WHEN u.ws_ttl IS NOT NULL THEN NOW() + make_interval(secs => u.ws_ttl) ELSE NULL END,
                NOW()
            FROM UNNEST(
                $1::bigint[],
                $2::text[],
                $3::bigint[],
                $4::bigint[],
                $5::int4[],
                $6::jsonb[],
                $7::bigint[],
                $8::jsonb[],
                $9::float8[]
            ) AS u(sid, stype, chk, psh, onl, ld, ld_at, met, ws_ttl)
            ON CONFLICT (server_id) DO UPDATE SET
                server_type = CASE WHEN EXCLUDED.server_type <> '' THEN EXCLUDED.server_type ELSE v2_server_runtime_state.server_type END,
                last_check_at = COALESCE(EXCLUDED.last_check_at, v2_server_runtime_state.last_check_at),
                last_push_at = COALESCE(EXCLUDED.last_push_at, v2_server_runtime_state.last_push_at),
                online_user_count = COALESCE(EXCLUDED.online_user_count, v2_server_runtime_state.online_user_count),
                load_status = COALESCE(EXCLUDED.load_status, v2_server_runtime_state.load_status),
                last_load_at = COALESCE(EXCLUDED.last_load_at, v2_server_runtime_state.last_load_at),
                metrics = COALESCE(EXCLUDED.metrics, v2_server_runtime_state.metrics),
                ws_alive_until = COALESCE(EXCLUDED.ws_alive_until, v2_server_runtime_state.ws_alive_until),
                updated_at = NOW()
            "#,
        )
        .bind(&sids)
        .bind(&stypes)
        .bind(&checks)
        .bind(&pushes)
        .bind(&onlines)
        .bind(&loads)
        .bind(&load_ats)
        .bind(&metrics_list)
        .bind(&ws_ttls)
        .execute(&self.db)
        .await?;
        Ok(())
    }
}

impl ServerNodeStore for PgRedisServerNodeStore {
    fn find_server_by_id(&self, node_id: i64) -> BoxFuture<'_, AppResult<Option<Server>>> {
        Box::pin(async move {
            let srv: Option<Server> = sqlx::query_as("SELECT * FROM v2_server WHERE id = $1")
                .bind(node_id)
                .fetch_optional(&self.db)
                .await?;
            Ok(srv)
        })
    }

    fn find_servers_by_ids(&self, node_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let ids = node_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let rows: Vec<Server> = sqlx::query_as("SELECT * FROM v2_server WHERE id = ANY($1)")
                .bind(&ids)
                .fetch_all(&self.db)
                .await?;
            Ok(rows)
        })
    }

    fn list_servers_by_group(&self, group_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let int_json = json!([group_id]);
            let str_json = json!([group_id.to_string()]);
            let rows: Vec<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE group_ids @> $1::jsonb OR group_ids @> $2::jsonb
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .bind(int_json)
            .bind(str_json)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn list_machine_nodes(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        Box::pin(async move {
            let rows: Vec<Server> = sqlx::query_as(
                r#"
                SELECT * FROM v2_server
                WHERE machine_id = $1 AND COALESCE(enabled, TRUE) = TRUE
                ORDER BY sort ASC NULLS LAST, id ASC
                "#,
            )
            .bind(machine_id)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn authenticate_machine<'a>(
        &'a self,
        machine_id: i64,
        token: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<ServerMachine>>> {
        Box::pin(async move {
            let machine: Option<ServerMachine> =
                sqlx::query_as("SELECT * FROM v2_server_machine WHERE id = $1")
                    .bind(machine_id)
                    .fetch_optional(&self.db)
                    .await?;
            let Some(m) = machine else {
                return Ok(None);
            };
            if !crate::crypto::constant_time_eq_str(token, &m.token) || !m.is_active {
                return Ok(None);
            }
            let _ = sqlx::query(
                r#"
                UPDATE v2_server_machine
                SET last_seen_at = NOW()
                WHERE id = $1
                  AND (last_seen_at IS NULL OR last_seen_at < NOW() - INTERVAL '30 seconds')
                "#,
            )
            .bind(machine_id)
            .execute(&self.db)
            .await;
            Ok(Some(m))
        })
    }

    fn fetch_routes(&self, route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>> {
        let ids = route_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let rows: Vec<ServerRoute> =
                sqlx::query_as("SELECT * FROM v2_server_route WHERE id = ANY($1) ORDER BY id ASC")
                    .bind(&ids)
                    .fetch_all(&self.db)
                    .await?;
            Ok(rows
                .into_iter()
                .map(|r| NodeRouteItem {
                    id: r.id,
                    matches: r.matches.0,
                    action: r.action,
                    action_value: r.action_value,
                })
                .collect())
        })
    }

    fn fetch_available_users(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NodeAvailableUser>>> {
        let ids = group_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            type AvailableUserRow = (i64, Uuid, Option<i32>, Option<i32>, i64, i64, i64);
            let rows: Vec<AvailableUserRow> = sqlx::query_as(
                r#"
                SELECT id, uuid, speed_limit, device_limit, u, d, transfer_enable
                FROM v2_user
                WHERE group_id = ANY($1)
                  AND banned = FALSE
                  AND transfer_enable > 0
                  AND (u::numeric + d::numeric) < transfer_enable::numeric
                  AND (expired_at IS NULL OR expired_at >= NOW())
                ORDER BY id ASC
                "#,
            )
            .bind(&ids)
            .fetch_all(&self.db)
            .await?;

            Ok(rows
                .into_iter()
                .map(
                    |(id, uuid, speed_limit, device_limit, u, d, transfer_enable)| {
                        NodeAvailableUser {
                            id,
                            uuid,
                            speed_limit,
                            device_limit,
                            // Always computed here; the service layer
                            // strips it when `fast_cutoff_enable` is off.
                            near_quota: is_near_quota(u, d, transfer_enable),
                        }
                    },
                )
                .collect())
        })
    }

    fn fetch_available_user_ids_by_groups(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<HashMap<i64, Vec<i64>>>> {
        let ids = group_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(HashMap::new());
            }
            let rows: Vec<(i64, i64)> = sqlx::query_as(
                r#"
                SELECT id, group_id
                FROM v2_user
                WHERE group_id = ANY($1)
                  AND banned = FALSE
                  AND transfer_enable > 0
                  AND (u::numeric + d::numeric) < transfer_enable::numeric
                  AND (expired_at IS NULL OR expired_at >= NOW())
                ORDER BY id ASC
                "#,
            )
            .bind(&ids)
            .fetch_all(&self.db)
            .await?;

            let mut out: HashMap<i64, Vec<i64>> = HashMap::with_capacity(ids.len());
            for (uid, gid) in rows {
                out.entry(gid).or_default().push(uid);
            }
            Ok(out)
        })
    }

    fn filter_user_ids_in_groups(
        &self,
        group_ids: &[i64],
        user_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<i64>>> {
        let gids = group_ids.to_vec();
        let uids = user_ids.to_vec();
        Box::pin(async move {
            if gids.is_empty() || uids.is_empty() {
                return Ok(Vec::new());
            }
            let allowed: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM v2_user WHERE id = ANY($1) AND group_id = ANY($2)",
            )
            .bind(&uids)
            .bind(&gids)
            .fetch_all(&self.db)
            .await?;
            Ok(allowed)
        })
    }

    fn find_cutoff_users(
        &self,
        user_ids: &[i64],
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<CutoffUser>>> {
        let uids = user_ids.to_vec();
        let gids = group_ids.to_vec();
        Box::pin(async move {
            if uids.is_empty() || gids.is_empty() {
                return Ok(Vec::new());
            }
            // Exact negation of the `fetch_available_users` predicate,
            // scoped to the reporting node's permission groups.
            let rows: Vec<(i64, Uuid, i64)> = sqlx::query_as(
                r#"
                SELECT id, uuid, group_id
                FROM v2_user
                WHERE id = ANY($1)
                  AND group_id = ANY($2)
                  AND (
                      banned = TRUE
                      OR transfer_enable <= 0
                      OR (u::numeric + d::numeric) >= transfer_enable::numeric
                      OR (expired_at IS NOT NULL AND expired_at < NOW())
                  )
                ORDER BY id ASC
                "#,
            )
            .bind(&uids)
            .bind(&gids)
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|(id, uuid, group_id)| CutoffUser { id, uuid, group_id })
                .collect())
        })
    }

    fn find_near_quota_users(
        &self,
        user_ids: &[i64],
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NearQuotaUser>>> {
        let uids = user_ids.to_vec();
        let gids = group_ids.to_vec();
        Box::pin(async move {
            if uids.is_empty() || gids.is_empty() {
                return Ok(Vec::new());
            }
            // The `fetch_available_users` availability predicate
            // (inverse of `find_cutoff_users`), scoped to the
            // reporting node's permission groups, plus the
            // near-quota condition mirroring `is_near_quota`:
            // remaining > 0 (the `< transfer_enable` clause) and
            // remaining * 100 <= transfer_enable * threshold
            // (exactly 5% remaining counts). `numeric` arithmetic
            // keeps the comparison exact at i64 extremes.
            let rows: Vec<(i64, Uuid, i64)> = sqlx::query_as(
                r#"
                SELECT id, uuid, group_id
                FROM v2_user
                WHERE id = ANY($1)
                  AND group_id = ANY($2)
                  AND banned = FALSE
                  AND transfer_enable > 0
                  AND (u::numeric + d::numeric) < transfer_enable::numeric
                  AND (expired_at IS NULL OR expired_at >= NOW())
                  AND (transfer_enable::numeric - (u::numeric + d::numeric)) * 100
                      <= transfer_enable::numeric * $3::numeric
                ORDER BY id ASC
                "#,
            )
            .bind(&uids)
            .bind(&gids)
            .bind(NEAR_QUOTA_THRESHOLD_PERCENT as i64)
            .fetch_all(&self.db)
            .await?;
            Ok(rows
                .into_iter()
                .map(|(id, uuid, group_id)| NearQuotaUser { id, uuid, group_id })
                .collect())
        })
    }

    fn list_server_ids_for_groups(
        &self,
        group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<(i64, i64)>>> {
        let gids = group_ids.to_vec();
        Box::pin(async move {
            if gids.is_empty() {
                return Ok(Vec::new());
            }
            // Same enabled-node + group-membership semantics as the
            // periodic check job's `find_servers_for_group`, batched
            // over all groups in one query. `group_ids` JSON may hold
            // numbers or strings depending on the writer.
            let rows: Vec<(i64, i64)> = sqlx::query_as(
                r#"
                SELECT s.id, g.gid
                FROM v2_server s
                CROSS JOIN UNNEST($1::bigint[]) AS g(gid)
                WHERE COALESCE(s.enabled, TRUE) = TRUE
                  AND (s.group_ids @> to_jsonb(g.gid) OR s.group_ids @> to_jsonb(g.gid::text))
                ORDER BY s.id ASC, g.gid ASC
                "#,
            )
            .bind(&gids)
            .fetch_all(&self.db)
            .await?;
            Ok(rows)
        })
    }

    fn commit_traffic_batch<'a>(
        &'a self,
        node: &'a Server,
        rate_bps: i64,
        _raw_total_u: i64,
        _raw_total_d: i64,
        deltas: &'a [UserTrafficDelta],
        day_start_utc: DateTime<Utc>,
        batch_id: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async move {
            if deltas.is_empty() {
                return Ok(false);
            }

            // Fail-closed: nodes with no assigned permission groups cannot pull users
            // and MUST NOT mutate traffic for any user or server aggregate.
            let node_group_ids = extract_server_group_ids(node);
            if node_group_ids.is_empty() {
                return Ok(false);
            }

            // Defense-in-depth: aggregate duplicate `user_id` rows into sorted unique keys so
            // PostgreSQL `UPDATE ... FROM UNNEST` never drops deltas and `INSERT ... ON CONFLICT DO UPDATE`
            // never aborts the batch with SQLSTATE `21000`.
            let mut merged_by_uid: BTreeMap<i64, (i64, i64, i64, i64)> = BTreeMap::new();
            for item in deltas {
                let entry = merged_by_uid.entry(item.user_id).or_insert((0, 0, 0, 0));
                entry.0 = entry
                    .0
                    .saturating_add(item.raw_u)
                    .min(MAX_ACCUMULATED_TRAFFIC_BYTES);
                entry.1 = entry
                    .1
                    .saturating_add(item.raw_d)
                    .min(MAX_ACCUMULATED_TRAFFIC_BYTES);
                entry.2 = entry
                    .2
                    .saturating_add(item.charged_u)
                    .min(MAX_ACCUMULATED_TRAFFIC_BYTES);
                entry.3 = entry
                    .3
                    .saturating_add(item.charged_d)
                    .min(MAX_ACCUMULATED_TRAFFIC_BYTES);
            }

            let mut uids = Vec::with_capacity(merged_by_uid.len());
            let mut u_list = Vec::with_capacity(merged_by_uid.len());
            let mut d_list = Vec::with_capacity(merged_by_uid.len());
            for (&uid, &(_raw_u, _raw_d, charged_u, charged_d)) in &merged_by_uid {
                uids.push(uid);
                u_list.push(charged_u);
                d_list.push(charged_d);
            }

            let norm_batch_id = normalize_traffic_batch_id(batch_id);
            let mut tx = self.db.begin().await?;

            // 0. Transactional batch deduplication when caller supplies an idempotency key.
            if let Some(ref bid) = norm_batch_id {
                let inserted = sqlx::query(
                    r#"
                    INSERT INTO v2_traffic_report_dedup (server_id, batch_id, created_at)
                    VALUES ($1, $2, NOW())
                    ON CONFLICT (server_id, batch_id) DO NOTHING
                    "#,
                )
                .bind(node.id)
                .bind(bid)
                .execute(&mut *tx)
                .await?;
                if inserted.rows_affected() == 0 {
                    tx.rollback().await?;
                    return Ok(false);
                }
            }

            // 1. Atomic bulk increment on `v2_user` via PostgreSQL UNNEST, clamped against i64 overflow
            //    and strictly scoped to users belonging to this node's permission groups (`M5`).
            let updated_uids: Vec<i64> = sqlx::query_scalar(
                r#"
                UPDATE v2_user AS u
                SET u = LEAST(u.u::numeric + batch.du::numeric, $5::numeric)::bigint,
                    d = LEAST(u.d::numeric + batch.dd::numeric, $5::numeric)::bigint,
                    t = NOW(),
                    updated_at = NOW()
                FROM UNNEST($1::bigint[], $2::bigint[], $3::bigint[]) AS batch(uid, du, dd)
                WHERE u.id = batch.uid
                  AND u.group_id = ANY($4)
                RETURNING u.id
                "#,
            )
            .bind(&uids)
            .bind(&u_list)
            .bind(&d_list)
            .bind(&node_group_ids)
            .bind(MAX_ACCUMULATED_TRAFFIC_BYTES)
            .fetch_all(&mut *tx)
            .await?;

            if updated_uids.is_empty() {
                tx.commit().await?;
                return Ok(true);
            }

            // Compute raw server totals strictly from authorized users actually updated.
            let mut auth_raw_u: i64 = 0;
            let mut auth_raw_d: i64 = 0;
            for &uid in &updated_uids {
                if let Some(&(raw_u, raw_d, _, _)) = merged_by_uid.get(&uid) {
                    auth_raw_u = auth_raw_u.saturating_add(raw_u);
                    auth_raw_d = auth_raw_d.saturating_add(raw_d);
                }
            }

            // 2. Atomic bulk upsert on `v2_stat_user` (strictly for group-authorized user_ids)
            sqlx::query(
                r#"
                INSERT INTO v2_stat_user (user_id, server_rate_bps, u, d, record_type, record_at, created_at, updated_at)
                SELECT batch.uid, $4, batch.du, batch.dd, 'd', $5, NOW(), NOW()
                FROM UNNEST($1::bigint[], $2::bigint[], $3::bigint[]) AS batch(uid, du, dd)
                INNER JOIN v2_user usr ON usr.id = batch.uid
                WHERE usr.group_id = ANY($6)
                ON CONFLICT (user_id, server_rate_bps, record_type, record_at)
                DO UPDATE SET
                    u = LEAST(v2_stat_user.u::numeric + EXCLUDED.u::numeric, $7::numeric)::bigint,
                    d = LEAST(v2_stat_user.d::numeric + EXCLUDED.d::numeric, $7::numeric)::bigint,
                    updated_at = NOW()
                "#,
            )
            .bind(&uids)
            .bind(&u_list)
            .bind(&d_list)
            .bind(rate_bps)
            .bind(day_start_utc)
            .bind(&node_group_ids)
            .bind(MAX_ACCUMULATED_TRAFFIC_BYTES)
            .execute(&mut *tx)
            .await?;

            // 3. Atomic raw traffic increment on `v2_server` without mutating `updated_at`/`config_version`
            //    so node list ETags and cached UniProxy configs stay valid across traffic reports.
            sqlx::query(
                r#"
                UPDATE v2_server
                SET u = LEAST(u::numeric + $1::numeric, $4::numeric)::bigint,
                    d = LEAST(d::numeric + $2::numeric, $4::numeric)::bigint
                WHERE id = $3
                "#,
            )
            .bind(auth_raw_u)
            .bind(auth_raw_d)
            .bind(node.id)
            .bind(MAX_ACCUMULATED_TRAFFIC_BYTES)
            .execute(&mut *tx)
            .await?;

            // 4. Atomic daily server traffic upsert on `v2_stat_server` (numeric-safe clamp)
            sqlx::query(
                r#"
                INSERT INTO v2_stat_server (server_id, server_type, u, d, record_type, record_at, created_at, updated_at)
                VALUES ($1, $2, $3, $4, 'd', $5, NOW(), NOW())
                ON CONFLICT (server_id, server_type, record_type, record_at)
                DO UPDATE SET
                    u = LEAST(v2_stat_server.u::numeric + EXCLUDED.u::numeric, $6::numeric)::bigint,
                    d = LEAST(v2_stat_server.d::numeric + EXCLUDED.d::numeric, $6::numeric)::bigint,
                    updated_at = NOW()
                "#,
            )
            .bind(node.id)
            .bind(&node.server_type)
            .bind(auth_raw_u)
            .bind(auth_raw_d)
            .bind(day_start_utc)
            .bind(MAX_ACCUMULATED_TRAFFIC_BYTES)
            .execute(&mut *tx)
            .await?;

            // 5. Enqueue ONLY authorized updated user IDs into `v2_traffic_pending_check`.
            //    Clearing any existing lease ensures newly arrived traffic triggers a fresh sweep.
            sqlx::query(
                r#"
                INSERT INTO v2_traffic_pending_check (user_id, enqueued_at)
                SELECT DISTINCT uid, NOW()
                FROM UNNEST($1::bigint[]) AS uid
                ON CONFLICT (user_id) DO UPDATE
                    SET enqueued_at = NOW(),
                        locked_at = NULL,
                        lease_token = NULL
                "#,
            )
            .bind(&updated_uids)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(true)
        })
    }

    fn set_cache_json<'a>(
        &'a self,
        key: &'a str,
        val: &'a Value,
        ttl_secs: u64,
    ) -> BoxFuture<'a, AppResult<()>> {
        let entries = vec![(key.to_string(), val.clone(), ttl_secs)];
        Box::pin(async move { self.set_cache_json_batch(&entries).await })
    }

    fn set_cache_json_batch(
        &self,
        entries: &[(String, Value, u64)],
    ) -> BoxFuture<'_, AppResult<()>> {
        let mut patches = BTreeMap::new();
        let mut encoded = Vec::with_capacity(entries.len());
        for (k, v, ttl) in entries {
            Self::parse_runtime_entry(&mut patches, k, v, *ttl);
            encoded.push((
                k.clone(),
                serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
                *ttl,
            ));
        }
        Box::pin(async move {
            // 1. Persist batched runtime state to PostgreSQL (`v2_server_runtime_state`)
            self.flush_runtime_patches(patches).await?;
            // 2. Mirror best-effort into Redis read cache when enabled
            self.redis.set_strings_ex_batch(&encoded).await;
            Ok(())
        })
    }

    fn save_machine_status<'a>(
        &'a self,
        machine_id: i64,
        load_status: &'a Value,
        cpu_bps: i32,
        report: &'a MachineStatusReport,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            sqlx::query(
                r#"
                UPDATE v2_server_machine
                SET load_status = $1, last_seen_at = NOW(), updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(sqlx::types::Json(load_status.clone()))
            .bind(machine_id)
            .execute(&self.db)
            .await?;

            let net_in = report
                .net
                .as_ref()
                .and_then(|n| n.in_speed)
                .map(|v| v.max(0.0) as i64);
            let net_out = report
                .net
                .as_ref()
                .and_then(|n| n.out_speed)
                .map(|v| v.max(0.0) as i64);

            sqlx::query(
                r#"
                INSERT INTO v2_server_machine_load_history (
                    machine_id, cpu_bps, mem_total, mem_used, disk_total, disk_used,
                    net_in_speed, net_out_speed, recorded_at, created_at, updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NOW(), NOW(), NOW())
                "#,
            )
            .bind(machine_id)
            .bind(cpu_bps)
            .bind(report.mem.total.max(0))
            .bind(report.mem.used.max(0))
            .bind(report.disk.total.max(0))
            .bind(report.disk.used.max(0))
            .bind(net_in)
            .bind(net_out)
            .execute(&self.db)
            .await?;

            // Retention cleanup for `v2_server_machine_load_history` is handled in bounded chunks
            // by the scheduled maintenance job rather than probabilistic inline DELETEs here.
            Ok(())
        })
    }
}

/// Byte-weighted capacity ceiling for serialized `/UniProxy/user` group snapshots (64 MiB).
pub const GROUP_USERS_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;
/// Byte-weighted capacity ceiling for serialized `/UniProxy/config` node snapshots (16 MiB).
pub const CONFIG_PAYLOAD_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Pre-serialized JSON payload paired with its lowercase SHA-1 hex ETag digest.
/// Implements `AsRef<[u8]>` so HTTP handlers can construct zero-copy `Bytes::from_owner(Arc<Self>)`
/// responses without cloning the underlying JSON buffer.
#[derive(Debug, Clone)]
pub struct CachedJsonPayload {
    pub bytes: Vec<u8>,
    pub sha1_hex: String,
}

impl AsRef<[u8]> for CachedJsonPayload {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

type NodeConfigCacheKey = (u64, i64, i64, i64, i64, i64, u8);
/// `(users_epoch, group_ids, fast_cutoff_enable)` — the toggle is part
/// of the key so flipping it never serves a cached snapshot carrying
/// (or missing) `near_quota` hints from the other mode.
type GroupUsersCacheKey = (u64, Vec<i64>, bool);

/// How long a fast-cutoff removal push for one user suppresses
/// duplicate pushes triggered by other nodes' reports. Matches the
/// periodic check job's cadence, which remains the fallback and
/// re-pushes within ~1 minute regardless.
const FAST_CUTOFF_DEDUPE_TTL_SECS: u64 = 60;
/// Max users per `sync.user.delta` removal frame (same batch size as
/// the periodic check job).
const FAST_CUTOFF_FRAME_MAX_USERS: usize = 500;

#[derive(Default)]
struct DeviceSyncCoalescer {
    pending_groups: std::sync::Mutex<std::collections::HashSet<i64>>,
    scheduled: std::sync::atomic::AtomicBool,
}

/// Clears `near_quota` hints (toggle off): with the field omitted
/// when `false`, the serialized payload is byte-identical to the
/// legacy user-sync format.
fn strip_near_quota_hints(users: &mut [NodeAvailableUser]) {
    for user in users {
        user.near_quota = false;
    }
}

/// Pushes `sync.user.delta` `remove` frames for `users` to every
/// node in `server_ids` (local WS, else PG outbox for cross-instance
/// delivery), chunked to [`FAST_CUTOFF_FRAME_MAX_USERS`] users per
/// frame. Same wire shape as the periodic `check:traffic-exceeded`
/// job, so existing nodes handle it unchanged. Returns whether at
/// least one node accepted at least one frame.
pub async fn push_user_removal_delta(
    registry: &NodeRegistry,
    server_ids: &[i64],
    users: &[CutoffUser],
) -> bool {
    let pairs: Vec<(i64, Uuid)> = users.iter().map(|u| (u.id, u.uuid)).collect();
    push_user_delta(registry, server_ids, &pairs, "remove").await
}

/// Pushes `sync.user.delta` `refresh` frames for near-quota `users`
/// to every node in `server_ids`, prompting nodes to re-pull user
/// sync immediately (picking up the `near_quota` hint and shortening
/// their reporting interval) instead of waiting for the next
/// periodic pull. Nodes that do not know the `refresh` action fall
/// back to a full user reconcile/pull, so this is safe for legacy
/// nodes. Returns whether at least one node accepted a frame.
async fn push_user_refresh_delta(
    registry: &NodeRegistry,
    server_ids: &[i64],
    users: &[NearQuotaUser],
) -> bool {
    let pairs: Vec<(i64, Uuid)> = users.iter().map(|u| (u.id, u.uuid)).collect();
    push_user_delta(registry, server_ids, &pairs, "refresh").await
}

/// Shared `sync.user.delta` fan-out for [`push_user_removal_delta`]
/// and [`push_user_refresh_delta`].
async fn push_user_delta(
    registry: &NodeRegistry,
    server_ids: &[i64],
    users: &[(i64, Uuid)],
    action: &str,
) -> bool {
    // Bounded-concurrency fan-out: cross-instance delivery is one
    // PG outbox INSERT per node, and this runs on the traffic-report
    // path, so sequential sends to many nodes would delay the
    // report ACK. Local WS sends are non-blocking try_sends.
    use futures_util::stream::{self, StreamExt};
    let frames: Vec<Value> = users
        .chunks(FAST_CUTOFF_FRAME_MAX_USERS)
        .map(|chunk| {
            let payload_users: Vec<Value> = chunk
                .iter()
                .map(|(id, uuid)| json!({ "id": id, "uuid": uuid.to_string() }))
                .collect();
            json!({
                "action": action,
                "users": payload_users,
            })
        })
        .collect();
    // Tag each frame with its target `node_id`: the registry only
    // injects it for machine-multiplexed sockets, and some nodes
    // (RsNode) ignore `sync.user.delta` frames without it even on a
    // dedicated connection. Additive for nodes that key off the
    // connection instead (xbnode parses it optionally).
    let sends: Vec<(i64, Value)> = frames
        .iter()
        .flat_map(|delta| {
            server_ids.iter().map(move |&sid| {
                let mut delta = delta.clone();
                if let Value::Object(ref mut map) = delta {
                    map.insert("node_id".to_string(), json!(sid));
                }
                (sid, delta)
            })
        })
        .collect();
    stream::iter(sends)
        .map(|(server_id, delta)| async move {
            registry
                .send_or_enqueue_node_event(server_id, "sync.user.delta", delta)
                .await
        })
        .buffer_unordered(16)
        .fold(false, |acc, delivered| async move { acc || delivered })
        .await
}

// =============================================================================
// ServerNodeService (UniProxy + ServerV2 + Machine + Real-time WS Sync)
// =============================================================================

#[derive(Clone)]
pub struct ServerNodeService {
    settings: SettingService,
    devices: DeviceStateService,
    registry: NodeRegistry,
    store: Arc<dyn ServerNodeStore>,
    config_payload_cache: Cache<NodeConfigCacheKey, Arc<CachedJsonPayload>>,
    group_users_payload_cache: Cache<GroupUsersCacheKey, Arc<CachedJsonPayload>>,
    touch_debounce_cache: Cache<i64, ()>,
    device_sync_coalescer: Arc<DeviceSyncCoalescer>,
    /// Users already sent a fast-cutoff removal push recently
    /// (per-user dedupe against push storms from staggered node
    /// reports; see [`FAST_CUTOFF_DEDUPE_TTL_SECS`]).
    cutoff_push_dedupe: Cache<i64, ()>,
    /// Users already sent a near-quota `refresh` push recently.
    /// Separate from `cutoff_push_dedupe`: a refresh must not
    /// suppress the later removal push when the user exhausts
    /// quota, and vice versa. The 60s window also bounds refresh
    /// pushes from the shortened (10s) reporting interval a
    /// near-quota user triggers.
    near_quota_push_dedupe: Cache<i64, ()>,
}

impl ServerNodeService {
    pub fn new(
        settings: SettingService,
        devices: DeviceStateService,
        registry: NodeRegistry,
        store: Arc<dyn ServerNodeStore>,
    ) -> Self {
        let config_payload_cache = Cache::builder()
            .max_capacity(CONFIG_PAYLOAD_CACHE_MAX_BYTES)
            .weigher(
                |_k: &NodeConfigCacheKey, v: &Arc<CachedJsonPayload>| -> u32 {
                    u32::try_from(v.bytes.len().max(1)).unwrap_or(u32::MAX)
                },
            )
            .time_to_live(Duration::from_secs(15))
            .build();
        let group_users_payload_cache = Cache::builder()
            .max_capacity(GROUP_USERS_CACHE_MAX_BYTES)
            .weigher(
                |_k: &GroupUsersCacheKey, v: &Arc<CachedJsonPayload>| -> u32 {
                    u32::try_from(v.bytes.len().max(1)).unwrap_or(u32::MAX)
                },
            )
            .time_to_live(Duration::from_secs(5))
            .build();
        let touch_debounce_cache = Cache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(15))
            .build();
        let cutoff_push_dedupe = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(FAST_CUTOFF_DEDUPE_TTL_SECS))
            .build();
        let near_quota_push_dedupe = Cache::builder()
            .max_capacity(100_000)
            .time_to_live(Duration::from_secs(FAST_CUTOFF_DEDUPE_TTL_SECS))
            .build();
        Self {
            settings,
            devices,
            registry,
            store,
            config_payload_cache,
            group_users_payload_cache,
            touch_debounce_cache,
            device_sync_coalescer: Arc::new(DeviceSyncCoalescer::default()),
            cutoff_push_dedupe,
            near_quota_push_dedupe,
        }
    }

    pub fn from_pg_redis(
        db: PgPool,
        redis: RuntimeRedisCache,
        settings: SettingService,
        devices: DeviceStateService,
        registry: NodeRegistry,
    ) -> Self {
        Self::new(
            settings,
            devices,
            registry,
            Arc::new(PgRedisServerNodeStore::new(db, redis)),
        )
    }

    pub fn devices(&self) -> &DeviceStateService {
        &self.devices
    }

    pub fn registry(&self) -> &NodeRegistry {
        &self.registry
    }

    pub fn store(&self) -> &Arc<dyn ServerNodeStore> {
        &self.store
    }

    /// Invalidates cached serialized `/UniProxy/user` snapshots across all permission groups.
    pub fn invalidate_group_users_cache(&self) {
        self.registry.bump_users_cache_epoch();
        self.group_users_payload_cache.invalidate_all();
    }

    /// Invalidates cached serialized `/UniProxy/config` snapshots across all nodes.
    pub fn invalidate_config_cache(&self) {
        self.registry.bump_config_cache_epoch();
        self.config_payload_cache.invalidate_all();
    }

    /// Marks `SERVER_{TYPE}_LAST_CHECK_AT_{id}` in cache (`ServerService::touchNode`),
    /// debounced to at most one write per 15s per node so 304 ETag polls stay zero-write.
    pub async fn touch_node(&self, node: &Server) -> AppResult<()> {
        if self.touch_debounce_cache.get(&node.id).await.is_some() {
            return Ok(());
        }
        let upper = node.server_type.to_ascii_uppercase();
        let key = format!("SERVER_{upper}_LAST_CHECK_AT_{}", node.id);
        self.store
            .set_cache_json(&key, &json!(Utc::now().timestamp()), 3600)
            .await?;
        self.touch_debounce_cache.insert(node.id, ()).await;
        Ok(())
    }

    /// Builds raw node config (`sync.config` payload without HTTP `base_config`).
    pub async fn build_raw_node_config(&self, node: &Server) -> AppResult<Map<String, Value>> {
        let routes = self.store.fetch_routes(&node.route_ids.0).await?;
        Ok(build_node_config_json(node, &routes))
    }

    /// Builds HTTP `GET /UniProxy/config` response including `base_config`.
    pub async fn build_http_node_config(&self, node: &Server) -> AppResult<Map<String, Value>> {
        let mut cfg = self.build_raw_node_config(node).await?;
        let push_interval = self.settings.get_i64("server_push_interval", 60).await?;
        let pull_interval = self.settings.get_i64("server_pull_interval", 60).await?;
        cfg.insert(
            "base_config".to_string(),
            json!({
                "push_interval": push_interval,
                "pull_interval": pull_interval,
            }),
        );
        Ok(cfg)
    }

    /// Returns a version-cached pre-serialized `/UniProxy/config` JSON payload and SHA-1 ETag.
    /// Singleflight-coalesces concurrent pulls for the same node config version via `try_get_with`.
    pub async fn get_cached_http_node_config_json(
        &self,
        node: &Server,
    ) -> AppResult<Arc<CachedJsonPayload>> {
        self.get_cached_http_node_config_json_with_format(node, RealityDestFormat::CombinedHostPort)
            .await
    }

    /// Returns a version-cached pre-serialized `/UniProxy/config` JSON payload and SHA-1 ETag
    /// formatted for either `V2bX` (`SplitHostAndPort`) or `Xboard-Node` (`CombinedHostPort`).
    pub async fn get_cached_http_node_config_json_with_format(
        &self,
        node: &Server,
        reality_dest_format: RealityDestFormat,
    ) -> AppResult<Arc<CachedJsonPayload>> {
        let push_interval = self.settings.get_i64("server_push_interval", 60).await?;
        let pull_interval = self.settings.get_i64("server_pull_interval", 60).await?;
        let cache_key: NodeConfigCacheKey = (
            self.registry.config_cache_epoch(),
            node.id,
            node.config_version.max(1),
            node.updated_at.timestamp(),
            push_interval,
            pull_interval,
            reality_dest_format.cache_discriminant(),
        );
        let node_clone = node.clone();
        let store = Arc::clone(&self.store);
        self.config_payload_cache
            .try_get_with(cache_key, async move {
                let routes = store.fetch_routes(&node_clone.route_ids.0).await?;
                let mut cfg =
                    build_node_config_json_with_format(&node_clone, &routes, reality_dest_format);
                cfg.insert(
                    "base_config".to_string(),
                    json!({
                        "push_interval": push_interval,
                        "pull_interval": pull_interval,
                    }),
                );
                let bytes = serde_json::to_vec(&cfg).map_err(|err| {
                    AppError::Internal(anyhow::anyhow!("JSON encode error: {err}"))
                })?;
                let sha1_hex = hex::encode(Sha1::digest(&bytes));
                Ok::<Arc<CachedJsonPayload>, AppError>(Arc::new(CachedJsonPayload {
                    bytes,
                    sha1_hex,
                }))
            })
            .await
            .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                Ok(err) => err,
                Err(shared) => AppError::Internal(anyhow::anyhow!("{shared}")),
            })
    }

    /// Returns a short-TTL group-snapshot pre-serialized `{"users": [...]}` JSON payload and SHA-1 ETag.
    /// Multiple nodes sharing the same permission groups reuse one serialized snapshot + SHA-1 digest.
    pub async fn get_cached_available_users_json(
        &self,
        node: &Server,
    ) -> AppResult<Arc<CachedJsonPayload>> {
        let mut group_ids = extract_server_group_ids(node);
        group_ids.sort_unstable();
        group_ids.dedup();
        if group_ids.is_empty() {
            let bytes = br#"{"users":[]}"#.to_vec();
            let sha1_hex = hex::encode(Sha1::digest(&bytes));
            return Ok(Arc::new(CachedJsonPayload { bytes, sha1_hex }));
        }
        let fast_cutoff = self.fast_cutoff_enabled().await;
        let cache_key: GroupUsersCacheKey = (
            self.registry.users_cache_epoch(),
            group_ids.clone(),
            fast_cutoff,
        );
        let store = Arc::clone(&self.store);
        self.group_users_payload_cache
            .try_get_with(cache_key, async move {
                let mut users = store.fetch_available_users(&group_ids).await?;
                if !fast_cutoff {
                    strip_near_quota_hints(&mut users);
                }
                let bytes = serde_json::to_vec(&json!({ "users": users })).map_err(|err| {
                    AppError::Internal(anyhow::anyhow!("JSON encode error: {err}"))
                })?;
                let sha1_hex = hex::encode(Sha1::digest(&bytes));
                Ok::<Arc<CachedJsonPayload>, AppError>(Arc::new(CachedJsonPayload {
                    bytes,
                    sha1_hex,
                }))
            })
            .await
            .map_err(|arc_err| match Arc::try_unwrap(arc_err) {
                Ok(err) => err,
                Err(shared) => AppError::Internal(anyhow::anyhow!("{shared}")),
            })
    }

    /// Returns available users belonging to `node.group_ids` (`GET /UniProxy/user`).
    pub async fn get_available_users(&self, node: &Server) -> AppResult<Vec<NodeAvailableUser>> {
        let group_ids = extract_server_group_ids(node);
        let mut users = self.store.fetch_available_users(&group_ids).await?;
        if !self.fast_cutoff_enabled().await {
            strip_near_quota_hints(&mut users);
        }
        Ok(users)
    }

    /// Whether fast traffic-exhaustion cutoff is enabled
    /// (`fast_cutoff_enable`, default on). A settings read failure
    /// fails closed to the legacy behavior (no push, no hint); the
    /// periodic check job still removes cutoff users.
    pub async fn fast_cutoff_enabled(&self) -> bool {
        match self.settings.get_bool(FAST_CUTOFF_ENABLE_KEY, true).await {
            Ok(enabled) => enabled,
            Err(err) => {
                tracing::warn!(error = %err, "Failed to read fast_cutoff_enable; treating as disabled");
                false
            }
        }
    }

    /// Fast cutoff after a traffic report: immediately push
    /// `sync.user.delta` removal for reported users who are now over
    /// quota / expired / banned, to every enabled node serving their
    /// permission group (local WS or PG outbox via
    /// `send_or_enqueue_node_event`), instead of waiting for the
    /// periodic `check:traffic-exceeded` job. Reported users who are
    /// still available but now near quota (remaining at or below
    /// [`NEAR_QUOTA_THRESHOLD_PERCENT`]%) get a `refresh` delta
    /// instead, so nodes re-pull user sync and pick up the
    /// `near_quota` hint (shortening their reporting interval)
    /// immediately rather than at the next periodic pull — without
    /// this, a report that crosses the threshold only takes effect
    /// up to one pull interval later.
    ///
    /// Best-effort by contract: never returns an error and never
    /// touches billing or the `v2_traffic_pending_check` queue, so a
    /// push failure cannot break report handling and the periodic
    /// job / periodic pull remain the fallback. The cutoff and
    /// near-quota checks are independent: one failing does not skip
    /// the other. Per-user dedupe ([`FAST_CUTOFF_DEDUPE_TTL_SECS`],
    /// separate caches per action) bounds push storms from
    /// staggered reports across nodes; a user is only marked
    /// deduped once at least one node accepted the frame (or no
    /// node serves their group), so total send failure retries on
    /// the next report.
    async fn fast_cutoff_after_report(&self, node: &Server, reported_uids: &[i64]) {
        if reported_uids.is_empty() || !self.fast_cutoff_enabled().await {
            return;
        }
        let node_groups = extract_server_group_ids(node);
        if node_groups.is_empty() {
            return;
        }
        let cutoff = match self
            .store
            .find_cutoff_users(reported_uids, &node_groups)
            .await
        {
            Ok(users) => users,
            Err(err) => {
                tracing::warn!(node_id = node.id, error = %err, "Fast-cutoff user check failed; periodic job remains fallback");
                Vec::new()
            }
        };
        let near_quota = match self
            .store
            .find_near_quota_users(reported_uids, &node_groups)
            .await
        {
            Ok(users) => users,
            Err(err) => {
                tracing::warn!(node_id = node.id, error = %err, "Near-quota user check failed; periodic pull remains fallback");
                Vec::new()
            }
        };

        // Dedupe against pushes already sent for these users. A
        // user is never both cutoff and near-quota (the predicates
        // are disjoint), so the two lists cannot overlap.
        let mut fresh_cutoff: Vec<CutoffUser> = Vec::with_capacity(cutoff.len());
        for user in cutoff {
            if self.cutoff_push_dedupe.get(&user.id).await.is_none() {
                fresh_cutoff.push(user);
            }
        }
        let mut fresh_near: Vec<NearQuotaUser> = Vec::with_capacity(near_quota.len());
        for user in near_quota {
            if self.near_quota_push_dedupe.get(&user.id).await.is_none() {
                fresh_near.push(user);
            }
        }
        if fresh_cutoff.is_empty() && fresh_near.is_empty() {
            return;
        }

        // Nodes re-pulling after the delta (and HTTP-pull nodes on
        // their next pull) must see the removal / new `near_quota`
        // hint: invalidate the serialized user snapshots (epoch +
        // cache) before pushing, exactly like the periodic job's
        // epoch bump.
        self.invalidate_group_users_cache();

        let mut cutoff_by_group: BTreeMap<i64, Vec<CutoffUser>> = BTreeMap::new();
        for user in fresh_cutoff {
            cutoff_by_group.entry(user.group_id).or_default().push(user);
        }
        let mut near_by_group: BTreeMap<i64, Vec<NearQuotaUser>> = BTreeMap::new();
        for user in fresh_near {
            near_by_group.entry(user.group_id).or_default().push(user);
        }
        let group_ids: Vec<i64> = cutoff_by_group
            .keys()
            .chain(near_by_group.keys())
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let server_groups = match self.store.list_server_ids_for_groups(&group_ids).await {
            Ok(pairs) => pairs,
            Err(err) => {
                tracing::warn!(node_id = node.id, error = %err, "Fast-cutoff server lookup failed; periodic job/pull remains fallback");
                return;
            }
        };
        let mut servers_by_group: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        for (server_id, group_id) in server_groups {
            servers_by_group
                .entry(group_id)
                .or_default()
                .push(server_id);
        }

        for group_id in group_ids {
            let server_ids = servers_by_group.get(&group_id).cloned().unwrap_or_default();
            // Mark deduped only when a node accepted the frame or
            // there is no node to notify; on total send failure the
            // next report (or the periodic job/pull) retries.
            if let Some(users) = cutoff_by_group.get(&group_id) {
                let delivered = push_user_removal_delta(&self.registry, &server_ids, users).await;
                if delivered || server_ids.is_empty() {
                    for user in users {
                        self.cutoff_push_dedupe.insert(user.id, ()).await;
                    }
                }
            }
            if let Some(users) = near_by_group.get(&group_id) {
                let delivered = push_user_refresh_delta(&self.registry, &server_ids, users).await;
                if delivered || server_ids.is_empty() {
                    for user in users {
                        self.near_quota_push_dedupe.insert(user.id, ()).await;
                    }
                }
            }
        }
    }

    /// Processes reported `[u, d]` traffic map (`POST /UniProxy/push` & `POST /v2/server/report`).
    pub async fn process_traffic(
        &self,
        node: &Server,
        raw_traffic: &HashMap<String, Value>,
    ) -> AppResult<()> {
        let _ = self
            .process_traffic_with_batch_id(node, raw_traffic, None)
            .await?;
        Ok(())
    }

    /// Processes typed `(user_id, u_raw, d_raw)` traffic deltas directly without intermediate
    /// `serde_json::Value` boxing, combining online-count and last-push-at updates into one batch write.
    ///
    /// Audit #24: the `SERVER_{TYPE}_ONLINE_USER_{id}` count is computed
    /// here from the reported uids filtered through the node's permission
    /// groups — the caller-passed `_reported_count` is NOT trusted (a
    /// compromised node could otherwise inflate the cache with arbitrary
    /// IDs). `process_traffic_with_batch_id` pre-filters the same way;
    /// double-filtering is idempotent.
    pub async fn process_traffic_typed<I>(
        &self,
        node: &Server,
        entries: I,
        _reported_count: usize,
        batch_id: Option<&str>,
    ) -> AppResult<bool>
    where
        I: IntoIterator<Item = (i64, i64, i64)>,
    {
        let now = Utc::now();
        let rate_bps = resolve_effective_rate_bps(node, now);
        // M5: Cap single-interval raw upload/download report at 10 TiB per user to reject corrupted/spoofed deltas
        const MAX_REPORT_BYTES_PER_INTERVAL: i64 = 10 * 1_099_511_627_776;

        // Aggregate by `user_id` before persisting so string-key aliases (`"10"`, `" 10 "`, `"010"`)
        // or repeated entries merge cleanly into one unique row per user (preventing PG `21000`).
        let mut aggregated: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        // Distinct non-negative reported uids, INCLUDING zero-traffic ones
        // (online but idle) — the online-count population, before group
        // filtering below.
        let mut reported_uids: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for (uid, u_raw, d_raw) in entries {
            if u_raw < 0 || d_raw < 0 {
                continue;
            }
            reported_uids.insert(uid);
            if u_raw == 0 && d_raw == 0 {
                continue;
            }
            let entry = aggregated.entry(uid).or_insert((0, 0));
            entry.0 = entry
                .0
                .saturating_add(u_raw.min(MAX_REPORT_BYTES_PER_INTERVAL))
                .min(MAX_REPORT_BYTES_PER_INTERVAL);
            entry.1 = entry
                .1
                .saturating_add(d_raw.min(MAX_REPORT_BYTES_PER_INTERVAL))
                .min(MAX_REPORT_BYTES_PER_INTERVAL);
        }

        let mut deltas = Vec::with_capacity(aggregated.len());
        let mut raw_total_u: i64 = 0;
        let mut raw_total_d: i64 = 0;
        for (uid, (u_clamped, d_clamped)) in aggregated {
            raw_total_u = raw_total_u.saturating_add(u_clamped);
            raw_total_d = raw_total_d.saturating_add(d_clamped);
            deltas.push(UserTrafficDelta {
                user_id: uid,
                raw_u: u_clamped,
                raw_d: d_clamped,
                charged_u: apply_rate_bps(u_clamped, rate_bps),
                charged_d: apply_rate_bps(d_clamped, rate_bps),
            });
        }

        let upper = node.server_type.to_ascii_uppercase();
        // Audit #24 (see the fn doc): only users in the node's permission
        // groups count as online. On filter error, report 0 for the metric
        // (fail-closed) but still commit traffic below — charging is
        // separately group-filtered in `commit_traffic_batch`.
        let node_group_ids = extract_server_group_ids(node);
        let reported_uids: Vec<i64> = reported_uids.into_iter().collect();
        let online_count = match self
            .store
            .filter_user_ids_in_groups(&node_group_ids, &reported_uids)
            .await
        {
            Ok(filtered) => filtered.len(),
            Err(err) => {
                tracing::warn!(node_id = node.id, error = %err, "online-user group filter failed; reporting 0 online users");
                0
            }
        };
        let runtime_entries = [
            (
                format!("SERVER_{upper}_ONLINE_USER_{}", node.id),
                json!(online_count),
                3600u64,
            ),
            (
                format!("SERVER_{upper}_LAST_PUSH_AT_{}", node.id),
                json!(now.timestamp()),
                3600u64,
            ),
        ];
        self.store.set_cache_json_batch(&runtime_entries).await?;

        let applied = if deltas.is_empty() {
            false
        } else {
            // Bucket by the CST (Shanghai) calendar day, not the UTC day, so
            // the daily rows line up with the dashboard "今日" window.
            let day_start = traffic_day_start(now);

            self.store
                .commit_traffic_batch(
                    node,
                    rate_bps,
                    raw_total_u,
                    raw_total_d,
                    &deltas,
                    day_start,
                    batch_id,
                )
                .await?
        };

        // Fast cutoff (best-effort, toggle-gated): after billing has
        // committed, immediately push removal for reported users who
        // are now over quota / expired / banned, and a `refresh`
        // delta for reported users now near quota so nodes pick up
        // the hint without waiting for their next pull. Runs also for
        // zero-traffic and duplicate-batch reports — the check is
        // state-based and idempotent, and per-user dedupe bounds
        // repeat pushes; billing and `batch_id` dedup above are
        // untouched. A commit error propagates before this point, so
        // no push is ever based on uncommitted traffic.
        self.fast_cutoff_after_report(node, &reported_uids).await;

        Ok(applied)
    }

    /// Processes reported `[u, d]` traffic map with optional transactional `batch_id` deduplication.
    /// Returns `Ok(true)` when newly applied, `Ok(false)` when deduplicated or no authorized traffic.
    pub async fn process_traffic_with_batch_id(
        &self,
        node: &Server,
        raw_traffic: &HashMap<String, Value>,
        batch_id: Option<&str>,
    ) -> AppResult<bool> {
        let mut typed = Vec::with_capacity(raw_traffic.len());
        let mut distinct_uids = std::collections::HashSet::with_capacity(raw_traffic.len());
        for (uid_str, val) in raw_traffic {
            if matches!(
                uid_str.as_str(),
                "token" | "node_id" | "node_type" | "machine_id"
            ) {
                continue;
            }
            let Ok(uid) = uid_str.trim().parse::<i64>() else {
                continue;
            };
            let Some(arr) = val.as_array() else {
                continue;
            };
            if arr.len() != 2 {
                continue;
            }
            let (Some(u), Some(d)) = (arr[0].as_i64(), arr[1].as_i64()) else {
                continue;
            };
            if u < 0 || d < 0 {
                continue;
            }
            distinct_uids.insert(uid);
            typed.push((uid, u, d));
        }
        // R-L15: count AFTER group filtering. The old code counted every
        // parseable user ID in the report — including IDs outside the node's
        // permission groups, whose traffic `commit_traffic_batch` correctly
        // drops — so a compromised node could inflate the
        // `SERVER_{TYPE}_ONLINE_USER_{id}` cache with arbitrary IDs.
        // `filter_user_ids_in_groups` is fail-closed (empty groups -> empty).
        let node_group_ids = extract_server_group_ids(node);
        let reported_uids: Vec<i64> = distinct_uids.into_iter().collect();
        let reported_count = self
            .store
            .filter_user_ids_in_groups(&node_group_ids, &reported_uids)
            .await?
            .len();
        self.process_traffic_typed(node, typed, reported_count, batch_id)
            .await
    }

    /// Processes `GET /UniProxy/alivelist` -> returns `BTreeMap<String, u32>` (`{}` when empty).
    pub async fn get_alive_list(&self, node: &Server) -> AppResult<BTreeMap<String, u32>> {
        let users = self.get_available_users(node).await?;
        let limited_ids: Vec<i64> = users
            .into_iter()
            .filter(|u| u.device_limit.unwrap_or(0) > 0)
            .map(|u| u.id)
            .collect();
        self.devices.get_alive_list(&limited_ids).await
    }

    /// Processes `POST /UniProxy/alive` and broadcasts updated device state to peer WS nodes
    /// sharing permission groups with `node`. Strictly filters reported UIDs to `node.group_ids`.
    pub async fn process_alive(
        &self,
        node: &Server,
        alive_map: &BTreeMap<String, Vec<String>>,
    ) -> AppResult<()> {
        let node_groups = extract_server_group_ids(node);
        // An explicitly empty alive map is a real snapshot ("nobody is
        // online on this node"), not a missing field: clear the node's
        // device rows immediately instead of letting stale IPs linger for
        // the full TTL and inflate device counts. Callers only invoke
        // this when the node actually sent an alive field.
        if alive_map.is_empty() {
            self.devices.clear_all_node_devices(node.id).await?;
            if !node_groups.is_empty() {
                self.broadcast_device_sync_for_groups(&node_groups).await?;
            }
            return Ok(());
        }
        if node_groups.is_empty() {
            return Ok(());
        }
        let mut parsed = Vec::with_capacity(alive_map.len());
        let mut candidate_uids = Vec::with_capacity(alive_map.len());
        for (uid_str, ips) in alive_map {
            if let Ok(uid) = uid_str.trim().parse::<i64>()
                && uid > 0
            {
                candidate_uids.push(uid);
                parsed.push((uid, ips.clone()));
            }
        }
        if parsed.is_empty() {
            return Ok(());
        }
        let allowed_set: std::collections::HashSet<i64> = self
            .store
            .filter_user_ids_in_groups(&node_groups, &candidate_uids)
            .await?
            .into_iter()
            .collect();
        let batch: Vec<(i64, Vec<String>)> = parsed
            .into_iter()
            .filter(|(uid, _)| allowed_set.contains(uid))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        self.devices.set_devices_batch(node.id, &batch).await?;
        self.broadcast_device_sync_for_groups(&node_groups).await
    }

    /// Processes WebSocket `report.devices` snapshot for `node_id` with strict permission-group
    /// enforcement so a node cannot overwrite device presence for users outside its groups.
    pub async fn process_ws_device_snapshot(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
    ) -> AppResult<Vec<i64>> {
        let Some(node) = self.store.find_server_by_id(node_id).await? else {
            return Ok(Vec::new());
        };
        let node_groups = extract_server_group_ids(&node);
        if node_groups.is_empty() {
            let _ = self.devices.clear_all_node_devices(node_id).await;
            return Ok(Vec::new());
        }
        let candidate_uids: Vec<i64> = reported.keys().copied().collect();
        let allowed_set: std::collections::HashSet<i64> = self
            .store
            .filter_user_ids_in_groups(&node_groups, &candidate_uids)
            .await?
            .into_iter()
            .collect();
        let filtered: BTreeMap<i64, Vec<String>> = reported
            .iter()
            .filter(|(uid, _)| allowed_set.contains(uid))
            .map(|(&uid, ips)| (uid, ips.clone()))
            .collect();
        self.devices
            .apply_node_device_snapshot(node_id, &filtered)
            .await?;
        Ok(node_groups)
    }

    /// Broadcasts `sync.devices` ONLY to connected WS nodes sharing at least one permission group
    /// with `source_node`, deduplicating SQL user lookups and pipelining Redis device reads once.
    pub async fn broadcast_device_sync_for_node_groups(
        &self,
        source_node: &Server,
    ) -> AppResult<()> {
        let source_groups = extract_server_group_ids(source_node);
        self.broadcast_device_sync_for_groups(&source_groups).await
    }

    /// Convenience helper for WS handlers given a `source_node_id` (or list of disconnected `node_ids`).
    pub async fn broadcast_device_sync_for_node_ids(
        &self,
        source_node_ids: &[i64],
    ) -> AppResult<()> {
        if self.registry.node_count() == 0 || source_node_ids.is_empty() {
            return Ok(());
        }
        let sources = self.store.find_servers_by_ids(source_node_ids).await?;
        let mut group_set = std::collections::BTreeSet::new();
        for srv in &sources {
            for gid in extract_server_group_ids(srv) {
                group_set.insert(gid);
            }
        }
        let groups: Vec<i64> = group_set.into_iter().collect();
        self.broadcast_device_sync_for_groups(&groups).await
    }

    pub async fn broadcast_device_sync_for_groups(&self, source_groups: &[i64]) -> AppResult<()> {
        // Fail-closed: empty permission groups MUST NOT fan out to all online WS nodes.
        if source_groups.is_empty() {
            return Ok(());
        }
        let connected_ids = self.registry.connected_node_ids();
        if connected_ids.is_empty() {
            return Ok(());
        }

        let connected_servers = self.store.find_servers_by_ids(&connected_ids).await?;
        let source_group_set: std::collections::HashSet<i64> =
            source_groups.iter().copied().collect();

        // Filter peer nodes strictly to those overlapping with `source_groups`.
        let mut targets: Vec<(i64, Vec<i64>)> = Vec::new();
        let mut unique_groups = std::collections::BTreeSet::new();
        for srv in connected_servers {
            let gids = extract_server_group_ids(&srv);
            let overlaps = gids.iter().any(|g| source_group_set.contains(g));
            if overlaps && !gids.is_empty() {
                for &g in &gids {
                    unique_groups.insert(g);
                }
                targets.push((srv.id, gids));
            }
        }
        if targets.is_empty() {
            return Ok(());
        }

        // Fetch available user IDs for ALL target groups in ONE batch query instead of N serial queries.
        let unique_group_vec: Vec<i64> = unique_groups.into_iter().collect();
        let users_by_group = self
            .store
            .fetch_available_user_ids_by_groups(&unique_group_vec)
            .await?;
        let mut all_user_ids = std::collections::BTreeSet::new();
        for uids in users_by_group.values() {
            for &uid in uids {
                all_user_ids.insert(uid);
            }
        }

        // Pipelined single-pass read for ALL unique user IDs across all target peers!
        let all_uid_vec: Vec<i64> = all_user_ids.into_iter().collect();
        let all_devices = self.devices.get_users_devices(&all_uid_vec).await?;

        // Slice in memory per peer node and send via bounded channel
        for (peer_nid, peer_groups) in targets {
            let mut peer_devices = BTreeMap::new();
            for gid in peer_groups {
                if let Some(uids) = users_by_group.get(&gid) {
                    for &uid in uids {
                        let key = uid.to_string();
                        if let Some(ips) = all_devices.get(&key) {
                            peer_devices.insert(key, ips.clone());
                        }
                    }
                }
            }
            self.registry
                .send_to_node(peer_nid, "sync.devices", json!({ "users": peer_devices }));
        }
        Ok(())
    }

    /// Coalesces rapid `report.devices` updates across nodes within a short window (120ms) into a
    /// single batched `broadcast_device_sync_for_groups` pass instead of spawning one task per frame.
    pub fn schedule_device_sync_broadcast(&self, source_groups: &[i64]) {
        if source_groups.is_empty() || self.registry.node_count() == 0 {
            return;
        }
        {
            let mut guard = self
                .device_sync_coalescer
                .pending_groups
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for &gid in source_groups {
                guard.insert(gid);
            }
        }
        if self
            .device_sync_coalescer
            .scheduled
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            let svc = self.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let groups: Vec<i64> = {
                        let mut guard = svc
                            .device_sync_coalescer
                            .pending_groups
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        guard.drain().collect()
                    };
                    if !groups.is_empty() {
                        let _ = svc.broadcast_device_sync_for_groups(&groups).await;
                    }
                    svc.device_sync_coalescer
                        .scheduled
                        .store(false, std::sync::atomic::Ordering::Release);

                    // Re-check in case another group arrived between drain and clearing `scheduled`.
                    let has_more = !svc
                        .device_sync_coalescer
                        .pending_groups
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    if !has_more
                        || svc
                            .device_sync_coalescer
                            .scheduled
                            .compare_exchange(
                                false,
                                true,
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                            )
                            .is_err()
                    {
                        break;
                    }
                }
            });
        }
    }

    /// Pushes `sync.devices` to a single connected WS node (`NodeEventHandlers::pushDeviceStateToNode`).
    pub async fn push_device_state_to_node(&self, node_id: i64) -> AppResult<()> {
        if !self.registry.is_node_online(node_id) {
            return Ok(());
        }
        let Some(node) = self.store.find_server_by_id(node_id).await? else {
            return Ok(());
        };
        let users = self.get_available_users(&node).await?;
        let uids: Vec<i64> = users.into_iter().map(|u| u.id).collect();
        let devices = self.devices.get_users_devices(&uids).await?;
        self.registry
            .send_to_node(node_id, "sync.devices", json!({ "users": devices }));
        Ok(())
    }

    /// Pushes `sync.config` + `sync.users` to a newly connected WS node (`NodeEventHandlers::pushFullSync`).
    /// Includes `base_config` so the WS config hash matches HTTP `GET /api/v2/server/config` identically
    /// and does not trigger a spurious kernel restart immediately after WS connect.
    pub async fn push_full_sync(&self, node: &Server) -> AppResult<()> {
        let config = self.build_http_node_config(node).await?;
        self.registry
            .send_to_node(node.id, "sync.config", json!({ "config": config }));

        let users = self.get_available_users(node).await?;
        self.registry
            .send_to_node(node.id, "sync.users", json!({ "users": users }));
        Ok(())
    }

    /// Backpressured variant of `push_full_sync` used during initial WS handshake after the writer
    /// task is already running, preventing frame drops on multi-node machines.
    pub async fn push_full_sync_async(&self, node: &Server) -> AppResult<bool> {
        let config = self.build_http_node_config(node).await?;
        if !self
            .registry
            .send_to_node_async(node.id, "sync.config", json!({ "config": config }))
            .await
        {
            return Ok(false);
        }

        let users = self.get_available_users(node).await?;
        Ok(self
            .registry
            .send_to_node_async(node.id, "sync.users", json!({ "users": users }))
            .await)
    }

    /// Processes `POST /UniProxy/status`.
    pub async fn process_status(&self, node: &Server, status: &NodeStatusReport) -> AppResult<()> {
        validate_node_status_report(status)?;

        let push_interval = self.settings.get_i64("server_push_interval", 60).await?;
        let ttl = u64::try_from((push_interval.saturating_mul(3)).max(300)).unwrap_or(300);
        let now_ts = Utc::now().timestamp();
        let upper = node.server_type.to_ascii_uppercase();

        let status_data = json!({
            "cpu": status.cpu,
            "mem": { "total": status.mem.total, "used": status.mem.used },
            "swap": { "total": status.swap.total, "used": status.swap.used },
            "disk": { "total": status.disk.total, "used": status.disk.used },
            "updated_at": now_ts,
            "kernel_status": status.kernel_status,
        });

        let status_entries = [
            (
                format!("SERVER_{upper}_LOAD_STATUS_{}", node.id),
                status_data,
                ttl,
            ),
            (
                format!("SERVER_{upper}_LAST_LOAD_AT_{}", node.id),
                json!(now_ts),
                ttl,
            ),
        ];
        self.store.set_cache_json_batch(&status_entries).await
    }

    /// Deprecated compatibility no-op for legacy `online` per-user connection-count maps.
    /// Device concurrency (`v2_user.online_count` and `/alivelist`) is tracked strictly from
    /// unique IP sets reported via `alive` (`DeviceStateService`); nothing consumes
    /// `USER_ONLINE_CONN_*`, so skipping the group query and cache writes avoids wasted I/O
    /// while remaining wire-compatible with older `Xboard-Node` payloads.
    pub async fn process_online(
        &self,
        _node: &Server,
        _online: &BTreeMap<String, i64>,
    ) -> AppResult<()> {
        Ok(())
    }

    /// Processes runtime metrics from WS `node.status` or V2 `/server/report` (`ServerService::updateMetrics`).
    pub async fn update_metrics(
        &self,
        node: &Server,
        metrics: &Map<String, Value>,
    ) -> AppResult<()> {
        let push_interval = self.settings.get_i64("server_push_interval", 60).await?;
        let ttl = u64::try_from((push_interval.saturating_mul(3)).max(300)).unwrap_or(300);
        let upper = node.server_type.to_ascii_uppercase();

        let metrics_data = json!({
            "uptime": json_int(metrics.get("uptime"), 0),
            "goroutines": json_int(metrics.get("goroutines"), 0),
            "active_connections": json_int(metrics.get("active_connections"), 0),
            "total_connections": json_int(metrics.get("total_connections"), 0),
            "total_users": json_int(metrics.get("total_users"), 0),
            "active_users": json_int(metrics.get("active_users"), 0),
            "inbound_speed": json_int(metrics.get("inbound_speed"), 0),
            "outbound_speed": json_int(metrics.get("outbound_speed"), 0),
            "cpu_per_core": metrics.get("cpu_per_core").cloned().unwrap_or_else(|| json!([])),
            "load": metrics.get("load").cloned().unwrap_or_else(|| json!([])),
            "speed_limiter": metrics.get("speed_limiter").cloned().unwrap_or_else(|| json!([])),
            "gc": metrics.get("gc").cloned().unwrap_or_else(|| json!([])),
            "api": metrics.get("api").cloned().unwrap_or_else(|| json!([])),
            "ws": metrics.get("ws").cloned().unwrap_or_else(|| json!([])),
            "limits": metrics.get("limits").cloned().unwrap_or_else(|| json!([])),
            "updated_at": Utc::now().timestamp(),
            "kernel_status": json_bool(metrics.get("kernel_status"), false),
        });

        self.store
            .set_cache_json(
                &format!("SERVER_{upper}_METRICS_{}", node.id),
                &metrics_data,
                ttl,
            )
            .await
    }

    /// Implements `V2\Server\MachineController@nodes`.
    pub async fn list_machine_node_briefs(
        &self,
        machine_id: i64,
        token: &str,
    ) -> AppResult<(Vec<MachineNodeBrief>, Value)> {
        let machine = self
            .store
            .authenticate_machine(machine_id, token)
            .await?
            .ok_or_else(|| AppError::Forbidden("Machine not found or disabled".to_string()))?;

        let nodes = self.store.list_machine_nodes(machine.id).await?;
        let briefs = nodes
            .into_iter()
            .map(|n| MachineNodeBrief {
                id: n.id,
                server_type: n.server_type,
                name: n.name,
            })
            .collect();

        let push_interval = self.settings.get_i64("server_push_interval", 60).await?;
        let pull_interval = self.settings.get_i64("server_pull_interval", 60).await?;
        let base_config = json!({
            "push_interval": push_interval,
            "pull_interval": pull_interval,
        });

        Ok((briefs, base_config))
    }

    /// Implements `V2\Server\MachineController@status`.
    pub async fn report_machine_status(
        &self,
        machine_id: i64,
        token: &str,
        report: &MachineStatusReport,
    ) -> AppResult<()> {
        if !(0.0..=100.0).contains(&report.cpu) || report.mem.total < 0 || report.mem.used < 0 {
            return Err(AppError::validation("Invalid machine status metrics"));
        }

        let machine = self
            .store
            .authenticate_machine(machine_id, token)
            .await?
            .ok_or_else(|| AppError::Forbidden("Machine not found or disabled".to_string()))?;

        let recorded_at = Utc::now().timestamp();
        let mut load_obj = json!({
            "cpu": report.cpu,
            "mem": { "total": report.mem.total, "used": report.mem.used },
            "swap": { "total": report.swap.total.max(0), "used": report.swap.used.max(0) },
            "disk": { "total": report.disk.total.max(0), "used": report.disk.used.max(0) },
            "updated_at": recorded_at,
        });

        if let Some(ref net) = report.net
            && let (Some(in_spd), Some(out_spd)) = (net.in_speed, net.out_speed)
            && let Value::Object(ref mut m) = load_obj
        {
            m.insert(
                "net".to_string(),
                json!({ "in_speed": in_spd, "out_speed": out_spd }),
            );
        }

        let cpu_bps = parse_decimal_to_bps(&format!("{:.2}", report.cpu), 0) as i32;
        self.store
            .save_machine_status(machine.id, &load_obj, cpu_bps, report)
            .await
    }

    /// Checks whether WebSocket node sync is enabled (`V2\Server\ServerController@handshake`).
    pub async fn is_ws_enabled(&self) -> AppResult<bool> {
        self.settings.get_bool("server_ws_enable", true).await
    }

    pub async fn custom_ws_url(&self) -> AppResult<Option<String>> {
        Ok(self
            .settings
            .get_opt_string("server_ws_url")
            .await?
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty()))
    }

    /// WebSocket URL handed to nodes at `v2_handshake` (R-L2). Built ONLY
    /// from operator-configured settings — `server_ws_url` first, then the
    /// origin of the configured `app_url` — never from the request's raw
    /// `Host` header or unvalidated `X-Forwarded-Proto`: both are
    /// client-controlled values, and a forged Host/Proto would hand the
    /// node a `ws_url` pointing at an attacker host (self-directed, same
    /// family as C-L3, but there is no reason to trust the request for a
    /// value the operator already configured). When neither setting is
    /// configured, the loopback default is used (same as the old fallback
    /// host, minus the attacker-controlled scheme/host).
    pub async fn handshake_ws_url(&self) -> AppResult<String> {
        if let Some(custom) = self.custom_ws_url().await? {
            return Ok(custom);
        }
        let app_url = self.settings.get_opt_string("app_url").await?;
        handshake_ws_url_from_config(app_url.as_deref())
    }
}

/// Derives the node WebSocket URL from the configured `app_url` only
/// (R-L2): `http` → `ws`, `https` → `wss`, origin host (+ explicit port)
/// preserved, path forced to `/ws`. `None`/empty falls back to the
/// loopback default; a malformed or non-http(s) `app_url` fails closed
/// rather than building a URL from an untrusted value. The request's
/// `Host` / `X-Forwarded-Proto` are never inputs here.
pub fn handshake_ws_url_from_config(app_url: Option<&str>) -> AppResult<String> {
    let Some(raw) = app_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("ws://127.0.0.1:7001/ws".to_string());
    };
    let parsed = url::Url::parse(raw)
        .map_err(|_| AppError::validation("app_url 格式不正确，无法推导 WebSocket 地址"))?;
    let scheme = match parsed.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => {
            return Err(AppError::validation(
                "app_url 必须使用 http(s):// 协议，无法推导 WebSocket 地址",
            ));
        }
    };
    let host = parsed
        .host()
        .ok_or_else(|| AppError::validation("app_url 缺少有效主机名"))?;
    // `Host` renders IPv6 with brackets (`[::1]`), so the authority is
    // always unambiguous with an explicit port appended.
    let authority = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    Ok(format!("{scheme}://{authority}/ws"))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use sqlx::types::Json;

    use super::*;
    use crate::services::device::normalize_device_ip;

    fn make_sample_node(server_type: &str, settings: Value) -> Server {
        let created = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        Server {
            id: 1,
            server_type: server_type.to_string(),
            code: Some("node-1".to_string()),
            parent_id: None,
            machine_id: None,
            group_ids: Json(vec![json!(1)]),
            route_ids: Json(vec![10]),
            name: format!("Test {server_type}"),
            rate_bps: 15_000, // 1.50x
            rate_time_enable: false,
            rate_time_ranges: None,
            transfer_enable: None,
            u: 0,
            d: 0,
            tags: Json(vec![]),
            excludes: None,
            ips: None,
            host: "edge.example.com".to_string(),
            port: "443".to_string(),
            server_port: 8443,
            protocol_settings: Json(settings),
            custom_outbounds: None,
            custom_routes: None,
            cert_config: None,
            show: true,
            enabled: Some(true),
            sort: Some(1),
            config_version: 1,
            created_at: created,
            updated_at: created,
        }
    }

    #[test]
    fn all_11_node_protocols_build_exact_uniproxy_config_json() {
        let routes = vec![NodeRouteItem {
            id: 10,
            matches: vec!["geosite:cn".to_string()],
            action: "block".to_string(),
            action_value: None,
        }];

        // 1. Shadowsocks 2022 (`2022-blake3-aes-128-gcm` -> 16-char MD5 hex slice base64 = 24 chars)
        let mut ss_node = make_sample_node(
            "shadowsocks",
            json!({
                "cipher": "2022-blake3-aes-128-gcm",
                "plugin": "obfs-local",
                "plugin_opts": "obfs=http"
            }),
        );
        ss_node.cert_config = Some(Json(
            json!({"mode": "dns", "cert_domain": "edge.example.com"}),
        ));
        let ss_cfg = build_node_config_json(&ss_node, &routes);
        assert_eq!(ss_cfg["protocol"], "shadowsocks");
        assert_eq!(ss_cfg["listen_ip"], "0.0.0.0");
        assert_eq!(ss_cfg["server_port"], 8443);
        assert_eq!(ss_cfg["cipher"], "2022-blake3-aes-128-gcm");
        assert_eq!(ss_cfg["server_key"].as_str().unwrap().len(), 24);
        assert_eq!(ss_cfg["routes"][0]["id"], 10);
        // Verify `"mode"` normalized to `"cert_mode"`
        assert_eq!(ss_cfg["cert_config"]["cert_mode"], "dns");

        // 2. VMess
        let vmess_cfg = build_node_config_json(
            &make_sample_node(
                "vmess",
                json!({
                    "tls": 1,
                    "network": "ws",
                    "network_settings": {"path": "/vmess"},
                    "tls_settings": {"server_name": "cdn.example.com"}
                }),
            ),
            &[],
        );
        assert_eq!(vmess_cfg["protocol"], "vmess");
        assert_eq!(vmess_cfg["tls"], 1);
        assert_eq!(vmess_cfg["network"], "ws");
        assert_eq!(vmess_cfg["networkSettings"]["path"], "/vmess");

        // 3. Trojan (Reality tls=2)
        let trojan_cfg = build_node_config_json(
            &make_sample_node(
                "trojan",
                json!({
                    "tls": 2,
                    "tls_settings": {"server_name": "sni.example.com"},
                    "reality_settings": {"public_key": "pub123", "short_id": "ab"}
                }),
            ),
            &[],
        );
        assert_eq!(trojan_cfg["protocol"], "trojan");
        assert_eq!(trojan_cfg["host"], "edge.example.com");
        assert_eq!(trojan_cfg["server_name"], "sni.example.com");
        assert_eq!(trojan_cfg["tls_settings"]["public_key"], "pub123");

        // 4. VLESS (Reality tls=2 + encryption enabled)
        let vless_cfg = build_node_config_json(
            &make_sample_node(
                "vless",
                json!({
                    "tls": 2,
                    "flow": "xtls-rprx-vision",
                    "encryption": {"enabled": true, "decryption": "mlkem768-priv"},
                    "reality_settings": {"public_key": "pub_vless", "private_key": "priv_vless", "short_id": "01"}
                }),
            ),
            &[],
        );
        assert_eq!(vless_cfg["protocol"], "vless");
        assert_eq!(vless_cfg["flow"], "xtls-rprx-vision");
        assert_eq!(vless_cfg["decryption"], "mlkem768-priv");
        assert_eq!(vless_cfg["tls_settings"]["private_key"], "priv_vless");

        // 5. Hysteria v2 (hyphenated `obfs-password`)
        let hy2_cfg = build_node_config_json(
            &make_sample_node(
                "hysteria",
                json!({
                    "version": 2,
                    "bandwidth": {"up": 100, "down": 500},
                    "obfs": {"open": true, "type": "salamander", "password": "hy2-secret"},
                    "tls": {"server_name": "hy2.example.com", "allow_insecure": false}
                }),
            ),
            &[],
        );
        assert_eq!(hy2_cfg["protocol"], "hysteria");
        assert_eq!(hy2_cfg["version"], 2);
        assert_eq!(hy2_cfg["up_mbps"], 100);
        assert_eq!(hy2_cfg["down_mbps"], 500);
        assert_eq!(hy2_cfg["obfs"], "salamander");
        assert_eq!(hy2_cfg["obfs-password"], "hy2-secret");

        // 6. TUIC v5
        let tuic_cfg = build_node_config_json(
            &make_sample_node(
                "tuic",
                json!({
                    "version": 5,
                    "congestion_control": "bbr",
                    "tls": {"server_name": "tuic.example.com"}
                }),
            ),
            &[],
        );
        assert_eq!(tuic_cfg["protocol"], "tuic");
        assert_eq!(tuic_cfg["congestion_control"], "bbr");
        assert_eq!(tuic_cfg["auth_timeout"], "3s");
        assert_eq!(tuic_cfg["zero_rtt_handshake"], false);

        // 7. AnyTLS
        let anytls_cfg = build_node_config_json(
            &make_sample_node("anytls", json!({"tls": {"server_name": "any.example.com"}})),
            &[],
        );
        assert_eq!(anytls_cfg["protocol"], "anytls");
        assert!(anytls_cfg["padding_scheme"].as_array().unwrap().len() >= 8);

        // 8, 9, 10. SOCKS, Naive, HTTP
        for proto in ["socks", "naive", "http"] {
            let c = build_node_config_json(&make_sample_node(proto, json!({"tls": 1})), &[]);
            assert_eq!(c["protocol"], proto);
            assert_eq!(c["tls"], 1);
        }

        // 11. Mieru
        let mieru_cfg = build_node_config_json(
            &make_sample_node(
                "mieru",
                json!({"transport": "UDP", "traffic_pattern": "pattern-a"}),
            ),
            &[],
        );
        assert_eq!(mieru_cfg["protocol"], "mieru");
        assert_eq!(mieru_cfg["transport"], "UDP");
        assert_eq!(mieru_cfg["traffic_pattern"], "pattern-a");
    }

    #[test]
    fn cert_config_dns_env_object_forwarded_to_node_verbatim() {
        // xbnode parses `dns_env` as `map[string]string`: the panel must send
        // an OBJECT, never the `KEY=VALUE` string the admin form edits.
        // `cert_mode: "none"` is dropped; every other mode is forwarded.
        let mut node = make_sample_node("vless", json!({}));
        node.cert_config = Some(Json(json!({
            "cert_mode": "dns",
            "domain": "node.example.com",
            "email": "admin@example.com",
            "dns_provider": "cloudflare",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "cf-token-123"}
        })));
        let cfg = build_node_config_json(&node, &[]);
        assert_eq!(cfg["cert_config"]["cert_mode"], "dns");
        assert_eq!(cfg["cert_config"]["domain"], "node.example.com");
        assert_eq!(cfg["cert_config"]["dns_provider"], "cloudflare");
        assert_eq!(
            cfg["cert_config"]["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            "cf-token-123"
        );

        let mut content_node = make_sample_node("vless", json!({}));
        content_node.cert_config = Some(Json(json!({
            "cert_mode": "content",
            "domain": "node.example.com",
            "cert_content": "-----BEGIN CERTIFICATE-----",
            "key_content": "-----BEGIN PRIVATE KEY-----"
        })));
        let content_cfg = build_node_config_json(&content_node, &[]);
        assert_eq!(content_cfg["cert_config"]["cert_mode"], "content");
        assert_eq!(
            content_cfg["cert_config"]["key_content"],
            "-----BEGIN PRIVATE KEY-----"
        );

        let mut none_node = make_sample_node("vless", json!({}));
        none_node.cert_config = Some(Json(json!({"cert_mode": "none"})));
        // `none` drops the key entirely (matches the original panel).
        assert!(
            build_node_config_json(&none_node, &[])
                .get("cert_config")
                .is_none()
        );
    }

    #[test]
    fn dynamic_time_range_rate_and_i128_traffic_billing_are_exact() {
        let mut node = make_sample_node("vless", json!({}));
        node.rate_bps = 20_000; // 2.00x default
        node.rate_time_enable = true;
        node.rate_time_ranges = Some(Json(json!([
            { "start": "01:00", "end": "07:00", "rate": "0.5" },
            { "start": "20:00", "end": "23:59", "rate": 1.25 }
        ])));

        // Ranges are Beijing wall-clock (O-M3): 03:30 CST matches the
        // 01:00–07:00 night range, while 03:30 UTC (= 11:30 CST) does not.
        let night = Utc.with_ymd_and_hms(2026, 11, 30, 19, 30, 0).unwrap();
        let noon = Utc.with_ymd_and_hms(2026, 12, 1, 4, 0, 0).unwrap();
        let peak = Utc.with_ymd_and_hms(2026, 12, 1, 13, 15, 0).unwrap();
        let utc_night = Utc.with_ymd_and_hms(2026, 12, 1, 3, 30, 0).unwrap();

        assert_eq!(resolve_effective_rate_bps(&node, night), 5_000);
        assert_eq!(resolve_effective_rate_bps(&node, noon), 20_000);
        assert_eq!(resolve_effective_rate_bps(&node, peak), 12_500);
        assert_eq!(resolve_effective_rate_bps(&node, utc_night), 20_000);

        // 10 GiB * 1.25x = 12.5 GiB exact in bytes without f64 drift
        let raw_10_gib: i64 = 10 * 1_073_741_824;
        assert_eq!(apply_rate_bps(raw_10_gib, 12_500), 13_421_772_800);
        assert_eq!(apply_rate_bps(raw_10_gib, 5_000), 5_368_709_120);
    }

    #[test]
    fn ipv4_and_ipv6_port_stripping_works() {
        assert_eq!(normalize_device_ip("198.51.100.7:54321"), "198.51.100.7");
        assert_eq!(normalize_device_ip("198.51.100.7"), "198.51.100.7");
        // IPv6 folds to its /64 device identity.
        assert_eq!(normalize_device_ip("[2001:db8::1]:443"), "2001:db8::");
        assert_eq!(normalize_device_ip("2001:db8::1"), "2001:db8::");
        // Node-local probes never count as a device.
        assert_eq!(normalize_device_ip("127.0.0.1"), "");
    }

    #[test]
    fn xray_v26_11_9_uniproxy_config_forwards_finalmask_mldsa65_xhttp_and_decryption() {
        let mut node = make_sample_node(
            "vless",
            json!({
                "network": "xhttp",
                "network_settings": {
                    "path": "/xhttp-v26",
                    "host": "cdn.example.com",
                    "mode": "packet-up",
                    "extra": {
                        "noGRPCHeader": true,
                        "scMaxEachPostBytes": 1000000
                    }
                },
                "tls": 2,
                "flow": "xtls-rprx-vision-udp443",
                "encryption": {
                    "enabled": true,
                    "encryption": "mlkem768x25519plus.native.0rtt.clientPub",
                    "decryption": "mlkem768x25519plus.native.600s.serverPriv"
                },
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "server_port": 443,
                    "private_key": "priv_v26",
                    "public_key": "pub_v26",
                    "short_id": "a1b2c3d4",
                    "spider_x": "/v26",
                    "mldsa65Seed": "seed_mldsa65_priv",
                    "mldsa65Verify": "verify_mldsa65_pub"
                },
                "finalmask": {
                    "tcp": [{
                        "type": "fragment",
                        "settings": { "packets": "tlshello", "length": "10-20", "interval": "10-20" }
                    }]
                }
            }),
        );
        node.custom_outbounds = Some(Json(json!([{ "tag": "direct", "protocol": "freedom" }])));
        node.custom_routes = Some(Json(
            json!([{ "type": "field", "domain": ["geosite:cn"], "outboundTag": "direct" }]),
        ));

        let cfg = build_node_config_json(&node, &[]);
        assert_eq!(cfg["protocol"], "vless");
        assert_eq!(cfg["network"], "xhttp");
        assert_eq!(cfg["networkSettings"]["mode"], "packet-up");
        assert_eq!(cfg["networkSettings"]["extra"]["noGRPCHeader"], true);
        // Xray-core v26.11.9 VLESS inbound rejects `-udp443`; server config MUST normalize to `xtls-rprx-vision`
        assert_eq!(cfg["flow"], "xtls-rprx-vision");
        assert_eq!(
            cfg["decryption"],
            "mlkem768x25519plus.native.600s.serverPriv"
        );
        // V2bX reads structured `encryption` + `encryption_settings` alongside `decryption`
        assert_eq!(cfg["encryption"], "mlkem768x25519plus");
        assert_eq!(cfg["encryption_settings"]["mode"], "native");
        assert_eq!(cfg["encryption_settings"]["ticket"], "600s");
        assert_eq!(cfg["encryption_settings"]["server_padding"], "");
        assert_eq!(cfg["encryption_settings"]["private_key"], "serverPriv");
        assert_eq!(cfg["tls"], 2);
        // Default (`CombinedHostPort`, used by Xboard-Node V2 & WS) preserves `host:port`
        assert_eq!(cfg["tls_settings"]["dest"], "www.microsoft.com:443");
        assert_eq!(cfg["tls_settings"]["server_name"], "www.microsoft.com");
        assert_eq!(cfg["tls_settings"]["server_port"], "443");
        // `SplitHostAndPort` (used by V2bX V1 HTTP) keeps `server_port` string and omits redundant `dest`
        let v2bx_cfg =
            build_node_config_json_with_format(&node, &[], RealityDestFormat::SplitHostAndPort);
        assert!(v2bx_cfg["tls_settings"].get("dest").is_none());
        assert_eq!(v2bx_cfg["tls_settings"]["server_port"], "443");
        assert_eq!(cfg["tls_settings"]["mldsa65Seed"], "seed_mldsa65_priv");
        assert_eq!(cfg["tls_settings"]["mldsa65Verify"], "verify_mldsa65_pub");
        assert_eq!(cfg["finalmask"]["tcp"][0]["type"], "fragment");
        assert_eq!(cfg["custom_outbounds"][0]["tag"], "direct");
        assert_eq!(cfg["custom_routes"][0]["outboundTag"], "direct");

        // Malformed array `finalmask` / `extra` are ignored and `tls: 0` does not leak preserved `tls_settings`
        let malformed_node = make_sample_node(
            "vless",
            json!({
                "network": "xhttp",
                "network_settings": {
                    "path": "/x",
                    "extra": ["invalid-array"]
                },
                "tls": 0,
                "tls_settings": { "server_name": "preserved-inactive.example.com" },
                "reality_settings": { "private_key": "preserved-priv" },
                "finalmask": ["invalid-array"]
            }),
        );
        let malformed_cfg = build_node_config_json(&malformed_node, &[]);
        assert!(malformed_cfg.get("finalmask").is_none());
        assert!(malformed_cfg["networkSettings"].get("extra").is_none());
        assert_eq!(malformed_cfg["tls_settings"], Value::Null);

        // Trojan Reality preserves custom target port `8443` in `CombinedHostPort` (Xboard-Node)
        // AND string `server_port: "8443"` in `SplitHostAndPort` (V2bX)
        let trojan_node = make_sample_node(
            "trojan",
            json!({
                "network": "xhttp",
                "tls": 2,
                "reality_settings": {
                    "server_name": "reality-trojan.example.com",
                    "server_port": 8443,
                    "private_key": "priv_tr",
                    "public_key": "pub_tr",
                    "short_id": "beef",
                    "mldsa65_seed": "tr_seed"
                },
                "finalmask": { "tcp": [{ "type": "fragment" }] }
            }),
        );
        let tr_cfg = build_node_config_json(&trojan_node, &[]);
        assert_eq!(tr_cfg["server_name"], "reality-trojan.example.com");
        assert_eq!(
            tr_cfg["tls_settings"]["dest"],
            "reality-trojan.example.com:8443"
        );
        assert_eq!(tr_cfg["tls_settings"]["server_port"], "8443");
        assert_eq!(tr_cfg["tls_settings"]["mldsa65Seed"], "tr_seed");
        assert_eq!(tr_cfg["finalmask"]["tcp"][0]["type"], "fragment");
        let tr_v2bx = build_node_config_json_with_format(
            &trojan_node,
            &[],
            RealityDestFormat::SplitHostAndPort,
        );
        assert!(tr_v2bx["tls_settings"].get("dest").is_none());
        assert_eq!(tr_v2bx["tls_settings"]["server_port"], "8443");
    }

    #[test]
    fn v2bx_wire_contract_normalizes_network_reality_dest_xver_and_vless_encryption_padding() {
        // 1. Default `network` -> "tcp" for vless/vmess/trojan when omitted or empty
        for proto in ["vless", "vmess", "trojan"] {
            let cfg = build_node_config_json(&make_sample_node(proto, json!({})), &[]);
            assert_eq!(cfg["network"], "tcp", "protocol={proto}");
        }

        // 2. Explicit `dest: "host:port"` with legacy UI-default `server_port: 443` MUST NOT overwrite port `8443`
        let legacy_node = make_sample_node(
            "vless",
            json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "sni.example.com",
                    "dest": "198.51.100.10:8443",
                    "server_port": 443,
                    "xver": 1,
                    "private_key": "priv",
                    "short_id": "abcd"
                },
                "encryption": {
                    "enabled": true,
                    "decryption": "mlkem768x25519plus.xorpub.600s.100-111-1111.75-0-111.serverPrivKey"
                }
            }),
        );
        let v2bx_cfg = build_node_config_json_with_format(
            &legacy_node,
            &[],
            RealityDestFormat::SplitHostAndPort,
        );
        assert_eq!(v2bx_cfg["network"], "tcp");
        assert_eq!(v2bx_cfg["tls_settings"]["dest"], "198.51.100.10");
        assert_eq!(v2bx_cfg["tls_settings"]["server_port"], "8443");
        assert_eq!(v2bx_cfg["tls_settings"]["xver"], "1");
        assert_eq!(v2bx_cfg["encryption"], "mlkem768x25519plus");
        assert_eq!(v2bx_cfg["encryption_settings"]["mode"], "xorpub");
        assert_eq!(v2bx_cfg["encryption_settings"]["ticket"], "600s");
        assert_eq!(
            v2bx_cfg["encryption_settings"]["server_padding"],
            "100-111-1111.75-0-111"
        );
        assert_eq!(
            v2bx_cfg["encryption_settings"]["private_key"],
            "serverPrivKey"
        );

        let xboard_cfg = build_node_config_json_with_format(
            &legacy_node,
            &[],
            RealityDestFormat::CombinedHostPort,
        );
        assert_eq!(xboard_cfg["tls_settings"]["dest"], "198.51.100.10:8443");
        assert_eq!(xboard_cfg["tls_settings"]["server_port"], "8443");

        // 3. IPv6 REALITY target preserves `[...]` brackets in BOTH `SplitHostAndPort` (V2bX) and `CombinedHostPort` (Xboard-Node)
        let ipv6_node = make_sample_node(
            "vless",
            json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "dest": "[2001:db8::1]:8443",
                    "server_port": 443,
                    "xver": ""
                }
            }),
        );
        let v2bx_ipv6 = build_node_config_json_with_format(
            &ipv6_node,
            &[],
            RealityDestFormat::SplitHostAndPort,
        );
        assert_eq!(v2bx_ipv6["tls_settings"]["dest"], "[2001:db8::1]");
        assert_eq!(v2bx_ipv6["tls_settings"]["server_port"], "8443");
        assert!(v2bx_ipv6["tls_settings"].get("xver").is_none());

        let xboard_ipv6 = build_node_config_json_with_format(
            &ipv6_node,
            &[],
            RealityDestFormat::CombinedHostPort,
        );
        assert_eq!(xboard_ipv6["tls_settings"]["dest"], "[2001:db8::1]:8443");
        assert_eq!(xboard_ipv6["tls_settings"]["server_port"], "8443");

        // Bare IPv6 literal without brackets also gets bracketed safely
        let bare_ipv6 = make_sample_node(
            "vless",
            json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "dest": "2001:db8::2",
                    "server_port": 9443
                }
            }),
        );
        assert_eq!(
            build_node_config_json_with_format(
                &bare_ipv6,
                &[],
                RealityDestFormat::SplitHostAndPort
            )["tls_settings"]["dest"],
            "[2001:db8::2]"
        );
        assert_eq!(
            build_node_config_json_with_format(
                &bare_ipv6,
                &[],
                RealityDestFormat::CombinedHostPort
            )["tls_settings"]["dest"],
            "[2001:db8::2]:9443"
        );

        // 4. Bare IPv6 `server_name` in `SplitHostAndPort` MUST NOT drop brackets via `dest` omission
        //    (both when `dest` matches `server_name` and when `dest` is absent).
        let bare_ipv6_sni_matching_dest = make_sample_node(
            "vless",
            json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "2001:db8::1",
                    "dest": "[2001:db8::1]:8443",
                    "server_port": 443
                }
            }),
        );
        let sni_match_v2bx = build_node_config_json_with_format(
            &bare_ipv6_sni_matching_dest,
            &[],
            RealityDestFormat::SplitHostAndPort,
        );
        assert_eq!(sni_match_v2bx["tls_settings"]["dest"], "[2001:db8::1]");
        assert_eq!(sni_match_v2bx["tls_settings"]["server_port"], "8443");

        let bare_ipv6_sni_no_dest = make_sample_node(
            "vless",
            json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "2001:db8::3",
                    "server_port": 8443
                }
            }),
        );
        let sni_only_v2bx = build_node_config_json_with_format(
            &bare_ipv6_sni_no_dest,
            &[],
            RealityDestFormat::SplitHostAndPort,
        );
        assert_eq!(sni_only_v2bx["tls_settings"]["dest"], "[2001:db8::3]");
        assert_eq!(sni_only_v2bx["tls_settings"]["server_port"], "8443");
    }

    #[test]
    fn handshake_ws_url_derives_only_from_configured_app_url() {
        // R-L2: the ws_url comes from the configured app_url (or the
        // loopback default) — never from a request Host / X-Forwarded-Proto.
        assert_eq!(
            handshake_ws_url_from_config(None).unwrap(),
            "ws://127.0.0.1:7001/ws"
        );
        assert_eq!(
            handshake_ws_url_from_config(Some("")).unwrap(),
            "ws://127.0.0.1:7001/ws"
        );
        assert_eq!(
            handshake_ws_url_from_config(Some("https://panel.example.com")).unwrap(),
            "wss://panel.example.com/ws"
        );
        assert_eq!(
            handshake_ws_url_from_config(Some("http://panel.example.com:8080")).unwrap(),
            "ws://panel.example.com:8080/ws"
        );
        // A path on app_url is dropped: only the origin is used.
        assert_eq!(
            handshake_ws_url_from_config(Some("https://panel.example.com/xboard/")).unwrap(),
            "wss://panel.example.com/ws"
        );
        // IPv6 keeps its brackets.
        assert_eq!(
            handshake_ws_url_from_config(Some("https://[2001:db8::1]:8443")).unwrap(),
            "wss://[2001:db8::1]:8443/ws"
        );
        // A forged-looking Host value is never an input: only app_url is
        // read, so an attacker Host cannot steer the URL.
        assert_eq!(
            handshake_ws_url_from_config(Some("https://panel.example.com")).unwrap(),
            "wss://panel.example.com/ws"
        );
        // Malformed / non-http(s) app_url fails closed, never falls back
        // to a request-derived value.
        assert!(handshake_ws_url_from_config(Some("not a url")).is_err());
        assert!(handshake_ws_url_from_config(Some("ftp://panel.example.com")).is_err());
        assert!(handshake_ws_url_from_config(Some("https://")).is_err());
    }

    #[test]
    fn traffic_bucket_day_start_uses_shanghai_midnight() {
        let utc = |y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32| {
            Utc.with_ymd_and_hms(y, mo, d, h, mi, s).single().unwrap()
        };
        // UTC 2026-12-09 18:00 = CST 2026-12-10 02:00: traffic at 02:00
        // Beijing belongs to the CST 12-10 bucket (UTC 12-09 16:00),
        // NOT the UTC 12-09 bucket (UTC 12-09 00:00).
        assert_eq!(
            traffic_day_start(utc(2026, 12, 9, 18, 0, 0)),
            utc(2026, 12, 9, 16, 0, 0)
        );
        // UTC 2026-12-09 15:00 = CST 2026-12-09 23:00: stays in the
        // CST 12-09 bucket (UTC 12-08 16:00).
        assert_eq!(
            traffic_day_start(utc(2026, 12, 9, 15, 0, 0)),
            utc(2026, 12, 8, 16, 0, 0)
        );
        // UTC 2026-12-09 00:00 = CST 2026-12-09 08:00: still CST 12-09.
        assert_eq!(
            traffic_day_start(utc(2026, 12, 9, 0, 0, 0)),
            utc(2026, 12, 8, 16, 0, 0)
        );
    }
    // =====================================================================
    // Fast traffic-exhaustion cutoff
    // =====================================================================

    #[test]
    fn near_quota_threshold_boundaries() {
        // 1000 total: remaining <= 50 (5%, inclusive) is near.
        assert!(!is_near_quota(0, 0, 1000));
        assert!(!is_near_quota(900, 49, 1000)); // remaining 51 > 5%
        assert!(is_near_quota(900, 50, 1000)); // remaining 50 = exactly 5%
        assert!(is_near_quota(900, 51, 1000)); // remaining 49 < 5%
        assert!(is_near_quota(999, 0, 1000)); // remaining 1
        // At/over quota is cutoff, not near.
        assert!(!is_near_quota(1000, 0, 1000));
        assert!(!is_near_quota(1500, 0, 1000));
        // No quota / negative quota never near.
        assert!(!is_near_quota(0, 0, 0));
        assert!(!is_near_quota(0, 0, -5));
        // i64 extremes must not overflow the percentage comparison.
        assert!(is_near_quota(i64::MAX - 1, 0, i64::MAX));
        assert!(!is_near_quota(0, 0, i64::MAX));
    }

    #[test]
    fn cutoff_predicate_mirrors_availability() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        let past = Some(now - chrono::Duration::seconds(1));
        let future = Some(now + chrono::Duration::seconds(1));
        assert!(!user_is_cutoff(false, 10, 10, 1000, None, now));
        assert!(!user_is_cutoff(false, 10, 10, 1000, future, now));
        assert!(user_is_cutoff(true, 0, 0, 1000, None, now)); // banned
        assert!(user_is_cutoff(false, 600, 400, 1000, None, now)); // exactly quota
        assert!(user_is_cutoff(false, 600, 401, 1000, None, now)); // over quota
        assert!(user_is_cutoff(false, 0, 0, 0, None, now)); // no quota
        assert!(user_is_cutoff(false, 0, 0, 1000, past, now)); // expired
        // Expiry exactly now is still available (fetch uses >= NOW()).
        assert!(!user_is_cutoff(false, 0, 0, 1000, Some(now), now));
    }

    #[test]
    fn near_quota_omitted_from_wire_when_false() {
        let base = NodeAvailableUser {
            id: 7,
            uuid: Uuid::nil(),
            speed_limit: None,
            device_limit: Some(3),
            near_quota: false,
        };
        let wire = serde_json::to_string(&base).unwrap();
        assert!(
            !wire.contains("near_quota"),
            "false hint must be omitted for legacy byte-identity: {wire}"
        );
        let near = NodeAvailableUser {
            near_quota: true,
            ..base
        };
        let wire = serde_json::to_string(&near).unwrap();
        assert!(wire.contains(r#""near_quota":true"#), "{wire}");
        // Old payloads without the field still deserialize.
        let old: NodeAvailableUser = serde_json::from_str(
            r#"{"id":7,"uuid":"00000000-0000-0000-0000-000000000000","speed_limit":null,"device_limit":3}"#,
        )
        .unwrap();
        assert!(!old.near_quota);
    }

    /// In-memory settings backing for fast-cutoff tests.
    struct FakeSettingStore {
        values: std::sync::Mutex<HashMap<String, Option<String>>>,
    }

    impl crate::settings::SettingStore for FakeSettingStore {
        fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
            Box::pin(async { Ok(None) })
        }
        fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
            let values = self.values.lock().unwrap().clone();
            Box::pin(async move { Ok(values) })
        }
        fn upsert_entries(
            &self,
            _entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn delete_entry(&self, _name: &str) -> BoxFuture<'_, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// Minimal node store: one node (id 1, group 1), user 42 whose
    /// usage crosses quota on commit, user 43 near quota, user 44
    /// at exactly 5% remaining. Does not override
    /// `find_near_quota_users`, so the trait default (filtering
    /// `fetch_available_users`) is exercised.
    struct FakeCutoffStore {
        usage: std::sync::Mutex<HashMap<i64, (i64, i64, i64)>>, // uid -> (u, d, quota)
        cutoff_queries: std::sync::atomic::AtomicUsize,
    }

    impl ServerNodeStore for FakeCutoffStore {
        fn find_server_by_id(&self, _node_id: i64) -> BoxFuture<'_, AppResult<Option<Server>>> {
            Box::pin(async { Ok(None) })
        }
        fn list_servers_by_group(&self, _group_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
            let node = make_sample_node("vless", json!({}));
            Box::pin(async move { Ok(vec![node]) })
        }
        fn list_machine_nodes(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn authenticate_machine<'a>(
            &'a self,
            _machine_id: i64,
            _token: &'a str,
        ) -> BoxFuture<'a, AppResult<Option<crate::models::ServerMachine>>> {
            Box::pin(async { Ok(None) })
        }
        fn fetch_routes(&self, _route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn fetch_available_users(
            &self,
            _group_ids: &[i64],
        ) -> BoxFuture<'_, AppResult<Vec<NodeAvailableUser>>> {
            let usage = self.usage.lock().unwrap().clone();
            Box::pin(async move {
                Ok(usage
                    .into_iter()
                    .filter(|(_, (u, d, quota))| u + d < *quota)
                    .map(|(id, (u, d, quota))| NodeAvailableUser {
                        id,
                        uuid: Uuid::nil(),
                        speed_limit: None,
                        device_limit: None,
                        near_quota: is_near_quota(u, d, quota),
                    })
                    .collect())
            })
        }
        fn find_cutoff_users(
            &self,
            user_ids: &[i64],
            group_ids: &[i64],
        ) -> BoxFuture<'_, AppResult<Vec<CutoffUser>>> {
            self.cutoff_queries
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let usage = self.usage.lock().unwrap().clone();
            let uids = user_ids.to_vec();
            let in_group = group_ids.contains(&1);
            Box::pin(async move {
                if !in_group {
                    return Ok(Vec::new());
                }
                Ok(uids
                    .into_iter()
                    .filter(|uid| usage.get(uid).is_some_and(|(u, d, quota)| u + d >= *quota))
                    .map(|id| CutoffUser {
                        id,
                        uuid: Uuid::nil(),
                        group_id: 1,
                    })
                    .collect())
            })
        }
        fn commit_traffic_batch<'a>(
            &'a self,
            _node: &'a Server,
            _rate_bps: i64,
            _raw_total_u: i64,
            _raw_total_d: i64,
            deltas: &'a [UserTrafficDelta],
            _day_start_utc: DateTime<Utc>,
            _batch_id: Option<&'a str>,
        ) -> BoxFuture<'a, AppResult<bool>> {
            let deltas: Vec<(i64, i64, i64)> = deltas
                .iter()
                .map(|d| (d.user_id, d.charged_u, d.charged_d))
                .collect();
            Box::pin(async move {
                let mut usage = self.usage.lock().unwrap();
                for (uid, du, dd) in deltas {
                    if let Some(entry) = usage.get_mut(&uid) {
                        entry.0 += du;
                        entry.1 += dd;
                    }
                }
                Ok(true)
            })
        }
        fn set_cache_json<'a>(
            &'a self,
            _key: &'a str,
            _val: &'a Value,
            _ttl_secs: u64,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
        fn save_machine_status<'a>(
            &'a self,
            _machine_id: i64,
            _load_status: &'a Value,
            _cpu_bps: i32,
            _report: &'a MachineStatusReport,
        ) -> BoxFuture<'a, AppResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn make_cutoff_service(
        fast_cutoff: Option<&str>,
    ) -> (
        ServerNodeService,
        NodeRegistry,
        Arc<FakeCutoffStore>,
        tokio::sync::mpsc::Receiver<String>,
    ) {
        let mut settings_values = HashMap::new();
        if let Some(v) = fast_cutoff {
            settings_values.insert(FAST_CUTOFF_ENABLE_KEY.to_string(), Some(v.to_string()));
        }
        let settings = SettingService::with_store(
            Arc::new(FakeSettingStore {
                values: std::sync::Mutex::new(settings_values),
            }),
            Duration::from_secs(60),
        );
        let store = Arc::new(FakeCutoffStore {
            usage: std::sync::Mutex::new(HashMap::from([
                (42, (900, 0, 1000)),
                (43, (960, 0, 1000)), // near quota (4% left)
                (44, (950, 0, 1000)), // exactly 5% left (near, inclusive)
            ])),
            cutoff_queries: std::sync::atomic::AtomicUsize::new(0),
        });
        let registry = NodeRegistry::new();
        let (tx, rx) = tokio::sync::mpsc::channel::<String>(64);
        registry.register_node(1, 1, tx);
        let svc = ServerNodeService::new(
            settings,
            DeviceStateService::new(Arc::new(
                crate::services::device::InMemoryDeviceStore::default(),
            )),
            registry.clone(),
            store.clone(),
        );
        (svc, registry, store, rx)
    }

    #[tokio::test]
    async fn traffic_report_crossing_quota_pushes_immediate_removal() {
        let (svc, _registry, _store, mut rx) = make_cutoff_service(None);
        let node = make_sample_node("vless", json!({}));
        // rate 1.5x: raw 100 -> charged 150; 900 + 150 >= 1000.
        let applied = svc
            .process_traffic_typed(&node, [(42, 100, 0)], 1, Some("batch-1"))
            .await
            .unwrap();
        assert!(applied);
        let frame = rx.try_recv().expect("removal frame must be pushed");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["event"], "sync.user.delta");
        assert_eq!(frame["data"]["action"], "remove");
        assert_eq!(frame["data"]["users"][0]["id"], 42);

        // A second report for the same cutoff user is deduped: no
        // duplicate removal frame within the dedupe window.
        svc.process_traffic_typed(&node, [(42, 100, 0)], 1, Some("batch-2"))
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "duplicate cutoff push must be deduped"
        );
    }

    #[tokio::test]
    async fn toggle_off_disables_push_and_hint() {
        let (svc, _registry, store, mut rx) = make_cutoff_service(Some("0"));
        let node = make_sample_node("vless", json!({}));
        let applied = svc
            .process_traffic_typed(&node, [(42, 100, 0)], 1, Some("batch-1"))
            .await
            .unwrap();
        assert!(applied, "billing still applies with toggle off");
        assert!(rx.try_recv().is_err(), "no removal push with toggle off");
        assert_eq!(
            store
                .cutoff_queries
                .load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no cutoff query with toggle off (legacy behavior)"
        );
        // Near-quota user reporting with toggle off: no refresh push.
        svc.process_traffic_typed(&node, [(43, 10, 0)], 1, Some("batch-2"))
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "no near-quota refresh push with toggle off"
        );
        // Near-quota hint stripped from user sync with toggle off.
        let users = svc.get_available_users(&node).await.unwrap();
        assert!(users.iter().all(|u| !u.near_quota));
    }

    #[tokio::test]
    async fn toggle_on_exposes_near_quota_hint() {
        let (svc, _registry, _store, _rx) = make_cutoff_service(None);
        let node = make_sample_node("vless", json!({}));
        let users = svc.get_available_users(&node).await.unwrap();
        let mut near: Vec<i64> = users
            .iter()
            .filter(|u| u.near_quota)
            .map(|u| u.id)
            .collect();
        near.sort_unstable();
        // 43 (4% left) and 44 (exactly 5% left, inclusive).
        assert_eq!(near, vec![43, 44]);
    }

    #[tokio::test]
    async fn traffic_report_crossing_near_quota_pushes_refresh_and_dedupes() {
        let (svc, _registry, _store, mut rx) = make_cutoff_service(None);
        let node = make_sample_node("vless", json!({}));
        // rate 1.5x: raw 40 -> charged 60; 900 + 60 = 960, 4% left.
        // The crossing report itself must push a refresh so the
        // node re-pulls and shortens its interval immediately,
        // instead of waiting for its next periodic pull.
        let applied = svc
            .process_traffic_typed(&node, [(42, 40, 0)], 1, Some("batch-1"))
            .await
            .unwrap();
        assert!(applied);
        let frame = rx.try_recv().expect("refresh frame must be pushed");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["event"], "sync.user.delta");
        assert_eq!(frame["data"]["action"], "refresh");
        assert_eq!(frame["data"]["node_id"], 1);
        assert_eq!(frame["data"]["users"][0]["id"], 42);

        // Still near quota on the next report, but deduped within
        // the window: no repeat refresh (the node is already on
        // the shortened interval).
        svc.process_traffic_typed(&node, [(42, 10, 0)], 1, Some("batch-2"))
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "duplicate near-quota refresh must be deduped"
        );

        // Exactly 5% remaining also triggers a refresh, even on a
        // zero-traffic report.
        svc.process_traffic_typed(&node, [(44, 0, 0)], 1, Some("batch-3"))
            .await
            .unwrap();
        let frame = rx
            .try_recv()
            .expect("refresh frame for exactly-5% user must be pushed");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["data"]["action"], "refresh");
        assert_eq!(frame["data"]["users"][0]["id"], 44);
    }
}
