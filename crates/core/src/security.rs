use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use tokio::net::lookup_host;
use url::Url;

use crate::error::{AppError, AppResult};

// =============================================================================
// 1. JWT Secret Validation (`C1`)
// =============================================================================

const FORBIDDEN_JWT_SECRETS: &[&str] = &[
    "please-change-this-32-byte-jwt-secret-key",
    "replace-with-random-secret-at-least-32-chars",
    "change-me-please-at-least-32-bytes-long",
    "0123456789abcdef0123456789abcdef",
    "secret",
    "changeme",
    "xboard_secure_password",
];

/// Validates that `JWT_SECRET` is at least 32 bytes long, not a known placeholder,
/// and contains sufficient byte diversity (`>= 8` distinct byte values).
pub fn validate_jwt_secret_strength(secret: &str) -> Result<(), String> {
    let trimmed = secret.trim();
    if trimmed.len() < 32 {
        return Err("JWT_SECRET must be at least 32 bytes long".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if FORBIDDEN_JWT_SECRETS.contains(&lower.as_str())
        || lower.starts_with("please-change")
        || lower.starts_with("please_change")
        || lower.starts_with("replace-with")
        || lower.starts_with("replace_with")
        || lower.contains("change-me")
        || lower.contains("change_me")
        || lower.contains("changeme")
        || lower.contains("replace-me")
        || lower.contains("replace_me")
    {
        return Err("JWT_SECRET uses an insecure placeholder value; generate a random secret (e.g. `openssl rand -hex 32`)".to_string());
    }
    let distinct: HashSet<u8> = trimmed.bytes().collect();
    if distinct.len() < 8 {
        return Err(
            "JWT_SECRET has insufficient entropy (fewer than 8 distinct byte values)".to_string(),
        );
    }
    Ok(())
}

// =============================================================================
// 2. Trusted Proxy CIDR & Real Client IP Extraction (`H3`)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpCidr {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (ip_str, prefix_opt) = match trimmed.split_once('/') {
            Some((ip_part, pfx_part)) => {
                (ip_part.trim(), Some(pfx_part.trim().parse::<u8>().ok()?))
            }
            None => (trimmed, None),
        };
        match ip_str.parse::<IpAddr>().ok()? {
            IpAddr::V4(v4) => {
                let prefix = prefix_opt.unwrap_or(32);
                if prefix > 32 {
                    return None;
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                Some(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix = prefix_opt.unwrap_or(128);
                if prefix > 128 {
                    return None;
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                Some(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    /// Prefix length (bits).
    pub fn prefix_len(&self) -> u32 {
        match self {
            Self::V4 { mask, .. } => mask.count_ones(),
            Self::V6 { mask, .. } => mask.count_ones(),
        }
    }

    /// M54: a trusted-proxy range wider than /16 (v4) or /32 (v6) is
    /// almost certainly a misconfiguration worth a loud warning.
    pub fn is_overly_wide(&self) -> bool {
        match self {
            Self::V4 { .. } => self.prefix_len() < 16,
            Self::V6 { .. } => self.prefix_len() < 32,
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let canonical = match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            other => other,
        };
        match (*self, canonical) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            _ => false,
        }
    }
}

impl std::fmt::Display for IpCidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::V4 { network, .. } => {
                write!(f, "{}/{}", Ipv4Addr::from(*network), self.prefix_len())
            }
            Self::V6 { network, .. } => {
                write!(f, "{}/{}", Ipv6Addr::from(*network), self.prefix_len())
            }
        }
    }
}

pub fn parse_trusted_proxy_cidrs(raw_csv: &str) -> Vec<IpCidr> {
    raw_csv.split(',').filter_map(IpCidr::parse).collect()
}

pub fn is_trusted_proxy(ip: IpAddr, trusted_proxies: &[IpCidr]) -> bool {
    trusted_proxies.iter().any(|cidr| cidr.contains(ip))
}

/// Resolves the authentic client IP:
/// - If `peer_ip` is NOT in `trusted_proxies` (including when `trusted_proxies` is empty),
///   `X-Forwarded-For` and `X-Real-IP` are strictly ignored!
/// - When `peer_ip` IS a trusted proxy, walks `X-Forwarded-For` right-to-left and returns
///   the rightmost valid IP that is NOT in `trusted_proxies`, falling back to `X-Real-IP` or `peer_ip`.
pub fn resolve_trusted_client_ip(
    peer_ip: Option<IpAddr>,
    xff_header: Option<&str>,
    x_real_ip_header: Option<&str>,
    trusted_proxies: &[IpCidr],
) -> Option<String> {
    let peer = peer_ip?;
    if !is_trusted_proxy(peer, trusted_proxies) {
        return Some(peer.to_string());
    }

    if let Some(xff) = xff_header {
        let hops: Vec<IpAddr> = xff
            .split(',')
            .filter_map(|part| part.trim().parse::<IpAddr>().ok())
            .collect();
        for hop in hops.iter().rev() {
            if !is_trusted_proxy(*hop, trusted_proxies) {
                return Some(hop.to_string());
            }
        }
        if let Some(first) = hops.first() {
            return Some(first.to_string());
        }
    }

    if let Some(real_ip) = x_real_ip_header
        .map(str::trim)
        .and_then(|s| s.parse::<IpAddr>().ok())
    {
        return Some(real_ip.to_string());
    }

    Some(peer.to_string())
}

/// Resolves the real client IP for subscription fetches behind Cloudflare
/// (SubscriptionGuard port).
///
/// Priority: `CF-Connecting-IP` -> `X-Forwarded-For` -> `X-Real-IP` ->
/// direct peer.
///
/// Trust is split in two on purpose (R2-M1):
/// - `CF-Connecting-IP` is honoured ONLY when the TCP peer is in
///   `cloudflare_proxies` — the operator's explicit Cloudflare edge
///   ranges (`CLOUDFLARE_TRUSTED_PROXIES`, default empty = never
///   honoured). A same-host reverse proxy (loopback, trusted by default
///   for XFF/XFP) passes this header through untouched, so a trusted
///   loopback peer is NOT proof the request came through Cloudflare —
///   honouring it from any `trusted_proxies` peer let any client forge
///   an arbitrary client IP and bypass every per-IP rate limit.
/// - `X-Forwarded-For` / `X-Real-IP` are honoured only when the TCP peer
///   is in `trusted_proxies`, as before: Caddy overwrites `X-Real-IP`
///   and appends the real peer to `X-Forwarded-For`, so a forged value
///   there is walked past by the right-to-left walk in
///   [`resolve_trusted_client_ip`].
///
/// R3-M1 — which variable to fill depends on the topology, because the
/// API only ever sees its TCP peer:
/// - Standard deployment (`client -> Cloudflare -> Caddy/nginx on this
///   host -> API`): the peer is loopback, NEVER a Cloudflare edge node,
///   so `CLOUDFLARE_TRUSTED_PROXIES` can never match and the CF header
///   is unreachable here by design. The correct setup is to list the
///   Cloudflare edge ranges in `TRUSTED_PROXIES` (alongside loopback)
///   and KEEP the proxy's `CF-Connecting-IP` strip: Cloudflare writes
///   the real client IP into `X-Forwarded-For` and the proxy appends
///   the edge IP, so the right-to-left walk skips the trusted edge hop
///   and returns the real client. Filling only
///   `CLOUDFLARE_TRUSTED_PROXIES` (and removing the strip) does NOT
///   work in this topology — the walk then stops at the untrusted edge
///   hop and every Cloudflare user is attributed to one edge IP.
/// - API directly facing Cloudflare (no reverse proxy, the TCP peer IS
///   an edge node): only here does `CLOUDFLARE_TRUSTED_PROXIES` apply,
///   and the edge ranges must be listed in `TRUSTED_PROXIES` too —
///   the function returns the peer itself before looking at any header
///   when the peer is not in `trusted_proxies`.
///
/// A direct client can send any header it likes, so an untrusted peer
/// always resolves to itself. Deployments behind Cloudflare must list
/// the Cloudflare edge ranges in `CLOUDFLARE_TRUSTED_PROXIES` (env,
/// comma-separated CIDRs); on the staging host the only trusted proxy
/// is the local Caddy (`127.0.0.1/32`), so a `CF-Connecting-IP` header
/// arriving from anywhere else is ignored.
///
/// Deviation from the literal "XFF first" wording: the `X-Forwarded-For`
/// leg reuses the audited right-to-left walk in
/// [`resolve_trusted_client_ip`] instead of blindly taking the first entry.
/// Taking the first entry is spoofable by any client that prepends a fake
/// address; the right-to-left walk returns the same real client whenever
/// the proxy chain is trusted (every hop after the client is a trusted
/// proxy), and falls back to the first entry when the whole chain is
/// trusted. A proxy in front of the user (the user's own words: "显示代理
/// IP 就可以") is reported as-is — no attempt is made to see past it.
pub fn resolve_subscribe_client_ip(
    peer_ip: Option<IpAddr>,
    cf_connecting_ip: Option<&str>,
    xff_header: Option<&str>,
    x_real_ip_header: Option<&str>,
    trusted_proxies: &[IpCidr],
    cloudflare_proxies: &[IpCidr],
) -> Option<String> {
    let peer = peer_ip?;
    if !is_trusted_proxy(peer, trusted_proxies) {
        return Some(peer.to_string());
    }
    // R2-M1: `CF-Connecting-IP` is a Cloudflare-set header, not a
    // generic proxy header — it is only meaningful when the TCP peer
    // is a Cloudflare edge node. A loopback-trusted Caddy passes the
    // header through verbatim, so trusting it here would let any
    // client dictate its own "real IP".
    if is_trusted_proxy(peer, cloudflare_proxies)
        && let Some(cf) = cf_connecting_ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<IpAddr>().ok())
    {
        return Some(cf.to_string());
    }
    resolve_trusted_client_ip(peer_ip, xff_header, x_real_ip_header, trusted_proxies)
}

/// Settings key for the real-client-IP resolution toggle (admin
/// config, default on). Off = always report the direct TCP peer.
pub const REAL_IP_RESOLVE_ENABLE_KEY: &str = "real_ip_resolve_enable";

/// Cloudflare's published edge ranges (cloudflare.com/ips). Built in
/// so the standard `client -> Cloudflare -> nginx/Caddy (loopback)
/// -> API` deployment resolves the real client without operator
/// env config: the proxy appends the edge IP to `X-Forwarded-For`,
/// and the right-to-left walk must skip that hop or every
/// Cloudflare user is attributed to an edge address (the
/// `2400:cb00::/32` subscription-log symptom).
const CLOUDFLARE_EDGE_CIDRS: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

pub fn cloudflare_edge_cidrs() -> &'static [IpCidr] {
    static CIDRS: std::sync::OnceLock<Vec<IpCidr>> = std::sync::OnceLock::new();
    CIDRS.get_or_init(|| {
        CLOUDFLARE_EDGE_CIDRS
            .iter()
            .filter_map(|s| IpCidr::parse(s))
            .collect()
    })
}

