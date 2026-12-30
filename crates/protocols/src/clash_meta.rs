use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::helpers::{
    build_clash_xhttp_opts, extract_alpn, extract_reality_support_x25519mlkem768,
    extract_vless_encryption, get_reality_fingerprint, get_tls_fingerprint, json_bool, json_i64,
    json_str, normalize_ech, normalize_vless_flow_standard, parse_plugin_opts, quic_alpn,
    raw_urlencode, render_clash_family_yaml, string_vec, subscription_userinfo_value,
    to_mihomo_ech_config,
};
use crate::templates::DEFAULT_CLASH_YAML;
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

pub fn render_clash_meta(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .clashmeta
        .as_deref()
        .or(user.custom_templates.clash.as_deref())
        .unwrap_or(DEFAULT_CLASH_YAML);

    let mut proxies = Vec::new();
    let mut proxy_names = Vec::new();

    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let built = match node.node_type.as_str() {
            "shadowsocks" => Some(build_shadowsocks(&password, node)),
            "vmess" => Some(build_vmess(&password, node)),
            "trojan" => Some(build_trojan(&password, node)),
            "vless" => Some(build_vless(&password, node)),
            "hysteria" => Some(build_hysteria(&password, node)),
            "tuic" => Some(build_tuic(&password, node)),
            "anytls" => Some(build_anytls(&password, node)),
            "socks" => Some(crate::clash::build_socks5(&password, node)),
            "http" => Some(crate::clash::build_http(&password, node)),
            "mieru" => Some(build_mieru(&password, node)),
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
        protocol: ClientProtocolFlag::ClashMeta,
        content_type: "text/yaml".to_string(),
        headers,
        body,
    })
}

