//! TLS certificate config (`cert_config`) handling for node admin.
//!
//! Certificate issuance and renewal live in xbnode (certmagic: ACME HTTP-01 /
//! DNS-01, self-signed, file, content); the panel only stores `cert_config`
//! and forwards it verbatim with the node config. Two safety rules live here:
//!
//! - Admin reads never echo secrets in plaintext: DNS provider keys/tokens
//!   in `dns_env` and the `key_content` private key are masked.
//! - Saving a masked value back preserves the stored secret instead of
//!   overwriting it with the mask.

use serde_json::{Map, Value};

/// Placeholder shown to admins in place of a stored secret. The frontend
/// displays exactly this string; saving it back keeps the stored value.
pub const CERT_SECRET_MASK: &str = "••••••••";

/// Names that mark a `dns_env` entry as secret. Covers every provider in
/// xbnode `docs-dns-providers.md` (tokens, API keys, access secrets).
pub fn is_cert_secret_key(key: &str) -> bool {
    let upper = key.trim().to_ascii_uppercase();
    upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("PASSWD")
        || upper.contains("API_KEY")
        || upper.contains("APIKEY")
        || upper.contains("ACCESS_KEY")
        || upper.ends_with("_KEY")
        || upper == "KEY"
        || upper.contains("PRIVATE")
}

