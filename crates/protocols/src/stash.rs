use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::helpers::{
    build_clash_xhttp_opts, extract_alpn, extract_reality_support_x25519mlkem768,
    extract_vless_encryption, get_reality_fingerprint, get_tls_fingerprint, json_bool, json_i64,
    json_str, normalize_vless_flow_standard, quic_alpn, raw_urlencode, render_clash_family_yaml,
    string_vec, subscription_userinfo_value,
};
use crate::templates::DEFAULT_CLASH_YAML;
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

pub fn render_stash(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .stash
        .as_deref()
        .or(user.custom_templates.clash.as_deref())
        .unwrap_or(DEFAULT_CLASH_YAML);

    let mut proxies = Vec::new();
    let mut proxy_names = Vec::new();

    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let built = match node.node_type.as_str() {
            "shadowsocks" => Some(crate::clash::build_shadowsocks_no_obfs_defaults(
                &password, node,
            )),
            "vmess" => Some(build_vmess(&password, node)),
            "vless" => Some(build_vless(&password, node)),
            "hysteria" => Some(build_hysteria(&password, node)),
            "trojan" => Some(build_trojan(&password, node)),
            "tuic" => Some(build_tuic(&password, node)),
            "anytls" => Some(build_anytls(&password, node)),
            "socks" => Some(build_socks5(&password, node)),
            "http" => Some(build_http(&password, node)),
            _ => None,
        };

        if let Some(proxy_val) = built {
            proxy_names.push(node.name.clone());
            proxies.push(proxy_val);
        }
    }

    let body = render_clash_family_yaml(
        template,
        &user.app_name,
        user.subscribe_domain.as_deref(),
        proxies,
        &proxy_names,
    )?;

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
    headers.insert("profile-update-interval".to_string(), "24".to_string());
    headers.insert(
        "content-disposition".to_string(),
        format!(
            "attachment;filename*=UTF-8''{}",
            raw_urlencode(&user.app_name)
        ),
    );

    Ok(RenderedSubscription {
        protocol: ClientProtocolFlag::Stash,
        content_type: "text/yaml".to_string(),
        headers,
        body,
    })
}

fn build_vmess(uuid: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("vmess"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("uuid".to_string(), json!(uuid));
    obj.insert("alterId".to_string(), json!(0));
    obj.insert("cipher".to_string(), json!("auto"));
    obj.insert("udp".to_string(), json!(true));
    let tls_enabled = json_bool(s, "/tls");
    obj.insert("tls".to_string(), json!(tls_enabled));
    if tls_enabled {
        obj.insert(
            "skip-cert-verify".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            obj.insert("servername".to_string(), json!(sni));
        }
        if let Some(alpn) = extract_alpn(s) {
            obj.insert("alpn".to_string(), json!(alpn));
        }
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let header_type = json_str(s, "/network_settings/header/type").unwrap_or("tcp");
            if header_type == "http" {
                obj.insert("network".to_string(), json!("http"));
                let mut http_opts = Map::new();
                let path = s
                    .pointer("/network_settings/header/request/path")
                    .cloned()
                    .unwrap_or_else(|| json!(["/"]));
                http_opts.insert("path".to_string(), path);
                if let Some(host) = s.pointer("/network_settings/header/request/headers/Host")
                    && !host.is_null()
                {
                    http_opts.insert("headers".to_string(), json!({ "Host": host }));
                }
                obj.insert("http-opts".to_string(), Value::Object(http_opts));
            } else {
                obj.insert("network".to_string(), json!("tcp"));
            }
        }
        Some("ws") => {
            obj.insert("network".to_string(), json!("ws"));
            let mut ws_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                ws_opts.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                ws_opts.insert("headers".to_string(), json!({ "Host": host }));
            }
            obj.insert("ws-opts".to_string(), Value::Object(ws_opts));
        }
        Some("grpc") => {
            obj.insert("network".to_string(), json!("grpc"));
            obj.insert(
                "grpc-opts".to_string(),
                json!({
                    "grpc-service-name": json_str(s, "/network_settings/serviceName").unwrap_or("")
                }),
            );
        }
        Some("h2") => {
            obj.insert("network".to_string(), json!("h2"));
            obj.insert("tls".to_string(), json!(true));
            let mut h2_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                h2_opts.insert("path".to_string(), json!(path));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                h2_opts.insert("host".to_string(), json!(hosts));
            }
            obj.insert("h2-opts".to_string(), Value::Object(h2_opts));
        }
        _ => {}
    }

    Value::Object(obj)
}

