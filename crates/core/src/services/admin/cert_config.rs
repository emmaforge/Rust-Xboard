//! TLS certificate config (`cert_config`) handling for node admin.
//!
//! Certificate issuance and renewal live in xbnode (certmagic: ACME HTTP-01 /
//! DNS-01, self-signed, file, content); the panel only stores `cert_config`
//! and forwards it verbatim with the node config.
//!
//! Like the original Xboard panel, admin reads return `cert_config` in
//! plaintext (DNS provider keys/tokens in `dns_env`, `key_content`): the
//! admin edits the stored values directly in a `KEY=VALUE` textarea.
//! One guard remains from the earlier masked UI: if a legacy mask
//! placeholder is submitted back (stale tab / cached frontend), it keeps
//! the stored secret instead of overwriting it.

use serde_json::{Map, Value};

/// Legacy placeholder the old masked admin UI showed in place of a stored
/// secret. Admin reads no longer produce it, but saving it back still
/// keeps the stored value (see `merge_cert_config_for_save`).
pub const CERT_SECRET_MASK: &str = "••••••••";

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

/// Merge an incoming `cert_config` over the stored one: a legacy mask
/// placeholder (exactly `CERT_SECRET_MASK`, from a stale masked-UI tab)
/// keeps the stored value instead of overwriting it. Everything else —
/// including genuinely new secrets typed in plaintext — passes through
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
        // Round-23 C23-P2-1 (`round23_nodeform_top_exact`):
        // verbatim-equal dns_env stays verbatim (comments /
        // non-string values / key order survive a rename);
        // an object carrying non-string values and no mask
        // placeholder is not rebuilt (rebuild stripped them).
        && &incoming_env != existing_env
        && !matches!(&incoming_env, Value::Object(m)
            if m.values().any(|v| !v.is_string())
                && !m.values().any(|v| v.as_str() == Some(CERT_SECRET_MASK)))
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
    fn merge_preserves_legacy_mask_placeholders() {
        // A stale masked-UI tab submitting the placeholder back must not
        // overwrite the stored secrets.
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
    fn merge_preserves_mask_placeholder_in_string_dns_env() {
        let existing = json!({
            "cert_mode": "dns",
            "dns_env": "ALICLOUD_ACCESS_KEY_ID=ak-id\nALICLOUD_ACCESS_KEY_SECRET=ak-secret"
        });
        let incoming = json!({
            "cert_mode": "dns",
            "dns_env": format!(
                "ALICLOUD_ACCESS_KEY_ID={CERT_SECRET_MASK}\nALICLOUD_ACCESS_KEY_SECRET={CERT_SECRET_MASK}"
            )
        });
        let merged = merge_cert_config_for_save(Some(&existing), &incoming);
        assert_eq!(
            merged["dns_env"],
            json!("ALICLOUD_ACCESS_KEY_ID=ak-id\nALICLOUD_ACCESS_KEY_SECRET=ak-secret")
        );
    }

    #[test]
    fn merge_replaces_secret_when_actually_changed() {
        // Plaintext editing (original-panel style): new values win.
        let existing = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "old-token"},
            "key_content": "old-private-key"
        });
        let incoming = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "new-token"},
            "key_content": "new-private-key"
        });
        let merged = merge_cert_config_for_save(Some(&existing), &incoming);
        assert_eq!(
            merged["dns_env"]["CLOUDFLARE_DNS_API_TOKEN"],
            json!("new-token")
        );
        assert_eq!(merged["key_content"], json!("new-private-key"));
    }

    #[test]
    fn merge_unchanged_plaintext_round_trips() {
        // Admin read echoes plaintext; saving it back unchanged is a no-op.
        let stored = json!({
            "cert_mode": "dns",
            "domain": "node.example.com",
            "dns_provider": "cloudflare",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "real-token"},
            "cert_content": "-----BEGIN CERTIFICATE-----",
            "key_content": "-----BEGIN PRIVATE KEY-----"
        });
        let merged = merge_cert_config_for_save(Some(&stored), &stored);
        assert_eq!(merged, stored);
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
    fn round23_dns_env_verbatim_and_non_string_preserved() {
        let existing = json!({"cert_mode":"dns","dns_env":"# note\nA=1\nBADLINE"});
        let merged = merge_cert_config_for_save(Some(&existing), &existing);
        assert_eq!(merged, existing);
        let existing2 = json!({"cert_mode":"dns","dns_env":{"A":1,"B":"x"}});
        let incoming2 = json!({"cert_mode":"dns","domain":"d","dns_env":{"A":1,"B":"x"}});
        let merged2 = merge_cert_config_for_save(Some(&existing2), &incoming2);
        assert_eq!(merged2["dns_env"], json!({"A":1,"B":"x"}));
    }

    #[test]
    fn merge_clearing_dns_env_clears_it() {
        let existing = json!({
            "cert_mode": "dns",
            "dns_env": {"CLOUDFLARE_DNS_API_TOKEN": "real-token"}
        });
        let incoming = json!({
            "cert_mode": "dns",
            "dns_env": {}
        });
        let merged = merge_cert_config_for_save(Some(&existing), &incoming);
        assert_eq!(merged["dns_env"], json!({}));
    }
}
