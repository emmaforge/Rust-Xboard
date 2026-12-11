//! Minimal User-Agent description for the "active sessions" list.
//!
//! Turns a raw `User-Agent` header into a short human-readable label such
//! as `iPhone · Safari` or `Windows · Chrome`. Hand-written substring
//! matching on purpose: the panel has no UA-parsing dependency, and the
//! label only needs to be recognizable, not exact.
//!
//! Rules:
//! - Empty / missing UA -> `未知设备`.
//! - Recognized OS + browser -> `{OS} · {Browser}`.
//! - Recognized OS but no known browser -> just the OS.
//! - Nothing recognized -> the first token of the raw UA, truncated, so a
//!   weird client still shows something identifiable instead of a blank.

/// Short human-readable device label for a raw User-Agent header value.
pub fn describe_user_agent(user_agent: Option<&str>) -> String {
    let Some(raw) = user_agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return "未知设备".to_string();
    };

    let os = detect_os(raw);
    let browser = detect_browser(raw);
    match (os, browser) {
        (Some(os), Some(browser)) => format!("{os} · {browser}"),
        (Some(os), None) => os.to_string(),
        (None, Some(browser)) => browser.to_string(),
        (None, None) => {
            // Unrecognized UA: show its first token so the row is not blank.
            let first = raw.split_whitespace().next().unwrap_or(raw);
            let mut label: String = first.chars().take(48).collect();
            if first.chars().count() > 48 {
                label.push('…');
            }
            label
        }
    }
}

/// Operating system / device family, if recognizable.
fn detect_os(ua: &str) -> Option<&'static str> {
    if ua.contains("iPhone") {
        Some("iPhone")
    } else if ua.contains("iPad") {
        Some("iPad")
    } else if ua.contains("Android") {
        Some("Android")
    } else if ua.contains("Windows NT") {
        Some("Windows")
    } else if ua.contains("Macintosh") {
        Some("macOS")
    } else if ua.contains("CrOS") {
        Some("ChromeOS")
    } else if ua.contains("Linux") {
        Some("Linux")
    } else {
        None
    }
}

/// Browser, if recognizable. Edge must be checked before Chrome: Edge's UA
/// contains a `Chrome/` token too.
fn detect_browser(ua: &str) -> Option<&'static str> {
    if ua.contains("Edg/") || ua.contains("Edge/") {
        Some("Edge")
    } else if ua.contains("Firefox/") {
        Some("Firefox")
    } else if ua.contains("Chrome/") {
        Some("Chrome")
    } else if ua.contains("Safari/") {
        Some("Safari")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iphone_safari() {
        assert_eq!(
            describe_user_agent(Some(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Mobile/15E148 Safari/604.1"
            )),
            "iPhone · Safari"
        );
    }

    #[test]
    fn windows_chrome() {
        assert_eq!(
            describe_user_agent(Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36"
            )),
            "Windows · Chrome"
        );
    }

    #[test]
    fn android_chrome() {
        assert_eq!(
            describe_user_agent(Some(
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.6099.43 Mobile Safari/537.36"
            )),
            "Android · Chrome"
        );
    }

    #[test]
    fn macos_safari_and_edge_before_chrome() {
        assert_eq!(
            describe_user_agent(Some(
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.1 Safari/605.1.15"
            )),
            "macOS · Safari"
        );
        // Edge UA carries a Chrome/ token; Edge must win.
        assert_eq!(
            describe_user_agent(Some(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36 Edg/120.0.0.0"
            )),
            "Windows · Edge"
        );
    }

    #[test]
    fn missing_or_empty_is_unknown() {
        assert_eq!(describe_user_agent(None), "未知设备");
        assert_eq!(describe_user_agent(Some("   ")), "未知设备");
    }

    #[test]
    fn unrecognized_ua_shows_first_token() {
        assert_eq!(
            describe_user_agent(Some("SomeWeirdClient/1.2.3 (something)")),
            "SomeWeirdClient/1.2.3"
        );
    }
}
