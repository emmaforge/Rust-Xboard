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
use crate::services::device::{ClearOutcomeRound21, DeviceStateService, SnapshotOutcomeRound29};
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
/// R6 E-M19: clamp a reported `used` into `[0, total]` (when total
/// is known) so admin displays never show >100% from a buggy node.
fn clamp_used_to_total(used: i64, total: i64) -> i64 {
    let total = total.max(0);
    if total > 0 {
        used.clamp(0, total)
    } else {
        used.max(0)
    }
}

/// R6 E-M19: bound a node-supplied metrics sub-value before it is
/// stored/served: depth, array/object sizes and string lengths are
/// capped; scalars pass through. Prevents a compromised node from
/// parking an arbitrarily nested blob in runtime state.
fn sanitize_metrics_value(val: Option<&Value>, depth: usize) -> Value {
    match val {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Bool(b)) => json!(b),
        Some(Value::Number(n)) => Value::Number(n.clone()),
        Some(Value::String(text)) => json!(text.chars().take(256).collect::<String>()),
        Some(Value::Array(items)) => {
            if depth >= 3 {
                return Value::Null;
            }
            Value::Array(
                items
                    .iter()
                    .take(256)
                    .map(|item| sanitize_metrics_value(Some(item), depth + 1))
                    .collect(),
            )
        }
        Some(Value::Object(map)) => {
            if depth >= 3 {
                return Value::Null;
            }
            Value::Object(
                map.iter()
                    .take(64)
                    .map(|(k, v)| {
                        (
                            k.chars().take(64).collect::<String>(),
                            sanitize_metrics_value(Some(v), depth + 1),
                        )
                    })
                    .collect(),
            )
        }
    }
}

/// Safe per-direction ceiling (`4.5e18` bytes ≈ 4,500 PB) so `u + d <= 9e18 < i64::MAX`
/// and accumulated traffic columns never overflow PostgreSQL `BIGINT` arithmetic.
pub const MAX_ACCUMULATED_TRAFFIC_BYTES: i64 = 4_500_000_000_000_000_000;
/// R6 B-L6/E-M17/E-M18: hard entry caps for node reports. The 16MiB
/// body limit alone still allowed hundreds of thousands of entries
/// driving aggregation + DB load in one request.
pub const MAX_TRAFFIC_REPORT_ENTRIES: usize = 100_000;
pub const MAX_ALIVE_REPORT_USERS: usize = 100_000;

/// Normalizes an optional traffic report idempotency/batch key (trimmed, <= 128 chars).
/// M30: over-long keys return None here and are REJECTED by
/// `validate_traffic_batch_id` at ingestion — truncating would let
/// two distinct batches collide into one dedup row and silently
/// swallow the second batch's traffic.
pub fn normalize_traffic_batch_id(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 128 {
        return None;
    }
    Some(trimmed.to_string())
}

/// M30: validates a client-supplied batch_id; over-long is an error,
/// never a truncation.
pub fn validate_traffic_batch_id(raw: Option<&str>) -> AppResult<Option<String>> {
    match raw {
        None => Ok(None),
        Some(v) if v.trim().is_empty() => Ok(None),
        Some(v) if v.trim().chars().count() > 128 => {
            Err(AppError::validation("batch_id exceeds 128 characters"))
        }
        Some(v) => Ok(Some(v.trim().to_string())),
    }
}