fn is_cloudflare_edge(ip: IpAddr, extra: &[IpCidr]) -> bool {
    is_trusted_proxy(ip, cloudflare_edge_cidrs()) || is_trusted_proxy(ip, extra)
}

/// Unified real-client-IP resolution used by every call site
/// (subscription log, login log, admin audit, anti-sharing,
/// rate limiting). Anti-spoof contract:
///
/// - Toggle off, or peer not in `trusted_proxies` (direct-to-origin):
///   return the peer itself; all headers ignored, so a direct
///   client cannot forge its IP.
/// - Peer trusted (loopback reverse proxy by default): walk
///   `X-Forwarded-For` right-to-left skipping trusted proxies AND
///   Cloudflare edge hops. The proxy appends the real peer, so a
///   forged left-hand entry is walked past; a direct forger's own
///   address is the rightmost hop and is what gets returned.
/// - `CF-Connecting-IP` is honoured only with proof the request
///   traversed Cloudflare: peer itself is an edge node, or the
///   rightmost XFF hop (appended by our proxy) is an edge address.
///   A loopback peer alone is not proof (R2-M1).
/// - `X-Real-IP` only when no usable XFF, peer trusted (the proxy
///   overwrites it; with nginx `real_ip` it already holds the
///   real client).
pub fn resolve_real_client_ip(
    peer_ip: Option<IpAddr>,
    cf_connecting_ip: Option<&str>,
    xff_header: Option<&str>,
    x_real_ip_header: Option<&str>,
    trusted_proxies: &[IpCidr],
    cloudflare_proxies: &[IpCidr],
    enabled: bool,
) -> Option<String> {
    let peer = peer_ip?;
    if !enabled || !is_trusted_proxy(peer, trusted_proxies) {
        return Some(peer.to_string());
    }
    let hops: Vec<IpAddr> = xff_header
        .map(|xff| {
            xff.split(',')
                .filter_map(|part| part.trim().parse::<IpAddr>().ok())
                .collect()
        })
        .unwrap_or_default();
    let traversed_cloudflare = is_cloudflare_edge(peer, cloudflare_proxies)
        || hops
            .last()
            .is_some_and(|hop| is_cloudflare_edge(*hop, cloudflare_proxies));
    if traversed_cloudflare
        && let Some(cf) = cf_connecting_ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<IpAddr>().ok())
    {
        return Some(cf.to_string());
    }
    for hop in hops.iter().rev() {
        if !is_trusted_proxy(*hop, trusted_proxies) && !is_cloudflare_edge(*hop, cloudflare_proxies)
        {
            return Some(hop.to_string());
        }
    }
    if let Some(real_ip) = x_real_ip_header
        .map(str::trim)
        .and_then(|s| s.parse::<IpAddr>().ok())
        && !is_cloudflare_edge(real_ip, cloudflare_proxies)
    {
        return Some(real_ip.to_string());
    }
    if let Some(first) = hops.first() {
        return Some(first.to_string());
    }
    Some(peer.to_string())
}

/// Resolves `"http"` or `"https"` scheme, trusting `X-Forwarded-Proto` ONLY when `peer_ip` is in `trusted_proxies`.
pub fn resolve_trusted_scheme(
    peer_ip: Option<IpAddr>,
    xfp_header: Option<&str>,
    trusted_proxies: &[IpCidr],
) -> &'static str {
    if let Some(peer) = peer_ip
        && is_trusted_proxy(peer, trusted_proxies)
        && let Some(raw_proto) = xfp_header
        && let Some(first) = raw_proto.split(',').next()
    {
        match first.trim().to_ascii_lowercase().as_str() {
            "https" => return "https",
            "http" => return "http",
            _ => {}
        }
    }
    "http"
}

// =============================================================================
// 3. Outbound SSRF & Public URL Validation (`H10`)
// =============================================================================

pub fn is_forbidden_ssrf_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    v4.is_unspecified()          // 0.0.0.0/8
        || octets[0] == 0
        || v4.is_loopback()      // 127.0.0.0/8
        || v4.is_private()       // 10/8, 172.16/12, 192.168/16
        || v4.is_link_local()    // 169.254.0.0/16 (AWS/GCP/Azure metadata 169.254.169.254)
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_multicast()
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64) // 100.64.0.0/10 CGNAT
        || (octets[0] == 198 && (octets[1] == 18 || octets[1] == 19)) // 198.18.0.0/15 benchmark
        || octets[0] >= 240 // Reserved class E
}

