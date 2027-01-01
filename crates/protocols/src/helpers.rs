use std::cmp::Ordering;
use std::collections::HashSet;
use std::net::Ipv6Addr;
use std::sync::{Arc, LazyLock};

use base64::Engine;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL_NOPAD,
};
use chrono::DateTime;
use dashmap::DashMap;
use md5::{Digest, Md5};
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};

use crate::ProtocolError;

const MAX_PARSED_TEMPLATE_CACHE: usize = 128;
const MAX_COMPILED_REGEX_CACHE: usize = 256;

static YAML_TEMPLATE_CACHE: LazyLock<DashMap<[u8; 16], Arc<Value>>> = LazyLock::new(DashMap::new);
static DELIMITED_REGEX_CACHE: LazyLock<DashMap<String, Option<Regex>>> =
    LazyLock::new(DashMap::new);
static SINGBOX_BARE_REGEX_CACHE: LazyLock<DashMap<String, Option<Regex>>> =
    LazyLock::new(DashMap::new);

/// Computes a compact 16-byte content fingerprint for caching parsed templates.
pub fn template_content_key(content: &str) -> [u8; 16] {
    Md5::digest(content.as_bytes()).into()
}

/// Parses and caches a YAML template AST by content digest so repeated subscription renders
/// clone an in-memory `serde_json::Value` instead of re-parsing YAML from scratch.
pub fn parse_yaml_template_cached(template_yaml: &str) -> Result<Value, ProtocolError> {
    let key = template_content_key(template_yaml);
    if let Some(entry) = YAML_TEMPLATE_CACHE.get(&key) {
        return Ok((**entry).clone());
    }
    let parsed: Value = serde_saphyr::from_str(template_yaml)
        .map_err(|err| ProtocolError::TemplateParse(format!("YAML parse error: {err}")))?;
    if YAML_TEMPLATE_CACHE.len() >= MAX_PARSED_TEMPLATE_CACHE {
        YAML_TEMPLATE_CACHE.clear();
    }
    YAML_TEMPLATE_CACHE.insert(key, Arc::new(parsed.clone()));
    Ok(parsed)
}

/// Standard Base64 encoding (`+`, `/`, `=` padding).
pub fn b64_std(data: impl AsRef<[u8]>) -> String {
    BASE64_STD.encode(data.as_ref())
}

/// URL-safe Base64 encoding without `=` padding (`Helper::base64EncodeUrlSafe`).
pub fn b64_url_nopad(data: impl AsRef<[u8]>) -> String {
    BASE64_URL_NOPAD.encode(data.as_ref())
}

/// Exact match for `Helper::getServerKey($timestamp, $length)`:
/// lowercase hex MD5 of `timestamp`, sliced to `length` ASCII hex bytes, standard Base64.
pub fn derive_server_key(created_at_ts: i64, length: usize) -> String {
    let md5_hex = hex::encode(Md5::digest(created_at_ts.to_string().as_bytes()));
    let end = length.min(md5_hex.len());
    b64_std(&md5_hex.as_bytes()[..end])
}

/// Exact match for `Helper::uuidToBase64($uuid, $length)`.
pub fn uuid_to_base64(uuid: &str, length: usize) -> String {
    let bytes = uuid.as_bytes();
    let end = length.min(bytes.len());
    b64_std(&bytes[..end])
}

/// Exact match for `Server::generateServerPassword($user)`:
/// derives `{serverKey}:{userKey}` for Shadowsocks 2022 ciphers, otherwise returns `user_uuid`.
pub fn derive_node_password(
    node_type: &str,
    cipher: Option<&str>,
    created_at_ts: i64,
    user_uuid: &str,
) -> String {
    if !node_type.eq_ignore_ascii_case("shadowsocks") {
        return user_uuid.to_string();
    }

    let (server_key_len, user_key_len) = match cipher.unwrap_or("") {
        "2022-blake3-aes-128-gcm" => (16, 16),
        "2022-blake3-aes-256-gcm" | "2022-blake3-chacha20-poly1305" => (32, 32),
        _ => return user_uuid.to_string(),
    };

    let server_key = derive_server_key(created_at_ts, server_key_len);
    let user_key = uuid_to_base64(user_uuid, user_key_len);
    format!("{server_key}:{user_key}")
}

/// Wraps raw IPv6 literals in `[...]` (`Helper::wrapIPv6`). Already-bracketed IPv6 stays `[...]`.
pub fn wrap_ipv6(host: &str) -> String {
    let trimmed = host.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        return trimmed.to_string();
    }
    if trimmed.parse::<Ipv6Addr>().is_ok() {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

// PHP's form and raw encodings differ only for spaces and tildes.
fn append_encoded<const FORM: bool>(out: &mut String, input: &str) {
    const HEX: &[u8] = b"0123456789ABCDEF";
    for b in input.bytes() {
        match b {
            b' ' if FORM => out.push('+'),
            b'~' if !FORM => out.push('~'),
            b'-' | b'_' | b'.' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z' => out.push(b.into()),
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize].into());
                out.push(HEX[(b & 15) as usize].into());
            }
        }
    }
}

/// RFC 3986 percent-encoding matching PHP `rawurlencode()`.
pub fn raw_urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    append_encoded::<false>(&mut out, input);
    out
}

/// RFC 1738 query-value encoding matching PHP `urlencode()`.
pub fn form_urlencode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    append_encoded::<true>(&mut out, input);
    out
}

fn build_query<const FORM: bool>(pairs: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(pairs.iter().map(|(k, v)| k.len() + v.len() + 2).sum());
    for (i, (key, value)) in pairs.iter().enumerate() {
        if i != 0 {
            out.push('&');
        }
        append_encoded::<FORM>(&mut out, key);
        out.push('=');
        append_encoded::<FORM>(&mut out, value);
    }
    out
}

pub fn build_query_rfc1738(pairs: &[(&str, String)]) -> String {
    build_query::<true>(pairs)
}

pub fn build_query_rfc3986(pairs: &[(&str, String)]) -> String {
    build_query::<false>(pairs)
}

/// Formats `subscription-userinfo` HTTP header value.
pub fn subscription_userinfo_value(
    upload_bytes: i64,
    download_bytes: i64,
    total_bytes: i64,
    expired_at: Option<i64>,
) -> String {
    let expire_str = expired_at.map(|ts| ts.to_string()).unwrap_or_default();
    format!(
        "upload={upload_bytes}; download={download_bytes}; total={total_bytes}; expire={expire_str}"
    )
}