fn build_vless(uuid: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("vless"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("uuid".to_string(), json!(uuid));
    obj.insert("udp".to_string(), json!(true));
    let enc = extract_vless_encryption(s);
    if enc != "none" {
        obj.insert("encryption".to_string(), json!(enc));
    }

    if let Some(fp) = get_tls_fingerprint(s) {
        obj.insert("client-fingerprint".to_string(), json!(fp));
    }

    match json_i64(s, "/tls").unwrap_or(0) {
        1 => {
            obj.insert("tls".to_string(), json!(true));
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/tls_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                obj.insert("servername".to_string(), json!(sni));
            }
            if let Some(alpn) = extract_alpn(s) {
                obj.insert("alpn".to_string(), json!(alpn));
            }
            if let Some(flow) = json_str(s, "/flow") {
                obj.insert(
                    "flow".to_string(),
                    json!(normalize_vless_flow_standard(flow)),
                );
            }
        }
        2 => {
            obj.insert("tls".to_string(), json!(true));
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/reality_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                obj.insert("servername".to_string(), json!(sni));
                obj.insert("sni".to_string(), json!(sni));
            }
            if let Some(flow) = json_str(s, "/flow") {
                obj.insert(
                    "flow".to_string(),
                    json!(normalize_vless_flow_standard(flow)),
                );
            }
            let mut reality_opts = Map::new();
            reality_opts.insert(
                "public-key".to_string(),
                json!(json_str(s, "/reality_settings/public_key").unwrap_or("")),
            );
            reality_opts.insert(
                "short-id".to_string(),
                json!(json_str(s, "/reality_settings/short_id").unwrap_or("")),
            );
            if extract_reality_support_x25519mlkem768(s) {
                reality_opts.insert("support-x25519mlkem768".to_string(), json!(true));
            }
            obj.insert("reality-opts".to_string(), Value::Object(reality_opts));
            obj.insert(
                "client-fingerprint".to_string(),
                json!(get_reality_fingerprint(s)),
            );
        }
        _ => {
            if enc != "none"
                && let Some(flow) = json_str(s, "/flow")
            {
                obj.insert(
                    "flow".to_string(),
                    json!(normalize_vless_flow_standard(flow)),
                );
            }
        }
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let header_type = json_str(s, "/network_settings/header/type").unwrap_or("tcp");
            if header_type == "http" {
                obj.insert("network".to_string(), json!("http"));
                let mut http_opts = Map::new();
                if let Some(headers) = s.pointer("/network_settings/header/request/headers")
                    && !headers.is_null()
                {
                    http_opts.insert("headers".to_string(), headers.clone());
                }
                let path = s
                    .pointer("/network_settings/header/request/path")
                    .cloned()
                    .unwrap_or_else(|| json!(["/"]));
                http_opts.insert("path".to_string(), path);
                obj.insert("http-opts".to_string(), Value::Object(http_opts));
            } else {
                obj.insert("network".to_string(), json!("tcp"));
            }
        }
        Some("ws") => {
            obj.insert("network".to_string(), json!("ws"));
            let mut ws_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                ws_opts.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                ws_opts.insert("headers".to_string(), json!({ "Host": host }));
            }
            obj.insert("ws-opts".to_string(), Value::Object(ws_opts));
        }
        Some("grpc") => {
            obj.insert("network".to_string(), json!("grpc"));
            obj.insert(
                "grpc-opts".to_string(),
                json!({
                    "grpc-service-name": json_str(s, "/network_settings/serviceName").unwrap_or("")
                }),
            );
        }
        Some("h2") => {
            obj.insert("network".to_string(), json!("h2"));
            let mut h2_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                h2_opts.insert("path".to_string(), json!(path));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                h2_opts.insert("host".to_string(), json!(hosts));
            }
            obj.insert("h2-opts".to_string(), Value::Object(h2_opts));
        }
        Some("xhttp") => {
            obj.insert("network".to_string(), json!("xhttp"));
            let xhttp_opts = build_clash_xhttp_opts(s, true);
            if !xhttp_opts.is_empty() {
                obj.insert("xhttp-opts".to_string(), Value::Object(xhttp_opts));
            }
        }
        _ => {}
    }

    Value::Object(obj)
}