pub fn is_forbidden_ssrf_v6(v6: Ipv6Addr) -> bool {
    if let Some(mapped_v4) = v6.to_ipv4_mapped() {
        return is_forbidden_ssrf_v4(mapped_v4);
    }
    let segs = v6.segments();
    // M51: transition mechanisms embedding an IPv4 address -- the
    // embedded address decides. NAT64 64:ff9b::/96 (and the local-use
    // 64:ff9b:1::/48), 6to4 2002::/16, Teredo 2001::/32 (server v4 in
    // bits 32-64), and the deprecated IPv4-compatible ::a.b.c.d form
    // must not smuggle 127.0.0.1 / 169.254.169.254 past the v4 rules.
    let embedded_v4 =
        |hi: u16, lo: u16| Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
    if segs[0] == 0x0064 && segs[1] == 0xff9b {
        // 64:ff9b::/96 well-known NAT64; 64:ff9b:1::/48 local-use.
        return is_forbidden_ssrf_v4(embedded_v4(segs[6], segs[7]));
    }
    if segs[0] == 0x2002 {
        return is_forbidden_ssrf_v4(embedded_v4(segs[1], segs[2]));
    }
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        // Teredo: server IPv4 in segments 2-3.
        return is_forbidden_ssrf_v4(embedded_v4(segs[2], segs[3]));
    }
    if segs[..6] == [0, 0, 0, 0, 0, 0] && (segs[6] != 0 || segs[7] > 1) {
        // IPv4-compatible ::a.b.c.d (excluding :: and ::1, handled below).
        return is_forbidden_ssrf_v4(embedded_v4(segs[6], segs[7]));
    }
    v6.is_unspecified()                       // ::
        || v6.is_loopback()                   // ::1
        || v6.is_multicast()                  // ff00::/8
        || (segs[0] & 0xfe00) == 0xfc00       // fc00::/7 Unique Local
        || (segs[0] & 0xffc0) == 0xfe80       // fe80::/10 Link-Local
        || (segs[0] & 0xffc0) == 0xfec0       // fec0::/10 site-local (deprecated)
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // 2001:db8::/32 Documentation
}

pub fn is_forbidden_ssrf_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ssrf_v4(v4),
        IpAddr::V6(v6) => is_forbidden_ssrf_v6(v6),
    }
}

/// Validates a URL's scheme (`http`/`https`), rejects embedded credentials,
/// and blocks loopback/private/link-local/metadata hostnames & IP literals.
pub fn validate_public_http_url(raw: &str, allow_http: bool) -> AppResult<Url> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| AppError::validation("URL 格式不合法"))?;

    match parsed.scheme() {
        "https" => {}
        "http" if allow_http => {}
        _ => {
            return Err(AppError::validation(if allow_http {
                "URL 仅允许 http 或 https 协议"
            } else {
                "URL 必须使用 https 协议"
            }));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::validation("URL 不允许包含内嵌凭据"));
    }

    let host_str = parsed
        .host_str()
        .ok_or_else(|| AppError::validation("URL 缺少有效主机名"))?;
    let lower_host = host_str.trim_matches(['[', ']']).to_ascii_lowercase();

    if lower_host.is_empty()
        || lower_host == "localhost"
        || lower_host.ends_with(".localhost")
        || lower_host.ends_with(".local")
        || lower_host.ends_with(".internal")
        || lower_host == "metadata.google.internal"
    {
        return Err(AppError::validation(
            "禁止将外部服务 URL 指向本地或内网保留主机",
        ));
    }

    if let Ok(ip) = lower_host.parse::<IpAddr>()
        && is_forbidden_ssrf_ip(ip)
    {
        return Err(AppError::validation(
            "禁止将外部服务 URL 指向内网、回环或元数据 IP 地址",
        ));
    }

    Ok(parsed)
}

/// Validates URL syntax AND resolves DNS via `lookup_host` to prevent DNS-rebinding SSRF to internal IPs.
pub async fn ensure_safe_outbound_url(
    raw: &str,
    allow_http: bool,
    enforce_ssrf: bool,
) -> AppResult<Url> {
    let trimmed = raw.trim();
    if !enforce_ssrf {
        let parsed = Url::parse(trimmed).map_err(|_| AppError::validation("URL 格式不合法"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(AppError::validation("URL 仅允许 http 或 https 协议"));
        }
        return Ok(parsed);
    }

    let parsed = validate_public_http_url(trimmed, allow_http)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::validation("URL 缺少有效主机名"))?
        .trim_matches(['[', ']']);
    let port = parsed.port_or_known_default().unwrap_or(443);

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ssrf_ip(ip) {
            return Err(AppError::validation("禁止访问内网或回环地址"));
        }
        return Ok(parsed);
    }

    let addrs: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .map_err(|_| AppError::business(502, 502, "无法解析目标网关域名"))?
        .collect();
    if addrs.is_empty() {
        return Err(AppError::business(502, 502, "目标网关域名无有效解析记录"));
    }
    for addr in addrs {
        if is_forbidden_ssrf_ip(addr.ip()) {
            return Err(AppError::validation(
                "目标域名解析到了受禁止的内网或元数据地址",
            ));
        }
    }

    Ok(parsed)
}

/// M51 pinned resolution: resolve ONCE, validate every address, and
/// return the validated socket addresses so the caller can pin the
/// connection to them (reqwest `resolve_to_addrs`) instead of letting
/// the transport re-resolve -- closing the DNS-rebinding TOCTOU that
/// resolve-then-check leaves open. Returns `(url, host, addrs)`.
pub async fn resolve_pinned_outbound_url(
    raw: &str,
    allow_http: bool,
) -> AppResult<(Url, String, Vec<SocketAddr>)> {
    let parsed = validate_public_http_url(raw.trim(), allow_http)?;
    let host = parsed
        .host_str()
        .ok_or_else(|| AppError::validation("URL 缺少有效主机名"))?
        .trim_matches(['[', ']'])
        .to_string();
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ssrf_ip(ip) {
            return Err(AppError::validation("禁止访问内网或回环地址"));
        }
        vec![SocketAddr::new(ip, port)]
    } else {
        let addrs: Vec<SocketAddr> = lookup_host((host.as_str(), port))
            .await
            .map_err(|_| AppError::business(502, 502, "无法解析目标网关域名"))?
            .collect();
        if addrs.is_empty() {
            return Err(AppError::business(502, 502, "目标网关域名无有效解析记录"));
        }
        for addr in &addrs {
            if is_forbidden_ssrf_ip(addr.ip()) {
                return Err(AppError::validation(
                    "目标域名解析到了受禁止的内网或元数据地址",
                ));
            }
        }
        addrs
    };
    Ok((parsed, host, addrs))
}

/// Builds a reqwest client pinned to `addrs` for `host` (M51), so the
/// TCP connection goes to a validated address while TLS SNI/cert
/// verification still use the hostname. Redirects are disabled --
/// callers re-validate each hop through
/// [`resolve_pinned_outbound_url`].
pub fn pinned_http_client(
    host: &str,
    addrs: &[SocketAddr],
    timeout: std::time::Duration,
) -> AppResult<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, addrs)
        .build()
        .map_err(|e| AppError::business(502, 502, format!("无法构建出站客户端：{e}")))
}

