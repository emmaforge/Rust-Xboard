//! Subscription-client identification from the `User-Agent` header
//! (SubscriptionGuard port).
//!
//! Subscription clients (Clash / Clash Meta / SingBox / Shadowrocket /
//! Quantumult X / Surge / Stash / Loon / Surfboard / V2RayNG / NekoBox /
//! FlClash ...) each send a characteristic `User-Agent`. This module turns
//! it into a short human label for the anti-sharing log, e.g.
//! `Clash Meta 1.18.0`.
//!
//! Matching is specific-before-generic: `ClashMeta`/`Mihomo` must be
//! checked before `Clash`, because `clashmeta` contains `clash`. When no
//! known client matches, the first whitespace-separated token of the UA is
//! shown (truncated); an empty UA reports `未知`.
//!
//! This is deliberately separate from `user_agent::describe_user_agent`
//! (browser/OS labels for the login/session pages) and from
//! `xboard_protocols::resolve_client_info` (protocol routing): subscription
//! clients are identified here, by name, for display only.

/// Short display label for a subscription client's `User-Agent`, e.g.
/// `Clash Meta 1.18.0`, `Shadowrocket`, `未知`.
pub fn describe_subscribe_client(user_agent: Option<&str>) -> String {
    let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return "未知".to_string();
    };
    let lower = ua.to_ascii_lowercase();
    // (needle, label) in priority order — specific before generic.
    const CLIENTS: &[(&str, &str)] = &[
        ("clashmeta", "Clash Meta"),
        ("mihomo", "Clash Meta"),
        ("sing-box", "SingBox"),
        ("singbox", "SingBox"),
        ("shadowrocket", "Shadowrocket"),
        ("quantumult x", "Quantumult X"),
        ("quantumult", "Quantumult X"),
        ("surge", "Surge"),
        ("stash", "Stash"),
        ("loon", "Loon"),
        ("surfboard", "Surfboard"),
        ("v2rayng", "V2RayNG"),
        ("nekobox", "NekoBox"),
        ("flclash", "FlClash"),
        ("clash verge", "Clash Verge"),
        ("verge", "Clash Verge"),
        ("clash nyanpasu", "Clash Nyanpasu"),
        ("nyanpasu", "Clash Nyanpasu"),
        ("hiddify", "Hiddify"),
        ("karing", "Karing"),
        ("streisand", "Streisand"),
        ("v2ray", "V2Ray"),
        ("clash", "Clash"),
    ];
    for (needle, label) in CLIENTS {
        if let Some(pos) = lower.find(needle) {
            let version = extract_version(&lower[pos + needle.len()..]);
            return match version {
                Some(v) => format!("{label} {v}"),
                None => label.to_string(),
            };
        }
    }
    // Unknown client: show the first token of the UA, truncated.
    let first = ua.split_whitespace().next().unwrap_or("");
    let short: String = first.chars().take(48).collect();
    if short.is_empty() {
        "未知".to_string()
    } else {
        short
    }
}

/// Extracts a `X.Y[.Z]` version from the text right after a client token,
/// e.g. `/1.18.0` or ` 2.5.1`. Returns `None` when nothing version-like
/// follows.
fn extract_version(after: &str) -> Option<String> {
    let after = after.trim_start_matches(['/', ' ', '-']);
    let after = after.strip_prefix('v').unwrap_or(after);
    let mut end = 0;
    let mut dots = 0;
    for (i, c) in after.char_indices() {
        if c.is_ascii_digit() {
            end = i + 1;
        } else if c == '.' && dots < 2 && end > 0 && i == end {
            dots += 1;
            end = i + 1;
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let v = &after[..end];
    // Require at least one digit and no trailing dot.
    if v.chars().any(|c| c.is_ascii_digit()) && !v.ends_with('.') {
        Some(v.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_clients() {
        assert_eq!(
            describe_subscribe_client(Some("ClashMeta/1.18.0")),
            "Clash Meta 1.18.0"
        );
        assert_eq!(
            describe_subscribe_client(Some("mihomo/1.19.0")),
            "Clash Meta 1.19.0"
        );
        assert_eq!(
            describe_subscribe_client(Some("sing-box/1.12.0")),
            "SingBox 1.12.0"
        );
        assert_eq!(
            describe_subscribe_client(Some("Shadowrocket/2.2.31")),
            "Shadowrocket 2.2.31"
        );
        assert_eq!(
            describe_subscribe_client(Some("Quantumult X/1.0.40")),
            "Quantumult X 1.0.40"
        );
        assert_eq!(
            describe_subscribe_client(Some("Surge/5.9.0")),
            "Surge 5.9.0"
        );
        assert_eq!(
            describe_subscribe_client(Some("Stash/2.6.2")),
            "Stash 2.6.2"
        );
        assert_eq!(describe_subscribe_client(Some("Loon/3.2.2")), "Loon 3.2.2");
        assert_eq!(
            describe_subscribe_client(Some("Surfboard/2.25.1")),
            "Surfboard 2.25.1"
        );
        assert_eq!(
            describe_subscribe_client(Some("v2rayNG/1.9.35")),
            "V2RayNG 1.9.35"
        );
        assert_eq!(
            describe_subscribe_client(Some("NekoBox/1.3.8")),
            "NekoBox 1.3.8"
        );
        assert_eq!(
            describe_subscribe_client(Some("FlClash/0.8.80")),
            "FlClash 0.8.80"
        );
        // `clashmeta` must win over the generic `clash` substring.
        assert_eq!(
            describe_subscribe_client(Some("clash-verge/2.0")),
            "Clash Verge 2.0"
        );
        assert_eq!(
            describe_subscribe_client(Some("Clash/1.11.8")),
            "Clash 1.11.8"
        );
        // No version present: bare label.
        assert_eq!(
            describe_subscribe_client(Some("Shadowrocket")),
            "Shadowrocket"
        );
    }

    #[test]
    fn unknown_and_empty() {
        assert_eq!(describe_subscribe_client(Some("curl/8.5.0")), "curl/8.5.0");
        assert_eq!(
            describe_subscribe_client(Some("SomeWeirdClient 1.0 (Linux)")),
            "SomeWeirdClient"
        );
        assert_eq!(describe_subscribe_client(None), "未知");
        assert_eq!(describe_subscribe_client(Some("")), "未知");
        assert_eq!(describe_subscribe_client(Some("   ")), "未知");
    }
}