fn build_trojan(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("trojan"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("password".to_string(), json!(password));
    obj.insert("udp".to_string(), json!(true));

    match json_i64(s, "/tls").unwrap_or(1) {
        2 => {
            obj.insert("tls".to_string(), json!(true));
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/reality_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                obj.insert("sni".to_string(), json!(sni));
            }
            obj.insert(
                "reality-opts".to_string(),
                json!({
                    "public-key": json_str(s, "/reality_settings/public_key").unwrap_or(""),
                    "short-id": json_str(s, "/reality_settings/short_id").unwrap_or(""),
                }),
            );
            obj.insert(
                "client-fingerprint".to_string(),
                json!(get_reality_fingerprint(s)),
            );
        }
        _ => {
            if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                obj.insert("sni".to_string(), json!(sni));
            }
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/tls_settings/allow_insecure")),
            );
            if let Some(alpn) = extract_alpn(s) {
                obj.insert("alpn".to_string(), json!(alpn));
            }
            if let Some(fp) = get_tls_fingerprint(s) {
                obj.insert("client-fingerprint".to_string(), json!(fp));
            }
        }
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let header_type = json_str(s, "/network_settings/header/type").unwrap_or("tcp");
            if header_type == "http" {
                obj.insert("network".to_string(), json!("http"));
                let mut http_opts = Map::new();
                let path = s
                    .pointer("/network_settings/header/request/path")
                    .cloned()
                    .unwrap_or_else(|| json!(["/"]));
                http_opts.insert("path".to_string(), path);
                if let Some(host) = s.pointer("/network_settings/header/request/headers/Host")
                    && !host.is_null()
                {
                    http_opts.insert("headers".to_string(), json!({ "Host": host }));
                }
                obj.insert("http-opts".to_string(), Value::Object(http_opts));
            } else {
                obj.insert("network".to_string(), json!("tcp"));
            }
        }
        Some("ws") => {
            obj.insert("network".to_string(), json!("ws"));
            let mut ws_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                ws_opts.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                ws_opts.insert("headers".to_string(), json!({ "Host": host }));
            }
            obj.insert("ws-opts".to_string(), Value::Object(ws_opts));
        }
        Some("grpc") => {
            obj.insert("network".to_string(), json!("grpc"));
            if let Some(service_name) = json_str(s, "/network_settings/serviceName") {
                obj.insert(
                    "grpc-opts".to_string(),
                    json!({ "grpc-service-name": service_name }),
                );
            }
        }
        // Round-5 U4: gate allows h2; builder must render it.
        Some("h2") => {
            obj.insert("network".to_string(), json!("h2"));
            let mut h2_opts = Map::new();
            if let Some(path) = json_str(s, "/network_settings/path") {
                h2_opts.insert("path".to_string(), json!(path));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                h2_opts.insert("host".to_string(), json!(hosts));
            }
            obj.insert("h2-opts".to_string(), Value::Object(h2_opts));
        }
        _ => {}
    }

    Value::Object(obj)
}