/// Resolves a BARE hostname (no URL — e.g. an SMTP host) and rejects it when
/// any resolved IP is forbidden (R-L7). Same resolve-then-check posture as
/// [`ensure_safe_outbound_url`], for call sites that have a host + port
/// rather than a URL: a hostname resolving to a private/loopback/metadata
/// IP must fail before any credentials are sent to it. Literal IPs are
/// checked directly without DNS. With `enforce_ssrf = false` (dev
/// carve-out) this is a no-op, mirroring `ensure_safe_outbound_url`.
///
/// Residual, recorded honestly: like `ensure_safe_outbound_url`, this is a
/// pre-connect check — the transport re-resolves at connect time, so a
/// rebinding hostname can still land on an internal IP. For HTTP call
/// sites [`reject_forbidden_peer_addr`] closes that window after connect;
/// SMTP (lettre) exposes no connected-peer address, so no post-connect
/// check exists for it. The SMTP host is admin-controlled (not
/// user-supplied), so the remaining risk is a malicious/compromised admin
/// setting, not unauthenticated SSRF.
pub async fn ensure_safe_outbound_host(host: &str, port: u16, enforce_ssrf: bool) -> AppResult<()> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err(AppError::validation("目标主机名不能为空"));
    }
    if !enforce_ssrf {
        return Ok(());
    }
    let bare = trimmed.trim_matches(['[', ']']);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_forbidden_ssrf_ip(ip) {
            return Err(AppError::validation("禁止将外部服务指向内网或回环地址"));
        }
        return Ok(());
    }
    let addrs: Vec<SocketAddr> = lookup_host((trimmed, port))
        .await
        .map_err(|_| AppError::business(502, 502, "无法解析目标主机域名"))?
        .collect();
    if addrs.is_empty() {
        return Err(AppError::business(502, 502, "目标主机域名无有效解析记录"));
    }
    for addr in addrs {
        if is_forbidden_ssrf_ip(addr.ip()) {
            return Err(AppError::validation(
                "目标域名解析到了受禁止的内网或元数据地址",
            ));
        }
    }
    Ok(())
}

/// Validates the admin-saved `app_url` site base URL. Empty means
/// "unset" and is allowed. A non-empty value must be an
/// `http(s)://host[:port]` URL, optionally carrying a frontend entry
/// path (e.g. `https://panel.example.com/app/` for a hash-routed
/// SPA served under a sub-path). A path-bearing `app_url` is the
/// human-facing frontend base: page links are built from it verbatim
/// (see `frontend_page_url`), while machine callbacks derive only
/// the origin (see `origin_url`), so the entry path can never leak
/// into notify/webhook/subscribe URLs.
///
/// The path is validated on the RAW string with a strict allowlist
/// (segments of `[A-Za-z0-9._~-]` joined by single `/`), because
/// `Url::parse` normalizes away exactly the smuggling shapes that
/// must be rejected: `..` / `.` segments collapse, backslashes are
/// treated as slashes, and percent-encoded separators (`%2f`,
/// `%5c`, `%2e%2e`) survive parsing only to be decoded downstream.
/// Query, fragment and embedded credentials are rejected outright.
///
/// Deliberately NOT the SSRF validator: `app_url` is never fetched
/// outbound, so `http` (staging) and private/LAN hosts are legitimate.
pub fn validate_app_url(raw: &str) -> AppResult<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > 2048
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        || trimmed.contains('\\')
    {
        return Err(AppError::validation(
            "app_url 格式不正确：应为合法的 http(s):// 地址，例如 https://panel.example.com",
        ));
    }
    let parsed = Url::parse(trimmed).map_err(|_| {
        AppError::validation(
            "app_url 格式不正确：应为合法的 http(s):// 地址，例如 https://panel.example.com",
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::validation("app_url 仅允许 http 或 https 协议"));
    }
    if parsed.host_str().is_none_or(|h| h.is_empty()) {
        return Err(AppError::validation("app_url 缺少有效主机名"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::validation("app_url 不允许包含内嵌凭据"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(AppError::validation("app_url 不允许包含查询参数或锚点"));
    }
    // Raw-path allowlist (pre-normalization): everything after the
    // authority. `?`/`#` anywhere already failed above via the parsed
    // query/fragment checks, but an empty `?`/`#` parses to None, so
    // reject those raw markers here too.
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err(AppError::validation("app_url 不允许包含查询参数或锚点"));
    }
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or("");
    let raw_path = match after_scheme.find('/') {
        Some(idx) => &after_scheme[idx..],
        None => "",
    };
    if raw_path.len() > 512 {
        return Err(AppError::validation("app_url 路径过长"));
    }
    let inner = raw_path
        .strip_prefix('/')
        .unwrap_or(raw_path)
        .strip_suffix('/')
        .unwrap_or_else(|| raw_path.strip_prefix('/').unwrap_or(raw_path));
    let segments: Vec<&str> = inner.split('/').collect();
    let path_ok = !raw_path.contains("//")
        && (raw_path.is_empty()
            || raw_path == "/"
            || segments.iter().all(|seg| {
                !seg.is_empty()
                    && *seg != "."
                    && *seg != ".."
                    && seg.bytes().all(|b| {
                        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-')
                    })
            }));
    if !path_ok {
        return Err(AppError::validation(
            "app_url 路径格式不正确：仅允许字母、数字与 -._~ 组成的路径段，例如 https://panel.example.com/app/",
        ));
    }
    Ok(())
}

/// Human-facing frontend base: the configured `app_url` verbatim
/// (including any entry path), trimmed of whitespace/trailing slash.
pub fn frontend_url(app_url: &str) -> String {
    app_url.trim().trim_end_matches('/').to_string()
}

/// Machine-facing origin: scheme + host + port only, entry path
/// stripped. Payment notify, Telegram webhook, subscription and
/// node-install URLs must be built from this, never from a
/// path-bearing `app_url`. Unparseable input falls back to the
/// trimmed value (callers validate `app_url` on save).
pub fn origin_url(app_url: &str) -> String {
    let trimmed = app_url.trim();
    if let Ok(parsed) = Url::parse(trimmed)
        && matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|h| !h.is_empty())
    {
        return parsed.origin().ascii_serialization();
    }
    frontend_url(trimmed)
}

/// Builds a human-facing page link from `app_url`. A path-bearing
/// `app_url` denotes a hash-routed SPA entry, so the link uses
/// `{app_url}/#/{hash_route}`; a bare-origin `app_url` keeps the
/// native frontend shape `{app_url}/{plain_route}`.
pub fn frontend_page_url(app_url: &str, plain_route: &str, hash_route: &str) -> String {
    let base = frontend_url(app_url);
    let has_entry_path = Url::parse(&base)
        .map(|u| !u.path().trim_matches('/').is_empty())
        .unwrap_or(false);
    if has_entry_path {
        format!("{base}/#/{}", hash_route.trim_start_matches('/'))
    } else {
        format!("{base}/{}", plain_route.trim_start_matches('/'))
    }
}

/// Validates a browser-loaded URL (P3-M1): the login background image
/// is fetched by the visitor's browser, not by the server, so the
/// SSRF validator's HTTPS + public-host rules are wrong here — a
/// staging/LAN `http://` image host is legitimate. Syntax-only:
/// http(s) scheme, a host present, no embedded credentials; a path,
/// query or fragment is fine (the background URL carries a path).
/// Deliberately NOT `validate_app_url` (that restricts the path) and NOT
/// `validate_public_http_url` (that demands https + a public host).
/// Use only for browser-loaded URLs, never for server fetches.
pub fn validate_browser_url(raw: &str) -> AppResult<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| AppError::validation("URL 格式不正确：应为合法的 http(s):// 地址"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::validation("URL 仅允许 http 或 https 协议"));
    }
    if parsed.host_str().is_none_or(|h| h.is_empty()) {
        return Err(AppError::validation("URL 缺少有效主机名"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::validation("URL 不允许包含内嵌凭据"));
    }
    Ok(())
}

