use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::helpers::{json_str, subscription_userinfo_value};
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

const SIP008_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-256-gcm",
    "aes-192-gcm",
    "chacha20-ietf-poly1305",
    // C-L6: SS2022 ciphers were silently dropped, leaving SS2022 users with an
    // empty subscription. The SIP008 `method` field accepts any cipher string;
    // PHP's identical allowlist is the bug being fixed, not parity to keep.
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-poly1305",
];

pub fn render_shadowsocks_sip008(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let bytes_used = user.upload_bytes.saturating_add(user.download_bytes);
    let bytes_remaining = user.total_bytes.saturating_sub(bytes_used);

    let mut servers: Vec<Value> = Vec::new();
    for node in nodes {
        if node.node_type != "shadowsocks" {
            continue;
        }
        let cipher = json_str(&node.protocol_settings, "/cipher").unwrap_or("");
        if !SIP008_CIPHERS.contains(&cipher) {
            continue;
        }
        let password = node.resolved_password(&user.uuid);
        servers.push(json!({
            "id": node.id,
            "remarks": node.name,
            "server": node.host,
            "server_port": node.port,
            "password": password,
            "method": cipher,
        }));
    }

    let payload = json!({
        "version": 1,
        "bytes_used": bytes_used,
        "bytes_remaining": bytes_remaining,
        "servers": servers,
    });

    let body = serde_json::to_string(&payload)
        .map_err(|err| ProtocolError::Serialize(format!("SIP008 JSON encode error: {err}")))?;

    let mut headers = BTreeMap::new();
    headers.insert(
        "subscription-userinfo".to_string(),
        subscription_userinfo_value(
            user.upload_bytes,
            user.download_bytes,
            user.total_bytes,
            user.expired_at,
        ),
    );

    Ok(RenderedSubscription {
        protocol: ClientProtocolFlag::Shadowsocks,
        content_type: "application/json".to_string(),
        headers,
        body,
    })
}