fn build_hysteria(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    if let Some(up) = json_i64(s, "/bandwidth/up") {
        obj.insert("up-speed".to_string(), json!(up));
    }
    if let Some(down) = json_i64(s, "/bandwidth/down") {
        obj.insert("down-speed".to_string(), json!(down));
    }
    obj.insert(
        "skip-cert-verify".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    if let Some(sni) = json_str(s, "/tls/server_name") {
        obj.insert("sni".to_string(), json!(sni));
    }
    if let Some(alpn) = quic_alpn(s) {
        obj.insert("alpn".to_string(), json!(alpn));
    }
    if let Some(ref ports) = node.ports {
        obj.insert("ports".to_string(), json!(ports));
    }

    match json_i64(s, "/version").unwrap_or(2) {
        1 => {
            obj.insert("type".to_string(), json!("hysteria"));
            obj.insert("auth-str".to_string(), json!(password));
            obj.insert("protocol".to_string(), json!("udp"));
            if json_bool(s, "/obfs/open")
                && let Some(obfs_pw) = json_str(s, "/obfs/password")
            {
                obj.insert("obfs".to_string(), json!(obfs_pw));
            }
        }
        _ => {
            obj.insert("type".to_string(), json!("hysteria2"));
            obj.insert("auth".to_string(), json!(password));
            obj.insert("fast-open".to_string(), json!(true));
            if json_bool(s, "/obfs/open") {
                let obfs_type = json_str(s, "/obfs/type").unwrap_or("salamander");
                obj.insert("obfs".to_string(), json!(obfs_type));
                if let Some(obfs_pw) = json_str(s, "/obfs/password") {
                    obj.insert("obfs-password".to_string(), json!(obfs_pw));
                }
            }
        }
    }

    Value::Object(obj)
}

fn build_tuic(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let ver = json_i64(s, "/version").unwrap_or(5);
    let alpn = quic_alpn(s).unwrap_or_else(|| vec!["h3".to_string()]);

    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("tuic"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert(
        "congestion-controller".to_string(),
        json!(json_str(s, "/congestion_control").unwrap_or("cubic")),
    );
    obj.insert(
        "udp-relay-mode".to_string(),
        json!(json_str(s, "/udp_relay_mode").unwrap_or("native")),
    );
    obj.insert("alpn".to_string(), json!(alpn));
    obj.insert("reduce-rtt".to_string(), json!(true));
    obj.insert("fast-open".to_string(), json!(true));
    obj.insert("heartbeat-interval".to_string(), json!(10000));
    obj.insert("request-timeout".to_string(), json!(8000));
    obj.insert("max-udp-relay-packet-size".to_string(), json!(1500));
    obj.insert("version".to_string(), json!(ver));

    if ver == 4 {
        obj.insert("token".to_string(), json!(password));
    } else {
        obj.insert("uuid".to_string(), json!(password));
        obj.insert("password".to_string(), json!(password));
    }

    obj.insert(
        "skip-cert-verify".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    if let Some(sni) = json_str(s, "/tls/server_name") {
        obj.insert("sni".to_string(), json!(sni));
    }

    Value::Object(obj)
}

fn build_anytls(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("anytls"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("password".to_string(), json!(password));
    if let Some(sni) = json_str(s, "/tls/server_name") {
        obj.insert("sni".to_string(), json!(sni));
    }
    obj.insert(
        "skip-cert-verify".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    if let Some(alpn) = extract_alpn(s) {
        obj.insert("alpn".to_string(), json!(alpn));
    }
    obj.insert("udp".to_string(), json!(true));
    Value::Object(obj)
}

fn build_socks5(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("socks5"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    obj.insert("udp".to_string(), json!(true));
    if json_bool(s, "/tls") {
        obj.insert("tls".to_string(), json!(true));
        obj.insert(
            "skip-cert-verify".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            obj.insert("sni".to_string(), json!(sni));
        }
    }
    Value::Object(obj)
}

fn build_http(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("http"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    if json_bool(s, "/tls") {
        obj.insert("tls".to_string(), json!(true));
        obj.insert(
            "skip-cert-verify".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            obj.insert("sni".to_string(), json!(sni));
        }
    }
    Value::Object(obj)
}