/// Validates a node host saved via the admin panel (C-L2): it must be a bare IP
/// literal or DNS name — no userinfo, path, query, whitespace or control
/// characters, and no embedded port (the port is a separate field). Uses
/// `url::Host::parse`, which rejects `victim.com@attacker.com`, `host/path` and
/// similar smuggling outright.
pub fn validate_node_host(host: &str) -> AppResult<()> {
    let h = host.trim();
    if h.is_empty() {
        return Err(AppError::validation("节点地址不能为空"));
    }
    if url::Host::parse(h).is_err() {
        return Err(AppError::validation(
            "节点地址格式不正确：仅允许 IP 或域名（不含协议、端口、路径或 @）",
        ));
    }
    Ok(())
}

/// Post-connect SSRF guard (C-M5 residual): after an outbound request completes,
/// rejects the response when the socket actually connected to a forbidden
/// (private/loopback/link-local/metadata) IP. This closes the resolve-then-check
/// TOCTOU / DNS-rebinding window for call sites that invoke it: `ensure_safe_outbound_url`
/// validates the IPs returned by DNS at check time, but the HTTP client re-resolves
/// at connect time — a rebinding hostname can still land on an internal IP, and only
/// the connected peer address proves where the request actually went.
/// `None` (peer address unavailable, e.g. non-network responses) is allowed: there is
/// no peer to check. Invoked by `getBotInfo` and — since R-L8 — by every
/// payment driver that makes HTTP requests (AlipayF2F, Stripe, BTCPay,
/// Coinbase, MGate; EPay and CoinPayments make no HTTP requests). The full
/// fix — pinning the validated IPs into the HTTP client's resolver so the
/// client cannot re-resolve at all — is a design proposal in `notes-ws1c.md`
/// (it touches every outbound call site, incl. payment drivers).
pub fn reject_forbidden_peer_addr(addr: Option<SocketAddr>) -> AppResult<()> {
    if let Some(peer) = addr
        && is_forbidden_ssrf_ip(peer.ip())
    {
        return Err(AppError::validation(
            "目标服务解析到了受禁止的内网或元数据地址",
        ));
    }
    Ok(())
}

// =============================================================================
// 4. Open-Redirect Sanitizer (`H5`)
// =============================================================================

/// Sanitizes a frontend SPA `redirect` target so it can NEVER trigger an open redirect
/// or inject extra query/fragment parameters. Returns a clean relative path segment (default `"dashboard"`).
pub fn sanitize_relative_redirect(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return "dashboard".to_string();
    };
    let stripped = s
        .strip_prefix("#/")
        .or_else(|| s.strip_prefix('#'))
        .unwrap_or(s)
        .trim_start_matches('/');

    if stripped.is_empty()
        || stripped.len() > 128
        || stripped.contains("://")
        || stripped.contains("//")
        || stripped.contains('\\')
        || stripped.contains("..")
        || stripped.contains('@')
        || stripped.contains(':')
        || !stripped
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_'))
    {
        return "dashboard".to_string();
    }

    stripped.to_string()
}

// =============================================================================
// 5. CSV Formula Injection Defense (`M6`), LIKE Escaper (`M7`) & URI Redactor (`M10`)
// =============================================================================

/// Escapes a CSV cell per RFC 4180 AND neutralizes spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`).
pub fn csv_escape_safe(input: &str) -> String {
    let trimmed_start = input.trim_start_matches(' ');
    let first_byte = trimmed_start.as_bytes().first().copied();
    let is_pure_signed_number = matches!(first_byte, Some(b'-' | b'+'))
        && trimmed_start.len() > 1
        && trimmed_start[1..]
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.');

    let safe_val = if !is_pure_signed_number
        && matches!(
            input.as_bytes().first().copied().or(first_byte),
            Some(b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r')
        ) {
        format!("'{input}")
    } else {
        input.to_string()
    };

    if safe_val.contains(',')
        || safe_val.contains('"')
        || safe_val.contains('\n')
        || safe_val.contains('\r')
        || safe_val.starts_with('\'')
    {
        format!("\"{}\"", safe_val.replace('"', "\"\""))
    } else {
        safe_val
    }
}

/// Escapes SQL `LIKE` / `ILIKE` wildcard metacharacters (`\`, `%`, `_`) for `ESCAPE '\'`.
pub fn escape_like_pattern(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Redacts sensitive query parameter values (`token`, `access_token`, `auth_data`, `authorization`,
/// `verify`, `password`, `secret`, `sign`) for safe structured logging.
pub fn redact_uri_query(raw_uri: &str) -> String {
    let Some((path, query)) = raw_uri.split_once('?') else {
        return raw_uri.to_string();
    };
    if query.is_empty() {
        return path.to_string();
    }
    let redacted_pairs: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) => {
                let kl = k.trim().to_ascii_lowercase();
                if matches!(
                    kl.as_str(),
                    "token"
                        | "access_token"
                        | "auth_data"
                        | "authorization"
                        | "verify"
                        | "password"
                        | "secret"
                        | "sign"
                ) || kl.ends_with("_token")
                    || kl.ends_with("_key")
                {
                    format!("{k}=[REDACTED]")
                } else {
                    pair.to_string()
                }
            }
            None => pair.to_string(),
        })
        .collect();
    format!("{path}?{}", redacted_pairs.join("&"))
}