/// Formats scaled hundredths (e.g. `1050` -> `"10.5"`, `1000` -> `"10"`, `1025` -> `"10.25"`),
/// matching PHP `round($val, 2)` stringification using pure integer arithmetic.
pub fn format_hundredths(hundredths: i128) -> String {
    let neg = hundredths < 0;
    let abs = hundredths.unsigned_abs();
    let whole = abs / 100;
    let frac = abs % 100;
    let sign = if neg { "-" } else { "" };
    if frac == 0 {
        format!("{sign}{whole}")
    } else if frac.is_multiple_of(10) {
        format!("{sign}{whole}.{}", frac / 10)
    } else {
        format!("{sign}{whole}.{frac:02}")
    }
}

/// Pure `i128` integer rounding of `(bytes * 100) / unit` (half-up).
pub fn div_round_hundredths(bytes: i64, unit: i64) -> i128 {
    let b = i128::from(bytes);
    let u = i128::from(unit);
    if b >= 0 {
        (b * 100 + u / 2) / u
    } else {
        (b * 100 - u / 2) / u
    }
}

/// Exact integer-only match for `Helper::trafficConvert(bytes)` (zero `f32`/`f64`).
pub fn traffic_convert(bytes: i64) -> String {
    const KB: i64 = 1024;
    const MB: i64 = 1_048_576;
    const GB: i64 = 1_073_741_824;

    if bytes < 0 {
        "0".to_string()
    } else if bytes > GB {
        format!("{} GB", format_hundredths(div_round_hundredths(bytes, GB)))
    } else if bytes > MB {
        format!("{} MB", format_hundredths(div_round_hundredths(bytes, MB)))
    } else if bytes > KB {
        format!("{} KB", format_hundredths(div_round_hundredths(bytes, KB)))
    } else {
        format!("{bytes} B")
    }
}

/// Pure integer GB hundredths (`round(bytes / 1073741824, 2)` * 100) for Surge/Surfboard/Shadowrocket.
pub fn bytes_to_gb_hundredths(bytes: i64) -> i128 {
    div_round_hundredths(bytes, 1_073_741_824)
}

/// Formats a Unix timestamp as `YYYY-MM-DD` (UTC).
pub fn format_date_ymd(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string())
}

/// Formats a Unix timestamp as `YYYY-MM-DD HH:MM:SS` (UTC).
pub fn format_datetime_ymdhms(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "1970-01-01 00:00:00".to_string())
}

// =============================================================================
// JSON Pointer / Protocol Settings Extractors
// =============================================================================

// The common protocol paths are unescaped object keys. serde_json's
// general pointer parser also handles arrays and escaped keys, but allocates
// temporary strings for each key. Keep those semantics on the fallback path.
fn setting_at<'a>(val: &'a Value, pointer: &str) -> Option<&'a Value> {
    let Some(path) = pointer.strip_prefix('/') else {
        return val.pointer(pointer);
    };
    let mut current = val;
    for key in path.split('/') {
        if key.contains('~') || current.is_array() {
            return val.pointer(pointer);
        }
        current = current.get(key)?;
    }
    Some(current)
}

#[test]
fn setting_lookup_matches_json_pointer() {
    let settings = json!({"": 0, "tls": {"a/b": [1, {"~foo": 2}], "": 3}});
    for path in [
        "",
        "/",
        "tls",
        "/tls/",
        "/tls/a~1b",
        "/tls/a~1b/1/~0foo",
        "/none",
        "/tls/a~1b/00",
    ] {
        assert_eq!(setting_at(&settings, path), settings.pointer(path));
    }
    let array = json!([{"key": 7}]);
    assert_eq!(setting_at(&array, "/0/key"), array.pointer("/0/key"));
}

/// Reads a JSON pointer (e.g. `"/tls_settings/server_name"`) and returns a trimmed non-empty `&str`.
pub fn json_str<'a>(val: &'a Value, pointer: &str) -> Option<&'a str> {
    setting_at(val, pointer)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Reads a JSON pointer as `bool`, accepting booleans, integers (`1`/`0`), or `"true"`/`"1"`.
pub fn json_bool(val: &Value, pointer: &str) -> bool {
    match setting_at(val, pointer) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true"),
        _ => false,
    }
}

/// Reads a JSON pointer as `i64`, accepting integer numbers or numeric strings.
pub fn json_i64(val: &Value, pointer: &str) -> Option<i64> {
    match setting_at(val, pointer) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Picks a string from either a string value or the first element of a string array.
pub fn first_str<'a>(val: &'a Value, pointer: &str) -> Option<&'a str> {
    match setting_at(val, pointer) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        // Skip empty/whitespace-only elements (I2-M2): the old
        // `find_map` took the first string element whatever it was,
        // so `["", "real.example.com"]` collapsed to `None` and the
        // configured value was silently replaced by a fallback.
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|s| !s.is_empty()),
        _ => None,
    }
}

/// Collects a string or string-array at `pointer` into `Vec<String>`.
pub fn string_vec(val: &Value, pointer: &str) -> Option<Vec<String>> {
    match setting_at(val, pointer) {
        Some(Value::Array(arr)) => {
            let items: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if items.is_empty() { None } else { Some(items) }
        }
        Some(Value::String(s)) if !s.trim().is_empty() => Some(
            s.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToOwned::to_owned)
                .collect(),
        ),
        _ => None,
    }
}

/// Extracts ALPN list from `protocol_settings` (`alpn`, `tls.alpn`, or `tls_settings.alpn`).
pub fn extract_alpn(settings: &Value) -> Option<Vec<String>> {
    string_vec(settings, "/alpn")
        .or_else(|| string_vec(settings, "/tls/alpn"))
        .or_else(|| string_vec(settings, "/tls_settings/alpn"))
}

/// ALPN for QUIC protocols (Hysteria2/TUIC): always `h3`.
/// The panel's generic TLS ALPN (h2,http/1.1) is meant for TCP
/// TLS; carrying it into a Hy2/TUIC subscription makes clients
/// offer only those values, so the server either rejects the
/// handshake (no_application_protocol) or negotiates a non-h3
/// ALPN that strict clients silently drop, surfacing as a
/// handshake timeout. The configured value is deliberately
/// ignored here.
pub fn quic_alpn(_settings: &Value) -> Option<Vec<String>> {
    Some(vec!["h3".to_string()])
}

