pub mod clash;
pub mod clash_meta;
pub mod general;
pub mod helpers;
pub mod loon;
pub mod quantumult_x;
pub mod shadowrocket;
pub mod shadowsocks;
pub mod sing_box;
pub mod stash;
pub mod surfboard;
pub mod surge;
pub mod templates;

use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::helpers::{
    b64_std, compare_versions, derive_node_password, format_date_ymd, is_tcp_http_camo,
    is_vless_pq_encryption, json_bool, json_i64, json_str, raw_urlencode,
    subscription_userinfo_value, traffic_convert,
};

pub type ContentType = String;
pub type ResponseHeaders = BTreeMap<String, String>;

/// All 11 supported client subscription output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientProtocolFlag {
    Clash,
    ClashMeta,
    SingBox,
    Surge,
    QuantumultX,
    Shadowrocket,
    Loon,
    Stash,
    Surfboard,
    Shadowsocks,
    General,
}

/// Pure function error type for subscription rendering.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("subscription template parse failed: {0}")]
    TemplateParse(String),
    #[error("subscription serialization failed: {0}")]
    Serialize(String),
    #[error("invalid node configuration: {0}")]
    InvalidNode(String),
}

/// Optional per-protocol template overrides (from `v2_subscribe_templates`).
/// When `None`, the compile-time embedded templates in `rust-xboard/rules/*` are used.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TemplateOverrides {
    pub clash: Option<String>,
    pub clashmeta: Option<String>,
    pub stash: Option<String>,
    pub singbox: Option<String>,
    pub surge: Option<String>,
    pub surfboard: Option<String>,
}

/// User subscription metadata and site rendering options (100% I/O-free).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSubscriptionInfo {
    pub uuid: String,
    pub token: String,
    /// Uploaded traffic in bytes (`i64`, never floating-point).
    pub upload_bytes: i64,
    /// Downloaded traffic in bytes (`i64`, never floating-point).
    pub download_bytes: i64,
    /// Total traffic quota in bytes (`i64`, never floating-point).
    pub total_bytes: i64,
    /// Expiration Unix timestamp in seconds (`None` = permanent / `长期有效`).
    pub expired_at: Option<i64>,
    /// Remaining days until next traffic reset (`距离下次重置剩余：N 天`).
    pub reset_day: Option<i32>,
    /// Panel display name (`app_name`, default `"XBoard"`).
    pub app_name: String,
    /// Panel website URL (`app_url`).
    pub app_url: Option<String>,
    /// Full subscription URL (`$subs_link` in Surge/Surfboard). Auto-built if `None`.
    pub subscribe_url: Option<String>,
    /// Request `Host` domain (`$subs_domain` / `DOMAIN,{host},DIRECT`).
    pub subscribe_domain: Option<String>,
    /// Whether to prepend remaining traffic / reset day / expiry virtual nodes (`show_info_to_server_enable`).
    pub show_info_to_server: bool,
    /// Whether to prepend `[vless]` / `[Hy2]` protocol prefixes (`show_protocol_to_server_enable`).
    pub show_protocol_to_server: bool,
    /// Optional `?types=vless|hysteria` filter string.
    pub types_filter: Option<String>,
    /// Optional `?filter=HK|SG` keyword filter string (`<= 20` chars).
    pub keywords_filter: Option<String>,
    /// Optional custom template overrides.
    pub custom_templates: TemplateOverrides,
}

impl Default for UserSubscriptionInfo {
    fn default() -> Self {
        Self {
            uuid: "00000000-0000-0000-0000-000000000000".to_string(),
            token: "00000000000000000000000000000000".to_string(),
            upload_bytes: 0,
            download_bytes: 0,
            total_bytes: 0,
            expired_at: None,
            reset_day: None,
            app_name: "XBoard".to_string(),
            app_url: None,
            subscribe_url: None,
            subscribe_domain: None,
            show_info_to_server: false,
            show_protocol_to_server: false,
            types_filter: None,
            keywords_filter: None,
            custom_templates: TemplateOverrides::default(),
        }
    }
}

impl UserSubscriptionInfo {
    pub fn resolved_subscribe_url(&self) -> String {
        if let Some(ref url) = self.subscribe_url
            && !url.trim().is_empty()
        {
            return url.clone();
        }
        if let Some(ref domain) = self.subscribe_domain
            && !domain.trim().is_empty()
        {
            return format!("https://{}/s/{}", domain.trim(), self.token);
        }
        if let Some(ref app_url) = self.app_url
            && !app_url.trim().is_empty()
        {
            return format!("{}/s/{}", app_url.trim_end_matches('/'), self.token);
        }
        format!("https://localhost/s/{}", self.token)
    }
}

/// Pure in-memory node configuration input for subscription rendering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub id: i64,
    pub name: String,
    /// Server protocol (`shadowsocks`, `vmess`, `vless`, `trojan`, `hysteria`, `tuic`, `anytls`, `socks`, `naive`, `http`, `mieru`).
    pub node_type: String,
    pub host: String,
    /// Resolved client connection port.
    pub port: u16,
    /// Optional port-hopping range (e.g. `"20000-30000"`).
    pub ports: Option<String>,
    /// Optional pre-computed server password. If `None`, automatically derived (including SS2022 `{serverKey}:{userKey}`).
    pub password: Option<String>,
    /// Node (or parent node) creation Unix timestamp in seconds, used for SS2022 `serverKey` derivation.
    pub created_at: i64,
    /// Node tags used by `?filter=` keyword matching.
    pub tags: Vec<String>,
    /// Protocol-specific JSON settings (`v2_server.protocol_settings`).
    pub protocol_settings: Value,
}

impl NodeConfig {
    /// Resolves the password for `user_uuid`, honoring explicit `self.password` if set
    /// or computing SS2022 `{serverKey}:{userKey}` / `user_uuid` automatically.
    pub fn resolved_password(&self, user_uuid: &str) -> String {
        if let Some(ref pw) = self.password
            && !pw.is_empty()
        {
            return pw.clone();
        }
        let cipher = json_str(&self.protocol_settings, "/cipher");
        derive_node_password(&self.node_type, cipher, self.created_at, user_uuid)
    }
}

/// Input selector: either a raw `User-Agent` / `?flag=` string or an explicit `ClientProtocolFlag`.
#[derive(Debug, Clone)]
pub enum UserAgentOrFlag {
    Raw(String),
    Protocol(ClientProtocolFlag),
}

impl From<&str> for UserAgentOrFlag {
    fn from(value: &str) -> Self {
        Self::Raw(value.to_string())
    }
}

impl From<String> for UserAgentOrFlag {
    fn from(value: String) -> Self {
        Self::Raw(value)
    }
}

impl From<&String> for UserAgentOrFlag {
    fn from(value: &String) -> Self {
        Self::Raw(value.clone())
    }
}

impl From<ClientProtocolFlag> for UserAgentOrFlag {
    fn from(value: ClientProtocolFlag) -> Self {
        Self::Protocol(value)
    }
}