/// Parse a `dns_env` value (object map, or legacy `KEY=VALUE` lines) into entries.
pub fn parse_dns_env(value: &Value) -> Vec<(String, String)> {
    match value {
        Value::Object(map) => map
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect(),
        Value::String(text) => text
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let (k, v) = line.split_once('=')?;
                let k = k.trim();
                if k.is_empty() {
                    return None;
                }
                Some((k.to_string(), v.trim().to_string()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Mask secrets inside a stored `cert_config` for admin display.
pub fn mask_cert_config_for_admin(cert: &Value) -> Value {
    let Value::Object(map) = cert else {
        return cert.clone();
    };
    let mut out = map.clone();
    if let Some(Value::String(key)) = out.get("key_content")
        && !key.is_empty()
    {
        out.insert(
            "key_content".to_string(),
            Value::String(CERT_SECRET_MASK.to_string()),
        );
    }
    if let Some(dns_env) = out.get("dns_env").cloned() {
        match &dns_env {
            Value::Object(env) => {
                let mut masked = Map::new();
                for (k, v) in env {
                    if is_cert_secret_key(k)
                        && let Value::String(s) = v
                        && !s.is_empty()
                    {
                        masked.insert(k.clone(), Value::String(CERT_SECRET_MASK.to_string()));
                    } else {
                        masked.insert(k.clone(), v.clone());
                    }
                }
                out.insert("dns_env".to_string(), Value::Object(masked));
            }
            Value::String(_) => {
                let masked = parse_dns_env(&dns_env)
                    .into_iter()
                    .map(|(k, v)| {
                        if is_cert_secret_key(&k) && !v.is_empty() {
                            format!("{k}={CERT_SECRET_MASK}")
                        } else {
                            format!("{k}={v}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                out.insert("dns_env".to_string(), Value::String(masked));
            }
            _ => {}
        }
    }
    Value::Object(out)
}

/// Merge an incoming `cert_config` over the stored one: a masked secret
/// (exactly `CERT_SECRET_MASK`) keeps the stored value instead of
/// overwriting it. Non-secret fields and genuinely new secrets pass through
/// unchanged. Clearing `dns_env` (empty object/string) clears it.
pub fn merge_cert_config_for_save(existing: Option<&Value>, incoming: &Value) -> Value {
    let Value::Object(incoming_map) = incoming else {
        return incoming.clone();
    };
    let Some(existing) = existing else {
        return incoming.clone();
    };
    let Value::Object(existing_map) = existing else {
        return incoming.clone();
    };
    let mut out = incoming_map.clone();
    if let Some(Value::String(v)) = out.get("key_content")
        && v == CERT_SECRET_MASK
        && let Some(Value::String(stored)) = existing_map.get("key_content")
        && !stored.is_empty()
    {
        out.insert("key_content".to_string(), Value::String(stored.clone()));
    }
    if let Some(incoming_env) = out.get("dns_env").cloned()
        && let Some(existing_env) = existing_map.get("dns_env")
    {
        let stored = parse_dns_env(existing_env);
        let incoming_entries = parse_dns_env(&incoming_env);
        if !incoming_entries.is_empty() || matches!(incoming_env, Value::Object(_)) {
            let mut merged: Vec<(String, String)> = incoming_entries
                .into_iter()
                .map(|(k, v)| {
                    if v == CERT_SECRET_MASK {
                        let kept = stored
                            .iter()
                            .find(|(sk, _)| sk == &k)
                            .map(|(_, sv)| sv.clone())
                            .unwrap_or_default();
                        (k, kept)
                    } else {
                        (k, v)
                    }
                })
                .collect();
            // Preserve the incoming shape: object stays an object, string stays a string.
            match incoming_env {
                Value::Object(_) => {
                    let mut map = Map::new();
                    for (k, v) in merged.drain(..) {
                        map.insert(k, Value::String(v));
                    }
                    out.insert("dns_env".to_string(), Value::Object(map));
                }
                Value::String(_) => {
                    let text = merged
                        .into_iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    out.insert("dns_env".to_string(), Value::String(text));
                }
                _ => {}
            }
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mask_hides_dns_secrets_and_private_key() {
        let cert = json!({
            "cert_mode": "dns",
            "domain": "node.example.com",
            "dns_provider": "cloudflare",
            "dns_env": {
                "CLOUDFLARE_DNS_API_TOKEN": "cf-token-123",
                "CLOUDFLARE_ZONE_ID": "zone-1"
            },
            "cert_content": "-----BEGIN CERTIFICATE-----",
            "key_content": "-----BEGIN PRIVATE KEY-----"
        });
        let masked = mask_cert_config_for_admin(&cert);
        assert_eq!(
            masked["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            json!(CERT_SECRET_MASK)
        );
        // Non-secret entries pass through.
        assert_eq!(masked["dns_env"]["CLOUDFLARE_ZONE_ID"], json!("zone-1"));
        // Public cert passes through; private key is masked.
        assert_eq!(masked["cert_content"], json!("-----BEGIN CERTIFICATE-----"));
        assert_eq!(masked["key_content"], json!(CERT_SECRET_MASK));
        assert_eq!(masked["domain"], json!("node.example.com"));
    }

    #[test]
    fn mask_handles_legacy_string_dns_env() {
        let cert = json!({
            "cert_mode": "dns",
            "dns_env": "ALICLOUD_ACCESS_KEY_ID=ak-id\nALICLOUD_ACCESS_KEY_SECRET=ak-secret"
        });
        let masked = mask_cert_config_for_admin(&cert);
        assert_eq!(
            masked["dns_env"],
            json!("ALICLOUD_ACCESS_KEY_ID=••••••••\nALICLOUD_ACCESS_KEY_SECRET=••••••••")
        );
    }

    #[test]
    fn merge_preserves_masked_secrets() {
        let existing = json!({
            "cert_mode": "dns",
            "dns_env": {
                "CLOUDFLARE_DNS_API_TOKEN": "real-token",
                "CLOUDFLARE_ZONE_ID": "zone-1"
            },
            "key_content": "real-private-key"
        });
        let incoming = json!({
            "cert_mode": "dns",
            "domain": "node.example.com",
            "dns_env": {
                "CLOUDFLARE_DNS_API_TOKEN": CERT_SECRET_MASK,
                "CLOUDFLARE_ZONE_ID": "zone-1"
            },
            "key_content": CERT_SECRET_MASK
        });
        let merged = merge_cert_config_for_save(Some(&existing), &incoming);
        assert_eq!(
            merged["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            json!("real-token")
        );
        assert_eq!(merged["key_content"], json!("real-private-key"));
        assert_eq!(merged["domain"], json!("node.example.com"));
    }

    #[test]
    fn merge_replaces_secret_when_actually_changed() {
        let existing = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "old-token"}
        });
        let incoming = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "new-token"}
        });
        let merged = merge_cert_config_for_save(Some(&existing), &incoming);
        assert_eq!(
            merged["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            json!("new-token")
        );
    }

    #[test]
    fn merge_without_existing_passes_through() {
        let incoming = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "fresh-token"}
        });
        let merged = merge_cert_config_for_save(None, &incoming);
        assert_eq!(
            merged["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            json!("fresh-token")
        );
    }

    #[test]
    fn secret_key_detection_covers_all_documented_providers() {
        for key in [
            "CLOUDFLARE_DNS_API_TOKEN",
            "ALICLOUD_ACCESS_KEY_ID",
            "ALICLOUD_ACCESS_KEY_SECRET",
            "TENCENTCLOUD_SECRET_ID",
            "TENCENTCLOUD_SECRET_KEY",
            "GODADDY_API_KEY",
            "GODADDY_API_SECRET",
            "NAMECHEAP_API_KEY",
            "NAMESILO_API_TOKEN",
            "DO_AUTH_TOKEN",
            "LINODE_TOKEN",
            "HETZNER_API_TOKEN",
            "GANDI_BEARER_TOKEN",
            "PORKBUN_API_KEY",
            "PORKBUN_API_SECRET_KEY",
            "NETLIFY_PERSONAL_ACCESS_TOKEN",
            "HUAWEICLOUD_ACCESS_KEY_ID",
            "HUAWEICLOUD_SECRET_ACCESS_KEY",
            "BUNNY_ACCESS_KEY",
            "DUCKDNS_TOKEN",
            "OVH_APPLICATION_KEY",
            "OVH_APPLICATION_SECRET",
            "OVH_CONSUMER_KEY",
            "VULTR_API_TOKEN",
            "DESEC_TOKEN",
        ] {
            assert!(is_cert_secret_key(key), "{key} should be treated as secret");
        }
        for key in [
            "CLOUDFLARE_ZONE_ID",
            "GCE_PROJECT",
            "AZURE_SUBSCRIPTION_ID",
            "NAMECHEAP_API_USER",
        ] {
            assert!(
                !is_cert_secret_key(key),
                "{key} should not be treated as secret"
            );
        }
    }
}