/// Resolves uTLS client fingerprint (`Helper::getTlsFingerprint`).
pub fn get_tls_fingerprint(settings: &Value) -> Option<String> {
    let utls = settings.get("utls")?;
    if !json_bool(utls, "/enabled") {
        return None;
    }
    let fp = json_str(utls, "/fingerprint").unwrap_or("chrome");
    if fp.eq_ignore_ascii_case("random") {
        Some("chrome".to_string())
    } else {
        Some(fp.to_string())
    }
}

/// Resolves uTLS client fingerprint for REALITY nodes.
/// Mihomo, Sing-Box, Stash, and Xray clients require a uTLS fingerprint for REALITY;
/// falls back to `"chrome"` when `utls` is omitted so REALITY subscriptions work out of the box.
pub fn get_reality_fingerprint(settings: &Value) -> String {
    get_tls_fingerprint(settings)
        .or_else(|| json_str(settings, "/reality_settings/fingerprint").map(ToOwned::to_owned))
        .unwrap_or_else(|| "chrome".to_string())
}

/// Normalizes ECH settings (`Helper::normalizeEchSettings`).
pub fn normalize_ech(ech: Option<&Value>) -> Option<NormalizedEch> {
    let ech_val = ech?;
    if !json_bool(ech_val, "/enabled") {
        return None;
    }
    Some(NormalizedEch {
        config: json_str(ech_val, "/config").map(ToOwned::to_owned),
        query_server_name: json_str(ech_val, "/query_server_name").map(ToOwned::to_owned),
    })
}

#[derive(Debug, Clone)]
pub struct NormalizedEch {
    pub config: Option<String>,
    pub query_server_name: Option<String>,
}

/// Strips PEM `-----BEGIN ECH CONFIGS-----` markers and whitespace (`Helper::toMihomoEchConfig`).
pub fn to_mihomo_ech_config(config: Option<&str>) -> Option<String> {
    let raw = config?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("-----BEGIN") {
        let start_marker = "-----BEGIN ECH CONFIGS-----";
        let end_marker = "-----END ECH CONFIGS-----";
        let start_idx = raw.find(start_marker)? + start_marker.len();
        let rest = &raw[start_idx..];
        let end_idx = rest.find(end_marker)?;
        let body: String = rest[..end_idx]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        return if body.is_empty() { None } else { Some(body) };
    }
    let compact: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        None
    } else {
        Some(compact)
    }
}

/// Compact base64 ECHConfigList for the `ech` share-link query parameter.
///
/// Verified wire form (official Hysteria2 URI scheme,
/// `v2.hysteria.network/docs/developers/URI-Scheme/`; the official client
/// emits `ech=<base64.StdEncoding of the raw ECHConfigList>` and parses it
/// back; 3x-ui generates and parses the same `ech` param on VLESS/Trojan
/// share links, and the Chute import manual lists `ech` for every TLS
/// query link). Only the config list is emitted — never the private key
/// (it stays server-side), and no `public_name` is synthesized: it is
/// already encoded inside the config. `query_server_name` has no share-link
/// spelling, so it is not emitted. Returns `None` when ECH is disabled or
/// no config is stored.
pub fn ech_config_list_param(ech: Option<&Value>) -> Option<String> {
    let norm = normalize_ech(ech)?;
    to_mihomo_ech_config(norm.config.as_deref())
}

/// Parses semicolon-delimited plugin options (`obfs=http;obfs-host=bing.com;tls`).
pub fn parse_plugin_opts(opts: &str, allow_bare_flags: bool) -> Map<String, Value> {
    let mut map = Map::new();
    for part in opts.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                map.insert(key.to_string(), Value::String(v.trim().to_string()));
            }
        } else if allow_bare_flags {
            map.insert(trimmed.to_string(), Value::Bool(true));
        }
    }
    map
}

// =============================================================================
// Version Comparison & Regex Group Helpers (Clash / Mihomo / Stash / SingBox)
// =============================================================================

/// Compares dot-separated version strings numerically (`"1.12.0"` > `"1.9.5"`, `"2592"` > `"1993"`).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    fn parts(s: &str) -> impl Iterator<Item = u64> + '_ {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split(['.', '-', '_'])
            .map(|segment| {
                let end = segment.bytes().take_while(u8::is_ascii_digit).count();
                segment[..end].parse().unwrap_or(0)
            })
    }
    let (mut left, mut right) = (parts(a), parts(b));
    loop {
        let pair = (left.next(), right.next());
        if pair == (None, None) {
            return Ordering::Equal;
        }
        let order = pair.0.unwrap_or_default().cmp(&pair.1.unwrap_or_default());
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// Parses a PHP-style delimited regex (`/pattern/i`, `~pattern~u`, `#pattern#`) into a Rust `Regex`,
/// caching compiled patterns across renders.
pub fn parse_delimited_regex(expr: &str) -> Option<Regex> {
    let trimmed = expr.trim();
    if trimmed.len() < 2 {
        return None;
    }
    if let Some(cached) = DELIMITED_REGEX_CACHE.get(trimmed) {
        return cached.clone();
    }
    let compiled = compile_delimited_regex(trimmed);
    if DELIMITED_REGEX_CACHE.len() >= MAX_COMPILED_REGEX_CACHE {
        DELIMITED_REGEX_CACHE.clear();
    }
    DELIMITED_REGEX_CACHE.insert(trimmed.to_string(), compiled.clone());
    compiled
}

fn compile_delimited_regex(trimmed: &str) -> Option<Regex> {
    let mut chars = trimmed.chars();
    let delim = chars.next()?;
    if !matches!(delim, '/' | '~' | '#' | '@' | '%') {
        return None;
    }
    let last_delim_byte = trimmed.rfind(delim)?;
    if last_delim_byte == 0 {
        return None;
    }
    let pattern = &trimmed[delim.len_utf8()..last_delim_byte];
    let flags = &trimmed[last_delim_byte + delim.len_utf8()..];
    if !flags.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }

    let mut builder = RegexBuilder::new(pattern);
    if flags.contains('i') {
        builder.case_insensitive(true);
    }
    if flags.contains('s') {
        builder.dot_matches_new_line(true);
    }
    if flags.contains('m') {
        builder.multi_line(true);
    }
    builder.build().ok()
}