/// Parsed client identity and version extracted from `UserAgentOrFlag`.
#[derive(Debug, Clone)]
pub struct ClientInfo {
    pub protocol: ClientProtocolFlag,
    pub raw_flag: String,
    pub name: Option<String>,
    pub version: Option<String>,
}

/// Structured output produced by a subscription renderer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenderedSubscription {
    pub protocol: ClientProtocolFlag,
    pub content_type: ContentType,
    pub headers: ResponseHeaders,
    pub body: String,
}

impl RenderedSubscription {
    pub fn into_tuple(self) -> (ContentType, ResponseHeaders, String) {
        (self.content_type, self.headers, self.body)
    }
}

pub const VALID_SERVER_TYPES: &[&str] = &[
    "hysteria",
    "vless",
    "trojan",
    "vmess",
    "tuic",
    "shadowsocks",
    "anytls",
    "socks",
    "naive",
    "http",
    "mieru",
];

/// Normalizes server protocol aliases (`v2ray -> vmess`, `hysteria2 -> hysteria`).
pub fn normalize_server_type(raw: &str) -> String {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "v2ray" => "vmess".to_string(),
        "hysteria2" => "hysteria".to_string(),
        _ => normalized,
    }
}

// =============================================================================
// Top-Level Pure Subscription Rendering Engine
// =============================================================================

/// Pure, I/O-free subscription rendering engine returning `(ContentType, ResponseHeaders, BodyString)`.
pub fn render_subscription(
    user: &UserSubscriptionInfo,
    nodes: Vec<NodeConfig>,
    ua_or_flag: impl Into<UserAgentOrFlag>,
) -> Result<(ContentType, ResponseHeaders, String), ProtocolError> {
    render_subscription_structured(user, nodes, ua_or_flag).map(RenderedSubscription::into_tuple)
}

/// Computes exact `(ContentType, ResponseHeaders)` for a subscription request (e.g. `HEAD`)
/// without loading/filtering proxy nodes, parsing templates, or serializing the response body.
pub fn render_subscription_headers(
    user: &UserSubscriptionInfo,
    ua_or_flag: impl Into<UserAgentOrFlag>,
) -> (ContentType, ResponseHeaders) {
    let client = resolve_client_info(ua_or_flag.into());
    let mut headers = BTreeMap::new();
    let userinfo = subscription_userinfo_value(
        user.upload_bytes,
        user.download_bytes,
        user.total_bytes,
        user.expired_at,
    );

    let content_type = match client.protocol {
        ClientProtocolFlag::Clash => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            headers.insert("profile-update-interval".to_string(), "24".to_string());
            headers.insert(
                "content-disposition".to_string(),
                format!(
                    "attachment;filename*=UTF-8''{}",
                    raw_urlencode(&user.app_name)
                ),
            );
            if let Some(ref app_url) = user.app_url
                && !app_url.trim().is_empty()
            {
                headers.insert("profile-web-page-url".to_string(), app_url.clone());
            }
            "text/yaml"
        }
        ClientProtocolFlag::ClashMeta | ClientProtocolFlag::Stash => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            headers.insert("profile-update-interval".to_string(), "24".to_string());
            headers.insert(
                "content-disposition".to_string(),
                format!(
                    "attachment;filename*=UTF-8''{}",
                    raw_urlencode(&user.app_name)
                ),
            );
            "text/yaml"
        }
        ClientProtocolFlag::SingBox => {
            headers.insert(
                "profile-title".to_string(),
                format!("base64:{}", b64_std(user.app_name.as_bytes())),
            );
            headers.insert("subscription-userinfo".to_string(), userinfo);
            headers.insert("profile-update-interval".to_string(), "24".to_string());
            "application/json"
        }
        ClientProtocolFlag::Surge => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            headers.insert(
                "content-disposition".to_string(),
                format!(
                    "attachment;filename*=UTF-8''{}.conf",
                    raw_urlencode(&user.app_name)
                ),
            );
            "application/octet-stream"
        }
        ClientProtocolFlag::Surfboard => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            headers.insert(
                "content-disposition".to_string(),
                format!(
                    "attachment;filename*=UTF-8''{}.conf",
                    raw_urlencode(&user.app_name)
                ),
            );
            "text/plain"
        }
        ClientProtocolFlag::Shadowsocks => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            "application/json"
        }
        ClientProtocolFlag::QuantumultX
        | ClientProtocolFlag::Shadowrocket
        | ClientProtocolFlag::Loon
        | ClientProtocolFlag::General => {
            headers.insert("subscription-userinfo".to_string(), userinfo);
            "text/plain"
        }
    };

    (content_type.to_string(), headers)
}

/// Pure, I/O-free subscription rendering engine returning [`RenderedSubscription`].
pub fn render_subscription_structured(
    user: &UserSubscriptionInfo,
    nodes: Vec<NodeConfig>,
    ua_or_flag: impl Into<UserAgentOrFlag>,
) -> Result<RenderedSubscription, ProtocolError> {
    let client = resolve_client_info(ua_or_flag.into());
    let prepared_nodes = prepare_nodes_for_client(user, nodes, &client);

    match client.protocol {
        ClientProtocolFlag::Clash => clash::render_clash(user, &prepared_nodes),
        ClientProtocolFlag::ClashMeta => clash_meta::render_clash_meta(user, &prepared_nodes),
        ClientProtocolFlag::SingBox => sing_box::render_sing_box(user, &prepared_nodes, &client),
        ClientProtocolFlag::Surge => surge::render_surge(user, &prepared_nodes),
        ClientProtocolFlag::QuantumultX => quantumult_x::render_quantumult_x(user, &prepared_nodes),
        ClientProtocolFlag::Shadowrocket => {
            shadowrocket::render_shadowrocket(user, &prepared_nodes)
        }
        ClientProtocolFlag::Loon => loon::render_loon(user, &prepared_nodes),
        ClientProtocolFlag::Stash => stash::render_stash(user, &prepared_nodes),
        ClientProtocolFlag::Surfboard => surfboard::render_surfboard(user, &prepared_nodes),
        ClientProtocolFlag::Shadowsocks => {
            shadowsocks::render_shadowsocks_sip008(user, &prepared_nodes)
        }
        ClientProtocolFlag::General => general::render_general(user, &prepared_nodes),
    }
}

// =============================================================================
// Client Flag & Version Resolution (`ProtocolManager` + `ClientController::getClientInfo`)
// =============================================================================

const PROTOCOL_FLAG_TABLE: &[(ClientProtocolFlag, &[&str])] = &[
    // Ordered in reverse alphabetical class order matching `ProtocolManager::matchProtocolClassName`
    (ClientProtocolFlag::Surge, &["surge"]),
    (ClientProtocolFlag::Surfboard, &["surfboard"]),
    (ClientProtocolFlag::Stash, &["stash"]),
    (
        ClientProtocolFlag::SingBox,
        &["sing-box", "singbox", "hiddify", "sfm"],
    ),
    (ClientProtocolFlag::Shadowsocks, &["shadowsocks"]),
    (ClientProtocolFlag::Shadowrocket, &["shadowrocket"]),
    (
        ClientProtocolFlag::QuantumultX,
        &["quantumult%20x", "quantumult-x", "quantumult x"],
    ),
    (ClientProtocolFlag::Loon, &["loon"]),
    (
        ClientProtocolFlag::General,
        &[
            "general", "v2rayn", "v2rayng", "passwall", "ssrplus", "sagernet",
        ],
    ),
    (
        ClientProtocolFlag::ClashMeta,
        &[
            "clashmetaforandroid",
            "clashmeta",
            "mihomo",
            "nekobox",
            "flclash",
            "verge",
            "meta",
        ],
    ),
    (ClientProtocolFlag::Clash, &["clash"]),
];

