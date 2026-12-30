use std::collections::BTreeMap;

use serde_json::Value;

use crate::helpers::{
    is_tcp_http_camo, json_bool, json_str, parse_plugin_opts, raw_urlencode, sanitize_conf_name,
    sanitize_conf_token, sanitize_subscribe_domain, subscription_userinfo_value,
};
use crate::surge::build_panel_subscribe_info;
use crate::templates::DEFAULT_SURFBOARD_CONF;
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

const SURFBOARD_SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
    "2022-blake3-chacha20-poly1305",
];

pub fn render_surfboard(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .surfboard
        .as_deref()
        .unwrap_or(DEFAULT_SURFBOARD_CONF);

    let mut proxies_buf = String::new();
    let mut group_names = Vec::new();

    for raw_node in nodes {
        let mut node = raw_node.clone();
        node.name = sanitize_conf_name(&node.name);
        node.host = sanitize_conf_token(&node.host);
        let password = node.resolved_password(&user.uuid);
        let line = match node.node_type.as_str() {
            "shadowsocks" => {
                let cipher = json_str(&node.protocol_settings, "/cipher").unwrap_or("");
                if SURFBOARD_SS_CIPHERS.contains(&cipher) {
                    build_shadowsocks(&password, &node)
                } else {
                    String::new()
                }
            }
            "vmess" => build_vmess(&password, &node),
            "trojan" => build_trojan(&password, &node),
            "anytls" => build_anytls(&password, &node),
            _ => String::new(),
        };

        if !line.is_empty() {
            proxies_buf.push_str(&line);
            group_names.push(node.name.clone());
        }
    }

    let subs_domain = user
        .subscribe_domain
        .as_deref()
        .and_then(sanitize_subscribe_domain)
        .unwrap_or_default();
    let subs_link = sanitize_conf_token(&user.resolved_subscribe_url());
    let proxy_group = group_names.join(", ");
    let subscribe_info = build_panel_subscribe_info(user);

    let body = crate::helpers::replace_placeholders(
        template,
        &[
            ("$subs_link", &subs_link),
            ("$subs_domain", &subs_domain),
            ("$proxies", &proxies_buf),
            ("$proxy_group", &proxy_group),
            ("$subscribe_info", &subscribe_info),
        ],
    );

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
    headers.insert(
        "content-disposition".to_string(),
        format!(
            "attachment;filename*=UTF-8''{}.conf",
            raw_urlencode(&user.app_name)
        ),
    );

    Ok(RenderedSubscription {
        protocol: ClientProtocolFlag::Surfboard,
        content_type: "text/plain".to_string(),
        headers,
        body,
    })
}

fn build_shadowsocks(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let cipher = json_str(s, "/cipher").unwrap_or("");
    let mut parts = vec![
        format!("{}=ss", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("encrypt-method={cipher}"),
        format!("password={}", sanitize_conf_token(password)),
        "tfo=true".to_string(),
        "udp-relay=true".to_string(),
    ];

    if let (Some("obfs"), Some(plugin_opts)) = (json_str(s, "/plugin"), json_str(s, "/plugin_opts"))
    {
        let parsed = parse_plugin_opts(plugin_opts, false);
        if let Some(obfs) = parsed.get("obfs").and_then(Value::as_str) {
            parts.push(format!("obfs={}", sanitize_conf_token(obfs)));
        }
        if let Some(host) = parsed.get("obfs-host").and_then(Value::as_str) {
            parts.push(format!("obfs-host={}", sanitize_conf_token(host)));
        }
        if let Some(path) = parsed.get("path").and_then(Value::as_str) {
            parts.push(format!("obfs-uri={}", sanitize_conf_token(path)));
        }
    }

    format!("{}\r\n", parts.join(","))
}

fn build_vmess(uuid: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    // F-M1: Surfboard has no verified TCP+HTTP syntax for VMess — exclude the
    // node (empty line; the caller skips it) rather than emitting a bare line
    // that can never connect. Follows the PQ-VLESS precedent (sing_box F-03,
    // quantumult_x F-04, lib.rs gate).
    if is_tcp_http_camo(s) {
        return String::new();
    }
    let mut parts = vec![
        format!("{}=vmess", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("username={uuid}"),
        "vmess-aead=true".to_string(),
        "tfo=true".to_string(),
        "udp-relay=true".to_string(),
    ];

    if json_bool(s, "/tls") {
        parts.push("tls=true".to_string());
        if json_bool(s, "/tls_settings/allow_insecure") {
            parts.push("skip-cert-verify=true".to_string());
        }
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            parts.push(format!("sni={}", sanitize_conf_token(sni)));
        }
    }

    if json_str(s, "/network") == Some("ws") {
        parts.push("ws=true".to_string());
        if let Some(path) = json_str(s, "/network_settings/path") {
            parts.push(format!("ws-path={}", sanitize_conf_token(path)));
        }
        if let Some(host) = json_str(s, "/network_settings/headers/Host") {
            parts.push(format!("ws-headers=Host:{}", sanitize_conf_token(host)));
        }
    }

    format!("{}\r\n", parts.join(","))
}

fn build_trojan(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    // F-M1: same exclusion as VMess above — no verified TCP+HTTP Trojan syntax.
    if is_tcp_http_camo(s) {
        return String::new();
    }
    let mut parts = vec![
        format!("{}=trojan", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("password={}", sanitize_conf_token(password)),
    ];
    if let Some(sni) = json_str(s, "/tls_settings/server_name") {
        parts.push(format!("sni={}", sanitize_conf_token(sni)));
    }
    parts.push("tfo=true".to_string());
    parts.push("udp-relay=true".to_string());
    if json_bool(s, "/tls_settings/allow_insecure") {
        parts.push("skip-cert-verify=true".to_string());
    }
    // Round-5 U4: gate allows ws; render it (same syntax as VMess).
    if json_str(s, "/network") == Some("ws") {
        parts.push("ws=true".to_string());
        if let Some(path) = json_str(s, "/network_settings/path") {
            parts.push(format!("ws-path={}", sanitize_conf_token(path)));
        }
        if let Some(host) = json_str(s, "/network_settings/headers/Host") {
            parts.push(format!("ws-headers=Host:{}", sanitize_conf_token(host)));
        }
    }
    format!("{}\r\n", parts.join(","))
}

fn build_anytls(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let mut parts = vec![
        format!("{}=anytls", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("password={}", sanitize_conf_token(password)),
        "tfo=true".to_string(),
        "udp-relay=true".to_string(),
    ];
    if let Some(sni) = json_str(s, "/tls/server_name") {
        parts.push(format!("sni={}", sanitize_conf_token(sni)));
    }
    if json_bool(s, "/tls/allow_insecure") {
        parts.push("skip-cert-verify=true".to_string());
    }
    format!("{}\r\n", parts.join(","))
}