/// M31: rate multiplication with remainder carry. `remainder` is the
/// leftover numerator (`(raw * rate_bps) mod 10000`, always < 10000)
/// from previous reports, so small high-frequency reports at a low
/// rate accumulate instead of rounding to zero forever.
pub fn apply_rate_bps_with_remainder(raw_bytes: i64, rate_bps: i64, remainder: i64) -> (i64, i64) {
    if rate_bps <= 0 {
        return (0, 0);
    }
    let total = i128::from(remainder.max(0)) + i128::from(raw_bytes.max(0)) * i128::from(rate_bps);
    let charged = i64::try_from(total / 10_000).unwrap_or(i64::MAX);
    let new_remainder = i64::try_from(total % 10_000).unwrap_or(0);
    (charged, new_remainder)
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
/// R6 E-M20: ranges are parsed as times, not compared as strings —
/// `8:00`, `08:00:00` and cross-midnight ranges (`22:00`–`02:00`,
/// which string comparison could never match) all work. Invalid
/// entries are skipped; the end minute is inclusive; first match
/// wins. (Deliberate deviation from the PHP string-compare quirk:
/// an admin who configured a night range meant it to apply.)
pub fn resolve_effective_rate_bps(node: &Server, now: DateTime<Utc>) -> i64 {
    if !node.rate_time_enable {
        return node.rate_bps.max(0);
    }

    fn parse_hhmm(raw: &str) -> Option<u32> {
        let mut parts = raw.trim().split(':');
        let hour: u32 = parts.next()?.parse().ok()?;
        let minute: u32 = parts.next()?.parse().ok()?;
        // Optional seconds are accepted and truncated to the minute.
        if let Some(sec) = parts.next() {
            let _: u32 = sec.parse().ok()?;
        }
        if parts.next().is_some() || hour > 23 || minute > 59 {
            return None;
        }
        Some(hour * 60 + minute)
    }

    let now_cst = now.with_timezone(&CST);
    let now_min = now_cst.hour() * 60 + now_cst.minute();
    if let Some(ref ranges_json) = node.rate_time_ranges
        && let Some(arr) = ranges_json.0.as_array()
    {
        for item in arr {
            let start = item
                .get("start")
                .and_then(Value::as_str)
                .and_then(parse_hhmm);
            let end = item.get("end").and_then(Value::as_str).and_then(parse_hhmm);
            let (Some(start), Some(end)) = (start, end) else {
                continue;
            };
            let in_range = if start <= end {
                now_min >= start && now_min <= end
            } else {
                now_min >= start || now_min <= end
            };
            if in_range && let Some(rate_val) = item.get("rate") {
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
    // Round-14 D14-P2-2: alias rows build the canonical config
    // (was exact match -> empty Map for hysteria2/v2ray).
    let canonical_type =
        crate::models::ServerType::canonical_storage_type_round14(&node.server_type);
    let node_type = canonical_type.as_str();

    let mut cfg = Map::new();
    cfg.insert("protocol".to_string(), json!(node_type));
    // R6 E-M19: honour an explicit protocol_settings.listen_ip
    // (validated as an IP literal) instead of always binding
    // 0.0.0.0 — IPv6-only / specific-interface nodes need it.
    let listen_ip = ps
        .get("listen_ip")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| v.parse::<std::net::IpAddr>().is_ok())
        .unwrap_or("0.0.0.0");
    cfg.insert("listen_ip".to_string(), json!(listen_ip));
    cfg.insert("server_port".to_string(), json!(node.server_port));
    let network = match ps
        .get("network")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(net) => Value::String(net.to_ascii_lowercase()),
        None if matches!(node_type, "vmess" | "vless" | "trojan") => {
            Value::String("tcp".to_string())
        }
        None => ps.get("network").cloned().unwrap_or(Value::Null),
    };
    cfg.insert("network".to_string(), network.clone());
    let mut network_settings = non_empty_value(ps.get("network_settings"));
    if let Value::Object(ref mut ns_map) = network_settings
        && let Some(extra_val) = ns_map.get("extra")
        && !matches!(extra_val, Value::Object(m) if !m.is_empty())
    {
        ns_map.remove("extra");
    }
    // D15-P2-2 consumption defense (`round15_xhttp_trim_gate`):
    // stock rows that slipped the shape gate (whitespace
    // network, pre-fix) must not ship extra.headers.Host to
    // the node alongside the top-level host. Re-saving the
    // node cleans the stored row (save gate rejects).
    if network.as_str() == Some("xhttp")
        && let Value::Object(ref mut ns_map) = network_settings
        && let Some(Value::Object(extra_map)) = ns_map.get_mut("extra")
        && let Some(Value::Object(headers)) = extra_map.get_mut("headers")
    {
        headers.retain(|k, _| !k.trim().eq_ignore_ascii_case("host"));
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
            // R6 E-M19: tls=2 (REALITY) must carry its settings —
            // the old code emitted tls:2 with tls_settings:null and
            // the node silently downgraded or rejected the inbound.
            let tls_settings = match tls {
                2 => {
                    build_uniproxy_reality_settings(ps.get("reality_settings"), reality_dest_format)
                }
                1 => ps.get("tls_settings").cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            cfg.insert("tls".to_string(), json!(tls));
            cfg.insert("tls_settings".to_string(), tls_settings);
            cfg.insert(
                "multiplex".to_string(),
                crate::ops_cli::clean_multiplex_for_delivery("vmess", ps),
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
                crate::ops_cli::clean_multiplex_for_delivery("trojan", ps),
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
                crate::ops_cli::clean_multiplex_for_delivery("vless", ps),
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
            // Round-5 U7: honour TUIC settings like the sing-box
            // subscription does (type-checked, safe defaults).
            cfg.insert(
                "zero_rtt_handshake".to_string(),
                json!(
                    ps.get("zero_rtt_handshake")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                ),
            );
            cfg.insert(
                "heartbeat".to_string(),
                json!(
                    ps.get("heartbeat")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("3s")
                ),
            );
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
            // RsNode parse_anytls_multiplex reads the same panel
            // `multiplex` object (enabled + max_streams honoured
            // server-side only; protocol/padding/min_streams/
            // max_connections have no AnyTLS counterpart anywhere --
            // subscriptions must not emit smux/multiplex for AnyTLS,
            // round-4 T2 -- and brutal is rejected at save time).
            // Absent forwards null = disabled, matching
            // vmess/vless/trojan.
            cfg.insert(
                "multiplex".to_string(),
                crate::ops_cli::clean_multiplex_for_delivery("anytls", ps),
            );
        }
        "socks" | "naive" | "http" => {
            let tls = json_int(ps.get("tls"), 0);
            cfg.insert("tls".to_string(), json!(tls));
            let tls_settings = match tls {
                2 => {
                    build_uniproxy_reality_settings(ps.get("reality_settings"), reality_dest_format)
                }
                1 => ps.get("tls_settings").cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            cfg.insert("tls_settings".to_string(), tls_settings);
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
        && custom_out.0.as_array().is_some_and(|a| !a.is_empty())
    {
        cfg.insert("custom_outbounds".to_string(), custom_out.0.clone());
    }

    if let Some(ref custom_rt) = node.custom_routes
        && custom_rt.0.as_array().is_some_and(|a| !a.is_empty())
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
        // R6 E-M19: forward ONLY the fields the active mode needs.
        // A node key leak must not also hand over DNS provider
        // credentials / private keys left over from a previous mode,
        // and an unknown mode forwards nothing (fail closed).
        let allowed: &[&str] = match cert_mode {
            "self" => &["cert_mode", "domain"],
            "http" => &["cert_mode", "domain", "email", "http_port"],
            "dns" => &["cert_mode", "domain", "email", "dns_provider", "dns_env"],
            "file" => &["cert_mode", "domain", "cert_file", "key_file"],
            "content" => &["cert_mode", "domain", "cert_content", "key_content"],
            _ => &[],
        };
        if !allowed.is_empty() {
            cert_map.retain(|k, _| allowed.contains(&k.as_str()));
            cfg.insert("cert_config".to_string(), Value::Object(cert_map));
        }
    }

    cfg
}

/// Extracts integer group IDs from `v2_server.group_ids` (supporting both `[1, 2]` and `["1", "2"]`).
pub fn extract_server_group_ids(node: &Server) -> Vec<i64> {
    parse_server_group_ids(&node.group_ids.0)
}

pub(crate) fn parse_server_group_ids(groups: &[Value]) -> Vec<i64> {
    groups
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

    /// Round-9 B9-P2-3: true only when the token is correct AND the
    /// machine is disabled (not wrong-key guessing).
    fn machine_disabled_with_valid_token<'a>(
        &'a self,
        _machine_id: i64,
        _token: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async { Ok(false) })
    }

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
            // Round-7 B7-P2-5: explicit false expires NOW (ttl 0 ->
            // ws_alive_until = NOW()), never extends by max(1).
            p.ws_alive_ttl_secs = if val.as_bool() == Some(false) {
                Some(0)
            } else {
                Some(i64::try_from(ttl_secs.max(1)).unwrap_or(86_400))
            };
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

    fn machine_disabled_with_valid_token<'a>(
        &'a self,
        machine_id: i64,
        token: &'a str,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async move {
            let machine: Option<ServerMachine> =
                sqlx::query_as("SELECT * FROM v2_server_machine WHERE id = $1")
                    .bind(machine_id)
                    .fetch_optional(&self.db)
                    .await?;
            Ok(machine.is_some_and(|m| {
                !m.is_active && crate::crypto::constant_time_eq_str(token, &m.token)
            }))
        })
    }

    fn fetch_routes(&self, route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>> {
        let ids = route_ids.to_vec();
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let rows: Vec<ServerRoute> =
                sqlx::query_as("SELECT * FROM v2_server_route WHERE id = ANY($1)")
                    .bind(&ids)
                    .fetch_all(&self.db)
                    .await?;
            // M33: preserve the node's configured route order (first
            // match wins in node kernels), dedup repeated ids.
            let by_id: std::collections::HashMap<i64, ServerRoute> =
                rows.into_iter().map(|r| (r.id, r)).collect();
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::with_capacity(ids.len());
            for id in &ids {
                if seen.insert(*id)
                    && let Some(r) = by_id.get(id)
                {
                    out.push(NodeRouteItem {
                        id: r.id,
                        matches: r.matches.0.clone(),
                        action: r.action.clone(),
                        action_value: r.action_value.clone(),
                    });
                }
            }
            Ok(out)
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
            // R6 E-M14: group membership AND subscription
            // availability — banned/expired/quota-exhausted users
            // must not count as online or keep device presence.
            let allowed: Vec<i64> = sqlx::query_scalar(
                r#"
                SELECT id FROM v2_user
                WHERE id = ANY($1) AND group_id = ANY($2)
                  AND banned = FALSE
                  AND transfer_enable > 0
                  AND (u::numeric + d::numeric) < transfer_enable::numeric
                  AND (expired_at IS NULL OR expired_at >= NOW())
                "#,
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

            // M30: over-long batch_id is rejected, never truncated.
            let norm_batch_id = validate_traffic_batch_id(batch_id)?;
            let mut tx = self.db.begin().await?;

            // R6 E-M17: lock the authorized user rows FIRST (also
            // captures pre-update u/d for exact applied-delta stat
            // accounting below). A batch whose users are ALL outside
            // the node's groups must not consume its batch_id — the
            // old order committed the dedup row, so fixing the group
            // and re-reporting the same batch was silently swallowed.
            let locked_rows: Vec<(i64, i64, i64, i64, i64)> = sqlx::query_as(
                "SELECT id, u, d, traffic_remainder_u, traffic_remainder_d FROM v2_user \
                 WHERE id = ANY($1) AND group_id = ANY($2) ORDER BY id FOR UPDATE",
            )
            .bind(&uids)
            .bind(&node_group_ids)
            .fetch_all(&mut *tx)
            .await?;
            if locked_rows.is_empty() {
                tx.rollback().await?;
                return Ok(false);
            }
            let prev_by_uid: std::collections::HashMap<i64, (i64, i64)> = locked_rows
                .iter()
                .map(|(id, u, d, _, _)| (*id, (*u, *d)))
                .collect();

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
                    // R6 E-M17 residual: the dedup table has no
                    // payload-hash column (schema change is outside
                    // this batch), so a same-batch_id/different-
                    // payload report cannot be distinguished from a
                    // retry. Log it loudly with the payload totals
                    // so the swallow is at least observable.
                    let (mut tot_u, mut tot_d) = (0i64, 0i64);
                    for (raw_u, raw_d, _, _) in merged_by_uid.values() {
                        tot_u = tot_u.saturating_add(*raw_u);
                        tot_d = tot_d.saturating_add(*raw_d);
                    }
                    tracing::warn!(
                        node_id = node.id,
                        batch_id = %bid,
                        users = merged_by_uid.len(),
                        raw_u = tot_u,
                        raw_d = tot_d,
                        "duplicate traffic batch_id ignored (retry or payload reuse)"
                    );
                    tx.rollback().await?;
                    return Ok(false);
                }
            }

            // M31: remainder carry. Fold each locked user's stored
            // rate remainder into this batch's charged amounts and
            // persist the new remainder in the same transaction
            // (step 1 UPDATE below). Raw bytes are the source of
            // truth; charged_* from the caller is only a fallback
            // when rate_bps is non-positive.
            let mut rem_u_list = vec![0i64; uids.len()];
            let mut rem_d_list = vec![0i64; uids.len()];
            if rate_bps > 0 {
                let remainders: std::collections::HashMap<i64, (i64, i64)> = locked_rows
                    .iter()
                    .map(|(id, _, _, ru, rd)| (*id, (*ru, *rd)))
                    .collect();
                for (idx, &uid) in uids.iter().enumerate() {
                    if let Some(&(prev_ru, prev_rd)) = remainders.get(&uid)
                        && let Some(&(raw_u, raw_d, _, _)) = merged_by_uid.get(&uid)
                    {
                        let (charged_u, new_ru) =
                            apply_rate_bps_with_remainder(raw_u, rate_bps, prev_ru);
                        let (charged_d, new_rd) =
                            apply_rate_bps_with_remainder(raw_d, rate_bps, prev_rd);
                        u_list[idx] = charged_u.min(MAX_ACCUMULATED_TRAFFIC_BYTES);
                        d_list[idx] = charged_d.min(MAX_ACCUMULATED_TRAFFIC_BYTES);
                        rem_u_list[idx] = new_ru;
                        rem_d_list[idx] = new_rd;
                    }
                }
            }

            // 1. Atomic bulk increment on `v2_user` via PostgreSQL UNNEST, clamped against i64 overflow
            //    and strictly scoped to users belonging to this node's permission groups (`M5`).
            let updated_rows: Vec<(i64, i64, i64)> = sqlx::query_as(
                r#"
                UPDATE v2_user AS u
                SET u = LEAST(u.u::numeric + batch.du::numeric, $5::numeric)::bigint,
                    d = LEAST(u.d::numeric + batch.dd::numeric, $5::numeric)::bigint,
                    traffic_remainder_u = batch.ru,
                    traffic_remainder_d = batch.rd,
                    t = NOW(),
                    updated_at = NOW()
                FROM UNNEST($1::bigint[], $2::bigint[], $3::bigint[], $6::bigint[], $7::bigint[]) AS batch(uid, du, dd, ru, rd)
                WHERE u.id = batch.uid
                  AND u.group_id = ANY($4)
                RETURNING u.id, u.u, u.d
                "#,
            )
            .bind(&uids)
            .bind(&u_list)
            .bind(&d_list)
            .bind(&node_group_ids)
            .bind(MAX_ACCUMULATED_TRAFFIC_BYTES)
            .bind(&rem_u_list)
            .bind(&rem_d_list)
            .fetch_all(&mut *tx)
            .await?;
            let updated_uids: Vec<i64> = updated_rows.iter().map(|(id, _, _)| *id).collect();

            if updated_uids.is_empty() {
                // R6 E-M17: roll back (releasing any dedup row)
                // instead of committing a no-op as success.
                tx.rollback().await?;
                return Ok(false);
            }
            // R6 E-M17: stat rows record the ACTUALLY applied delta
            // (post cumulative clamp), not the requested charged
            // amount — the two diverged for users near the cap.
            let mut stat_uids = Vec::with_capacity(updated_rows.len());
            let mut stat_u = Vec::with_capacity(updated_rows.len());
            let mut stat_d = Vec::with_capacity(updated_rows.len());
            for (uid, new_u, new_d) in &updated_rows {
                let (prev_u, prev_d) = prev_by_uid.get(uid).copied().unwrap_or((0, 0));
                stat_uids.push(*uid);
                stat_u.push(new_u.saturating_sub(prev_u).max(0));
                stat_d.push(new_d.saturating_sub(prev_d).max(0));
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
            .bind(&stat_uids)
            .bind(&stat_u)
            .bind(&stat_d)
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
            // R6 E-M19: both writes in one transaction; net speeds
            // must be finite (NaN/Infinity previously cast to
            // arbitrary i64) and used is clamped to total.
            let clamp_used = |used: i64, total: i64| {
                let total = total.max(0);
                if total > 0 {
                    used.clamp(0, total)
                } else {
                    used.max(0)
                }
            };
            let net_in = report
                .net
                .as_ref()
                .and_then(|n| n.in_speed)
                .filter(|v| v.is_finite())
                .map(|v| v.max(0.0) as i64);
            let net_out = report
                .net
                .as_ref()
                .and_then(|n| n.out_speed)
                .filter(|v| v.is_finite())
                .map(|v| v.max(0.0) as i64);

            let mut tx = self.db.begin().await?;
            sqlx::query(
                r#"
                UPDATE v2_server_machine
                SET load_status = $1, last_seen_at = NOW(), updated_at = NOW()
                WHERE id = $2
                "#,
            )
            .bind(sqlx::types::Json(load_status.clone()))
            .bind(machine_id)
            .execute(&mut *tx)
            .await?;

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
            .bind(clamp_used(report.mem.used, report.mem.total))
            .bind(report.disk.total.max(0))
            .bind(clamp_used(report.disk.used, report.disk.total))
            .bind(net_in)
            .bind(net_out)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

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

/// (epoch, node_id, config_version, updated_at, push, pull, format, route_ids_hash)
type NodeConfigCacheKey = (u64, i64, i64, i64, i64, i64, u8, u64);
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
/// job, so existing nodes handle it unchanged. Returns whether
/// EVERY target node accepted every frame (R6 P1-28).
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
/// nodes. Returns whether every node accepted every frame.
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
    // Clone only as the bounded stream polls a target. Materializing
    // frames × nodes up front would duplicate every user for every node.
    let targets = server_ids.to_vec();
    let sends = frames.into_iter().flat_map(move |delta| {
        targets.clone().into_iter().map(move |sid| {
            let mut payload = delta.clone();
            payload["node_id"] = json!(sid);
            (sid, payload)
        })
    });
    // R6 P1-28 (B-L5): success means EVERY target accepted (local
    // or outbox). The old any-node fold let callers dedupe/ack
    // while some nodes never got the removal and were never
    // retried. Duplicate deltas to already-delivered nodes on
    // retry are idempotent.
    stream::iter(sends)
        .map(|(server_id, delta)| async move {
            registry
                .send_or_enqueue_node_event(server_id, "sync.user.delta", delta)
                .await
        })
        .buffer_unordered(16)
        .fold(true, |acc, delivered| async move { acc && delivered })
        .await
}

// =============================================================================
// ServerNodeService (UniProxy + ServerV2 + Machine + Real-time WS Sync)
// =============================================================================

#[derive(Clone)]
pub struct ServerNodeService {
    // Only callers hold senders. The periodic worker must not keep itself alive.
    cleanup_owner: Option<tokio::sync::watch::Sender<()>>,
    settings: SettingService,
    devices: DeviceStateService,
    registry: NodeRegistry,
    store: Arc<dyn ServerNodeStore>,
    config_payload_cache: Cache<NodeConfigCacheKey, Arc<CachedJsonPayload>>,
    group_users_payload_cache: Cache<GroupUsersCacheKey, Arc<CachedJsonPayload>>,
    touch_debounce_cache: Cache<i64, ()>,
    device_sync_coalescer: Arc<DeviceSyncCoalescer>,
    /// Round-14 B14-P2-2 (`device_broadcast_lock_round14`):
    /// serializes sync.devices read+send across every producer
    /// (HTTP alive, coalescer, disconnect cleanup,
    /// request.devices) so an older read can never land after
    /// a newer frame. Counting semantics unchanged.
    device_broadcast_lock_round14: Arc<tokio::sync::Mutex<()>>,
    /// Round-14 B14-P2-2: monotonic sync.devices sequence so a
    /// node can drop a stale frame.
    device_sync_seq_round14: Arc<std::sync::atomic::AtomicU64>,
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

struct CleanupRetry {
    svc: ServerNodeService,
    node_id: i64,
    clear: bool,
}

impl Drop for CleanupRetry {
    fn drop(&mut self) {
        self.svc
            .registry
            .release_retry_round24(self.node_id, self.clear);
    }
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
            cleanup_owner: None,
            settings,
            devices,
            registry,
            store,
            config_payload_cache,
            group_users_payload_cache,
            touch_debounce_cache,
            device_sync_coalescer: Arc::new(DeviceSyncCoalescer::default()),
            device_broadcast_lock_round14: Arc::new(tokio::sync::Mutex::new(())),
            device_sync_seq_round14: Arc::new(std::sync::atomic::AtomicU64::new(0)),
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
        let mut svc = Self::new(
            settings,
            devices,
            registry,
            Arc::new(PgRedisServerNodeStore::new(db.clone(), redis)),
        );
        // Round-23: periodic obligation drain (5s) so
        // unbind/HTTP obligations consume even with no WS
        // session ticking. Empty take is a cheap lock+drain.
        let drain_svc = svc.clone();
        let (owner, mut stopped) = tokio::sync::watch::channel(());
        svc.cleanup_owner = Some(owner);
        tokio::spawn(async move {
            loop {
                // Finish any batch already taken before checking for shutdown.
                tokio::select! {
                    biased;
                    _ = db.close_event() => break,
                    _ = stopped.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                }
                let pending = drain_svc.registry.take_pending_cleanup_round20();
                if !pending.is_empty() {
                    drain_svc.drain_cleanup_obligations_round23(&pending).await;
                }
            }
        });
        svc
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
        // M33: route_ids content hash in the key — editing routes
        // within the same second (same updated_at/config_version)
        // must not serve the stale cached config.
        let route_ids_hash = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            node.route_ids.0.hash(&mut hasher);
            hasher.finish()
        };
        let cache_key: NodeConfigCacheKey = (
            self.registry.config_cache_epoch(),
            node.id,
            node.config_version.max(1),
            node.updated_at.timestamp(),
            push_interval,
            pull_interval,
            reality_dest_format.cache_discriminant(),
            route_ids_hash,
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
    /// IDs). Both report formats use this single membership check.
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
        // M30: reject over-long batch_id before any mutation.
        let batch_id_owned = validate_traffic_batch_id(batch_id)?;
        let batch_id = batch_id_owned.as_deref();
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
        // M31: malformed/clamped entries are counted and logged as a
        // reconciliation signal instead of vanishing silently; valid
        // entries in the same report still apply (rejecting the whole
        // report would make the node retry-loop and lose good data).
        let mut malformed_entries: u64 = 0;
        let mut clamped_entries: u64 = 0;
        let mut entry_count: usize = 0;
        for (uid, u_raw, d_raw) in entries {
            entry_count += 1;
            if entry_count > MAX_TRAFFIC_REPORT_ENTRIES {
                return Err(AppError::validation("traffic report exceeds entry limit"));
            }
            if uid <= 0 || u_raw < 0 || d_raw < 0 {
                malformed_entries += 1;
                continue;
            }
            if u_raw > MAX_REPORT_BYTES_PER_INTERVAL || d_raw > MAX_REPORT_BYTES_PER_INTERVAL {
                clamped_entries += 1;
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
        if malformed_entries > 0 || clamped_entries > 0 {
            tracing::error!(
                node_id = node.id,
                malformed_entries,
                clamped_entries,
                "traffic report contained malformed or over-ceiling entries (dropped/clamped)"
            );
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

        // M32: runtime state (online count / last_push_at) is written
        // only AFTER the traffic commit succeeds, so a failed commit
        // never shows a fresh push. Best-effort: a runtime write
        // failure must not fail the report (the node would retry and
        // double-count a batch without batch_id). Readers already
        // expire by last_push_at age; Redis mirror TTL is 600s.
        let runtime_entries = [
            (
                format!("SERVER_{upper}_ONLINE_USER_{}", node.id),
                json!(online_count),
                600u64,
            ),
            (
                format!("SERVER_{upper}_LAST_PUSH_AT_{}", node.id),
                json!(now.timestamp()),
                600u64,
            ),
        ];
        if let Err(err) = self.store.set_cache_json_batch(&runtime_entries).await {
            tracing::warn!(node_id = node.id, error = %err, "runtime state write after traffic commit failed");
        }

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
        if raw_traffic.len() > MAX_TRAFFIC_REPORT_ENTRIES {
            return Err(AppError::validation("traffic report exceeds entry limit"));
        }
        let mut typed = Vec::with_capacity(raw_traffic.len());
        let mut malformed_entries: u64 = 0;
        for (uid_str, val) in raw_traffic {
            if matches!(
                uid_str.as_str(),
                "token" | "node_id" | "node_type" | "machine_id"
            ) {
                continue;
            }
            let parsed = (|| {
                let uid = uid_str.trim().parse::<i64>().ok()?;
                let arr = val.as_array()?;
                if arr.len() != 2 {
                    return None;
                }
                let u = arr[0].as_i64()?;
                let d = arr[1].as_i64()?;
                if uid <= 0 || u < 0 || d < 0 {
                    return None;
                }
                Some((uid, u, d))
            })();
            match parsed {
                Some(entry) => typed.push(entry),
                None => malformed_entries += 1,
            }
        }
        if malformed_entries > 0 {
            tracing::error!(
                node_id = node.id,
                malformed_entries,
                "traffic report contained malformed entries (dropped)"
            );
        }
        // The typed path counts distinct eligible users (including idle ones)
        // and handles metric failures independently of traffic accounting.
        self.process_traffic_typed(node, typed, 0, batch_id).await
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

    /// Round-23 B23-P2-1 + staging round-22 merge
    /// (`round23_cleanup_drain_core`): ONE obligation drain
    /// in core, used by WS ticks AND a periodic task, so
    /// obligations recorded while no machine session is
    /// registered (admin unbind with the machine offline or
    /// connected as a single-node session -- refresh then
    /// records nothing) and pure-HTTP obligations still
    /// consume in bounded time instead of waiting for an
    /// unrelated WS tick / TTL. Kind + freshness rules:
    /// resync-only never clears; a device report after a
    /// clear-needed obligation was recorded downgrades it
    /// to resync-only (fresh HTTP rows are not deleted).
    pub async fn drain_cleanup_obligations_round23(
        &self,
        removed: &[(
            i64,
            Vec<i64>,
            crate::services::node_registry::CleanupKindRound23,
            std::time::Instant,
            u32,
        )],
    ) {
        // Round-25 B25-P2-4 (`round25_drain_bounded_concurrency`):
        // obligations drain with bounded concurrency (8) instead
        // of strictly serially -- one slow-DB obligation used to
        // head-of-line block the whole batch (and the WS tick
        // that called drain). Per-obligation semantics unchanged;
        // obligations are per-node independent (node_lock inside
        // the clear serializes same-node work).
        use futures_util::stream::{self, StreamExt};
        let cleared: Vec<i64> = stream::iter(removed.iter().cloned())
            .map(|obligation| {
                let svc = self.clone();
                async move { svc.drain_one_obligation_round25(obligation).await }
            })
            .buffer_unordered(8)
            .filter_map(|cleared| async move { cleared })
            .collect()
            .await;
        if !cleared.is_empty() {
            let svc = self.clone();
            tokio::spawn(async move {
                svc.broadcast_device_sync_for_node_ids_retry_round15(&cleared)
                    .await;
            });
        }
    }

    /// One obligation of `drain_cleanup_obligations_round23`;
    /// returns the node id when its affected set should be
    /// broadcast to peers.
    async fn drain_one_obligation_round25(
        &self,
        obligation: (
            i64,
            Vec<i64>,
            crate::services::node_registry::CleanupKindRound23,
            std::time::Instant,
            u32,
        ),
    ) -> Option<i64> {
        use crate::services::node_registry::CleanupKindRound23;
        let (nid, carried, kind, recorded_at, attempts) = obligation;
        let mut affected_all: Vec<i64> = carried.clone();
        let resync_only = kind == CleanupKindRound23::ResyncOnly
            || self
                .registry
                .device_reported_after_round23(nid, recorded_at);
        if resync_only {
            if !affected_all.is_empty() {
                if let Err(error) = self
                    .devices
                    .sync_online_counts_for_users_round21(&affected_all)
                    .await
                {
                    tracing::warn!(node_id = nid, error = %error, "resync-only obligation sync failed; re-recorded with backoff");
                    self.registry.rerecording_cleanup_failed_round24(
                        nid,
                        &affected_all,
                        CleanupKindRound23::ResyncOnly,
                        recorded_at,
                        attempts,
                    );
                } else {
                    return Some(nid);
                }
            }
            return None;
        }
        // Round-24 B24-P2-3: ONE clear attempt per drain;
        // failure re-records with exponential backoff
        // (the old 3-immediate-tries x every-machine-tick
        // shape hammered a failing DB). Round-24
        // B24-P2-1 (`round24_freshness_inside_node_lock`):
        // freshness is re-checked INSIDE the node lock
        // via still_valid, closing the check-then-report
        // race; a report landing after the pre-check but
        // before the lock now stops the clear.
        // Round-28 B28-P2-3: landing watermark at the
        // obligation birth so a stale pre-birth report
        // landing after this clear is dropped.
        self.registry
            .mark_device_report_at_round28(nid, recorded_at);
        let registry = self.registry.clone();
        let mut clear_failed = false;
        match self
            .devices
            .clear_all_node_devices_if_round21(nid, move || {
                !registry.is_node_online(nid)
                    && !registry.device_reported_after_round23(nid, recorded_at)
            })
            .await
        {
            // Round-28 B28-P2-1 (`round28_clear_skipped`):
            // online/fresh skip must NOT consume the
            // obligation. Re-record preserving birth/kind/
            // attempts (due now; take excludes prepare-
            // pending nodes) and mark resync so the owning
            // conn's prepare road discharges it merged.
            ClearOutcomeRound21::Skipped => {
                self.registry.record_cleanup_transfer_round26(
                    nid,
                    &affected_all,
                    kind,
                    recorded_at,
                    attempts,
                    std::time::Instant::now(),
                );
                if self.registry.is_node_online(nid) {
                    self.registry.mark_node_needs_resync(nid);
                }
                return None;
            }
            ClearOutcomeRound21::Done(affected) => {
                for uid in affected {
                    if !affected_all.contains(&uid) {
                        affected_all.push(uid);
                    }
                }
            }
            ClearOutcomeRound21::Partial { affected, error } => {
                tracing::warn!(node_id = nid, error = %error, "removed-node clear half-succeeded; resync-only re-record with backoff");
                for uid in affected {
                    if !affected_all.contains(&uid) {
                        affected_all.push(uid);
                    }
                }
                self.registry.rerecording_cleanup_failed_round24(
                    nid,
                    &affected_all,
                    CleanupKindRound23::ResyncOnly,
                    recorded_at,
                    attempts,
                );
            }
            ClearOutcomeRound21::Failed(error) => {
                tracing::warn!(node_id = nid, error = %error, "removed-node clear failed; clear-needed re-record with backoff");
                clear_failed = true;
                self.registry.rerecording_cleanup_failed_round24(
                    nid,
                    &affected_all,
                    CleanupKindRound23::ClearNeeded,
                    recorded_at,
                    attempts,
                );
            }
        }
        if clear_failed {
            return None;
        }
        if !carried.is_empty()
            && let Err(error) = self
                .devices
                .sync_online_counts_for_users_round21(&affected_all)
                .await
        {
            tracing::warn!(node_id = nid, error = %error, "carried resync failed; resync-only re-record with backoff");
            self.registry.rerecording_cleanup_failed_round24(
                nid,
                &affected_all,
                CleanupKindRound23::ResyncOnly,
                recorded_at,
                attempts,
            );
        }
        let cleared = if affected_all.is_empty() {
            None
        } else {
            Some(nid)
        };
        // Alive=false only when no fresh report landed
        // during the clear (still_valid may have stopped
        // the clear for exactly that reason).
        if !self.registry.is_node_online(nid)
            && !self
                .registry
                .device_reported_after_round23(nid, recorded_at)
        {
            if let Err(error) = self
                .store
                .set_cache_json(&format!("node_ws_alive:{nid}"), &json!(false), 0)
                .await
            {
                tracing::warn!(node_id = nid, error = %error, "alive=false write failed; cleanup re-recorded with backoff");
                self.registry.rerecording_cleanup_failed_round24(
                    nid,
                    &affected_all,
                    CleanupKindRound23::ClearNeeded,
                    recorded_at,
                    attempts,
                );
            }
            if self.registry.is_node_online(nid)
                && let Err(error) = self
                    .store
                    .set_cache_json(&format!("node_ws_alive:{nid}"), &json!(true), 180)
                    .await
            {
                tracing::warn!(node_id = nid, error = %error, "alive=true restore failed; cleanup re-recorded with backoff");
                self.registry.rerecording_cleanup_failed_round24(
                    nid,
                    &affected_all,
                    CleanupKindRound23::ClearNeeded,
                    recorded_at,
                    attempts,
                );
            }
        }
        cleared
    }

    /// Round-22 B22-P2-2 (`round22_carried_all_exits`): three-state clear for the HTTP-alive / snapshot
    /// exits. Partial (rows deleted, count sync failed)
    /// records the affected set as a cleanup obligation
    /// and reports success so the caller still broadcasts;
    /// Failed retries bounded, then records an empty
    /// cleanup obligation and propagates the error. The
    /// old signature discarded Partial's affected set.
    async fn clear_node_devices_record_round22(
        &self,
        node_id: i64,
        // Round-27 B27-P2-3 (`round27_http_clear_freshness`):
        // birth is the SNAPSHOT RECEIPT instant captured by
        // the caller before any filter/find await, and the
        // direct clear itself is freshness-guarded: a newer
        // non-empty report landing during the await/lock
        // window supersedes this empty snapshot (Done(empty),
        // no obligation) instead of being deleted by it.
        birth: std::time::Instant,
    ) -> AppResult<Vec<i64>> {
        // Round-28 B28-P2-3: empty snapshot landing
        // watermark (receipt instant).
        self.registry.mark_device_report_at_round28(node_id, birth);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let registry = self.registry.clone();
            match self
                .devices
                .clear_all_node_devices_if_round21(node_id, move || {
                    !registry.device_reported_after_round23(node_id, birth)
                })
                .await
            {
                ClearOutcomeRound21::Done(affected) => return Ok(affected),
                // Round-28 B28-P2-1/3: superseded by a newer
                // report; nothing cleared, no obligation --
                // the newer report's rows stand.
                ClearOutcomeRound21::Skipped => return Ok(Vec::new()),
                ClearOutcomeRound21::Partial { affected, error } => {
                    tracing::warn!(node_id, error = %error, "alive/snapshot clear half-succeeded; resync-only obligation recorded");
                    // Round-25 B25-P2-2: capture the obligation
                    // generation the retry discharges.
                    let (generation, _entry_birth) = self
                        .registry
                        .record_pending_resync_at_round27(node_id, &affected, birth);
                    self.spawn_resync_retry_round23(node_id, affected.clone(), generation);
                    return Ok(affected);
                }
                ClearOutcomeRound21::Failed(error) if attempt < 3 => {
                    tracing::warn!(node_id, attempt, error = %error, "alive/snapshot clear failed; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(50 * attempt)).await;
                }
                ClearOutcomeRound21::Failed(error) => {
                    let (generation, entry_birth) = self
                        .registry
                        .record_pending_cleanup_at_round27(node_id, &[], birth);
                    self.spawn_clear_retry_round23(node_id, generation, entry_birth);
                    return Err(error);
                }
            }
        }
    }

    fn acquire_cleanup_retry(&self, node_id: i64, clear: bool) -> Option<CleanupRetry> {
        self.registry
            .try_acquire_retry_round24(node_id, clear)
            .then(|| CleanupRetry {
                svc: self.clone(),
                node_id,
                clear,
            })
    }

    /// Round-23 B23-P2-1 (`round23_http_obligation_trigger`):
    /// bounded retry for resync-only obligations from HTTP
    /// exits (200ms/1s/3s); still failing leaves the
    /// obligation recorded for any later drain. Round-24
    /// B24-P2-3 (`round24_http_retry_dedupe` +
    /// `round24_retry_success_consumes`): at most one
    /// in-flight retry per (node, kind) -- repeated empty
    /// alive reports used to spawn unbounded tasks -- and
    /// success consumes the recorded obligation.
    fn spawn_resync_retry_round23(&self, node_id: i64, affected: Vec<i64>, generation: u64) {
        if affected.is_empty() {
            return;
        }
        let Some(retry) = self.acquire_cleanup_retry(node_id, false) else {
            return;
        };
        tokio::spawn(async move {
            let svc = &retry.svc;
            for delay_ms in [200u64, 1000, 3000] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                if svc
                    .devices
                    .sync_online_counts_for_users_round21(&affected)
                    .await
                    .is_ok()
                {
                    svc.registry.consume_cleanup_succeeded_round25(
                        node_id,
                        crate::services::node_registry::CleanupKindRound23::ResyncOnly,
                        &affected,
                        generation,
                    );
                    svc.broadcast_device_sync_for_node_ids_retry_round15(&[node_id])
                        .await;
                    break;
                }
            }
        });
    }

    /// Bounded retry for a failed HTTP clear, freshness-
    /// guarded INSIDE the node lock (round-24): a device
    /// report landing after the failure downgrades to
    /// resync-only instead of deleting the fresh rows.
    /// Deduped per node; success consumes the obligation.
    fn spawn_clear_retry_round23(
        &self,
        node_id: i64,
        generation: u64,
        // Round-26 B26-P2-1: freshness baseline is the
        // OBLIGATION BIRTH, not the spawn instant -- rows
        // reported between birth and spawn are exactly the
        // fresh HTTP rows the retry must not delete (the old
        // spawn-time baseline let the retry bypass drain's
        // freshness downgrade).
        recorded_at: std::time::Instant,
    ) {
        let Some(retry) = self.acquire_cleanup_retry(node_id, true) else {
            return;
        };
        tokio::spawn(async move {
            let svc = &retry.svc;
            for delay_ms in [200u64, 1000, 3000] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                if svc
                    .registry
                    .device_reported_after_round23(node_id, recorded_at)
                {
                    break;
                }
                let registry = svc.registry.clone();
                match svc
                    .devices
                    .clear_all_node_devices_if_round21(node_id, move || {
                        !registry.is_node_online(node_id)
                            && !registry.device_reported_after_round23(node_id, recorded_at)
                    })
                    .await
                {
                    // Round-28 B28-P2-1: online/fresh skip
                    // does NOT consume the gate obligation;
                    // prepare/drain discharge it later.
                    ClearOutcomeRound21::Skipped => {
                        if svc.registry.is_node_online(node_id) {
                            svc.registry.mark_node_needs_resync(node_id);
                        }
                        break;
                    }
                    ClearOutcomeRound21::Done(affected) => {
                        svc.registry.consume_cleanup_succeeded_round25(
                            node_id,
                            crate::services::node_registry::CleanupKindRound23::ClearNeeded,
                            &affected,
                            generation,
                        );
                        if !affected.is_empty() {
                            svc.broadcast_device_sync_for_node_ids_retry_round15(&[node_id])
                                .await;
                        }
                        break;
                    }
                    ClearOutcomeRound21::Partial { affected, .. } => {
                        let generation = svc.registry.record_pending_resync_at_round25(
                            node_id,
                            &affected,
                            recorded_at,
                        );
                        svc.spawn_resync_retry_round23(node_id, affected, generation);
                        break;
                    }
                    ClearOutcomeRound21::Failed(_) => {}
                }
            }
        });
    }

    /// Round-29 B29-P2-2 (`round29_snapshot_partial_outcome`):
    /// Partial (rows landed, count sync failed) records a
    /// ResyncOnly obligation + bounded resync retry -- the
    /// current rows must never be clear-obligated.
    fn record_snapshot_partial_round29(
        &self,
        node_id: i64,
        affected: Vec<i64>,
        birth: std::time::Instant,
    ) {
        let (generation, _entry_birth) = self
            .registry
            .record_pending_resync_at_round27(node_id, &affected, birth);
        self.spawn_resync_retry_round23(node_id, affected, generation);
    }
    /// Round-29: replace itself failed -- ClearNeeded
    /// obligation (birth = receipt) + bounded clear retry
    /// + resync mark for the prepare road.
    fn record_snapshot_failed_round29(&self, node_id: i64, birth: std::time::Instant) {
        let (generation, entry_birth) =
            self.registry
                .record_pending_cleanup_at_round27(node_id, &[], birth);
        self.spawn_clear_retry_round23(node_id, generation, entry_birth);
        if self.registry.is_node_online(node_id) {
            self.registry.mark_node_needs_resync(node_id);
        }
    }

    /// Processes `POST /UniProxy/alive` and broadcasts updated device state to peer WS nodes
    /// sharing permission groups with `node`. Strictly filters reported UIDs to `node.group_ids`.
    pub async fn process_alive(
        &self,
        node: &Server,
        alive_map: &BTreeMap<String, Vec<String>>,
    ) -> AppResult<()> {
        let snapshot_birth = std::time::Instant::now();
        if alive_map.len() > MAX_ALIVE_REPORT_USERS {
            return Err(AppError::validation("alive report exceeds user limit"));
        }
        let node_groups = extract_server_group_ids(node);
        // An explicitly empty alive map is a real snapshot ("nobody is
        // online on this node"), not a missing field: clear the node's
        // device rows immediately instead of letting stale IPs linger for
        // the full TTL and inflate device counts. Callers only invoke
        // this when the node actually sent an alive field.
        if alive_map.is_empty() {
            self.clear_node_devices_record_round22(node.id, snapshot_birth)
                .await?;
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
            // Every key malformed: not a trustworthy snapshot, do
            // not clear (a node bug must not wipe device state).
            tracing::warn!(
                node_id = node.id,
                "alive report had no parseable user ids; ignored"
            );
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
            // R6 E-M14: a real snapshot where nobody reported is
            // still allowed on this node (all moved groups / banned
            // / expired) — clear stale devices like an empty map,
            // instead of leaving them until TTL.
            self.clear_node_devices_record_round22(node.id, snapshot_birth)
                .await?;
            self.broadcast_device_sync_for_groups(&node_groups).await?;
            return Ok(());
        }
        // Round-27 B27-P2-1/2: while a prepare/ClearNeeded
        // gate obligation is pending, an upsert report would
        // freshness-block the deferred clear and leak the
        // previous incarnation's rows to TTL. Drop this
        // report (next periodic alive lands after the gate
        // discharges); empty snapshots above still clear.
        if self.registry.has_prepare_gate_obligation_round27(node.id) {
            tracing::debug!(
                node_id = node.id,
                "alive upsert deferred while prepare gate obligation pending"
            );
            return Ok(());
        }
        // Round-28 B28-P2-3 (`round28_report_receive_order`):
        // stale receipt (newer snapshot/clear already
        // landed) drops; watermark = receipt instant;
        // still_valid re-checked inside the node lock.
        if self
            .registry
            .device_reported_after_round23(node.id, snapshot_birth)
        {
            return Ok(());
        }
        self.registry
            .mark_device_report_at_round28(node.id, snapshot_birth);
        let registry = self.registry.clone();
        let nid = node.id;
        // Round-29 B29-P2-1 (`round29_gate_recheck_landing`):
        // still_valid rechecks the gate inside the node
        // lock -- an obligation recorded after the gate
        // check above (birth > receipt, so the watermark
        // stamp cannot freshness-block its discharge)
        // still stops this report landing.
        match self
            .devices
            .set_devices_batch_if_round29(node.id, &batch, move || {
                !registry.device_reported_after_round23(nid, snapshot_birth)
                    && !registry.has_prepare_gate_obligation_round27(nid)
            })
            .await
        {
            SnapshotOutcomeRound29::Done => {}
            SnapshotOutcomeRound29::Stale => return Ok(()),
            SnapshotOutcomeRound29::Partial { affected, error } => {
                tracing::warn!(node_id = nid, error = %error, "alive batch half-succeeded; resync-only obligation recorded");
                self.record_snapshot_partial_round29(nid, affected, snapshot_birth);
            }
            SnapshotOutcomeRound29::Failed(error) => {
                self.record_snapshot_failed_round29(nid, snapshot_birth);
                return Err(error);
            }
        }
        self.broadcast_device_sync_for_groups(&node_groups).await
    }

    /// Processes WebSocket `report.devices` snapshot for `node_id` with strict permission-group
    /// enforcement so a node cannot overwrite device presence for users outside its groups.
    pub async fn process_ws_device_snapshot(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
    ) -> AppResult<Vec<i64>> {
        let snapshot_birth = std::time::Instant::now();
        let Some(node) = self.store.find_server_by_id(node_id).await? else {
            return Ok(Vec::new());
        };
        // Round-8 B8-P2-1: a disabled node's reports are dropped.
        if !node.enabled.unwrap_or(true) {
            return Ok(Vec::new());
        }
        let node_groups = extract_server_group_ids(&node);
        if node_groups.is_empty() {
            // Round-22 (`round22_carried_all_exits`): Partial
            // records its affected set (see helper); the
            // snapshot itself still reports no groups.
            let _ = self
                .clear_node_devices_record_round22(node_id, snapshot_birth)
                .await;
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
        if filtered.is_empty() {
            // Round-27 B27-P2-3: empty filtered snapshot goes
            // through the freshness-guarded clear helper
            // (birth = receipt, before find/filter awaits),
            // not a direct empty replace that deletes rows
            // reported during those awaits.
            let _ = self
                .clear_node_devices_record_round22(node_id, snapshot_birth)
                .await?;
            return Ok(node_groups);
        }
        // Round-28 B28-P2-3 (`round28_snapshot_gate`):
        // non-empty snapshot joins the inbound gate (it
        // used to bypass it and mark before apply, so an
        // apply failure freshness-blocked the prepare
        // clear and stale rows leaked to TTL).
        if self.registry.has_prepare_gate_obligation_round27(node_id) {
            tracing::debug!(
                node_id,
                "device snapshot deferred while prepare gate obligation pending"
            );
            return Ok(node_groups);
        }
        if self
            .registry
            .device_reported_after_round23(node_id, snapshot_birth)
        {
            return Ok(node_groups);
        }
        self.registry
            .mark_device_report_at_round28(node_id, snapshot_birth);
        let registry = self.registry.clone();
        // Round-29 B29-P2-1/2: gate rechecked at landing;
        // Partial records ResyncOnly (current rows stand),
        // only a true replace failure records ClearNeeded.
        match self
            .devices
            .apply_node_device_snapshot_if_round29(node_id, &filtered, move || {
                !registry.device_reported_after_round23(node_id, snapshot_birth)
                    && !registry.has_prepare_gate_obligation_round27(node_id)
            })
            .await
        {
            SnapshotOutcomeRound29::Done | SnapshotOutcomeRound29::Stale => Ok(node_groups),
            SnapshotOutcomeRound29::Partial { affected, error } => {
                tracing::warn!(node_id, error = %error, "snapshot half-succeeded; resync-only obligation recorded");
                self.record_snapshot_partial_round29(node_id, affected, snapshot_birth);
                Ok(node_groups)
            }
            SnapshotOutcomeRound29::Failed(error) => {
                self.record_snapshot_failed_round29(node_id, snapshot_birth);
                Err(error)
            }
        }
    }

    /// M28: partial device update for a truncated `report.devices`
    /// frame (>10k users): upserts the reported users only, never
    /// deletes unreported ones the way a full snapshot does.
    pub async fn process_ws_device_partial(
        &self,
        node_id: i64,
        reported: &BTreeMap<i64, Vec<String>>,
    ) -> AppResult<Vec<i64>> {
        // Round-28 B28-P2-3: receipt instant for order.
        let snapshot_birth = std::time::Instant::now();
        let Some(node) = self.store.find_server_by_id(node_id).await? else {
            return Ok(Vec::new());
        };
        if !node.enabled.unwrap_or(true) {
            return Ok(Vec::new());
        }
        let node_groups = extract_server_group_ids(&node);
        if node_groups.is_empty() || reported.is_empty() {
            return Ok(node_groups);
        }
        let candidate_uids: Vec<i64> = reported.keys().copied().collect();
        let allowed_set: std::collections::HashSet<i64> = self
            .store
            .filter_user_ids_in_groups(&node_groups, &candidate_uids)
            .await?
            .into_iter()
            .collect();
        let batch: Vec<(i64, Vec<String>)> = reported
            .iter()
            .filter(|(uid, _)| allowed_set.contains(uid))
            .map(|(&uid, ips)| (uid, ips.clone()))
            .collect();
        // Round-27 B27-P2-1/2: partial upsert while a gate
        // obligation is pending would freshness-block the
        // deferred prepare clear; drop it (full snapshot
        // after full-sync replaces state anyway).
        if !batch.is_empty() && self.registry.has_prepare_gate_obligation_round27(node_id) {
            tracing::debug!(
                node_id,
                "partial device report deferred while prepare gate obligation pending"
            );
            return Ok(node_groups);
        }
        if !batch.is_empty() {
            if self
                .registry
                .device_reported_after_round23(node_id, snapshot_birth)
            {
                return Ok(node_groups);
            }
            self.registry
                .mark_device_report_at_round28(node_id, snapshot_birth);
            let registry = self.registry.clone();
            match self
                .devices
                .set_devices_batch_if_round29(node_id, &batch, move || {
                    !registry.device_reported_after_round23(node_id, snapshot_birth)
                        && !registry.has_prepare_gate_obligation_round27(node_id)
                })
                .await
            {
                SnapshotOutcomeRound29::Done | SnapshotOutcomeRound29::Stale => {}
                SnapshotOutcomeRound29::Partial { affected, error } => {
                    tracing::warn!(node_id, error = %error, "partial batch half-succeeded; resync-only obligation recorded");
                    self.record_snapshot_partial_round29(node_id, affected, snapshot_birth);
                }
                SnapshotOutcomeRound29::Failed(error) => {
                    self.record_snapshot_failed_round29(node_id, snapshot_birth);
                    return Err(error);
                }
            }
        }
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
        // B15-P2-2 (`round15_device_seq_attempt`): attempt moves
        // seq before any read, so a read failure still triggers
        // full-sync补推 (seq comparison) instead of silence.
        let _attempt_seq = self.next_device_sync_seq_round14();
        let sources = self.store.find_servers_by_ids(source_node_ids).await?;
        let mut group_set = std::collections::BTreeSet::new();
        for srv in &sources {
            for gid in extract_server_group_ids(srv) {
                group_set.insert(gid);
            }
        }
        // Round-8 B8-P2-5: source node deleted (or groups changed)
        // -- peers kept its stale device counts until TTL. Fall
        // back to every connected node's groups; each peer still
        // only receives its own groups' users.
        if sources.len() < source_node_ids.len() {
            let connected = self.registry.connected_node_ids();
            if let Ok(peers) = self.store.find_servers_by_ids(&connected).await {
                for srv in &peers {
                    for gid in extract_server_group_ids(srv) {
                        group_set.insert(gid);
                    }
                }
            }
        }
        let groups: Vec<i64> = group_set.into_iter().collect();
        self.broadcast_device_sync_for_groups(&groups).await
    }

    /// B15-P2-2: disconnect-cleanup broadcast with bounded
    /// retry (was fire-and-forget `let _ =`).
    pub async fn broadcast_device_sync_for_node_ids_retry_round15(&self, source_node_ids: &[i64]) {
        for attempt in 0..3u32 {
            match self
                .broadcast_device_sync_for_node_ids(source_node_ids)
                .await
            {
                Ok(()) => return,
                Err(err) => {
                    tracing::warn!(attempt, error = %err, "disconnect device broadcast failed; retrying");
                    tokio::time::sleep(Duration::from_millis(500u64 << attempt)).await;
                }
            }
        }
    }

    pub fn current_device_sync_seq_round14(&self) -> u64 {
        self.device_sync_seq_round14
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn next_device_sync_seq_round14(&self) -> u64 {
        self.device_sync_seq_round14
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1
    }

    pub async fn broadcast_device_sync_for_groups(&self, source_groups: &[i64]) -> AppResult<()> {
        // Fail-closed: empty permission groups MUST NOT fan out to all online WS nodes.
        if source_groups.is_empty() {
            return Ok(());
        }
        // Round-14 B14-P2-2: read+send under one lock.
        let _broadcast_guard = self.device_broadcast_lock_round14.lock().await;
        let connected_ids = self.registry.connected_node_ids();
        if connected_ids.is_empty() {
            return Ok(());
        }
        // B15-P2-2: seq allocated at attempt start (under lock,
        // before reads) -- read failure moves seq.
        let _attempt_seq = self.next_device_sync_seq_round14();
        let connected_servers = self.store.find_servers_by_ids(&connected_ids).await?;
        let source_group_set: std::collections::HashSet<i64> =
            source_groups.iter().copied().collect();

        // Filter peer nodes strictly to those overlapping with `source_groups`.
        let mut targets: Vec<(i64, Vec<i64>)> = Vec::new();
        let mut unique_groups = std::collections::BTreeSet::new();
        for srv in connected_servers {
            // Round-8 B8-P2-1: disabled nodes receive no device sync.
            if !srv.enabled.unwrap_or(true) {
                continue;
            }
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
            let seq = self.next_device_sync_seq_round14();
            self.registry.send_to_node(
                peer_nid,
                "sync.devices",
                json!({ "users": peer_devices, "seq": seq }),
            );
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
                        // B15-P2-2 (`round15_broadcast_retry`):
                        // transient DB/Redis failure retries with
                        // backoff instead of silently dropping.
                        for attempt in 0..3u32 {
                            match svc.broadcast_device_sync_for_groups(&groups).await {
                                Ok(()) => break,
                                Err(err) => {
                                    tracing::warn!(attempt, error = %err, "device sync broadcast failed; retrying");
                                    tokio::time::sleep(Duration::from_millis(500u64 << attempt))
                                        .await;
                                }
                            }
                        }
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
        // Round-14 B14-P2-2: same read+send serialization.
        let _broadcast_guard = self.device_broadcast_lock_round14.lock().await;
        if !self.registry.is_node_online(node_id) {
            return Ok(());
        }
        let _attempt_seq = self.next_device_sync_seq_round14();
        let Some(node) = self.store.find_server_by_id(node_id).await? else {
            return Ok(());
        };
        // Round-9 B9-P2-7: disabled nodes get no device state.
        if !node.enabled.unwrap_or(true) {
            return Ok(());
        }
        let users = self.get_available_users(&node).await?;
        let uids: Vec<i64> = users.into_iter().map(|u| u.id).collect();
        let devices = self.devices.get_users_devices(&uids).await?;
        let seq = self.next_device_sync_seq_round14();
        self.registry.send_to_node(
            node_id,
            "sync.devices",
            json!({ "users": devices, "seq": seq }),
        );
        Ok(())
    }

    /// Round-16 B16-P2-2 (`round16_push_retry`): bounded retry
    /// for the full-sync补推 / request.devices push. Final
    /// failure marks needs_resync so the tick full-syncs
    /// instead of leaving a silently stale device table.
    /// Counting semantics unchanged.
    pub async fn push_device_state_to_node_retry_round16(&self, node_id: i64) {
        for attempt in 0..3u32 {
            match self.push_device_state_to_node(node_id).await {
                Ok(()) => return,
                Err(err) => {
                    tracing::warn!(node_id, attempt, error = %err, "push_device_state failed; retrying");
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(500u64 << attempt)).await;
                    }
                }
            }
        }
        tracing::warn!(
            node_id,
            "push_device_state failed after retries; marking needs_resync"
        );
        self.registry.mark_node_needs_resync(node_id);
    }

    /// Backpressured full sync (`sync.config` + `sync.users`) for
    /// the OWNING WS session only (round-5 U3): frames go to
    /// `conn_id`'s channel or nowhere, so a stale session cannot
    /// inject its snapshot into the session that took over.
    /// Returns the sync.devices snapshot seq on success
    /// (round-14 B14-P2-2: caller补推 only if a broadcast
    /// landed after the snapshot, seq moved).
    pub async fn push_full_sync_async(
        &self,
        node: &Server,
        conn_id: u64,
    ) -> AppResult<Option<u64>> {
        let config = self.build_http_node_config(node).await?;
        if !self
            .registry
            .send_to_node_async_owned(
                node.id,
                Some(conn_id),
                "sync.config",
                json!({ "config": config }),
            )
            .await
        {
            return Ok(None);
        }

        let users = self.get_available_users(node).await?;
        if !self
            .registry
            .send_to_node_async_owned(
                node.id,
                Some(conn_id),
                "sync.users",
                json!({ "users": users.clone() }),
            )
            .await
        {
            return Ok(None);
        }
        // Round-8 B8-P2-5: full sync also carries sync.devices --
        // a reconnected node's local device table was empty/stale
        // until the next report broadcast or its own request.
        let uids: Vec<i64> = users.into_iter().map(|u| u.id).collect();
        // Round-14 B14-P2-2: snapshot read + seq under the
        // broadcast lock, so a broadcast either lands before
        // the read (included) or after (seq moves, caller
        //补推 after the gate opens).
        let (devices, seq) = {
            let _broadcast_guard = self.device_broadcast_lock_round14.lock().await;
            // B15-P2-2: seq before snapshot read.
            let seq = self.next_device_sync_seq_round14();
            let devices = self.devices.get_users_devices(&uids).await?;
            (devices, seq)
        };
        // Round-10 B10-P2-4: always send sync.devices, empty map
        // included (broadcast/push_device_state already do) -- a
        // rebind/reconnect snapshot with no devices must clear the
        // node's stale peer device counts, not leave them to TTL.
        let sent = self
            .registry
            .send_to_node_async_owned(
                node.id,
                Some(conn_id),
                "sync.devices",
                json!({ "users": devices, "seq": seq }),
            )
            .await;
        Ok(sent.then_some(seq))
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
            "mem": { "total": status.mem.total.max(0), "used": clamp_used_to_total(status.mem.used, status.mem.total) },
            "swap": { "total": status.swap.total.max(0), "used": clamp_used_to_total(status.swap.used, status.swap.total) },
            "disk": { "total": status.disk.total.max(0), "used": clamp_used_to_total(status.disk.used, status.disk.total) },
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
            "uptime": json_int(metrics.get("uptime"), 0).max(0),
            "goroutines": json_int(metrics.get("goroutines"), 0).max(0),
            "active_connections": json_int(metrics.get("active_connections"), 0).max(0),
            "total_connections": json_int(metrics.get("total_connections"), 0).max(0),
            "total_users": json_int(metrics.get("total_users"), 0).max(0),
            "active_users": json_int(metrics.get("active_users"), 0).max(0),
            "inbound_speed": json_int(metrics.get("inbound_speed"), 0).max(0),
            "outbound_speed": json_int(metrics.get("outbound_speed"), 0).max(0),
            "cpu_per_core": sanitize_metrics_value(metrics.get("cpu_per_core"), 0),
            "load": sanitize_metrics_value(metrics.get("load"), 0),
            "speed_limiter": sanitize_metrics_value(metrics.get("speed_limiter"), 0),
            "gc": sanitize_metrics_value(metrics.get("gc"), 0),
            "api": sanitize_metrics_value(metrics.get("api"), 0),
            "ws": sanitize_metrics_value(metrics.get("ws"), 0),
            "limits": sanitize_metrics_value(metrics.get("limits"), 0),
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

    /// Round-12 B12-P2-2: machine HTTP auth with the same
    /// disabled-machine split as WS -- correct token + disabled
    /// machine is a policy rejection (403/403004, ip_ban-exempt),
    /// not wrong-key guessing that bans the machine's IP and
    /// keeps banning after re-enable. Wrong token / missing
    /// machine stays the counted Forbidden (no oracle).
    async fn authenticate_machine_http(
        &self,
        machine_id: i64,
        token: &str,
    ) -> AppResult<ServerMachine> {
        if let Some(machine) = self.store.authenticate_machine(machine_id, token).await? {
            return Ok(machine);
        }
        if self
            .store
            .machine_disabled_with_valid_token(machine_id, token)
            .await?
        {
            return Err(AppError::business(403, 403004, "Machine is disabled"));
        }
        Err(AppError::Forbidden(
            "Machine not found or disabled".to_string(),
        ))
    }

    /// Implements `V2\Server\MachineController@nodes`.
    pub async fn list_machine_node_briefs(
        &self,
        machine_id: i64,
        token: &str,
    ) -> AppResult<(Vec<MachineNodeBrief>, Value)> {
        let machine = self.authenticate_machine_http(machine_id, token).await?;

        let nodes = self.store.list_machine_nodes(machine.id).await?;
        let briefs = nodes
            .into_iter()
            .map(|n| MachineNodeBrief {
                id: n.id,
                // B15-P2-3 (`round15_brief_canonical_type`)
                server_type: crate::models::ServerType::canonical_storage_type_round14(
                    &n.server_type,
                ),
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
        if !report.cpu.is_finite()
            || !(0.0..=100.0).contains(&report.cpu)
            || report.mem.total < 0
            || report.mem.used < 0
            || report.swap.total < 0
            || report.swap.used < 0
            || report.disk.total < 0
            || report.disk.used < 0
        {
            return Err(AppError::validation("Invalid machine status metrics"));
        }

        let machine = self.authenticate_machine_http(machine_id, token).await?;

        let recorded_at = Utc::now().timestamp();
        let mut load_obj = json!({
            "cpu": report.cpu,
            "mem": { "total": report.mem.total.max(0), "used": clamp_used_to_total(report.mem.used, report.mem.total) },
            "swap": { "total": report.swap.total.max(0), "used": clamp_used_to_total(report.swap.used, report.swap.total) },
            "disk": { "total": report.disk.total.max(0), "used": clamp_used_to_total(report.disk.used, report.disk.total) },
            "updated_at": recorded_at,
        });

        if let Some(ref net) = report.net
            && let (Some(in_spd), Some(out_spd)) = (net.in_speed, net.out_speed)
            && in_spd.is_finite()
            && out_spd.is_finite()
            && let Value::Object(ref mut m) = load_obj
        {
            m.insert(
                "net".to_string(),
                json!({ "in_speed": in_spd.max(0.0), "out_speed": out_spd.max(0.0) }),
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
        let configured = self
            .settings
            .get_opt_string("server_ws_url")
            .await?
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        // R6 E-M19: validate at hand-out time too (admin save already
        // checks, but imported/direct-DB values must not send nodes
        // to an arbitrary scheme/host with embedded credentials).
        if let Some(ref raw) = configured {
            let parsed = url::Url::parse(raw)
                .map_err(|_| AppError::validation("server_ws_url 格式不正确"))?;
            if !matches!(parsed.scheme(), "ws" | "wss" | "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(AppError::validation(
                    "server_ws_url 必须使用 ws(s):// 或 http(s):// 协议且不含凭据",
                ));
            }
        }
        Ok(configured)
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

    fn cleanup_service() -> (PgPool, ServerNodeService) {
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        let redis = RuntimeRedisCache::disabled();
        let svc = ServerNodeService::from_pg_redis(
            db.clone(),
            redis.clone(),
            SettingService::new(db.clone(), redis),
            DeviceStateService::new(Arc::new(
                crate::services::device::InMemoryDeviceStore::default(),
            )),
            NodeRegistry::new(),
        );
        (db, svc)
    }

    #[tokio::test]
    async fn cleanup_worker_drains_while_a_clone_lives_then_releases_store() {
        let (db, svc) = cleanup_service();
        let store = Arc::downgrade(svc.store());
        let other = svc.clone();
        drop(svc);
        let registry = other.registry();
        registry.record_pending_cleanup_round20(7, &[]);
        // A fresh report supersedes the clear. No database or WS is needed.
        registry.mark_device_report_round23(7);
        assert!(registry.has_prepare_gate_obligation_round27(7));
        tokio::time::timeout(Duration::from_secs(10), async {
            while registry.has_prepare_gate_obligation_round27(7) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("a surviving clone must keep the periodic drain active");
        drop(other);
        tokio::time::timeout(Duration::from_secs(1), async {
            while store.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("last service dropped but the worker still owns the store");
        assert!(!db.is_closed());
    }

    #[tokio::test]
    async fn cleanup_worker_releases_store_when_pool_closes() {
        let (db, svc) = cleanup_service();
        assert_eq!(Arc::strong_count(svc.store()), 2);
        db.close().await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(svc.store()) != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pool close must stop the worker even with a live service");
    }

    #[test]
    fn cleanup_retry_cancellation_releases_both_slots_before_first_poll() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let registry = runtime.block_on(async {
            let (svc, registry, _, _) = make_cutoff_service(None);
            svc.spawn_clear_retry_round23(7, 1, std::time::Instant::now());
            svc.spawn_resync_retry_round23(7, vec![42], 2);
            assert!(!registry.try_acquire_retry_round24(7, true));
            assert!(!registry.try_acquire_retry_round24(7, false));
            registry
        });
        drop(runtime);
        assert!(registry.try_acquire_retry_round24(7, true));
        assert!(registry.try_acquire_retry_round24(7, false));
    }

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
        // No multiplex configured: null, same as vmess/vless/trojan.
        assert!(anytls_cfg["multiplex"].is_null());
        let anytls_mux_cfg = build_node_config_json(
            &make_sample_node(
                "anytls",
                json!({
                    "tls": {"server_name": "any.example.com"},
                    "multiplex": {"enabled": true, "protocol": "yamux", "max_connections": 2, "max_streams": 16}
                }),
            ),
            &[],
        );
        assert_eq!(anytls_mux_cfg["multiplex"]["enabled"], true);
        assert_eq!(anytls_mux_cfg["multiplex"]["max_streams"], 16);
        // Round-6 V4: AnyTLS has no protocol/max_connections
        // counterpart; stored dirty values are stripped at delivery,
        // never forwarded verbatim.
        assert!(anytls_mux_cfg["multiplex"]["max_connections"].is_null());
        assert!(anytls_mux_cfg["multiplex"]["protocol"].is_null());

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
    fn rate_remainder_carries_small_reports_m31() {
        // 0.5x rate, 1-byte reports: charge lands every second report
        // instead of rounding to zero forever.
        let (c1, r1) = apply_rate_bps_with_remainder(1, 5_000, 0);
        assert_eq!((c1, r1), (0, 5_000));
        let (c2, r2) = apply_rate_bps_with_remainder(1, 5_000, r1);
        assert_eq!((c2, r2), (1, 0));
        // Exact rate leaves no remainder.
        assert_eq!(apply_rate_bps_with_remainder(100, 10_000, 0), (100, 0));
        // Non-positive rate charges nothing and clears remainder.
        assert_eq!(apply_rate_bps_with_remainder(100, 0, 123), (0, 0));
    }

    #[test]
    fn batch_id_overlong_rejected_not_truncated_m30() {
        let long = "x".repeat(129);
        assert!(validate_traffic_batch_id(Some(&long)).is_err());
        assert!(normalize_traffic_batch_id(Some(&long)).is_none());
        let ok = "x".repeat(128);
        assert_eq!(validate_traffic_batch_id(Some(&ok)).unwrap(), Some(ok));
        assert_eq!(validate_traffic_batch_id(Some("  ")).unwrap(), None);
        assert_eq!(validate_traffic_batch_id(None).unwrap(), None);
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
    async fn raw_traffic_pushes_immediate_removal_before_ack() {
        let (svc, _, store, mut rx) = make_cutoff_service(None);
        let node = make_sample_node("vless", json!({}));
        let raw = HashMap::from([
            ("42".into(), json!([100, 0])),
            ("node_id".into(), json!(1)),
            ("43".into(), json!([-1, 0])),
        ]);
        assert!(
            svc.process_traffic_with_batch_id(&node, &raw, Some("raw-report"))
                .await
                .unwrap()
        );
        assert_eq!(store.usage.lock().unwrap()[&42], (1050, 0, 1000));
        let frame: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(frame["event"], "sync.user.delta");
        assert_eq!(frame["data"]["node_id"], 1);
        assert_eq!(frame["data"]["action"], "remove");
        assert_eq!(
            frame["data"]["users"],
            json!([{"id":42,"uuid":Uuid::nil()}])
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn cutoff_fanout_chunks_all_users_and_reports_partial_failure() {
        let registry = NodeRegistry::new();
        let users: Vec<_> = (1..=501)
            .map(|id| CutoffUser {
                id,
                uuid: Uuid::from_u128(id as u128),
                group_id: 1,
            })
            .collect();
        let mut receivers = Vec::new();
        for sid in 1..=20 {
            let (tx, rx) = tokio::sync::mpsc::channel(2);
            registry.register_node(sid, sid as u64, tx);
            receivers.push((sid, rx));
        }
        // Missing node 0 must not short-circuit the remaining deliveries.
        assert!(!push_user_removal_delta(&registry, &(0..=20).collect::<Vec<_>>(), &users).await);
        for (sid, mut rx) in receivers {
            let mut received = Vec::new();
            for _ in 0..2 {
                let frame: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
                assert_eq!(frame["event"], "sync.user.delta");
                assert_eq!(frame["data"]["node_id"], sid);
                assert_eq!(frame["data"]["action"], "remove");
                let chunk = frame["data"]["users"].as_array().unwrap();
                assert!(chunk.len() <= 500);
                for row in chunk {
                    let id = row["id"].as_u64().unwrap();
                    assert_eq!(row["uuid"], Uuid::from_u128(id.into()).to_string());
                    received.push(id);
                }
            }
            received.sort_unstable();
            assert_eq!(received, (1..=501).collect::<Vec<_>>());
            assert!(rx.try_recv().is_err());
        }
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

    #[test]
    fn r6_rate_ranges_parse_formats_and_cross_midnight() {
        let mut node = make_sample_node("vless", json!({}));
        node.rate_time_enable = true;
        node.rate_time_ranges = Some(Json(json!([
            { "start": "22:00", "end": "2:00", "rate": "0.5" },
            { "start": "8:00:00", "end": "09:30", "rate": "2" }
        ])));
        // Beijing 01:00 = UTC 17:00 previous day: inside 22:00-02:00.
        let night = Utc.with_ymd_and_hms(2026, 12, 27, 17, 0, 0).unwrap();
        assert_eq!(resolve_effective_rate_bps(&node, night), 5_000);
        // Beijing 08:15 = UTC 00:15: inside 8:00:00-09:30.
        let morning = Utc.with_ymd_and_hms(2026, 12, 28, 0, 15, 0).unwrap();
        assert_eq!(resolve_effective_rate_bps(&node, morning), 20_000);
        // Beijing 12:00 = UTC 04:00: no range, base rate.
        let noon = Utc.with_ymd_and_hms(2026, 12, 28, 4, 0, 0).unwrap();
        assert_eq!(resolve_effective_rate_bps(&node, noon), 15_000);
    }

    #[test]
    fn r6_listen_ip_vmess_reality_and_cert_allowlist() {
        let mut node = make_sample_node(
            "vmess",
            json!({
                "listen_ip": "::",
                "tls": 2,
                "network": "tcp",
                "reality_settings": { "server_name": "www.example.com", "private_key": "k" }
            }),
        );
        node.cert_config = Some(Json(json!({
            "cert_mode": "http",
            "domain": "edge.example.com",
            "email": "a@example.com",
            "dns_env": { "CF_API_TOKEN": "secret" },
            "key_content": "private"
        })));
        let cfg = build_node_config_json(&node, &[]);
        assert_eq!(cfg["listen_ip"], "::");
        assert_eq!(cfg["tls"], 2);
        assert_eq!(cfg["tls_settings"]["server_name"], "www.example.com");
        assert_eq!(cfg["cert_config"]["domain"], "edge.example.com");
        assert!(cfg["cert_config"].get("dns_env").is_none());
        assert!(cfg["cert_config"].get("key_content").is_none());

        // Invalid listen_ip falls back, unknown cert mode forwards nothing.
        let mut bad = make_sample_node("vmess", json!({ "listen_ip": "not-an-ip", "tls": 0 }));
        bad.cert_config = Some(Json(json!({ "cert_mode": "bogus", "dns_env": {} })));
        let cfg = build_node_config_json(&bad, &[]);
        assert_eq!(cfg["listen_ip"], "0.0.0.0");
        assert!(cfg.get("cert_config").is_none());
    }
}