/// L36: flag match with word-ish boundaries so short flags (`meta`,
/// `loon`, `sfm`) don't fire inside unrelated words (`metadata`,
/// `balloon`). Boundary = start/end or a non-alphanumeric byte; flags
/// containing separators (e.g. `quantumult x`) match as-is.
fn flag_matches(lower: &str, flag: &str) -> bool {
    // Short flags (meta/loon/sfm) need word boundaries so "metadata" /
    // "balloon" don't match; longer client names legitimately concatenate
    // (ClashForWindows, HiddifyNext) and keep substring matching.
    if flag.len() > 4 || flag.chars().any(|c| !c.is_ascii_alphanumeric()) {
        return lower.contains(flag);
    }
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(flag) {
        let start = from + pos;
        let end = start + flag.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

pub fn resolve_client_info(input: UserAgentOrFlag) -> ClientInfo {
    match input {
        UserAgentOrFlag::Protocol(protocol) => ClientInfo {
            protocol,
            raw_flag: String::new(),
            name: Some(default_client_name(protocol).to_string()),
            version: None,
        },
        UserAgentOrFlag::Raw(raw) => {
            let lower = raw.to_ascii_lowercase();
            let mut matched_protocol = ClientProtocolFlag::General;
            for &(proto, flags) in PROTOCOL_FLAG_TABLE {
                if flags.iter().any(|f| flag_matches(&lower, f)) {
                    matched_protocol = proto;
                    break;
                }
            }

            let mut client_name: Option<String> = None;
            let mut client_version: Option<String> = None;

            static GENERIC_CLIENT_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
                RegexBuilder::new(r"([a-z0-9\-_]+)[/\s]+v?([0-9]+(?:\.[0-9]+){0,2})")
                    .build()
                    .expect("static client version regex must compile")
            });
            static FALLBACK_SLASH_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
                RegexBuilder::new(r"/v?(\d+(?:\.\d+){0,2})")
                    .build()
                    .expect("static fallback version regex must compile")
            });
            static SORTED_FLAG_MATCHERS: LazyLock<Vec<(&'static str, Regex)>> =
                LazyLock::new(|| {
                    let mut flags: Vec<&'static str> = PROTOCOL_FLAG_TABLE
                        .iter()
                        .flat_map(|(_, list)| list.iter().copied())
                        .collect();
                    flags.sort_by_key(|b| std::cmp::Reverse(b.len()));
                    flags
                        .into_iter()
                        .map(|flag| {
                            let escaped = regex::escape(flag);
                            let pat = format!(r"{escaped}[/\s]+v?([0-9]+(?:\.[0-9]+){{0,2}})");
                            let re = RegexBuilder::new(&pat)
                                .case_insensitive(true)
                                .build()
                                .expect("static flag version regex must compile");
                            (flag, re)
                        })
                        .collect()
                });

            if let Some(caps) = GENERIC_CLIENT_VER_RE.captures(&lower) {
                let potential = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let ver = caps.get(2).map(|m| m.as_str().to_string());
                if SORTED_FLAG_MATCHERS.iter().any(|(f, _)| *f == potential) {
                    client_name = Some(potential.to_string());
                    client_version = ver;
                }
            }

            if client_name.is_none() {
                for (flag_name, flag_re) in SORTED_FLAG_MATCHERS.iter() {
                    if flag_matches(&lower, flag_name) {
                        client_name = Some((*flag_name).to_string());
                        if client_version.is_none()
                            && let Some(caps) = flag_re.captures(&lower)
                            && let Some(m) = caps.get(1)
                        {
                            client_version = Some(m.as_str().to_string());
                        }
                        break;
                    }
                }
            }

            if client_version.is_none()
                && let Some(caps) = FALLBACK_SLASH_VER_RE.captures(&lower)
                && let Some(m) = caps.get(1)
            {
                client_version = Some(m.as_str().to_string());
            }

            ClientInfo {
                protocol: matched_protocol,
                raw_flag: lower,
                name: client_name,
                version: client_version,
            }
        }
    }
}

fn default_client_name(protocol: ClientProtocolFlag) -> &'static str {
    match protocol {
        ClientProtocolFlag::Clash => "clash",
        ClientProtocolFlag::ClashMeta => "meta",
        ClientProtocolFlag::SingBox => "sing-box",
        ClientProtocolFlag::Surge => "surge",
        ClientProtocolFlag::QuantumultX => "quantumult-x",
        ClientProtocolFlag::Shadowrocket => "shadowrocket",
        ClientProtocolFlag::Loon => "loon",
        ClientProtocolFlag::Stash => "stash",
        ClientProtocolFlag::Surfboard => "surfboard",
        ClientProtocolFlag::Shadowsocks => "shadowsocks",
        ClientProtocolFlag::General => "general",
    }
}

// =============================================================================
// Pre-filtering, Virtual Info Nodes, Prefixing & Version Compatibility
// =============================================================================

fn prepare_nodes_for_client(
    user: &UserSubscriptionInfo,
    raw_nodes: Vec<NodeConfig>,
    client: &ClientInfo,
) -> Vec<NodeConfig> {
    let total_before = raw_nodes.len();
    let allowed_types = parse_requested_types(user.types_filter.as_deref());
    let keywords = parse_filter_keywords(user.keywords_filter.as_deref());
    let mut filtered = raw_nodes;
    filtered.retain_mut(|node| {
        if !allowed_types.contains(&node.node_type.as_str()) {
            node.node_type = normalize_server_type(&node.node_type);
            if !allowed_types.contains(&node.node_type.as_str()) {
                return false;
            }
        }
        if !keywords.is_empty() {
            let name = node.name.to_lowercase();
            if !keywords
                .iter()
                .any(|(kw, lower)| name.contains(lower) || node.tags.iter().any(|tag| tag == kw))
            {
                return false;
            }
        }
        is_node_compatible_with_client(node, client)
    });
    let reject_count = total_before.saturating_sub(filtered.len());
    prepend_virtual_info_nodes(&mut filtered, user, reject_count, client.protocol);

    if user.show_protocol_to_server {
        for node in &mut filtered {
            node.name = prefixed_server_name(node);
        }
    }

    // L36 + R8: same-name nodes break name-keyed clients; also avoid
    // reserved names (proxy groups / built-ins / app name) and loop
    // the suffix until unused (a real node may already be "A (2)").
    let reserved = [
        "DIRECT",
        "REJECT",
        "REJECT-DROP",
        "PASS",
        "COMPATIBLE",
        "GLOBAL",
        "自动选择",
        "direct",
        "block",
        "dns-out",
        user.app_name.as_str(),
    ];
    // Names never leave the map, so a suffix already tried can never become free.
    // Borrow the final names in place, including generated and reserved ones.
    let mut next_suffix = HashMap::with_capacity(filtered.len() + reserved.len());
    next_suffix.extend(reserved.into_iter().map(|name| (name, Cell::new(2usize))));
    // Round-5 U7: line clients sanitize names at render; dedupe on
    // the sanitized form so names differing only by `= # [],;`
    // cannot collide (or become empty) after sanitization.
    let line_client = matches!(
        client.protocol,
        ClientProtocolFlag::Loon
            | ClientProtocolFlag::Surge
            | ClientProtocolFlag::Surfboard
            | ClientProtocolFlag::QuantumultX
    );
    for node in &mut filtered {
        if line_client {
            node.name = crate::helpers::sanitize_conf_name(&node.name);
        }
        if node.name.trim().is_empty() {
            node.name = "节点".to_string();
        }
        if let Some(start) = next_suffix.get(node.name.as_str()) {
            let mut n = start.get();
            loop {
                let candidate = format!("{} ({n})", node.name);
                n += 1;
                if !next_suffix.contains_key(candidate.as_str()) {
                    start.set(n);
                    node.name = candidate;
                    break;
                }
            }
        }
        next_suffix.insert(node.name.as_str(), Cell::new(2));
    }

    filtered
}

