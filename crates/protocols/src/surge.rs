use std::collections::BTreeMap;

use serde_json::Value;

use crate::helpers::{
    bytes_to_gb_hundredths, format_datetime_ymdhms, format_hundredths, is_tcp_http_camo, json_bool,
    json_i64, json_str, parse_plugin_opts, raw_urlencode, sanitize_conf_name, sanitize_conf_token,
    sanitize_subscribe_domain, subscription_userinfo_value,
};
use crate::templates::DEFAULT_SURGE_CONF;
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

const SURGE_SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
    "2022-blake3-aes-128-gcm",
    "2022-blake3-aes-256-gcm",
];

pub fn render_surge(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .surge
        .as_deref()
        .unwrap_or(DEFAULT_SURGE_CONF);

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
                if SURGE_SS_CIPHERS.contains(&cipher) {
                    build_shadowsocks(&password, &node)
                } else {
                    String::new()
                }
            }
            "vmess" => build_vmess(&password, &node),
            "trojan" => build_trojan(&password, &node),
            "hysteria" => build_hysteria(&password, &node),
            "anytls" => build_anytls(&password, &node),
            "socks" => build_socks(&password, &node),
            "http" => build_http(&password, &node),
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
        protocol: ClientProtocolFlag::Surge,
        content_type: "application/octet-stream".to_string(),
        headers,
        body,
    })
}

pub(crate) fn build_panel_subscribe_info(user: &UserSubscriptionInfo) -> String {
    let up_h = bytes_to_gb_hundredths(user.upload_bytes);
    let down_h = bytes_to_gb_hundredths(user.download_bytes);
    let total_h = bytes_to_gb_hundredths(user.total_bytes);
    let unused_h = total_h - (up_h + down_h);

    let upload = format_hundredths(up_h);
    let download = format_hundredths(down_h);
    let total = format_hundredths(total_h);
    let unused = format_hundredths(unused_h);
    let expire_date = user
        .expired_at
        .map(format_datetime_ymdhms)
        .unwrap_or_else(|| "长期有效".to_string());

    let safe_app_name = sanitize_conf_token(&user.app_name);
    format!(
        "title={safe_app_name}订阅信息, content=上传流量：{upload}GB\\n下载流量：{download}GB\\n剩余流量：{unused}GB\\n套餐流量：{total}GB\\n到期时间：{expire_date}",
    )
}

fn build_shadowsocks(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let cipher = json_str(s, "/cipher").unwrap_or("");
    let mut parts = vec![
        format!("{} = ss", node.name),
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
    // F-M1: Surge has no verified TCP+HTTP syntax for VMess — exclude the node
    // (empty line; the caller skips it) rather than emitting a bare line that
    // can never connect. Follows the PQ-VLESS precedent (sing_box F-03,
    // quantumult_x F-04, lib.rs gate).
    if is_tcp_http_camo(s) {
        return String::new();
    }
    let mut parts = vec![
        format!("{} = vmess", node.name),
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
        format!("{} = trojan", node.name),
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
        format!("{} = anytls", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("password={}", sanitize_conf_token(password)),
    ];
    if let Some(sni) = json_str(s, "/tls/server_name") {
        parts.push(format!("sni={}", sanitize_conf_token(sni)));
    }
    if json_bool(s, "/tls/allow_insecure") {
        parts.push("skip-cert-verify=true".to_string());
    }
    format!("{}\r\n", parts.join(","))
}

fn build_hysteria(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    if json_i64(s, "/version").unwrap_or(2) != 2 {
        return String::new();
    }
    let mut parts = vec![
        format!("{} = hysteria2", node.name),
        node.host.clone(),
        node.port.to_string(),
        format!("password={}", sanitize_conf_token(password)),
    ];
    if let Some(sni) = json_str(s, "/tls/server_name") {
        parts.push(format!("sni={}", sanitize_conf_token(sni)));
    }
    parts.push("udp-relay=true".to_string());
    if let Some(up) = json_i64(s, "/bandwidth/up")
        && up > 0
    {
        parts.push(format!("upload-bandwidth={up}"));
    }
    if let Some(down) = json_i64(s, "/bandwidth/down")
        && down > 0
    {
        parts.push(format!("download-bandwidth={down}"));
    }
    if json_bool(s, "/tls/allow_insecure") {
        parts.push("skip-cert-verify=true".to_string());
    }
    if json_bool(s, "/obfs/open") {
        // F-16: Surge's Hysteria2 has NO `obfs` / `obfs-password` parameters
        // (Surge manual: hysteria2 takes `salamander-password`, `port-hopping`,
        // `port-hopping-interval`). Hy2 obfs is salamander-only, so an open obfs
        // with a password is emitted as `salamander-password`.
        // R-L12: sanitize the password (C-L1) — a raw value could inject extra
        // parameters or a new line into another user's Surge subscription.
        if let Some(obfs_pw) = json_str(s, "/obfs/password") {
            parts.push(format!(
                "salamander-password={}",
                sanitize_conf_token(obfs_pw)
            ));
        }
    }
    if let Some(ref ports) = node.ports {
        // F-16: Surge wants port lists/ranges separated by semicolons
        // (`1234;5000-6000`); the panel stores them comma-separated.
        // R-L12: sanitize each comma-separated segment (C-L1) before joining
        // — `sanitize_conf_token` strips `,`/`;`, so it must run per segment,
        // not on the joined value, or the separators would be destroyed.
        let hopping = ports
            .split(',')
            .map(sanitize_conf_token)
            .filter(|seg| !seg.is_empty())
            .collect::<Vec<_>>()
            .join(";");
        if !hopping.is_empty() {
            parts.push(format!("port-hopping={hopping}"));
        }
    }
    format!("{}\r\n", parts.join(","))
}

fn build_socks(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let kind = if json_bool(s, "/tls") {
        "socks5-tls"
    } else {
        "socks5"
    };
    let mut parts = vec![
        format!("{} = {kind}", node.name),
        node.host.clone(),
        node.port.to_string(),
        password.to_string(),
        password.to_string(),
    ];
    if json_bool(s, "/tls") {
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            parts.push(format!("sni={}", sanitize_conf_token(sni)));
        }
        if json_bool(s, "/tls_settings/allow_insecure") {
            parts.push("skip-cert-verify=true".to_string());
        }
    }
    parts.push("udp-relay=true".to_string());
    format!("{}\r\n", parts.join(","))
}

fn build_http(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let kind = if json_bool(s, "/tls") {
        "https"
    } else {
        "http"
    };
    let mut parts = vec![
        format!("{} = {kind}", node.name),
        node.host.clone(),
        node.port.to_string(),
        password.to_string(),
        password.to_string(),
    ];
    if json_bool(s, "/tls") {
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            parts.push(format!("sni={}", sanitize_conf_token(sni)));
        }
        if json_bool(s, "/tls_settings/allow_insecure") {
            parts.push("skip-cert-verify=true".to_string());
        }
    }
    format!("{}\r\n", parts.join(","))
}