pub fn build_shadowsocks(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("ss"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert(
        "cipher".to_string(),
        json!(json_str(s, "/cipher").unwrap_or("")),
    );
    obj.insert("password".to_string(), json!(password));
    obj.insert("udp".to_string(), json!(true));

    if let (Some(plugin), Some(plugin_opts)) = (json_str(s, "/plugin"), json_str(s, "/plugin_opts"))
    {
        let parsed = parse_plugin_opts(plugin_opts, true);
        match plugin {
            "obfs" | "obfs-local" => {
                obj.insert("plugin".to_string(), json!("obfs"));
                let mode = parsed
                    .get("obfs")
                    .and_then(Value::as_str)
                    .or_else(|| parsed.get("mode").and_then(Value::as_str))
                    .unwrap_or("http");
                // No fabricated default: when the admin leaves the obfs host
                // empty, emit no `host` key at all — never invent
                // `www.bing.com` (inherited from upstream PHP
                // ClashMeta.php:292). Same "empty stays empty" rule as the
                // Shadowrocket TCP-camouflage fix.
                let host = parsed
                    .get("obfs-host")
                    .and_then(Value::as_str)
                    .or_else(|| parsed.get("host").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|h| !h.is_empty());
                let mut opts = Map::new();
                if !mode.is_empty() {
                    opts.insert("mode".to_string(), json!(mode));
                }
                if let Some(host) = host {
                    opts.insert("host".to_string(), json!(host));
                }
                obj.insert("plugin-opts".to_string(), Value::Object(opts));
            }
            "v2ray-plugin" => {
                obj.insert("plugin".to_string(), json!("v2ray-plugin"));
                let mut opts = Map::new();
                let mode = parsed
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("websocket");
                opts.insert("mode".to_string(), json!(mode));
                let tls = parsed.contains_key("tls") || parsed.contains_key("server");
                opts.insert("tls".to_string(), json!(tls));
                if let Some(host) = parsed.get("host").and_then(Value::as_str) {
                    opts.insert("host".to_string(), json!(host));
                }
                let path = parsed.get("path").and_then(Value::as_str).unwrap_or("/");
                opts.insert("path".to_string(), json!(path));
                if parsed.contains_key("mux") {
                    opts.insert("mux".to_string(), json!(true));
                }
                if let Some(host) = parsed.get("host").and_then(Value::as_str) {
                    opts.insert("headers".to_string(), json!({ "Host": host }));
                }
                obj.insert("plugin-opts".to_string(), Value::Object(opts));
            }
            "shadow-tls" => {
                obj.insert("plugin".to_string(), json!("shadow-tls"));
                let mut opts = Map::new();
                if let Some(host) = parsed.get("host").and_then(Value::as_str) {
                    opts.insert("host".to_string(), json!(host));
                }
                if let Some(pw) = parsed.get("password").and_then(Value::as_str) {
                    opts.insert("password".to_string(), json!(pw));
                }
                let ver = parsed
                    .get("version")
                    .and_then(Value::as_str)
                    .and_then(|v| v.parse::<i64>().ok())
                    .unwrap_or(2);
                opts.insert("version".to_string(), json!(ver));
                obj.insert("plugin-opts".to_string(), Value::Object(opts));
            }
            "restls" => {
                obj.insert("plugin".to_string(), json!("restls"));
                let mut opts = Map::new();
                if let Some(host) = parsed.get("host").and_then(Value::as_str) {
                    opts.insert("host".to_string(), json!(host));
                }
                if let Some(pw) = parsed.get("password").and_then(Value::as_str) {
                    opts.insert("password".to_string(), json!(pw));
                }
                let script = parsed
                    .get("restls-script")
                    .and_then(Value::as_str)
                    .unwrap_or("123");
                opts.insert("restls-script".to_string(), json!(script));
                obj.insert("plugin-opts".to_string(), Value::Object(opts));
            }
            other => {
                obj.insert("plugin".to_string(), json!(other));
                obj.insert("plugin-opts".to_string(), Value::Object(parsed));
            }
        }
    }

    Value::Object(obj)
}

pub fn build_vmess(uuid: &str, node: &NodeConfig) -> Value {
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

    if json_bool(s, "/tls") {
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
        append_ech(&mut obj, s.pointer("/tls_settings/ech"));
    }

    append_utls(&mut obj, s);
    append_multiplex(&mut obj, s);
    apply_mihomo_network(&mut obj, s, false);

    Value::Object(obj)
}

pub fn build_vless(uuid: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("vless"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("uuid".to_string(), json!(uuid));
    obj.insert("alterId".to_string(), json!(0));
    obj.insert("cipher".to_string(), json!("auto"));
    obj.insert("udp".to_string(), json!(true));
    if let Some(flow) = json_str(s, "/flow") {
        obj.insert(
            "flow".to_string(),
            json!(normalize_vless_flow_standard(flow)),
        );
    }
    let enc = extract_vless_encryption(s);
    obj.insert("encryption".to_string(), json!(enc));
    obj.insert("tls".to_string(), json!(false));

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
            append_ech(&mut obj, s.pointer("/tls_settings/ech"));
            append_utls(&mut obj, s);
        }
        2 => {
            obj.insert("tls".to_string(), json!(true));
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/reality_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                obj.insert("servername".to_string(), json!(sni));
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
        _ => {}
    }

    apply_mihomo_network(&mut obj, s, true);
    append_multiplex(&mut obj, s);

    Value::Object(obj)
}

pub fn build_trojan(password: &str, node: &NodeConfig) -> Value {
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
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/reality_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                obj.insert("sni".to_string(), json!(sni));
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
            obj.insert(
                "skip-cert-verify".to_string(),
                json!(json_bool(s, "/tls_settings/allow_insecure")),
            );
            if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                obj.insert("sni".to_string(), json!(sni));
            }
            if let Some(alpn) = extract_alpn(s) {
                obj.insert("alpn".to_string(), json!(alpn));
            }
            append_ech(&mut obj, s.pointer("/tls_settings/ech"));
            append_utls(&mut obj, s);
        }
    }

    append_multiplex(&mut obj, s);

    match json_str(s, "/network") {
        // F-17: TCP goes through `apply_mihomo_network` too, so a TCP+HTTP header
        // becomes `network=http` + `http-opts` instead of being silently dropped.
        // (PHP's ClashMeta Trojan only sets `network=tcp` here; the http-opts form
        // is the deliberate fix — a live Mihomo import still has to prove the core
        // enforces the header on Trojan.)
        Some("tcp") | Some("ws") | Some("grpc") | Some("h2") | Some("httpupgrade") => {
            apply_mihomo_network(&mut obj, s, false);
        }
        _ => {
            obj.insert("network".to_string(), json!("tcp"));
        }
    }

    Value::Object(obj)
}