fn parse_requested_types(input: Option<&str>) -> Cow<'static, [&'static str]> {
    let Some(input) = input.filter(|s| !s.is_empty()) else {
        return Cow::Borrowed(VALID_SERVER_TYPES);
    };
    let mut types = Vec::new();
    for raw in input.split(['|', ',', '｜']) {
        let normalized = normalize_server_type(raw);
        if let Some(&ty) = VALID_SERVER_TYPES.iter().find(|&&ty| ty == normalized)
            && !types.contains(&ty)
        {
            types.push(ty);
        }
    }
    // Empty, "all" and entirely unknown filters all select every supported type.
    if types.is_empty() {
        Cow::Borrowed(VALID_SERVER_TYPES)
    } else {
        Cow::Owned(types)
    }
}

fn parse_filter_keywords(input: Option<&str>) -> Vec<(&str, String)> {
    let s = input.unwrap_or_default().trim();
    if s.chars().count() > 20 {
        return Vec::new();
    }
    s.split(['|', ',', '｜'])
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| (k, k.to_lowercase()))
        .collect()
}

/// Clones a base node to inject `过滤掉N条线路`, `剩余流量`, `距离下次重置剩余`, and `套餐到期` virtual nodes.
fn prepend_virtual_info_nodes(
    nodes: &mut Vec<NodeConfig>,
    user: &UserSubscriptionInfo,
    reject_count: usize,
    protocol: ClientProtocolFlag,
) {
    if nodes.is_empty() || (!user.show_info_to_server && reject_count == 0) {
        return;
    }

    // Prefer cloning the first node supported by `protocol` so virtual info nodes aren't dropped
    // when `nodes[0]` is a protocol unsupported by legacy clients (e.g. VLESS on Classic Clash).
    let allowed = allowed_protocols_for(protocol);
    let template_node = nodes
        .iter()
        .find(|n| {
            allowed.contains(&n.node_type.as_str())
                && !(matches!(
                    protocol,
                    ClientProtocolFlag::Clash | ClientProtocolFlag::Shadowsocks
                ) && n.node_type == "shadowsocks"
                    && json_str(&n.protocol_settings, "/cipher")
                        .is_some_and(|c| c.starts_with("2022-")))
        })
        .cloned()
        .unwrap_or_else(|| nodes[0].clone());

    let mut info_nodes = Vec::new();

    if user.show_info_to_server {
        let used = user.upload_bytes.saturating_add(user.download_bytes);
        let remaining = traffic_convert(user.total_bytes.saturating_sub(used));

        let mut remain_node = template_node.clone();
        remain_node.name = format!("剩余流量：{remaining}");
        info_nodes.push(remain_node);

        if let Some(days) = user.reset_day
            && days > 0
        {
            let mut reset_node = template_node.clone();
            reset_node.name = format!("距离下次重置剩余：{days} 天");
            info_nodes.push(reset_node);
        }

        let expired_date = match user.expired_at {
            Some(ts) if ts > 0 => format_date_ymd(ts),
            _ => "长期有效".to_string(),
        };
        let mut expire_node = template_node.clone();
        expire_node.name = format!("套餐到期：{expired_date}");
        info_nodes.push(expire_node);
    }

    if reject_count > 0 {
        let mut reject_node = template_node;
        reject_node.name = format!("过滤掉{reject_count}条线路");
        info_nodes.push(reject_node);
    }

    if !info_nodes.is_empty() {
        info_nodes.append(nodes);
        *nodes = info_nodes;
    }
}

fn prefixed_server_name(node: &NodeConfig) -> String {
    let prefix = match node.node_type.as_str() {
        "hysteria" => match json_i64(&node.protocol_settings, "/version").unwrap_or(2) {
            2 => "[Hy2]",
            1 => "[Hy]",
            _ => "",
        },
        "vless" => "[vless]",
        "shadowsocks" => "[ss]",
        "vmess" => "[vmess]",
        "trojan" => "[trojan]",
        "tuic" => "[tuic]",
        "socks" => "[socks]",
        "anytls" => "[anytls]",
        _ => "",
    };
    format!("{prefix}{}", node.name)
}

fn allowed_protocols_for(protocol: ClientProtocolFlag) -> &'static [&'static str] {
    match protocol {
        ClientProtocolFlag::Clash => &["shadowsocks", "vmess", "trojan", "socks", "http"],
        ClientProtocolFlag::ClashMeta => &[
            "shadowsocks",
            "vmess",
            "trojan",
            "vless",
            "hysteria",
            "tuic",
            "anytls",
            "socks",
            "http",
            "mieru",
        ],
        ClientProtocolFlag::SingBox => &[
            "shadowsocks",
            "trojan",
            "vmess",
            "vless",
            "hysteria",
            "tuic",
            "anytls",
            "socks",
            "http",
        ],
        ClientProtocolFlag::Surge => &[
            "shadowsocks",
            "vmess",
            "trojan",
            "hysteria",
            "anytls",
            "socks",
            "http",
        ],
        ClientProtocolFlag::QuantumultX => &[
            "shadowsocks",
            "vmess",
            "vless",
            "trojan",
            "anytls",
            "socks",
            "http",
        ],
        ClientProtocolFlag::Shadowrocket => &[
            "shadowsocks",
            "vmess",
            "vless",
            "trojan",
            "hysteria",
            "tuic",
            "anytls",
            "socks",
        ],
        ClientProtocolFlag::Loon => &[
            "shadowsocks",
            "vmess",
            "trojan",
            "hysteria",
            "vless",
            "anytls",
        ],
        ClientProtocolFlag::Stash => &[
            "shadowsocks",
            "vmess",
            "vless",
            "hysteria",
            "trojan",
            "tuic",
            "anytls",
            "socks",
            "http",
        ],
        ClientProtocolFlag::Surfboard => &["shadowsocks", "vmess", "trojan", "anytls"],
        ClientProtocolFlag::Shadowsocks => &["shadowsocks"],
        ClientProtocolFlag::General => &[
            "vmess",
            "vless",
            "shadowsocks",
            "trojan",
            "hysteria",
            "anytls",
            "socks",
            "tuic",
            "http",
        ],
    }
}