/// Matches a Sing-box `include`/`exclude` pattern (either delimited `/foo/i` or bare `HK|香港`).
pub fn matches_singbox_pattern(pattern: &str, subject: &str) -> bool {
    singbox_pattern(pattern).is_some_and(|re| re.is_match(subject))
}

/// Resolve once per group, outside the per-node filter.
pub(crate) fn singbox_pattern(pattern: &str) -> Option<Regex> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(re) = parse_delimited_regex(trimmed) {
        return Some(re);
    }
    if let Some(cached) = SINGBOX_BARE_REGEX_CACHE.get(trimmed) {
        return cached.clone();
    }
    let compiled = RegexBuilder::new(trimmed)
        .case_insensitive(true)
        .build()
        .ok();
    if SINGBOX_BARE_REGEX_CACHE.len() >= MAX_COMPILED_REGEX_CACHE {
        SINGBOX_BARE_REGEX_CACHE.clear();
    }
    SINGBOX_BARE_REGEX_CACHE.insert(trimmed.to_string(), compiled.clone());
    compiled
}

#[test]
fn version_comparison_accepts_prefix_suffix_and_missing_zeroes() {
    for (a, b, order) in [
        (" v1.2 ", "V1.2.0", Ordering::Equal),
        ("1.12-beta", "1.9", Ordering::Greater),
        ("2592", "2593", Ordering::Less),
        ("1.2.3rc4", "1.2.3", Ordering::Equal),
        ("1.0.1", "1", Ordering::Greater),
        ("", "0", Ordering::Equal),
    ] {
        assert_eq!(compare_versions(a, b), order);
        assert_eq!(compare_versions(b, a), order.reverse());
    }
}

/// Strips control characters and comma/semicolon delimiters from line-oriented proxy names & fields (`M15`).
pub fn sanitize_conf_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | ',' | ';') && !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// L36: node-name variant — also strips `= # [ ]`, which break Surge-style
/// `name = type, ...` line structure / section headers.
pub fn sanitize_conf_name(raw: &str) -> String {
    sanitize_conf_token(raw)
        .chars()
        .filter(|c| !matches!(c, '=' | '#' | '[' | ']'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Validates and extracts a bare hostname/IP from `subscribe_domain`, rejecting commas, whitespace, or rule-injection payloads (`M15`).
pub fn sanitize_subscribe_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let host_only = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    }
    .trim();
    if host_only.is_empty() || host_only.len() > 253 {
        return None;
    }
    if host_only.parse::<std::net::IpAddr>().is_ok() {
        return Some(host_only.to_string());
    }
    if host_only.starts_with('.')
        || host_only.ends_with('.')
        || host_only.contains("..")
        || !host_only
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return None;
    }
    Some(host_only.to_string())
}

fn replace_app_name_in_value(val: &mut Value, app_name: &str) {
    match val {
        Value::String(s) => {
            if s.contains("$app_name") {
                *s = s.replace("$app_name", app_name);
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_app_name_in_value(item, app_name);
            }
        }
        Value::Object(map) => {
            let entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
            for (k, mut v) in entries {
                let new_k = if k.contains("$app_name") {
                    k.replace("$app_name", app_name)
                } else {
                    k
                };
                replace_app_name_in_value(&mut v, app_name);
                map.insert(new_k, v);
            }
        }
        _ => {}
    }
}

/// Shared YAML template merger for `Clash`, `ClashMeta`, and `Stash`.
pub fn render_clash_family_yaml(
    template_yaml: &str,
    app_name: &str,
    subscribe_domain: Option<&str>,
    built_proxies: Vec<Value>,
    proxy_names: &[String],
) -> Result<String, ProtocolError> {
    let mut config: Value = parse_yaml_template_cached(template_yaml)?;

    let root = config
        .as_object_mut()
        .ok_or_else(|| ProtocolError::TemplateParse("YAML root must be a mapping".to_string()))?;

    // Merge proxies
    let mut merged_proxies = match root.get("proxies") {
        Some(Value::Array(existing)) => existing.clone(),
        _ => Vec::new(),
    };
    merged_proxies.extend(built_proxies);
    root.insert("proxies".to_string(), Value::Array(merged_proxies));

    // Populate proxy-groups (supporting delimited regex filters or full node append)
    if let Some(Value::Array(groups)) = root.get_mut("proxy-groups") {
        let mut retained_groups = Vec::with_capacity(groups.len());
        for mut group in std::mem::take(groups) {
            if let Some(group_obj) = group.as_object_mut() {
                let current_items: Vec<String> = match group_obj.get("proxies") {
                    Some(Value::Array(arr)) => arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect(),
                    _ => Vec::new(),
                };

                let mut is_regex_filtered = false;
                let mut next_items: Vec<String> = current_items.clone();
                let mut seen: HashSet<String> = next_items.iter().cloned().collect();

                for src in &current_items {
                    if let Some(re) = parse_delimited_regex(src) {
                        is_regex_filtered = true;
                        next_items.retain(|item| item != src);
                        seen.remove(src);
                        for dst in proxy_names {
                            if re.is_match(dst) && seen.insert(dst.clone()) {
                                next_items.push(dst.clone());
                            }
                        }
                    }
                }

                if !is_regex_filtered {
                    next_items.extend(proxy_names.iter().cloned());
                }

                if !next_items.is_empty() {
                    group_obj.insert(
                        "proxies".to_string(),
                        Value::Array(next_items.into_iter().map(Value::String).collect()),
                    );
                    retained_groups.push(group);
                }
            }
        }
        *groups = retained_groups;
    }

    // Prepend `DOMAIN,{subs_domain},DIRECT` only when `subscribe_domain` is a valid safe hostname (`M15`)
    if let Some(host_only) = subscribe_domain.and_then(sanitize_subscribe_domain) {
        let direct_rule = Value::String(format!("DOMAIN,{host_only},DIRECT"));
        match root.get_mut("rules") {
            Some(Value::Array(rules)) => rules.insert(0, direct_rule),
            _ => {
                root.insert("rules".to_string(), json!([direct_rule]));
            }
        }
    }

    // M15: Substitute `$app_name` inside the structured `Value` AST BEFORE YAML serialization!
    replace_app_name_in_value(&mut config, app_name);

    serde_saphyr::to_string(&config)
        .map_err(|err| ProtocolError::Serialize(format!("YAML serialize error: {err}")))
}

// =============================================================================
// Xray-core v26.x Protocol Extractors (VLESS Encryption, ML-DSA-65, XHTTP, Finalmask)
// =============================================================================