pub fn build_hysteria(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    if let Some(sni) = json_str(s, "/tls/server_name") {
        obj.insert("sni".to_string(), json!(sni));
    }
    if let Some(up) = json_i64(s, "/bandwidth/up") {
        obj.insert("up".to_string(), json!(up));
    }
    if let Some(down) = json_i64(s, "/bandwidth/down") {
        obj.insert("down".to_string(), json!(down));
    }
    obj.insert(
        "skip-cert-verify".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    if let Some(alpn) = quic_alpn(s) {
        obj.insert("alpn".to_string(), json!(alpn));
    }
    if let Some(ref ports) = node.ports {
        obj.insert("ports".to_string(), json!(ports));
    }
    if let Some(hop) = json_i64(s, "/hop_interval")
        && hop > 0
    {
        obj.insert("hop-interval".to_string(), json!(hop));
    }
    append_utls(&mut obj, s);
    append_ech(&mut obj, s.pointer("/tls/ech"));

    match json_i64(s, "/version").unwrap_or(2) {
        1 => {
            obj.insert("type".to_string(), json!("hysteria"));
            obj.insert("auth_str".to_string(), json!(password));
            obj.insert("protocol".to_string(), json!("udp"));
            if json_bool(s, "/obfs/open")
                && let Some(obfs_pw) = json_str(s, "/obfs/password")
            {
                obj.insert("obfs".to_string(), json!(obfs_pw));
            }
            obj.insert("fast-open".to_string(), json!(true));
            obj.insert("disable_mtu_discovery".to_string(), json!(true));
        }
        _ => {
            obj.insert("type".to_string(), json!("hysteria2"));
            obj.insert("password".to_string(), json!(password));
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

pub fn build_tuic(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("tuic"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("udp".to_string(), json!(true));

    if json_i64(s, "/version") == Some(4) {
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
    if let Some(alpn) = quic_alpn(s) {
        obj.insert("alpn".to_string(), json!(alpn));
    }
    obj.insert(
        "congestion-controller".to_string(),
        json!(json_str(s, "/congestion_control").unwrap_or("cubic")),
    );
    obj.insert(
        "udp-relay-mode".to_string(),
        json!(json_str(s, "/udp_relay_mode").unwrap_or("native")),
    );

    Value::Object(obj)
}

pub fn build_anytls(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("anytls"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("password".to_string(), json!(password));
    obj.insert("udp".to_string(), json!(true));

    if let Some(sni) = json_str(s, "/tls/server_name") {
        obj.insert("sni".to_string(), json!(sni));
    }
    if json_bool(s, "/tls/allow_insecure") {
        obj.insert("skip-cert-verify".to_string(), json!(true));
    }
    if let Some(alpn) = extract_alpn(s) {
        obj.insert("alpn".to_string(), json!(alpn));
    }
    append_utls(&mut obj, s);
    append_ech(&mut obj, s.pointer("/tls/ech"));
    // Round-4 T2 (E4-M1): NO `smux` block for AnyTLS. Mihomo `smux`
    // is a sing-mux wrapper layer inside the AnyTLS stream, not
    // native session-pool tuning; emitting it changes the wire
    // protocol and the node stops working against a native AnyTLS
    // server. The panel switch only caps server-side streams on
    // RsNode nodes; native tuning fields (idle-session-*) do not map
    // to it and are not emitted.

    Value::Object(obj)
}

pub fn build_mieru(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("mieru"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    let transport = json_str(s, "/transport")
        .unwrap_or("TCP")
        .to_ascii_uppercase();
    obj.insert("transport".to_string(), json!(transport));
    if let Some(ref ports) = node.ports {
        obj.insert("port-range".to_string(), json!(ports));
    }
    Value::Object(obj)
}

fn apply_mihomo_network(obj: &mut Map<String, Value>, s: &Value, allow_xhttp: bool) {
    match json_str(s, "/network") {
        Some("tcp") => {
            let header_type = json_str(s, "/network_settings/header/type").unwrap_or("none");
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
            if !ws_opts.is_empty() {
                obj.insert("ws-opts".to_string(), Value::Object(ws_opts));
            }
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
        Some("httpupgrade") => {
            obj.insert("network".to_string(), json!("ws"));
            let mut ws_opts = Map::new();
            ws_opts.insert("v2ray-http-upgrade".to_string(), json!(true));
            if let Some(path) = json_str(s, "/network_settings/path") {
                ws_opts.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/host")
                .or_else(|| json_str(s, "/network_settings/headers/Host"))
            {
                ws_opts.insert("headers".to_string(), json!({ "Host": host }));
            }
            obj.insert("ws-opts".to_string(), Value::Object(ws_opts));
        }
        Some("xhttp") if allow_xhttp => {
            obj.insert("network".to_string(), json!("xhttp"));
            let xhttp_opts = build_clash_xhttp_opts(s, false);
            if !xhttp_opts.is_empty() {
                obj.insert("xhttp-opts".to_string(), Value::Object(xhttp_opts));
            }
        }
        _ => {}
    }
}

fn append_multiplex(obj: &mut Map<String, Value>, s: &Value) {
    if !json_bool(s, "/multiplex/enabled") {
        return;
    }
    // Round-6 V4 (E6-M3): stored Vision+mux must not render mux.
    if json_str(s, "/flow").is_some_and(|f| {
        f.trim()
            .to_ascii_lowercase()
            .starts_with("xtls-rprx-vision")
    }) {
        return;
    }
    let mut smux = Map::new();
    smux.insert("enabled".to_string(), json!(true));
    // Round-4 T2 defensive render (see sing_box::append_multiplex).
    match json_str(s, "/multiplex/protocol")
        .map(|p| p.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some(p @ ("yamux" | "smux" | "h2mux")) => {
            smux.insert("protocol".to_string(), json!(p));
        }
        Some(_) => {}
        None => {
            smux.insert("protocol".to_string(), json!("yamux"));
        }
    }
    // Round-7 B7-P2-1: stored XOR/min>max/zero shapes cleaned
    // at render (save validation rejects new ones; legacy rows
    // must not break clients). max_connections wins the XOR.
    let mc = json_i64(s, "/multiplex/max_connections").filter(|v| *v > 0);
    let mut min_s = json_i64(s, "/multiplex/min_streams").filter(|v| *v > 0);
    let max_s = json_i64(s, "/multiplex/max_streams").filter(|v| *v > 0);
    if mc.is_some() {
        min_s = None;
    }
    if let (Some(a), Some(b)) = (min_s, max_s)
        && a > b
    {
        min_s = Some(b);
    }
    let counts = [
        ("max-connections", mc),
        ("min-streams", if mc.is_some() { None } else { min_s }),
        ("max-streams", if mc.is_some() { None } else { max_s }),
    ];
    for (key, count) in counts {
        if let Some(v) = count {
            let cap = if key == "max-connections" {
                1024
            } else {
                65535
            };
            smux.insert(key.to_string(), json!(v.min(cap)));
        }
    }
    if json_bool(s, "/multiplex/padding") {
        smux.insert("padding".to_string(), json!(true));
    }
    // Brutal never renders (宝宝拍板全协议拒绝, round-6 V4).
    obj.insert("smux".to_string(), Value::Object(smux));
}

fn append_utls(obj: &mut Map<String, Value>, s: &Value) {
    if let Some(fp) = get_tls_fingerprint(s) {
        obj.insert("client-fingerprint".to_string(), json!(fp));
    }
}

fn append_ech(obj: &mut Map<String, Value>, ech_val: Option<&Value>) {
    if let Some(norm) = normalize_ech(ech_val) {
        let mut ech_opts = Map::new();
        ech_opts.insert("enable".to_string(), json!(true));
        if let Some(cfg) = to_mihomo_ech_config(norm.config.as_deref()) {
            ech_opts.insert("config".to_string(), json!(cfg));
        }
        if let Some(qsn) = norm.query_server_name {
            ech_opts.insert("query-server-name".to_string(), json!(qsn));
        }
        obj.insert("ech-opts".to_string(), Value::Object(ech_opts));
    }
}