/// Evaluates `allowedProtocols`, global `*` compatibility rules, and version-gated requirements
/// matching `AbstractProtocol::filterServersByVersion`.
fn is_build_number(ver: &str) -> bool {
    !ver.is_empty() && ver.chars().all(|c| c.is_ascii_digit())
}

fn is_node_compatible_with_client(node: &NodeConfig, client: &ClientInfo) -> bool {
    let t = node.node_type.as_str();
    if !allowed_protocols_for(client.protocol).contains(&t) {
        return false;
    }

    let s = &node.protocol_settings;
    let net = json_str(s, "/network");
    let tls_mode = json_i64(s, "/tls").unwrap_or(0);
    let hy_ver = json_i64(s, "/version").unwrap_or(2);

    // R8: no renderer emits REALITY for VMess — exclude instead of
    // silently downgrading to ordinary TLS (unconnectable node).
    if t == "vmess" && tls_mode == 2 {
        return false;
    }
    // R8 + round-5 U4: Trojan REALITY builders exist only where
    // verified (Stash gate already excludes; Clash/Surge/Surfboard
    // builders silently downgraded REALITY to plain TLS). Exclude
    // at the gate so reject_count reflects it.
    if matches!(
        client.protocol,
        ClientProtocolFlag::Loon
            | ClientProtocolFlag::Clash
            | ClientProtocolFlag::Surge
            | ClientProtocolFlag::Surfboard
    ) && t == "trojan"
        && tls_mode == 2
    {
        return false;
    }
    // Round-5 U4: Loon/Surge builders return empty for Hy1; exclude
    // at the gate instead of silently vanishing from the sub.
    if matches!(
        client.protocol,
        ClientProtocolFlag::Loon | ClientProtocolFlag::Surge
    ) && t == "hysteria"
        && hy_ver != 2
    {
        return false;
    }
    // R8: transport whitelist per renderer — anything the builder
    // has no arm for would be silently emitted as bare TCP.
    if matches!(t, "vmess" | "vless" | "trojan") {
        let n = net.unwrap_or("tcp");
        let supported: &[&str] = match (client.protocol, t) {
            (ClientProtocolFlag::Clash, _) => &["tcp", "ws", "grpc"],
            (ClientProtocolFlag::Stash, "vmess") => &["tcp", "ws", "grpc", "h2"],
            (ClientProtocolFlag::Stash, "vless") => &["tcp", "ws", "grpc", "h2", "xhttp"],
            (ClientProtocolFlag::Stash, "trojan") => &["tcp", "ws", "grpc", "h2"],
            (ClientProtocolFlag::Surge | ClientProtocolFlag::Surfboard, _) => &["tcp", "ws"],
            (ClientProtocolFlag::Loon, _) => &["tcp", "ws", "grpc", "h2", "httpupgrade", "xhttp"],
            (ClientProtocolFlag::Shadowrocket, "vmess") => {
                &["tcp", "ws", "grpc", "h2", "httpupgrade", "xhttp", "kcp"]
            }
            (ClientProtocolFlag::Shadowrocket, "vless") => {
                &["tcp", "ws", "grpc", "h2", "httpupgrade", "xhttp", "kcp"]
            }
            (ClientProtocolFlag::SingBox, _) => {
                &["tcp", "ws", "grpc", "h2", "http", "httpupgrade", "quic"]
            }
            (ClientProtocolFlag::General, _) => &[
                "tcp",
                "ws",
                "grpc",
                "h2",
                "httpupgrade",
                "xhttp",
                "kcp",
                "quic",
            ],
            _ => &[],
        };
        if !supported.is_empty() && !supported.contains(&n) {
            return false;
        }
    }

    // 1. Global rules (apply regardless of client version)
    match client.protocol {
        ClientProtocolFlag::ClashMeta => match t {
            "vless" => {
                let n = net.unwrap_or("tcp");
                if !matches!(
                    n,
                    "tcp" | "ws" | "grpc" | "http" | "h2" | "httpupgrade" | "xhttp"
                ) {
                    return false;
                }
            }
            "vmess" => {
                let n = net.unwrap_or("tcp");
                if !matches!(n, "tcp" | "ws" | "grpc" | "http" | "h2" | "httpupgrade") {
                    return false;
                }
            }
            "trojan" => {
                let n = net.unwrap_or("tcp");
                if !matches!(n, "tcp" | "ws" | "grpc" | "h2" | "httpupgrade") {
                    return false;
                }
            }
            _ => {}
        },
        ClientProtocolFlag::Stash => {
            if t == "trojan" && tls_mode == 2 {
                return false;
            }
            if t == "vmess" && net == Some("httpupgrade") {
                return false;
            }
        }
        ClientProtocolFlag::SingBox => {
            if matches!(t, "vless" | "vmess" | "trojan") && net == Some("xhttp") {
                return false;
            }
            // F-03: sing-box has no `encryption` field for VLESS at all (its
            // `VLESSOutboundOptions` carries no ML-KEM option), so a PQ node must be
            // excluded rather than emitted as a plain node that can never connect.
            if t == "vless" && is_vless_pq_encryption(s) {
                return false;
            }
        }
        ClientProtocolFlag::QuantumultX => {
            // F-04: Quantumult X likewise has no VLESS encryption support; exclude
            // PQ nodes instead of emitting them without their encryption.
            if t == "vless" && is_vless_pq_encryption(s) {
                return false;
            }
            // D-34 + R-L1: QX has no verified grpc/h2/xhttp/http/httpupgrade
            // syntax — `apply_transport_settings` silently drops every
            // other network, so such a node would be emitted as a bare
            // TCP/TLS line that can never connect. Whitelist the two
            // networks QX is known to render (tcp/ws) instead of
            // blacklisting the ones found so far, so a future unknown
            // network fails safe too. (T-2 was never verified live: no
            // http/httpupgrade node was confirmed in production, but the
            // exclusion is defensive either way.)
            if matches!(t, "vless" | "vmess" | "trojan")
                && !matches!(net.unwrap_or("tcp"), "tcp" | "ws")
            {
                return false;
            }
        }
        ClientProtocolFlag::Surge | ClientProtocolFlag::Surfboard => {
            // F-M1: Surge/Surfboard have no verified TCP+HTTP syntax for
            // VMess/Trojan at all, so such a node must be excluded rather
            // than emitted as a bare line that can never connect. (The
            // builders do the same for direct render callers; this gate
            // covers the structured render path. Follows the F-03/F-04
            // PQ-VLESS exclusion precedent.)
            if matches!(t, "vmess" | "trojan") && is_tcp_http_camo(s) {
                return false;
            }
        }
        ClientProtocolFlag::Shadowrocket => {
            // F-09: `xhttp` stays in the Trojan whitelist even though PHP's whitelist
            // excludes it. PHP's own `buildTrojan` has a working XHTTP arm, so the
            // original is internally inconsistent, and Shadowrocket 2.2.82+ documents
            // XHTTP support (incl. parsing xhttp options into obfsParam in 2.2.86).
            // Dropping it would withhold usable nodes; a live import on an older
            // Shadowrocket is still needed to confirm the floor version.
            if t == "trojan"
                && let Some(n) = net
                && !matches!(n, "tcp" | "ws" | "grpc" | "h2" | "httpupgrade" | "xhttp")
            {
                return false;
            }
        }
        _ => {}
    }

    // 2. Client-version-specific rules (only enforced when a version string was extracted)
    let Some(ref ver) = client.version else {
        return true;
    };
    let cname = client.name.as_deref().unwrap_or("");
    let lt = |min_ver: &str| compare_versions(ver, min_ver) == Ordering::Less;

    match client.protocol {
        ClientProtocolFlag::ClashMeta => {
            if t == "hysteria" && hy_ver == 2 {
                // F-10: PHP `ClashMeta.php` gates Hysteria2 at nekoray >= 3.24 and
                // ClashX Meta >= 1.3.5 (same table as the four gates below).
                // NOTE (P3-N7 / D-35, open decision): these gates are practically
                // unreachable through current UA -> name mapping — no UA resolves
                // to client name "nekoray" (bare nekoray UAs resolve to General),
                // and "ClashX Meta 1.3.5" resolves to name "meta" (see the
                // `test_18` UA fixtures). The gates are implemented here in the
                // builder layer so they fire for any caller that supplies those
                // names; making them reachable from real UAs needs the D-35
                // mapping decision, which is NOT made here.
                let min = match cname {
                    "nekobox" => Some("1.2.7"),
                    "clashmetaforandroid" => Some("2.9.0"),
                    "nekoray" => Some("3.24"),
                    "ClashX Meta" => Some("1.3.5"),
                    "verge" => Some("1.3.8"),
                    "flclash" => Some("0.8.0"),
                    _ => None,
                };
                if let Some(m) = min
                    && lt(m)
                {
                    return false;
                }
            }
            let ech_enabled = match t {
                "vmess" | "vless" => tls_mode == 1 && json_bool(s, "/tls_settings/ech/enabled"),
                "trojan" => tls_mode != 2 && json_bool(s, "/tls_settings/ech/enabled"),
                "anytls" => json_bool(s, "/tls/ech/enabled"),
                _ => false,
            };
            // D-08: PHP gates ECH >= 1.19.9 only for these five client names
            // (`ClashMeta.php`); other Mihomo-based clients must not be filtered out
            // on ECH alone.
            if ech_enabled
                && matches!(
                    cname,
                    "meta" | "verge" | "flclash" | "nekobox" | "clashmetaforandroid"
                )
                && lt("1.19.9")
            {
                return false;
            }
        }
        ClientProtocolFlag::Stash if cname == "stash" => {
            if t == "vless"
                && (tls_mode == 2
                    || matches!(
                        json_str(s, "/flow"),
                        Some("xtls-rprx-vision" | "xtls-rprx-vision-udp443")
                    ))
                && lt("3.1.0")
            {
                return false;
            }
            // F-12: Stash only gained XHTTP (incl. VLESS splithttp) in 5.0.0
            // (2026-11-14); older Stash must not receive XHTTP VLESS nodes.
            if t == "vless" && net == Some("xhttp") && lt("5.0.0") {
                return false;
            }
            if t == "hysteria" {
                if hy_ver == 1 && lt("2.0.0") {
                    return false;
                }
                if hy_ver == 2 && lt("2.5.0") {
                    return false;
                }
            }
            if t == "shadowsocks"
                && json_str(s, "/cipher").is_some_and(|c| c.starts_with("2022-"))
                && lt("3.0.0")
            {
                return false;
            }
        }
        ClientProtocolFlag::SingBox if cname == "sing-box" => {
            if t == "vless" && tls_mode == 2 && lt("1.6.0") {
                return false;
            }
            if t == "hysteria" && hy_ver == 2 && lt("1.5.0") {
                return false;
            }
            // F-11: sing-box gained ECH in 1.5.0 (PHP `SingBox.php`
            // requirements: VMess/VLESS/Trojan `tls_settings.ech.enabled` and
            // Hysteria/TUIC `tls.ech.enabled` all floor at 1.5.0) and VLESS
            // `xtls-rprx-vision` flow in 1.5.0. The ECH check is flag-only,
            // matching PHP (no tls-mode condition); AnyTLS keeps its own
            // 1.12.0 floor in the existing gate below.
            let singbox_ech_enabled = match t {
                "vmess" | "vless" | "trojan" => json_bool(s, "/tls_settings/ech/enabled"),
                "hysteria" | "tuic" => json_bool(s, "/tls/ech/enabled"),
                _ => false,
            };
            if singbox_ech_enabled && lt("1.5.0") {
                return false;
            }
            if t == "vless" && json_str(s, "/flow") == Some("xtls-rprx-vision") && lt("1.5.0") {
                return false;
            }
            if t == "anytls" && json_bool(s, "/tls/ech/enabled") && lt("1.12.0") {
                return false;
            }
        }
        // R8: these floors are BUILD numbers. A dotted marketing
        // version (e.g. Shadowrocket 2.2.86) cannot be compared
        // against them — applying the gate would exclude every
        // Hy2 node for current clients. Only bare-digit versions
        // (build numbers) are gated.
        ClientProtocolFlag::Shadowrocket if cname == "shadowrocket" => {
            if t == "hysteria" && hy_ver == 2 && is_build_number(ver) && lt("1993") {
                return false;
            }
        }
        ClientProtocolFlag::Loon if cname == "loon" => {
            if t == "hysteria" && hy_ver == 2 && is_build_number(ver) && lt("637") {
                return false;
            }
        }
        ClientProtocolFlag::Surge if cname == "surge" => {
            if t == "hysteria" && hy_ver == 2 && is_build_number(ver) && lt("2398") {
                return false;
            }
        }
        ClientProtocolFlag::General if t == "hysteria" && hy_ver == 2 => {
            if cname == "v2rayng" && lt("1.9.5") {
                return false;
            }
            if cname == "v2rayn" && lt("6.31") {
                return false;
            }
        }
        _ => {}
    }

    true
}