/// Resolves VLESS client `encryption` string (`"none"` when disabled or blank).
pub fn extract_vless_encryption(s: &Value) -> &str {
    if json_bool(s, "/encryption/enabled") {
        json_str(s, "/encryption/encryption")
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("none")
    } else {
        "none"
    }
}

/// Normalizes client-only `xtls-rprx-vision-udp443` to `xtls-rprx-vision` for clients
/// whose parsers only accept `xtls-rprx-vision` (sing-box, Mihomo, Stash, Quantumult X).
pub fn normalize_vless_flow_standard(flow: &str) -> &str {
    match flow.trim() {
        "xtls-rprx-vision-udp443" => "xtls-rprx-vision",
        other => other,
    }
}

/// Parsed fields of an Xray-core v26 VLESS Encryption client string
/// (`mlkem768x25519plus.<mode>.<rtt>.[<padding>...].<pubkey>[.<pubkey>...]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VlessEncryptionParts {
    pub mode: String,
    pub rtt: String,
    pub padding: Vec<String>,
    pub public_keys: Vec<String>,
}

fn is_vless_padding_triplet(seg: &str) -> bool {
    if seg.len() >= 20 {
        return false;
    }
    let mut parts = seg.split('-');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && !c.is_empty()
        && a.bytes().all(|x| x.is_ascii_digit())
        && b.bytes().all(|x| x.is_ascii_digit())
        && c.bytes().all(|x| x.is_ascii_digit())
}

/// Parses an Xray-core v26 `encryption` string into Loon's discrete encryption parameters.
///
/// Returns `Ok(None)` for an empty / `"none"` string, `Ok(Some(_))` on success, and
/// `Err(reason)` for a non-empty, non-`"none"` string that does not match Xray's
/// documented shape (`mlkem768x25519plus.<native|xorpub|random>.<0rtt|1rtt>
/// .[<padding-triplet>...].<pubkey>[.<pubkey>...]`). Callers must NOT silently
/// swallow the error: a malformed PQ string must fail the render loudly instead
/// of emitting the node as a plain (broken) VLESS node (F-15).
pub fn parse_vless_encryption_parts(enc: &str) -> Result<Option<VlessEncryptionParts>, String> {
    let trimmed = enc.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let segs: Vec<&str> = trimmed.split('.').collect();
    if segs.len() < 4 || segs[0] != "mlkem768x25519plus" {
        return Err(format!(
            "unsupported VLESS encryption scheme (expected `mlkem768x25519plus.<mode>.<rtt>.<pubkey>[...]`, got `{trimmed}`)"
        ));
    }
    let mode = segs[1];
    if !matches!(mode, "native" | "xorpub" | "random") {
        return Err(format!(
            "unsupported VLESS encryption mode `{mode}` (expected native, xorpub or random)"
        ));
    }
    let rtt = segs[2];
    if !matches!(rtt, "0rtt" | "1rtt") {
        return Err(format!(
            "unsupported VLESS encryption rtt `{rtt}` (expected 0rtt or 1rtt)"
        ));
    }
    let mut padding = Vec::new();
    let mut public_keys = Vec::new();
    let mut seen_key = false;
    for &seg in &segs[3..] {
        if seg.is_empty() {
            continue;
        }
        if !seen_key && is_vless_padding_triplet(seg) {
            padding.push(seg.to_string());
        } else {
            seen_key = true;
            public_keys.push(seg.to_string());
        }
    }
    if public_keys.is_empty() {
        return Err(format!(
            "VLESS encryption string has no public key: `{trimmed}`"
        ));
    }
    Ok(Some(VlessEncryptionParts {
        mode: mode.to_string(),
        rtt: rtt.to_string(),
        padding,
        public_keys,
    }))
}

/// Reports whether a node's VLESS `encryption` is a post-quantum (ML-KEM) string.
/// sing-box, Quantumult X (and the raw `encryption` string form in general) do not
/// support VLESS encryption at all, so PQ nodes must be EXCLUDED from those
/// outputs rather than emitted without their encryption (F-03/F-04). Loon is the
/// exception: it decomposes the string into its discrete `encryption-*` parameters.
pub fn is_vless_pq_encryption(s: &Value) -> bool {
    // R8: case variants count; enabled-but-empty is a broken PQ
    // config — treat as PQ so unsupported clients exclude it
    // instead of receiving a silently unencrypted node.
    if !json_bool(s, "/encryption/enabled") {
        return false;
    }
    let enc = extract_vless_encryption(s);
    enc == "none" || enc.to_ascii_lowercase().starts_with("mlkem768x25519plus")
}

/// Reports whether a node is TCP transport with an HTTP camouflage header
/// (`network: tcp` + `network_settings.header.type: http`). Surge and
/// Surfboard have no verified TCP+HTTP syntax for VMess/Trojan, so such
/// nodes must be EXCLUDED from those outputs rather than emitted as a bare
/// line that can never connect (F-M1).
pub fn is_tcp_http_camo(s: &Value) -> bool {
    json_str(s, "/network").unwrap_or("tcp") == "tcp"
        && json_str(s, "/network_settings/header/type") == Some("http")
}

