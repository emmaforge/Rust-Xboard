//! Offline IPv4 geolocation for the subscription anti-sharing log
//! (SubscriptionGuard port).
//!
//! Data: `crates/core/data/ip2region_v4.xdb`, vendored from the ip2region
//! project (<https://github.com/lionsoul2014/ip2region>,
//! `data/ip2region_v4.xdb` on master; 11,123,858 bytes, header `created_at`
//! 1795500917 = 2026-11-24). The database is embedded in the binary with
//! `include_bytes!`, so there is no runtime data file to deploy, lose, or
//! keep in sync — and a lookup can never fail the subscription request:
//! anything unresolvable is reported as `未知`.
//!
//! Updating the data: re-download the same file, replace
//! `crates/core/data/ip2region_v4.xdb`, rebuild. The upstream file changes
//! a few times a year; re-check the header `created_at` (first 256-byte
//! header: version u16 LE at 0, index_policy u16 LE at 2, `created_at` u32
//! LE at offset 4, start_index_ptr u32 LE at 8, end_index_ptr u32 LE at
//! 12) whenever the panel is re-released. IPv6 addresses are reported as
//! `IPv6` by design — the vendored database is IPv4-only, matching the
//! original plugin, which returned `'IPv6'` for any non-IPv4 address.
//!
//! Record format (v4 xdb): `国家|省份|城市|ISP|国家代码` — note there is
//! NO `区域` field, unlike the older v3 `国家|区域|省份|城市|ISP` layout.
//! Display format: `国家 省份 城市` with `0`/empty segments dropped
//! (e.g. `中国 广东省 深圳市`, `United States California Mountain View`).
//! Private / loopback / link-local addresses report `内网IP`; anything the
//! database does not know reports `未知`.

use std::net::IpAddr;

/// The vendored ip2region v4 database, embedded at compile time.
static IP2REGION_V4_DB: &[u8] = include_bytes!("../data/ip2region_v4.xdb");

/// Creation timestamp (seconds since epoch) baked into the vendored database
/// header. Useful for spotting a stale database; see the module docs for
/// the update procedure.
pub fn db_created_at() -> u32 {
    if IP2REGION_V4_DB.len() < 12 {
        return 0;
    }
    u32::from_le_bytes(IP2REGION_V4_DB[4..8].try_into().unwrap_or([0, 0, 0, 0]))
}

/// Human-readable region for an IP string, never fails.
///
/// - IPv6 (non-private) -> `IPv6`
/// - Private / loopback / link-local / unspecified -> `内网IP`
/// - IPv4 found in the database -> `国家 省份 城市` (`0` segments dropped)
/// - Anything else (unparsable, not in the database) -> `未知`
pub fn lookup_geo(ip: &str) -> String {
    let Ok(addr) = ip.trim().parse::<IpAddr>() else {
        return "未知".to_string();
    };
    lookup_geo_addr(addr)
}

/// Same as [`lookup_geo`] for an already-parsed address.
pub fn lookup_geo_addr(addr: IpAddr) -> String {
    match addr {
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() || v6.is_unicast_link_local() {
                return "内网IP".to_string();
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                // IPv4-mapped IPv6 (e.g. ::ffff:1.2.3.4) is really an IPv4
                // address; look it up as such.
                return lookup_ipv4(v4);
            }
            // Unique-local IPv6 (fc00::/7) is private address space.
            if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                return "内网IP".to_string();
            }
            "IPv6".to_string()
        }
        IpAddr::V4(v4) => {
            if v4.is_unspecified() || v4.is_loopback() || v4.is_link_local() || v4.is_private() {
                return "内网IP".to_string();
            }
            lookup_ipv4(v4)
        }
    }
}

fn lookup_ipv4(v4: std::net::Ipv4Addr) -> String {
    let raw = match xdb_parse::search_by_ipaddr(IpAddr::V4(v4), IP2REGION_V4_DB) {
        Ok(raw) => raw,
        Err(_) => return "未知".to_string(),
    };
    format_region(raw)
}

/// Formats a raw ip2region v4 `国家|省份|城市|ISP|国家代码` record as
/// `国家 省份 城市`, dropping `0`/empty segments. Returns `未知` when
/// nothing meaningful remains.
pub fn format_region(raw: &str) -> String {
    let parts: Vec<&str> = raw.split('|').collect();
    let pick = |i: usize| parts.get(i).copied().filter(|s| !s.is_empty() && *s != "0");
    let mut out: Vec<&str> = Vec::with_capacity(3);
    for i in [0usize, 1, 2] {
        if let Some(p) = pick(i) {
            out.push(p);
        }
    }
    if out.is_empty() {
        "未知".to_string()
    } else {
        out.join(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values verified against the vendored database with the
    // `xdb-parse` reference reader (2026-12-08).
    #[test]
    fn known_ips() {
        assert_eq!(lookup_geo("223.5.5.5"), "中国 浙江省 杭州市");
        assert_eq!(lookup_geo("114.114.114.114"), "中国 江苏省 南京市");
        assert_eq!(lookup_geo("202.96.128.86"), "中国 广东省 广州市");
        assert_eq!(
            lookup_geo("8.8.8.8"),
            "United States California Mountain View"
        );
        assert_eq!(lookup_geo("1.1.1.1"), "Australia Queensland Brisbane");
        assert_eq!(lookup_geo("103.45.12.34"), "中国 广东省 深圳市");
    }

    #[test]
    fn private_and_special_ips() {
        assert_eq!(lookup_geo("127.0.0.1"), "内网IP");
        assert_eq!(lookup_geo("192.168.1.1"), "内网IP");
        assert_eq!(lookup_geo("10.0.0.5"), "内网IP");
        assert_eq!(lookup_geo("172.16.0.9"), "内网IP");
        assert_eq!(lookup_geo("::1"), "内网IP");
        assert_eq!(lookup_geo("2409:8c00::1"), "IPv6");
    }

    #[test]
    fn unknown_and_garbage() {
        assert_eq!(lookup_geo("not-an-ip"), "未知");
        assert_eq!(lookup_geo(""), "未知");
        assert_eq!(lookup_geo("999.1.1.1"), "未知");
    }

    #[test]
    fn format_region_drops_zero_segments() {
        assert_eq!(
            format_region("中国|广东省|深圳市|电信|CN"),
            "中国 广东省 深圳市"
        );
        assert_eq!(
            format_region("United States|California|Mountain View|Google LLC|US"),
            "United States California Mountain View"
        );
        assert_eq!(format_region("中国|0|杭州市|阿里|CN"), "中国 杭州市");
        assert_eq!(format_region("0|0|0|0|0"), "未知");
        assert_eq!(format_region(""), "未知");
    }

    #[test]
    fn vendored_db_is_fresh_enough() {
        // The vendored database must not be silently ancient: fail loudly
        // in CI when it is older than ~2 years so someone re-downloads it.
        let created = db_created_at();
        assert!(created > 0, "vendored xdb header unreadable");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let age_days = now.saturating_sub(created) / 86_400;
        assert!(
            age_days < 730,
            "vendored ip2region db is {age_days} days old; re-download data/ip2region_v4.xdb"
        );
    }
}