#[cfg(test)]
mod perf_tests {
    use serde_json::json;

    use super::*;
    use crate::helpers::{
        parse_delimited_regex, parse_yaml_template_cached, render_clash_family_yaml,
    };

    #[test]
    fn render_subscription_headers_matches_full_render_across_all_11_protocols() {
        let user = UserSubscriptionInfo {
            uuid: "11111111-2222-3333-4444-555555555555".to_string(),
            token: "0123456789abcdef0123456789abcdef".to_string(),
            upload_bytes: 1_000,
            download_bytes: 2_000,
            total_bytes: 100_000,
            expired_at: Some(1_800_000_000),
            reset_day: Some(12),
            app_name: "XBoard Pro".to_string(),
            app_url: Some("https://panel.example.com".to_string()),
            subscribe_url: Some(
                "https://panel.example.com/s/0123456789abcdef0123456789abcdef".to_string(),
            ),
            subscribe_domain: Some("panel.example.com".to_string()),
            ..Default::default()
        };
        let sample_node = NodeConfig {
            id: 1,
            name: "HK 01".to_string(),
            node_type: "vless".to_string(),
            host: "hk.example.com".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["HK".to_string()],
            protocol_settings: json!({"tls": 1, "network": "tcp"}),
        };

        let all_flags = [
            ClientProtocolFlag::Clash,
            ClientProtocolFlag::ClashMeta,
            ClientProtocolFlag::SingBox,
            ClientProtocolFlag::Surge,
            ClientProtocolFlag::QuantumultX,
            ClientProtocolFlag::Shadowrocket,
            ClientProtocolFlag::Loon,
            ClientProtocolFlag::Stash,
            ClientProtocolFlag::Surfboard,
            ClientProtocolFlag::Shadowsocks,
            ClientProtocolFlag::General,
        ];

        for flag in all_flags {
            let (full_ct, full_headers, _body) =
                render_subscription(&user, vec![sample_node.clone()], flag).unwrap();
            let (fast_ct, fast_headers) = render_subscription_headers(&user, flag);
            assert_eq!(fast_ct, full_ct, "content-type mismatch for {flag:?}");
            assert_eq!(fast_headers, full_headers, "headers mismatch for {flag:?}");
        }
    }