/// Resolves REALITY post-quantum ML-DSA-65 verification key (`mldsa65Verify` -> `pqv`).
pub fn extract_reality_mldsa65_verify(s: &Value) -> Option<&str> {
    json_str(s, "/reality_settings/mldsa65Verify")
        .or_else(|| json_str(s, "/reality_settings/mldsa65_verify"))
        .or_else(|| json_str(s, "/reality_settings/pqv"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Reads explicit Reality `support_x25519mlkem768` / `support-x25519mlkem768` hybrid key exchange flag
/// (independent from ML-DSA-65 certificate signature verification `mldsa65Verify`).
pub fn extract_reality_support_x25519mlkem768(s: &Value) -> bool {
    json_bool(s, "/reality_settings/support_x25519mlkem768")
        || json_bool(s, "/reality_settings/support-x25519mlkem768")
}

/// Resolves optional REALITY `spider_x` / `spiderX` path.
pub fn extract_reality_spider_x(s: &Value) -> Option<&str> {
    json_str(s, "/reality_settings/spider_x")
        .or_else(|| json_str(s, "/reality_settings/spiderX"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Resolves XHTTP host from `/network_settings/host` or `/network_settings/headers/Host`.
pub fn extract_xhttp_host(s: &Value) -> Option<&str> {
    json_str(s, "/network_settings/host")
        .or_else(|| json_str(s, "/network_settings/headers/Host"))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// Resolves non-empty XHTTP `extra` JSON object from `/network_settings/extra`.
/// Xray-core parses `extra` strictly as `SplitHTTPConfig` (struct / JSON object), never an array.
pub fn extract_xhttp_extra(s: &Value) -> Option<&Value> {
    match s.pointer("/network_settings/extra")? {
        v @ Value::Object(map) if !map.is_empty() => Some(v),
        _ => None,
    }
}

/// R8: deep-strip private material keys from a raw xhttp `extra`
/// blob before it is copied into a subscription.
pub fn sanitize_xhttp_extra(extra: &Value) -> Value {
    fn walk(v: &Value) -> Value {
        match v {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(k, _)| {
                        !matches!(
                            k.to_ascii_lowercase().as_str(),
                            "private-key"
                                | "privatekey"
                                | "private_key"
                                | "certificate"
                                | "key"
                                | "privkey"
                                | "secret"
                                | "decryption"
                                | "authorization"
                        )
                    })
                    .map(|(k, val)| (k.clone(), walk(val)))
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(walk).collect()),
            other => other.clone(),
        }
    }
    let mut out = walk(extra);
    // D15-P2-2 consumption defense: stock extra.headers.Host
    // never ships in subscriptions (top-level host wins).
    if let Value::Object(map) = &mut out
        && let Some(Value::Object(headers)) = map.get_mut("headers")
    {
        headers.retain(|k, _| !k.trim().eq_ignore_ascii_case("host"));
    }
    out
}

/// Serializes non-empty Xray v26 `finalmask` JSON object into compact JSON for share-link `fm` parameter.
/// Xray-core parses `finalmask` strictly as `*FinalMask` (struct / JSON object), never an array.
pub fn extract_finalmask_json(s: &Value) -> Option<String> {
    let fm = s
        .get("finalmask")
        .or_else(|| s.pointer("/network_settings/finalmask"))?;
    match fm {
        // Round-5 U7: finalmask gets the same private-material scrub.
        Value::Object(map) if !map.is_empty() => {
            serde_json::to_string(&sanitize_xhttp_extra(fm)).ok()
        }
        _ => None,
    }
}

/// Converts an Xray `Int32Range` JSON value (string `"100-1000"`, number `1000000`,
/// or `{"from": 100, "to": 1000}`) into a Mihomo/Stash/Loon range string.
pub fn xray_range_to_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Object(map) => {
            let from = map.get("from").and_then(Value::as_i64)?;
            let to = map.get("to").and_then(Value::as_i64).unwrap_or(from);
            if from == to {
                Some(from.to_string())
            } else {
                Some(format!("{from}-{to}"))
            }
        }
        _ => None,
    }
}

fn map_first<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|k| map.get(*k))
        .filter(|v| !v.is_null())
}

fn map_first_str<'a>(map: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    map_first(map, keys)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn map_first_bool(map: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    map_first(map, keys).and_then(|v| match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|x| x != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    })
}

fn map_first_i64(map: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    map_first(map, keys).and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    })
}