/// L32: standards-shaped `If-None-Match` weak comparison against a
/// bare (unquoted) etag value. Handles `*`, comma lists, quoted and
/// `W/`-prefixed tags; a substring of a longer tag never matches
/// (the old `contains` check 304'd on partial collisions).
pub fn if_none_match_matches(header_value: &str, etag: &str) -> bool {
    let etag = etag.trim().trim_matches('"');
    if etag.is_empty() {
        return false;
    }
    header_value.split(',').any(|candidate| {
        let candidate = candidate.trim();
        if candidate == "*" {
            return true;
        }
        let candidate = candidate.strip_prefix("W/").unwrap_or(candidate).trim();
        candidate.trim_matches('"') == etag
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_weak_comparison() {
        assert!(if_none_match_matches("\"abc\"", "abc"));
        assert!(if_none_match_matches("W/\"abc\"", "abc"));
        assert!(if_none_match_matches("\"x\", \"abc\"", "abc"));
        assert!(if_none_match_matches("*", "abc"));
        assert!(if_none_match_matches("abc", "abc"));
        assert!(!if_none_match_matches("\"abcd\"", "abc"));
        assert!(!if_none_match_matches("\"xabc\"", "abc"));
        assert!(!if_none_match_matches("", "abc"));
        assert!(!if_none_match_matches("\"abc\"", ""));
    }

    #[test]
    fn jwt_secret_strength_rejects_placeholders_and_short_secrets() {
        assert!(validate_jwt_secret_strength("short").is_err());
        assert!(validate_jwt_secret_strength("please-change-this-32-byte-jwt-secret-key").is_err());
        assert!(
            validate_jwt_secret_strength("replace-with-random-secret-at-least-32-chars").is_err()
        );
        assert!(validate_jwt_secret_strength("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(
            validate_jwt_secret_strength(
                "9f8e7d6c5b4a39281706f5e4d3c2b1a09f8e7d6c5b4a39281706f5e4d3c2b1a0"
            )
            .is_ok()
        );
    }

    #[test]
    fn trusted_proxy_ip_extraction_prevents_xff_spoofing() {
        let peer_direct: IpAddr = "203.0.113.50".parse().unwrap();
        let peer_proxy: IpAddr = "10.0.0.2".parse().unwrap();
        let trusted = parse_trusted_proxy_cidrs("10.0.0.0/8, 172.16.0.0/12");

        // Untrusted peer spoofing X-Forwarded-For -> ignored, returns peer IP
        assert_eq!(
            resolve_trusted_client_ip(Some(peer_direct), Some("1.2.3.4"), None, &trusted)
                .as_deref(),
            Some("203.0.113.50")
        );

        // Trusted proxy forwarding chain `spoofed, real_client, inner_proxy` -> picks `real_client`
        assert_eq!(
            resolve_trusted_client_ip(
                Some(peer_proxy),
                Some("8.8.8.8, 198.51.100.77, 172.16.1.5"),
                None,
                &trusted
            )
            .as_deref(),
            Some("198.51.100.77")
        );
    }

    #[test]
    fn subscribe_client_ip_cf_header_wins_over_xff_and_peer() {
        let cf_edge: IpAddr = "203.0.113.10".parse().unwrap();
        let trusted = parse_trusted_proxy_cidrs("203.0.113.0/24, 127.0.0.1/32");
        let cloudflare = parse_trusted_proxy_cidrs("203.0.113.0/24");

        // CF-Connecting-IP beats X-Forwarded-For and the peer, but only
        // when the peer is a Cloudflare edge node.
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(cf_edge),
                Some("198.51.100.77"),
                Some("198.51.100.77, 203.0.113.10"),
                None,
                &trusted,
                &cloudflare
            )
            .as_deref(),
            Some("198.51.100.77")
        );
        // Invalid CF header falls back to XFF.
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(cf_edge),
                Some("not-an-ip"),
                Some("198.51.100.77"),
                None,
                &trusted,
                &cloudflare
            )
            .as_deref(),
            Some("198.51.100.77")
        );
        // No headers at all: direct peer.
        assert_eq!(
            resolve_subscribe_client_ip(Some(cf_edge), None, None, None, &trusted, &cloudflare)
                .as_deref(),
            Some("203.0.113.10")
        );
        // Untrusted peer: every header is ignored, even a plausible CF one.
        let direct: IpAddr = "198.51.100.99".parse().unwrap();
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(direct),
                Some("1.2.3.4"),
                Some("1.2.3.4"),
                None,
                &trusted,
                &cloudflare
            )
            .as_deref(),
            Some("198.51.100.99")
        );
        // No peer at all: nothing to trust.
        assert_eq!(
            resolve_subscribe_client_ip(None, Some("1.2.3.4"), None, None, &trusted, &cloudflare),
            None
        );
    }

    /// R2-M1: a loopback-trusted peer (same-host Caddy, the default) must
    /// NOT make `CF-Connecting-IP` trustworthy — Caddy passes the header
    /// through untouched, so any client could otherwise forge its own
    /// "real IP" and bypass every per-IP rate limit. With no Cloudflare
    /// edge configured the header is ignored and the XFF walk / peer
    /// decides; with the edge ranges configured it is honoured again.
    #[test]
    fn subscribe_client_ip_cf_header_ignored_from_loopback_proxy() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let trusted = parse_trusted_proxy_cidrs("127.0.0.0/8, ::1/128");
        let no_cloudflare: Vec<IpCidr> = vec![];

        // Forged CF header from a client behind loopback Caddy: ignored.
        // XFF is walked right-to-left; the forged first hop is passed
        // over because the loopback peer is trusted and appended last.
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(loopback),
                Some("1.2.3.4"),
                Some("1.2.3.4, 127.0.0.1"),
                None,
                &trusted,
                &no_cloudflare
            )
            .as_deref(),
            Some("1.2.3.4")
        );
        // No XFF either: the peer itself, never the forged CF value.
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(loopback),
                Some("1.2.3.4"),
                None,
                None,
                &trusted,
                &no_cloudflare
            )
            .as_deref(),
            Some("127.0.0.1")
        );
        // Same request, but the peer IS a configured Cloudflare edge:
        // the header is honoured again.
        let cf_edge: IpAddr = "173.245.48.10".parse().unwrap();
        let cf_trusted = parse_trusted_proxy_cidrs("173.245.48.0/20, 127.0.0.1/32");
        let cf_ranges = parse_trusted_proxy_cidrs("173.245.48.0/20");
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(cf_edge),
                Some("198.51.100.77"),
                None,
                None,
                &cf_trusted,
                &cf_ranges
            )
            .as_deref(),
            Some("198.51.100.77")
        );
    }

    /// R3-M1: the STANDARD topology (`client -> Cloudflare -> Caddy on
    /// this host -> API`) never sees a Cloudflare edge as its TCP peer
    /// — the peer is loopback — so the CF header is unreachable there
    /// and the real IP comes from the XFF walk instead: Cloudflare
    /// writes the client IP, Caddy appends the edge IP, and the walk
    /// (right-to-left) skips the edge hop only when the edge ranges are
    /// in `TRUSTED_PROXIES`. With only `CLOUDFLARE_TRUSTED_PROXIES`
    /// filled, the walk stops at the untrusted edge hop and every
    /// Cloudflare user is attributed to one edge IP.
    #[test]
    fn subscribe_client_ip_xff_walk_crosses_trusted_cloudflare_edge() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let edge_range = "173.245.48.0/20";
        // Edge ranges in TRUSTED_PROXIES (the documented standard-topology
        // setup): the walk skips the edge hop and returns the real client.
        let trusted = parse_trusted_proxy_cidrs(&format!("127.0.0.1/32, {edge_range}"));
        let no_cloudflare: Vec<IpCidr> = vec![];
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(loopback),
                Some("1.2.3.4"), // forged CF header: ignored from loopback
                Some("198.51.100.77, 173.245.48.10"),
                None,
                &trusted,
                &no_cloudflare
            )
            .as_deref(),
            Some("198.51.100.77")
        );
        // Same request, edge ranges NOT in TRUSTED_PROXIES (the old
        // docs' "only fill CLOUDFLARE_TRUSTED_PROXIES" setup): the walk
        // stops at the edge hop — the failure R3-M1 documents.
        let loopback_only = parse_trusted_proxy_cidrs("127.0.0.1/32");
        let cf_only = parse_trusted_proxy_cidrs(edge_range);
        assert_eq!(
            resolve_subscribe_client_ip(
                Some(loopback),
                Some("198.51.100.77"),
                Some("198.51.100.77, 173.245.48.10"),
                None,
                &loopback_only,
                &cf_only
            )
            .as_deref(),
            Some("173.245.48.10")
        );
    }

    /// `app_url`: bare origin or origin + frontend entry path.
    /// Empty = unset; `http`/LAN legitimate (never fetched outbound).
    /// The path allowlist must reject every smuggling shape that
    /// `Url::parse` would normalize away or a downstream decoder
    /// would resurrect.
    #[test]
    fn app_url_validator_accepts_origin_and_entry_path_rejects_smuggling() {
        for ok in [
            "",
            "   ",
            "https://panel.example.com",
            "https://panel.example.com/",
            "http://panel.example.com",
            "http://192.168.1.10:18080",
            "https://panel.example.com/app/",
            "https://panel.example.com/app",
            "https://panel.example.com/a-b_c.d~e/f2",
            "http://127.0.0.1:7001/console/",
        ] {
            assert!(validate_app_url(ok).is_ok(), "should accept {ok:?}");
        }
        for bad in [
            "panel.example.com",
            "//panel.example.com/app/",
            "ftp://panel.example.com",
            "javascript:alert(1)",
            "data:text/html;base64,PHNjcmlwdD4=",
            "https://",
            "https://panel.example.com/?x=1",
            "https://panel.example.com/app/?x=1",
            "https://panel.example.com/#frag",
            "https://panel.example.com/app/#",
            "https://panel.example.com/app/?",
            "https://user:pass@panel.example.com",
            "https://user@panel.example.com/app/",
            // double slash / empty segment (protocol-relative smuggling)
            "https://panel.example.com//evil.com",
            "https://panel.example.com/app//x",
            "https://panel.example.com/app//",
            // dot segments, raw and encoded
            "https://panel.example.com/../admin",
            "https://panel.example.com/app/../api",
            "https://panel.example.com/./app",
            "https://panel.example.com/%2e%2e/admin",
            "https://panel.example.com/%2E%2E%2fadmin",
            // encoded separators / backslash
            "https://panel.example.com/app%2f..%2fapi",
            "https://panel.example.com/app%5capi",
            "https://panel.example.com\\app",
            "https://panel.example.com/app\\..\\api",
            // whitespace / control / non-allowlist chars in path
            "https://panel.example.com/kun kun",
            "https://panel.example.com/app\u{0007}",
            "https://panel.example.com/app@evil.com",
            "https://panel.example.com/app:8080",
            "https://panel.example.com/入口",
        ] {
            assert!(validate_app_url(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn app_url_helpers_split_frontend_and_origin() {
        assert_eq!(
            frontend_url(" https://panel.example.com/app/ "),
            "https://panel.example.com/app"
        );
        assert_eq!(
            origin_url("https://panel.example.com/app/"),
            "https://panel.example.com"
        );
        assert_eq!(
            origin_url("http://192.168.1.10:18080/console/"),
            "http://192.168.1.10:18080"
        );
        assert_eq!(
            origin_url("https://panel.example.com"),
            "https://panel.example.com"
        );
        // Human links: entry path => hash route, bare origin => plain.
        assert_eq!(
            frontend_page_url(
                "https://panel.example.com/app/",
                "login?verify=abc",
                "login?verify=abc"
            ),
            "https://panel.example.com/app/#/login?verify=abc"
        );
        assert_eq!(
            frontend_page_url(
                "https://panel.example.com",
                "orders/T1",
                "orders?trade_no=T1"
            ),
            "https://panel.example.com/orders/T1"
        );
        assert_eq!(
            frontend_page_url(
                "https://panel.example.com/app/",
                "orders/T1",
                "orders?trade_no=T1"
            ),
            "https://panel.example.com/app/#/orders?trade_no=T1"
        );
        assert_eq!(
            frontend_page_url("https://panel.example.com/app/", "register", "register"),
            "https://panel.example.com/app/#/register"
        );
        // Trailing slash or not, concatenation never doubles the slash:
        // `frontend_url` trims trailing slashes and `origin_url` returns
        // a bare origin serialization, so callers appending `/...` (or
        // `/#/...`) always get exactly one separator.
        for base in [
            "https://panel.example.com/app",
            "https://panel.example.com/app/",
        ] {
            assert_eq!(frontend_url(base), "https://panel.example.com/app");
            assert_eq!(origin_url(base), "https://panel.example.com");
            assert_eq!(
                frontend_page_url(base, "login?verify=abc", "login?verify=abc"),
                "https://panel.example.com/app/#/login?verify=abc"
            );
            assert_eq!(
                frontend_page_url(base, "orders/T1", "orders?trade_no=T1"),
                "https://panel.example.com/app/#/orders?trade_no=T1"
            );
            assert_eq!(
                format!("{}/api/v1/guest/payment/notify/m/u", origin_url(base)),
                "https://panel.example.com/api/v1/guest/payment/notify/m/u"
            );
        }
        for base in ["https://panel.example.com", "https://panel.example.com/"] {
            assert_eq!(frontend_url(base), "https://panel.example.com");
            assert_eq!(origin_url(base), "https://panel.example.com");
            assert_eq!(
                frontend_page_url(base, "login?verify=abc", "login?verify=abc"),
                "https://panel.example.com/login?verify=abc"
            );
            assert_eq!(
                frontend_page_url(base, "orders/T1", "orders?trade_no=T1"),
                "https://panel.example.com/orders/T1"
            );
            assert_eq!(
                format!("{}/api/v1/guest/telegram/webhook", origin_url(base)),
                "https://panel.example.com/api/v1/guest/telegram/webhook"
            );
        }
    }

    /// P3-M1: a browser-loaded URL (login background) is syntax-only —
    /// http(s) + host, no credentials; a path/query/fragment is fine
    /// (the background URL carries a path), and `http` + private/LAN
    /// hosts are legitimate because the browser fetches it, not the
    /// server. `validate_app_url` would reject the path; the SSRF
    /// validator would demand https + a public host.
    #[test]
    fn browser_url_validator_allows_paths_and_private_hosts() {
        assert!(validate_browser_url("").is_ok());
        assert!(validate_browser_url("   ").is_ok());
        assert!(validate_browser_url("https://tc.565585.xyz/i/2026/09/12/5jqm2u.png").is_ok());
        assert!(validate_browser_url("http://192.168.1.10:8080/bg.jpg").is_ok());
        assert!(validate_browser_url("https://example.com/bg.jpg?x=1#f").is_ok());
        assert!(validate_browser_url("tc.565585.xyz/i/2026/09/12/5jqm2u.png").is_err());
        assert!(validate_browser_url("ftp://example.com/bg.jpg").is_err());
        assert!(validate_browser_url("https://").is_err());
        assert!(validate_browser_url("https://user:pass@example.com/bg.jpg").is_err());
    }

    #[test]
    fn ssrf_validator_blocks_private_loopback_and_metadata_targets() {
        assert!(
            validate_public_http_url("http://169.254.169.254/latest/meta-data/", true).is_err()
        );
        assert!(validate_public_http_url("https://127.0.0.1:8080/api", true).is_err());
        assert!(validate_public_http_url("https://10.1.2.3/webhook", true).is_err());
        assert!(validate_public_http_url("https://[::ffff:127.0.0.1]/x", true).is_err());
        assert!(validate_public_http_url("file:///etc/passwd", true).is_err());
        assert!(validate_public_http_url("https://localhost/api", true).is_err());
        assert!(
            validate_public_http_url("https://api.stripe.com/v1/checkout/sessions", false).is_ok()
        );
    }

    /// C-L2: node hosts must be bare IPs or DNS names.
    #[test]
    fn node_host_validator_rejects_smuggled_hosts() {
        assert!(validate_node_host("node1.example.com").is_ok());
        assert!(validate_node_host("203.0.113.10").is_ok());
        assert!(validate_node_host("[2001:db8::1]").is_ok());
        assert!(validate_node_host("victim.com@attacker.com").is_err());
        assert!(validate_node_host("example.com/path").is_err());
        assert!(validate_node_host("example.com:8443").is_err());
        assert!(validate_node_host("example.com?x=1").is_err());
        assert!(validate_node_host("exam ple.com").is_err());
        assert!(validate_node_host("").is_err());
        assert!(validate_node_host("   ").is_err());
    }

    /// F-27: post-connect peer check rejects forbidden peers (the address the request
    /// actually connected to) and allows public peers / unknown peers.
    #[test]
    fn forbidden_peer_addr_check_rejects_internal_peers() {
        let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(reject_forbidden_peer_addr(Some(loopback)).is_err());
        let private: SocketAddr = "10.0.0.5:443".parse().unwrap();
        assert!(reject_forbidden_peer_addr(Some(private)).is_err());
        let metadata: SocketAddr = "169.254.169.254:80".parse().unwrap();
        assert!(reject_forbidden_peer_addr(Some(metadata)).is_err());
        let public: SocketAddr = "149.154.167.220:443".parse().unwrap();
        assert!(reject_forbidden_peer_addr(Some(public)).is_ok());
        assert!(reject_forbidden_peer_addr(None).is_ok());
    }

    /// R-L7: a bare hostname resolving to a private/loopback IP is rejected,
    /// exactly like the URL form — the SMTP posture must match getBotInfo's.
    #[tokio::test]
    async fn safe_outbound_host_rejects_hostnames_resolving_to_private_ips() {
        // Literal private/loopback IPs: rejected without DNS.
        assert!(
            ensure_safe_outbound_host("127.0.0.1", 465, true)
                .await
                .is_err()
        );
        assert!(
            ensure_safe_outbound_host("10.0.0.5", 465, true)
                .await
                .is_err()
        );
        // `localhost` resolves to 127.0.0.1 — rejected via DNS, not literals.
        assert!(
            ensure_safe_outbound_host("localhost", 465, true)
                .await
                .is_err()
        );
        // Unresolvable hostnames fail closed (never silently pass).
        assert!(
            ensure_safe_outbound_host("nonexistent.invalid", 465, true)
                .await
                .is_err()
        );
        assert!(ensure_safe_outbound_host("", 465, true).await.is_err());
        // Dev carve-out off: everything passes (mirrors
        // `ensure_safe_outbound_url` with `enforce_ssrf = false`).
        assert!(
            ensure_safe_outbound_host("localhost", 465, false)
                .await
                .is_ok()
        );
    }

    /// F-27: `getBotInfo`-style enforcement rejects loopback/private targets when
    /// `enforce_ssrf` is on, while the old `enforce=false` path lets them through.
    #[tokio::test]
    async fn ensure_safe_outbound_url_enforcement_flag_matters() {
        assert!(
            ensure_safe_outbound_url("https://127.0.0.1:8080/botTOKEN/getMe", true, true)
                .await
                .is_err()
        );
        assert!(
            ensure_safe_outbound_url("https://localhost:8080/botTOKEN/getMe", true, true)
                .await
                .is_err()
        );
        assert!(
            ensure_safe_outbound_url("https://127.0.0.1:8080/botTOKEN/getMe", true, false)
                .await
                .is_ok()
        );
    }

    #[test]
    fn redirect_sanitizer_blocks_open_redirects_and_allows_spa_paths() {
        assert_eq!(
            sanitize_relative_redirect(Some("https://evil.com")),
            "dashboard"
        );
        assert_eq!(
            sanitize_relative_redirect(Some("//evil.com/login")),
            "dashboard"
        );
        assert_eq!(
            sanitize_relative_redirect(Some("javascript:alert(1)")),
            "dashboard"
        );
        assert_eq!(
            sanitize_relative_redirect(Some("dashboard&verify=hijack")),
            "dashboard"
        );
        assert_eq!(
            sanitize_relative_redirect(Some("/orders/20261201")),
            "orders/20261201"
        );
        assert_eq!(sanitize_relative_redirect(Some("#/tickets")), "tickets");
    }

    #[test]
    fn csv_escaper_neutralizes_formula_injection() {
        assert_eq!(
            csv_escape_safe("=cmd|'/c calc'!A0@evil.com"),
            "\"'=cmd|'/c calc'!A0@evil.com\""
        );
        assert_eq!(csv_escape_safe("@SUM(A1:A2)"), "\"'@SUM(A1:A2)\"");
        assert_eq!(csv_escape_safe("-250"), "-250");
        assert_eq!(csv_escape_safe("normal@example.com"), "normal@example.com");
    }

    #[test]
    fn uri_redactor_masks_sensitive_query_tokens() {
        assert_eq!(
            redact_uri_query("/api/v1/server/UniProxy/user?node_id=1&token=secret123"),
            "/api/v1/server/UniProxy/user?node_id=1&token=[REDACTED]"
        );
        assert_eq!(
            redact_uri_query("/api/v1/guest/telegram/webhook?access_token=abcdef"),
            "/api/v1/guest/telegram/webhook?access_token=[REDACTED]"
        );
    }

    #[test]
    fn real_ip_behind_cloudflare_and_loopback_proxy() {
        let trusted = parse_trusted_proxy_cidrs("127.0.0.0/8,::1/128");
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        // client -> CF edge (2400:cb00::/32) -> nginx appends edge to XFF
        let got = resolve_real_client_ip(
            Some(loopback),
            Some("203.0.113.7"),
            Some("203.0.113.7, 2400:cb00:1179:1000::1"),
            Some("2400:cb00:1179:1000::1"),
            &trusted,
            &[],
            true,
        );
        assert_eq!(got.as_deref(), Some("203.0.113.7"));
        // No CF header: XFF walk skips the edge hop.
        let got = resolve_real_client_ip(
            Some(loopback),
            None,
            Some("198.51.100.9, 104.16.1.2"),
            None,
            &trusted,
            &[],
            true,
        );
        assert_eq!(got.as_deref(), Some("198.51.100.9"));
    }

    #[test]
    fn real_ip_anti_spoof() {
        let trusted = parse_trusted_proxy_cidrs("127.0.0.0/8,::1/128");
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        // Direct forger via nginx: nginx appends forger's real address;
        // forged CF header + forged left XFF entries are ignored.
        let got = resolve_real_client_ip(
            Some(loopback),
            Some("203.0.113.7"),
            Some("203.0.113.7, 2400:cb00::1, 198.51.100.66"),
            Some("198.51.100.66"),
            &trusted,
            &[],
            true,
        );
        assert_eq!(got.as_deref(), Some("198.51.100.66"));
        // Direct-to-origin (untrusted peer): all headers ignored.
        let direct: IpAddr = "198.51.100.66".parse().unwrap();
        let got = resolve_real_client_ip(
            Some(direct),
            Some("203.0.113.7"),
            Some("203.0.113.7"),
            Some("203.0.113.7"),
            &trusted,
            &[],
            true,
        );
        assert_eq!(got.as_deref(), Some("198.51.100.66"));
        // Toggle off: peer only.
        let got = resolve_real_client_ip(
            Some(loopback),
            Some("203.0.113.7"),
            Some("203.0.113.7, 2400:cb00::1"),
            None,
            &trusted,
            &[],
            false,
        );
        assert_eq!(got.as_deref(), Some("127.0.0.1"));
        // Loopback alone does not prove Cloudflare (R2-M1).
        let got = resolve_real_client_ip(
            Some(loopback),
            Some("203.0.113.7"),
            None,
            None,
            &trusted,
            &[],
            true,
        );
        assert_eq!(got.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn embedded_v4_transition_addresses_rejected() {
        for ip in [
            "64:ff9b::7f00:1",    // NAT64 -> 127.0.0.1
            "64:ff9b::a9fe:a9fe", // NAT64 -> 169.254.169.254
            "2002:7f00:1::",      // 6to4 -> 127.0.0.1
            "2001:0:7f00:1::",    // Teredo server 127.0.0.1
            "::7f00:1",           // v4-compatible 127.0.0.1
            "fec0::1",            // site-local
        ] {
            assert!(
                is_forbidden_ssrf_ip(ip.parse().unwrap()),
                "{ip} must be forbidden"
            );
        }
        // Public embedded addresses stay allowed.
        assert!(!is_forbidden_ssrf_ip("64:ff9b::808:808".parse().unwrap()));
        assert!(!is_forbidden_ssrf_ip(
            "2606:4700:4700::1111".parse().unwrap()
        ));
    }
}