    #[test]
    fn cached_yaml_template_and_order_preserving_regex_dedup_work() {
        let tpl = r#"
proxies: []
proxy-groups:
  - name: "Select"
    type: select
    proxies:
      - "/HK|SG/i"
      - "/HK/i"
"#;
        let parsed1 = parse_yaml_template_cached(tpl).unwrap();
        let parsed2 = parse_yaml_template_cached(tpl).unwrap();
        assert_eq!(parsed1, parsed2);
        assert!(parse_delimited_regex("/HK|SG/i").is_some());

        let rendered = render_clash_family_yaml(
            tpl,
            "XBoard",
            None,
            vec![],
            &[
                "HK-01".to_string(),
                "US-01".to_string(),
                "SG-01".to_string(),
                "HK-02".to_string(),
            ],
        )
        .unwrap();
        let val: Value = serde_saphyr::from_str(&rendered).unwrap();
        let group_proxies: Vec<&str> = val["proxy-groups"][0]["proxies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        // Order preserved and HK nodes NOT duplicated by second regex
        assert_eq!(group_proxies, vec!["HK-01", "SG-01", "HK-02"]);
    }

    fn r8_node(name: &str, node_type: &str, settings: Value) -> NodeConfig {
        NodeConfig {
            id: 1,
            name: name.to_string(),
            node_type: node_type.to_string(),
            host: "hk.example.com".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: settings,
        }
    }

    #[test]
    fn round5_trojan_reality_and_hy1_gate_matches_builders() {
        let mk = |protocol| ClientInfo {
            protocol,
            name: None,
            version: None,
            raw_flag: String::new(),
        };
        let trojan_reality = r8_node("T", "trojan", json!({"tls": 2, "network": "tcp"}));
        for protocol in [
            ClientProtocolFlag::Clash,
            ClientProtocolFlag::Surge,
            ClientProtocolFlag::Surfboard,
            ClientProtocolFlag::Loon,
            ClientProtocolFlag::Stash,
        ] {
            assert!(
                !is_node_compatible_with_client(&trojan_reality, &mk(protocol)),
                "{protocol:?}"
            );
        }
        let hy1 = r8_node("H", "hysteria", json!({"version": 1}));
        assert!(!is_node_compatible_with_client(
            &hy1,
            &mk(ClientProtocolFlag::Loon)
        ));
        assert!(!is_node_compatible_with_client(
            &hy1,
            &mk(ClientProtocolFlag::Surge)
        ));
        let hy2 = r8_node("H", "hysteria", json!({"version": 2}));
        assert!(is_node_compatible_with_client(
            &hy2,
            &mk(ClientProtocolFlag::Surge)
        ));
    }

    #[test]
    fn r8_vmess_reality_and_unsupported_transport_excluded() {
        let user = UserSubscriptionInfo::default();
        let client = ClientInfo {
            protocol: ClientProtocolFlag::ClashMeta,
            name: None,
            version: None,
            raw_flag: String::new(),
        };
        let reality = r8_node("R", "vmess", json!({"tls": 2, "network": "tcp"}));
        assert!(!is_node_compatible_with_client(&reality, &client));
        let clash = ClientInfo {
            protocol: ClientProtocolFlag::Clash,
            name: None,
            version: None,
            raw_flag: String::new(),
        };
        let xhttp = r8_node("X", "trojan", json!({"tls": 1, "network": "xhttp"}));
        assert!(!is_node_compatible_with_client(&xhttp, &clash));
        let ok = r8_node("OK", "trojan", json!({"tls": 1, "network": "ws"}));
        assert!(is_node_compatible_with_client(&ok, &clash));
        let _ = user;
    }

    #[test]
    fn r8_dedupe_reserved_and_suffix_collision() {
        let user = UserSubscriptionInfo {
            app_name: "MyApp".to_string(),
            show_info_to_server: false,
            ..Default::default()
        };
        let client = ClientInfo {
            protocol: ClientProtocolFlag::General,
            name: None,
            version: None,
            raw_flag: String::new(),
        };
        let nodes = [
            "A", "A (2)", "A", "DIRECT", "MyApp", "A (2)", "A", "A (3)", "", " ",
        ]
        .map(|name| r8_node(name, "vless", json!({"tls": 1, "network": "tcp"})));
        let prepared = prepare_nodes_for_client(&user, nodes.into(), &client);
        let names: Vec<_> = prepared.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "A",
                "A (2)",
                "A (3)",
                "DIRECT (2)",
                "MyApp (2)",
                "A (2) (2)",
                "A (4)",
                "A (3) (2)",
                "节点",
                "节点 (2)"
            ]
        );
    }

    #[test]
    fn line_client_dedupes_after_sanitizing_and_filtering() {
        let user = UserSubscriptionInfo {
            show_info_to_server: false,
            types_filter: Some(" V2Ray ｜ vmess, HYSTERIA2".into()),
            keywords_filter: Some("HK|Tag".into()),
            ..Default::default()
        };
        let mut tagged = r8_node("H[K]", "Hysteria2", json!({"version": 2}));
        tagged.tags.push("Tag".into());
        let mut wrong_case = tagged.clone();
        wrong_case.tags = vec!["tag".into()];
        let nodes = vec![
            r8_node("HK", " v2ray ", json!({"network":"tcp"})),
            r8_node("hk", "trojan", json!({})),
            tagged,
            wrong_case,
        ];
        let client = resolve_client_info(ClientProtocolFlag::Surge.into());
        let prepared = prepare_nodes_for_client(&user, nodes, &client);
        let names: Vec<_> = prepared.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["过滤掉2条线路", "HK", "HK (2)"]);
        assert_eq!(prepared[1].node_type, "vmess");
        assert_eq!(prepared[2].node_type, "hysteria");
        assert_eq!(
            parse_requested_types(Some("unknown,all")).as_ref(),
            VALID_SERVER_TYPES
        );
    }
}