fn sanitize_string_headers(val: &Value) -> Option<Map<String, Value>> {
    let obj = val.as_object()?;
    let mut out = Map::new();
    for (k, v) in obj {
        if k.trim().eq_ignore_ascii_case("host") {
            // round16_xhttp_host_trim
            continue;
        }
        if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.insert(k.trim().to_string(), Value::String(s.to_string()));
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Converts Xray `xmux` (or kebab-case `reuse-settings`) into Mihomo/Stash `reuse-settings`.
pub fn convert_xhttp_reuse_settings(val: &Value) -> Option<Map<String, Value>> {
    let map = val.as_object()?;
    let mut out = Map::new();
    for (keys, dst) in [
        (
            &["maxConcurrency", "max-concurrency"][..],
            "max-concurrency",
        ),
        (
            &["maxConnections", "max-connections"][..],
            "max-connections",
        ),
        (
            &["cMaxReuseTimes", "c-max-reuse-times"][..],
            "c-max-reuse-times",
        ),
        (
            &["hMaxRequestTimes", "h-max-request-times"][..],
            "h-max-request-times",
        ),
        (
            &["hMaxReusableSecs", "h-max-reusable-secs"][..],
            "h-max-reusable-secs",
        ),
    ] {
        if let Some(raw) = map_first(map, keys)
            && let Some(s) = xray_range_to_string(raw)
        {
            out.insert(dst.to_string(), Value::String(s));
        }
    }
    if let Some(keepalive) = map_first_i64(map, &["hKeepAlivePeriod", "h-keep-alive-period"]) {
        out.insert("h-keep-alive-period".to_string(), json!(keepalive));
    }
    if out.is_empty() { None } else { Some(out) }
}

fn convert_download_ech(
    raw: &Map<String, Value>,
    tls_sub: Option<&Map<String, Value>>,
) -> Option<Value> {
    if let Some(Value::Object(ech_opts)) = raw.get("ech-opts")
        && !ech_opts.is_empty()
    {
        return Some(Value::Object(ech_opts.clone()));
    }
    if let Some(tls_map) = tls_sub {
        if let Some(norm) = normalize_ech(tls_map.get("ech")) {
            let mut ech_opts = Map::new();
            ech_opts.insert("enable".to_string(), json!(true));
            if let Some(cfg) = to_mihomo_ech_config(norm.config.as_deref()) {
                ech_opts.insert("config".to_string(), json!(cfg));
            }
            if let Some(qsn) = norm.query_server_name {
                ech_opts.insert("query-server-name".to_string(), json!(qsn));
            }
            return Some(Value::Object(ech_opts));
        }
        if let Some(cfg) = map_first_str(tls_map, &["echConfigList", "ech_config_list"])
            .and_then(|c| to_mihomo_ech_config(Some(c)))
        {
            return Some(json!({ "enable": true, "config": cfg }));
        }
    }
    None
}

/// Converts Xray `downloadSettings` (`StreamConfig`) or Mihomo/Stash `download-settings`
/// into Mihomo (`use_sni_key = false` -> `servername`) or Stash (`use_sni_key = true` -> `sni`).
pub fn convert_xhttp_download_settings(
    val: &Value,
    use_sni_key: bool,
) -> Option<Map<String, Value>> {
    let map = val.as_object()?;
    let mut out = Map::new();

    if let Some(server) = map_first_str(map, &["server", "address"]) {
        out.insert("server".to_string(), json!(server));
    }
    if let Some(port) = map_first_i64(map, &["port"])
        && (1..=65535).contains(&port)
    {
        out.insert("port".to_string(), json!(port));
    }

    let xhttp_sub = map
        .get("xhttpSettings")
        .or_else(|| map.get("splithttpSettings"))
        .and_then(Value::as_object);
    let xhttp_extra = xhttp_sub
        .and_then(|x| x.get("extra"))
        .and_then(Value::as_object);

    if let Some(path) = xhttp_sub
        .and_then(|x| map_first_str(x, &["path"]))
        .or_else(|| map_first_str(map, &["path"]))
    {
        out.insert("path".to_string(), json!(path));
    }
    if let Some(host) = xhttp_sub
        .and_then(|x| map_first_str(x, &["host"]))
        .or_else(|| map_first_str(map, &["host"]))
    {
        out.insert("host".to_string(), json!(host));
    }
    if let Some(headers) = xhttp_sub
        .and_then(|x| x.get("headers"))
        .or_else(|| xhttp_extra.and_then(|e| e.get("headers")))
        .or_else(|| map.get("headers"))
        .and_then(sanitize_string_headers)
    {
        out.insert("headers".to_string(), Value::Object(headers));
    }
    if let Some(reuse_raw) = xhttp_sub
        .and_then(|x| map_first(x, &["xmux", "reuse-settings"]))
        .or_else(|| xhttp_extra.and_then(|e| map_first(e, &["xmux", "reuse-settings"])))
        .or_else(|| map_first(map, &["xmux", "reuse-settings"]))
        && let Some(reuse) = convert_xhttp_reuse_settings(reuse_raw)
    {
        out.insert("reuse-settings".to_string(), Value::Object(reuse));
    }

    let security = map
        .get("security")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let tls_sub = map
        .get("tlsSettings")
        .or_else(|| map.get("tls_settings"))
        .and_then(Value::as_object);
    let reality_sub = map
        .get("realitySettings")
        .or_else(|| map.get("reality_settings"))
        .and_then(Value::as_object);
    let reality_opts_sub = map.get("reality-opts").and_then(Value::as_object);
    let sni_key = if use_sni_key { "sni" } else { "servername" };

    if security.as_deref() == Some("reality") || reality_sub.is_some() || reality_opts_sub.is_some()
    {
        out.insert("tls".to_string(), json!(true));
        if let Some(sni) = reality_sub
            .and_then(|r| map_first_str(r, &["serverName", "server_name"]))
            .or_else(|| map_first_str(map, &["servername", "sni"]))
        {
            out.insert(sni_key.to_string(), json!(sni));
        }
        if let Some(fp) = reality_sub
            .and_then(|r| map_first_str(r, &["fingerprint"]))
            .or_else(|| map_first_str(map, &["client-fingerprint"]))
        {
            out.insert("client-fingerprint".to_string(), json!(fp));
        }
        let mut r_opts = Map::new();
        if let Some(pbk) = reality_sub
            .and_then(|r| map_first_str(r, &["publicKey", "public_key"]))
            .or_else(|| reality_opts_sub.and_then(|r| map_first_str(r, &["public-key"])))
        {
            r_opts.insert("public-key".to_string(), json!(pbk));
        }
        if let Some(sid) = reality_sub
            .and_then(|r| map_first_str(r, &["shortId", "short_id"]))
            .or_else(|| reality_opts_sub.and_then(|r| map_first_str(r, &["short-id"])))
        {
            r_opts.insert("short-id".to_string(), json!(sid));
        }
        let support_pq = reality_sub
            .and_then(|r| map_first_bool(r, &["support_x25519mlkem768", "support-x25519mlkem768"]))
            .or_else(|| {
                reality_opts_sub.and_then(|r| {
                    map_first_bool(r, &["support-x25519mlkem768", "support_x25519mlkem768"])
                })
            })
            .unwrap_or(false);
        if support_pq {
            r_opts.insert("support-x25519mlkem768".to_string(), json!(true));
        }
        if !r_opts.is_empty() {
            out.insert("reality-opts".to_string(), Value::Object(r_opts));
        }
    } else if security.as_deref() == Some("tls")
        || tls_sub.is_some()
        || map_first_bool(map, &["tls"]) == Some(true)
    {
        out.insert("tls".to_string(), json!(true));
        if let Some(sni) = tls_sub
            .and_then(|t| map_first_str(t, &["serverName", "server_name"]))
            .or_else(|| map_first_str(map, &["servername", "sni"]))
        {
            out.insert(sni_key.to_string(), json!(sni));
        }
        if let Some(insecure) = tls_sub
            .and_then(|t| map_first_bool(t, &["allowInsecure", "allow_insecure"]))
            .or_else(|| map_first_bool(map, &["skip-cert-verify"]))
        {
            out.insert("skip-cert-verify".to_string(), json!(insecure));
        }
        if let Some(fp) = tls_sub
            .and_then(|t| map_first_str(t, &["fingerprint"]))
            .or_else(|| map_first_str(map, &["client-fingerprint"]))
        {
            out.insert("client-fingerprint".to_string(), json!(fp));
        }
        if let Some(ech_opts) = convert_download_ech(map, tls_sub) {
            out.insert("ech-opts".to_string(), ech_opts);
        }
    } else if security.as_deref() == Some("none") || map_first_bool(map, &["tls"]) == Some(false) {
        out.insert("tls".to_string(), json!(false));
    }

    if let Some(alpn) = tls_sub
        .and_then(|t| t.get("alpn"))
        .or_else(|| map.get("alpn"))
        .and_then(|v| string_vec(v, ""))
    {
        out.insert("alpn".to_string(), json!(alpn));
    }

    // R8: never ship private material to subscribers — a pasted
    // server-side downloadSettings must not leak its private key
    // (or certificate) into every subscription.
    for key in ["fingerprint", "server-cert-fingerprint", "name-cert-verify"] {
        if let Some(v) = map_first_str(map, &[key]) {
            out.insert(key.to_string(), json!(v));
        }
    }

    if out.is_empty() { None } else { Some(out) }
}

/// Builds a complete Mihomo / Stash `xhttp-opts` mapping from Xray `network_settings` + `extra`.
pub fn build_clash_xhttp_opts(s: &Value, use_sni_for_download: bool) -> Map<String, Value> {
    let mut xhttp_opts = Map::new();
    if let Some(path) = json_str(s, "/network_settings/path") {
        xhttp_opts.insert("path".to_string(), json!(path));
    }
    if let Some(host) = extract_xhttp_host(s) {
        xhttp_opts.insert("host".to_string(), json!(host));
    }
    let mode = json_str(s, "/network_settings/mode");
    if let Some(m) = mode {
        xhttp_opts.insert("mode".to_string(), json!(m));
    }

    if let Some(Value::Object(extra_map)) = extract_xhttp_extra(s) {
        for (keys, dst) in [
            (&["noGRPCHeader", "no-grpc-header"][..], "no-grpc-header"),
            (
                &["xPaddingObfsMode", "x-padding-obfs-mode"][..],
                "x-padding-obfs-mode",
            ),
        ] {
            if let Some(b) = map_first_bool(extra_map, keys) {
                xhttp_opts.insert(dst.to_string(), json!(b));
            }
        }

        for (keys, dst) in [
            (&["xPaddingKey", "x-padding-key"][..], "x-padding-key"),
            (
                &["xPaddingHeader", "x-padding-header"][..],
                "x-padding-header",
            ),
            (
                &["xPaddingPlacement", "x-padding-placement"][..],
                "x-padding-placement",
            ),
            (
                &["xPaddingMethod", "x-padding-method"][..],
                "x-padding-method",
            ),
            (
                &["uplinkHTTPMethod", "uplink-http-method"][..],
                "uplink-http-method",
            ),
            (
                &[
                    "sessionIDPlacement",
                    "sessionPlacement",
                    "session-placement",
                ][..],
                "session-placement",
            ),
            (
                &["sessionIDKey", "sessionKey", "session-key"][..],
                "session-key",
            ),
            (
                &["sessionIDTable", "sessionTable", "session-table"][..],
                "session-table",
            ),
            (&["seqPlacement", "seq-placement"][..], "seq-placement"),
            (&["seqKey", "seq-key"][..], "seq-key"),
            (
                &["uplinkDataPlacement", "uplink-data-placement"][..],
                "uplink-data-placement",
            ),
            (&["uplinkDataKey", "uplink-data-key"][..], "uplink-data-key"),
        ] {
            if let Some(v) = map_first_str(extra_map, keys) {
                xhttp_opts.insert(dst.to_string(), json!(v));
            }
        }

        for (keys, dst) in [
            (&["xPaddingBytes", "x-padding-bytes"][..], "x-padding-bytes"),
            (
                &["sessionIDLength", "sessionLength", "session-length"][..],
                "session-length",
            ),
            (
                &["uplinkChunkSize", "uplink-chunk-size"][..],
                "uplink-chunk-size",
            ),
            (
                &["scMaxEachPostBytes", "sc-max-each-post-bytes"][..],
                "sc-max-each-post-bytes",
            ),
            (
                &["scMinPostsIntervalMs", "sc-min-posts-interval-ms"][..],
                "sc-min-posts-interval-ms",
            ),
        ] {
            if let Some(raw) = map_first(extra_map, keys)
                && let Some(range_str) = xray_range_to_string(raw)
            {
                xhttp_opts.insert(dst.to_string(), Value::String(range_str));
            }
        }

        if let Some(mut headers) = extra_map.get("headers").and_then(sanitize_string_headers) {
            headers.retain(|k, _| !k.trim().eq_ignore_ascii_case("host"));
            if !headers.is_empty() {
                xhttp_opts.insert("headers".to_string(), Value::Object(headers));
            }
        }

        if let Some(reuse_raw) = map_first(extra_map, &["xmux", "reuse-settings"])
            && let Some(reuse) = convert_xhttp_reuse_settings(reuse_raw)
        {
            xhttp_opts.insert("reuse-settings".to_string(), Value::Object(reuse));
        }

        if mode != Some("stream-one")
            && let Some(dl_raw) = map_first(extra_map, &["downloadSettings", "download-settings"])
            && let Some(dl) = convert_xhttp_download_settings(dl_raw, use_sni_for_download)
        {
            xhttp_opts.insert("download-settings".to_string(), Value::Object(dl));
        }
    }

    xhttp_opts
}

/// Round-5 U7: single-pass `$placeholder` substitution for line
/// templates. Sequential `str::replace` re-expanded placeholders
/// contained in node names/hosts inserted by earlier replacements.
pub fn replace_placeholders(template: &str, pairs: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        if let Some((key, value)) = pairs.iter().find(|(k, _)| tail.starts_with(k)) {
            out.push_str(value);
            rest = &tail[key.len()..];
        } else {
            out.push('$');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn php_query_encoding_preserves_order_duplicates_empty_and_unicode() {
    let pairs = [
        ("a +", "中🌍~".into()),
        ("a +", "&=%".into()),
        ("", String::new()),
    ];
    assert_eq!(
        build_query_rfc1738(&pairs),
        "a+%2B=%E4%B8%AD%F0%9F%8C%8D%7E&a+%2B=%26%3D%25&="
    );
    assert_eq!(
        build_query_rfc3986(&pairs),
        "a%20%2B=%E4%B8%AD%F0%9F%8C%8D~&a%20%2B=%26%3D%25&="
    );
    assert!(build_query_rfc3986(&[]).is_empty());
    for byte in 0..=127u8 {
        let ch = char::from(byte).to_string();
        let encoded = if byte.is_ascii_alphanumeric() || b"-_.".contains(&byte) {
            ch.clone()
        } else {
            format!("%{byte:02X}")
        };
        assert_eq!(
            form_urlencode(&ch),
            if byte == b' ' { "+" } else { &encoded }
        );
        assert_eq!(
            raw_urlencode(&ch),
            if byte == b'~' { "~" } else { &encoded }
        );
    }
}

#[cfg(test)]
mod round16_tests {
    use super::*;

    #[test]
    fn round16_xhttp_host_trim_sanitize() {
        // D16-P2-3: " Host " must be dropped like "host", and
        // surviving keys are stored trimmed.
        let val = serde_json::json!({
            " Host ": "evil.example.com",
            "HOST": "evil2.example.com",
            " X-Custom ": " v ",
        });
        let out = sanitize_string_headers(&val).expect("one header survives");
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out.get("X-Custom").and_then(Value::as_str), Some("v"));
        assert!(!out.keys().any(|k| k.trim().eq_ignore_ascii_case("host")));
    }
}