#[cfg(test)]
mod version_gate_tests {
    use serde_json::json;

    use super::*;

    fn gate_node(node_type: &str, settings: Value) -> NodeConfig {
        NodeConfig {
            id: 1,
            name: "Gate-Node".to_string(),
            node_type: node_type.to_string(),
            host: "gate.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: settings,
        }
    }

    fn gate_client(protocol: ClientProtocolFlag, name: &str, version: Option<&str>) -> ClientInfo {
        ClientInfo {
            protocol,
            raw_flag: String::new(),
            name: Some(name.to_string()),
            version: version.map(str::to_string),
        }
    }

    // --- F-10: nekoray / ClashX Meta Hysteria2 gates -------------------------
    #[test]
    fn f10_hy2_gates_nekoray_and_clashx_meta() {
        let hy2 = gate_node("hysteria", json!({ "version": 2 }));
        let cm = ClientProtocolFlag::ClashMeta;

        // nekoray floor is 3.24 (PHP `ClashMeta.php`).
        assert!(!is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "nekoray", Some("3.23"))
        ));
        assert!(is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "nekoray", Some("3.24"))
        ));
        assert!(is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "nekoray", Some("4.0.0"))
        ));
        // ClashX Meta floor is 1.3.5 (PHP `ClashMeta.php`).
        assert!(!is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "ClashX Meta", Some("1.3.4"))
        ));
        assert!(is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "ClashX Meta", Some("1.3.5"))
        ));
        // Hysteria v1 is not gated by the Hy2 floors.
        let hy1 = gate_node("hysteria", json!({ "version": 1 }));
        assert!(is_node_compatible_with_client(
            &hy1,
            &gate_client(cm, "nekoray", Some("3.0.0"))
        ));
        // Version-less clients are never gated (existing behaviour).
        assert!(is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "nekoray", None)
        ));
        // The pre-existing four gates still hold.
        assert!(!is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "nekobox", Some("1.2.6"))
        ));
        assert!(is_node_compatible_with_client(
            &hy2,
            &gate_client(cm, "verge", Some("1.3.8"))
        ));
    }

    // --- F-11: SingBox ECH >= 1.5.0 + VLESS flow gate ------------------------
    #[test]
    fn f11_singbox_ech_floor_1_5_0() {
        let sb = ClientProtocolFlag::SingBox;
        let ech_tls_settings = json!({
            "tls": 1,
            "tls_settings": { "ech": { "enabled": true } }
        });
        let ech_tls = json!({ "tls": { "ech": { "enabled": true } } });

        // VMess / VLESS / Trojan read `tls_settings.ech.enabled`.
        for t in ["vmess", "vless", "trojan"] {
            let node = gate_node(t, ech_tls_settings.clone());
            assert!(
                !is_node_compatible_with_client(&node, &gate_client(sb, "sing-box", Some("1.4.9"))),
                "F-11: sing-box 1.4.9 must not receive ECH {t} node"
            );
            assert!(
                is_node_compatible_with_client(&node, &gate_client(sb, "sing-box", Some("1.5.0"))),
                "F-11: sing-box 1.5.0 must receive ECH {t} node"
            );
        }
        // Hysteria / TUIC read `tls.ech.enabled`. Hysteria uses version 1 here
        // so the pre-existing Hy2 >= 1.5.0 gate does not mask the ECH gate.
        let hy1_ech = gate_node(
            "hysteria",
            json!({ "version": 1, "tls": { "ech": { "enabled": true } } }),
        );
        assert!(
            !is_node_compatible_with_client(&hy1_ech, &gate_client(sb, "sing-box", Some("1.4.0"))),
            "F-11: sing-box 1.4.0 must not receive ECH hysteria node"
        );
        assert!(
            is_node_compatible_with_client(&hy1_ech, &gate_client(sb, "sing-box", Some("1.5.0"))),
            "F-11: sing-box 1.5.0 must receive ECH hysteria node"
        );
        let tuic_ech = gate_node("tuic", ech_tls.clone());
        assert!(
            !is_node_compatible_with_client(&tuic_ech, &gate_client(sb, "sing-box", Some("1.4.0"))),
            "F-11: sing-box 1.4.0 must not receive ECH tuic node"
        );
        assert!(
            is_node_compatible_with_client(&tuic_ech, &gate_client(sb, "sing-box", Some("1.5.0"))),
            "F-11: sing-box 1.5.0 must receive ECH tuic node"
        );
        // ECH disabled (or absent) is unaffected at any version.
        let plain = gate_node(
            "vless",
            json!({ "tls": 1, "tls_settings": { "ech": { "enabled": false } } }),
        );
        assert!(is_node_compatible_with_client(
            &plain,
            &gate_client(sb, "sing-box", Some("1.4.0"))
        ));
        let no_ech = gate_node("vless", json!({ "tls": 1 }));
        assert!(is_node_compatible_with_client(
            &no_ech,
            &gate_client(sb, "sing-box", Some("1.4.0"))
        ));
        // Version-less clients are never gated.
        let node = gate_node("vless", ech_tls_settings);
        assert!(is_node_compatible_with_client(
            &node,
            &gate_client(sb, "sing-box", None)
        ));
        // The pre-existing AnyTLS-ECH 1.12.0 floor is unchanged.
        let anytls = gate_node("anytls", ech_tls);
        assert!(!is_node_compatible_with_client(
            &anytls,
            &gate_client(sb, "sing-box", Some("1.11.9"))
        ));
        assert!(is_node_compatible_with_client(
            &anytls,
            &gate_client(sb, "sing-box", Some("1.12.0"))
        ));
    }

    #[test]
    fn f11_singbox_vless_flow_vision_floor_1_5_0() {
        let sb = ClientProtocolFlag::SingBox;
        let vision = gate_node(
            "vless",
            json!({ "tls": 1, "flow": "xtls-rprx-vision", "network": "tcp" }),
        );
        assert!(!is_node_compatible_with_client(
            &vision,
            &gate_client(sb, "sing-box", Some("1.4.0"))
        ));
        assert!(is_node_compatible_with_client(
            &vision,
            &gate_client(sb, "sing-box", Some("1.5.0"))
        ));
        // No flow (or another flow) is unaffected.
        let plain = gate_node("vless", json!({ "tls": 1, "network": "tcp" }));
        assert!(is_node_compatible_with_client(
            &plain,
            &gate_client(sb, "sing-box", Some("1.4.0"))
        ));
        // The flow gate only applies to VLESS, not VMess/Trojan.
        let vmess_vision = gate_node(
            "vmess",
            json!({ "tls": 1, "flow": "xtls-rprx-vision", "network": "tcp" }),
        );
        assert!(is_node_compatible_with_client(
            &vmess_vision,
            &gate_client(sb, "sing-box", Some("1.4.0"))
        ));
    }
}
