use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::helpers::{
    b64_std, b64_url_nopad, build_query_rfc1738, ech_config_list_param, extract_alpn,
    extract_finalmask_json, extract_reality_mldsa65_verify, extract_reality_spider_x,
    extract_vless_encryption, extract_xhttp_extra, extract_xhttp_host, first_str,
    get_reality_fingerprint, get_tls_fingerprint, json_bool, json_i64, json_str, quic_alpn,
    raw_urlencode, sanitize_xhttp_extra, string_vec, subscription_userinfo_value, wrap_ipv6,
};
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

pub fn render_general(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let mut uri_buf = String::new();

    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let line = match node.node_type.as_str() {
            "vmess" => build_vmess(&password, node),
            "vless" => build_vless(&password, node),
            "shadowsocks" => build_shadowsocks(&password, node),
            "trojan" => build_trojan(&password, node),
            "hysteria" => build_hysteria(&password, node),
            "anytls" => build_anytls(&password, node),
            "socks" => build_socks(&password, node),
            "tuic" => build_tuic(&password, node),
            "http" => build_http(&password, node),
            _ => String::new(),
        };
        uri_buf.push_str(&line);
    }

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
        protocol: ClientProtocolFlag::General,
        content_type: "text/plain".to_string(),
        headers,
        body: b64_std(uri_buf.as_bytes()),
    })
}

fn build_shadowsocks(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let cipher = json_str(s, "/cipher").unwrap_or("");
    let userinfo = b64_url_nopad(format!("{cipher}:{password}").as_bytes());
    let addr = wrap_ipv6(&node.host);

    let mut uri = format!("ss://{userinfo}@{addr}:{}", node.port);
    if let (Some(plugin), Some(plugin_opts)) = (json_str(s, "/plugin"), json_str(s, "/plugin_opts"))
    {
        uri.push_str(&format!(
            "/?plugin={}",
            raw_urlencode(&format!("{plugin};{plugin_opts}"))
        ));
    }
    format!("{uri}#{name}\r\n")
}

fn build_vmess(uuid: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let mut cfg = Map::new();
    cfg.insert("v".to_string(), json!("2"));
    cfg.insert("ps".to_string(), json!(node.name));
    cfg.insert("add".to_string(), json!(node.host));
    cfg.insert("port".to_string(), json!(node.port.to_string()));
    cfg.insert("id".to_string(), json!(uuid));
    cfg.insert("aid".to_string(), json!("0"));
    cfg.insert(
        "net".to_string(),
        json!(json_str(s, "/network").unwrap_or("tcp")),
    );
    cfg.insert("type".to_string(), json!("none"));
    cfg.insert("host".to_string(), json!(""));
    cfg.insert("path".to_string(), json!(""));
    let tls_enabled = json_bool(s, "/tls");
    cfg.insert(
        "tls".to_string(),
        json!(if tls_enabled { "tls" } else { "" }),
    );

    if tls_enabled {
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            cfg.insert("sni".to_string(), json!(sni));
        }
        if let Some(alpn) = extract_alpn(s) {
            cfg.insert("alpn".to_string(), json!(alpn.join(",")));
        }
        if let Some(fp) = get_tls_fingerprint(s) {
            cfg.insert("fp".to_string(), json!(fp));
        }
        if json_bool(s, "/tls_settings/allow_insecure") {
            cfg.insert("allowInsecure".to_string(), json!(1));
        }
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            if ht != "none" {
                cfg.insert("type".to_string(), json!(ht));
                let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
                cfg.insert("path".to_string(), json!(path));
                if let Some(host) = first_str(s, "/network_settings/header/request/headers/Host") {
                    cfg.insert("host".to_string(), json!(host));
                }
            }
        }
        Some("ws") => {
            cfg.insert("type".to_string(), json!("ws"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                cfg.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                cfg.insert("host".to_string(), json!(host));
            }
        }
        Some("grpc") => {
            cfg.insert("type".to_string(), json!("grpc"));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                cfg.insert("path".to_string(), json!(sn));
            }
        }
        Some("h2") => {
            cfg.insert("net".to_string(), json!("h2"));
            cfg.insert("type".to_string(), json!("h2"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                cfg.insert("path".to_string(), json!(path));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                cfg.insert("host".to_string(), json!(hosts.join(",")));
            }
        }
        Some("httpupgrade") => {
            cfg.insert("net".to_string(), json!("httpupgrade"));
            cfg.insert("type".to_string(), json!("httpupgrade"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                cfg.insert("path".to_string(), json!(path));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            cfg.insert("host".to_string(), json!(host));
        }
        Some("xhttp") => {
            cfg.insert("net".to_string(), json!("xhttp"));
            cfg.insert("type".to_string(), json!("xhttp"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                cfg.insert("path".to_string(), json!(path));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            cfg.insert("host".to_string(), json!(host));
            let mode = json_str(s, "/network_settings/mode").unwrap_or("auto");
            cfg.insert("mode".to_string(), json!(mode));
            if let Some(extra) = extract_xhttp_extra(s)
                && let Ok(extra_str) = serde_json::to_string(&sanitize_xhttp_extra(extra))
            {
                cfg.insert("extra".to_string(), json!(extra_str));
            }
        }
        _ => {}
    }

    let encoded = b64_std(serde_json::to_vec(&Value::Object(cfg)).unwrap_or_default());
    format!("vmess://{encoded}\r\n")
}

/// Standard Xray share-link VLESS URI (`vless://uuid@host:port?...`).
///
/// `pub(crate)` so `shadowrocket.rs` can reuse it verbatim: the v3 patch
/// (`Shadowrocket.php` `buildVless`) delegates VLESS nodes with
/// `encryption.enabled` to `General::buildVless` instead of emitting
/// Shadowrocket's own `auto:` form, whose `encryption` query param
/// Shadowrocket itself ignores.
pub(crate) fn build_vless(uuid: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let addr = wrap_ipv6(&node.host);
    let name = raw_urlencode(&node.name);

    let enc = extract_vless_encryption(s);
    let net_raw = json_str(s, "/network").unwrap_or("tcp");
    let mut mode = "multi".to_string();
    let mut net_type = net_raw.to_string();

    let mut security = String::new();
    let mut tls_pairs: Vec<(&str, String)> = Vec::new();
    match json_i64(s, "/tls").unwrap_or(0) {
        1 => {
            security = "tls".to_string();
            if let Some(fp) = get_tls_fingerprint(s) {
                tls_pairs.push(("fp", fp));
            }
            if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                tls_pairs.push(("sni", sni.to_string()));
            }
            if let Some(alpn) = extract_alpn(s) {
                tls_pairs.push(("alpn", alpn.join(",")));
            }
            if json_bool(s, "/tls_settings/allow_insecure") {
                tls_pairs.push(("allowInsecure", "1".to_string()));
            }
            // ECH: `ech=<base64 ECHConfigList>` — same verified param as
            // Shadowrocket's builders; REALITY (tls=2) takes no ECH.
            if let Some(ech) = ech_config_list_param(s.pointer("/tls_settings/ech")) {
                tls_pairs.push(("ech", ech));
            }
        }
        2 => {
            security = "reality".to_string();
            if let Some(pbk) = json_str(s, "/reality_settings/public_key") {
                tls_pairs.push(("pbk", pbk.to_string()));
            }
            if let Some(sid) = json_str(s, "/reality_settings/short_id") {
                tls_pairs.push(("sid", sid.to_string()));
            }
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                tls_pairs.push(("sni", sni.to_string()));
                tls_pairs.push(("servername", sni.to_string()));
            }
            tls_pairs.push((
                "spx",
                extract_reality_spider_x(s).unwrap_or("/").to_string(),
            ));
            if let Some(pqv) = extract_reality_mldsa65_verify(s) {
                tls_pairs.push(("pqv", pqv.to_string()));
            }
            tls_pairs.push(("fp", get_reality_fingerprint(s)));
        }
        _ => {}
    }

    let mut net_pairs: Vec<(&str, String)> = Vec::new();
    match net_raw {
        // F-01: TCP with an HTTP camouflage header. The XTLS share-link standard
        // carries this as `headerType` (+ path/host); without it the node is
        // emitted as bare TCP and the header the admin configured is lost.
        "tcp" => {
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            if ht != "none" {
                net_pairs.push(("headerType", ht.to_string()));
                let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
                net_pairs.push(("path", path.to_string()));
                if let Some(host) = first_str(s, "/network_settings/header/request/headers/Host") {
                    net_pairs.push(("host", host.to_string()));
                }
            }
        }
        "ws" => {
            if let Some(path) = json_str(s, "/network_settings/path") {
                net_pairs.push(("path", path.to_string()));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                net_pairs.push(("host", host.to_string()));
            }
        }
        "grpc" => {
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                net_pairs.push(("serviceName", sn.to_string()));
            }
        }
        "h2" => {
            net_type = "http".to_string();
            if let Some(path) = json_str(s, "/network_settings/path") {
                net_pairs.push(("path", path.to_string()));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                net_pairs.push(("host", hosts.join(",")));
            }
        }
        "kcp" => {
            if let Some(seed) = json_str(s, "/network_settings/seed") {
                net_pairs.push(("path", seed.to_string()));
            }
            net_type = json_str(s, "/network_settings/header/type")
                .unwrap_or("none")
                .to_string();
        }
        "httpupgrade" => {
            if let Some(path) = json_str(s, "/network_settings/path") {
                net_pairs.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            net_pairs.push(("host", host.to_string()));
        }
        "xhttp" => {
            if let Some(path) = json_str(s, "/network_settings/path") {
                net_pairs.push(("path", path.to_string()));
            }
            let host = extract_xhttp_host(s).unwrap_or(&node.host);
            net_pairs.push(("host", host.to_string()));
            mode = json_str(s, "/network_settings/mode")
                .unwrap_or("auto")
                .to_string();
            if let Some(extra) = extract_xhttp_extra(s)
                && let Ok(extra_str) = serde_json::to_string(&sanitize_xhttp_extra(extra))
            {
                net_pairs.push(("extra", extra_str));
            }
        }
        _ => {}
    }

    let mut q: Vec<(&str, String)> = vec![
        ("mode", mode),
        ("security", security),
        ("encryption", enc.to_string()),
        ("type", net_type),
    ];
    if let Some(flow) = json_str(s, "/flow") {
        q.push(("flow", flow.to_string()));
    }
    q.extend(tls_pairs);
    q.extend(net_pairs);
    if let Some(fm) = extract_finalmask_json(s) {
        q.push(("fm", fm));
    }

    format!(
        "vless://{uuid}@{addr}:{}?{}#{name}\r\n",
        node.port,
        build_query_rfc1738(&q)
    )
}

fn build_trojan(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let mut q: Vec<(&str, String)> = Vec::new();

    match json_i64(s, "/tls").unwrap_or(1) {
        2 => {
            q.push(("security", "reality".to_string()));
            if let Some(pbk) = json_str(s, "/reality_settings/public_key") {
                q.push(("pbk", pbk.to_string()));
            }
            if let Some(sid) = json_str(s, "/reality_settings/short_id") {
                q.push(("sid", sid.to_string()));
            }
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                q.push(("sni", sni.to_string()));
            }
            if let Some(pqv) = extract_reality_mldsa65_verify(s) {
                q.push(("pqv", pqv.to_string()));
            }
            q.push(("fp", get_reality_fingerprint(s)));
        }
        _ => {
            let insecure = if json_bool(s, "/tls_settings/allow_insecure") {
                "1"
            } else {
                "0"
            };
            q.push(("allowInsecure", insecure.to_string()));
            if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                q.push(("peer", sni.to_string()));
                q.push(("sni", sni.to_string()));
            }
            if let Some(alpn) = extract_alpn(s) {
                q.push(("alpn", alpn.join(",")));
            }
            if let Some(fp) = get_tls_fingerprint(s) {
                q.push(("fp", fp));
            }
            // ECH: `ech=<base64 ECHConfigList>` — see build_vless. Only in
            // the TLS arm; REALITY (tls=2) takes no ECH.
            if let Some(ech) = ech_config_list_param(s.pointer("/tls_settings/ech")) {
                q.push(("ech", ech));
            }
        }
    }

    match json_str(s, "/network") {
        // F-17: TCP with an HTTP camouflage header (`headerType` + path/host, same
        // transport parameters Trojan shares with VLESS per the XTLS standard).
        Some("tcp") => {
            q.push(("type", "tcp".to_string()));
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            if ht != "none" {
                q.push(("headerType", ht.to_string()));
                let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
                q.push(("path", path.to_string()));
                if let Some(host) = first_str(s, "/network_settings/header/request/headers/Host") {
                    q.push(("host", host.to_string()));
                }
            }
        }
        Some("ws") => {
            q.push(("type", "ws".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                q.push(("host", host.to_string()));
            }
        }
        Some("grpc") => {
            q.push(("type", "grpc".to_string()));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                q.push(("serviceName", sn.to_string()));
            }
        }
        Some("h2") => {
            q.push(("type", "http".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            if let Some(hosts) = string_vec(s, "/network_settings/host") {
                q.push(("host", hosts.join(",")));
            }
        }
        Some("httpupgrade") => {
            q.push(("type", "httpupgrade".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("host", host.to_string()));
        }
        Some("xhttp") => {
            q.push(("type", "xhttp".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = extract_xhttp_host(s).unwrap_or(&node.host);
            q.push(("host", host.to_string()));
            let mode = json_str(s, "/network_settings/mode").unwrap_or("auto");
            q.push(("mode", mode.to_string()));
            if let Some(extra) = extract_xhttp_extra(s)
                && let Ok(extra_str) = serde_json::to_string(&sanitize_xhttp_extra(extra))
            {
                q.push(("extra", extra_str));
            }
        }
        _ => {}
    }

    if let Some(fm) = extract_finalmask_json(s) {
        q.push(("fm", fm));
    }

    format!(
        "trojan://{password}@{addr}:{}?{}#{name}\r\n",
        node.port,
        build_query_rfc1738(&q)
    )
}

fn build_hysteria(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let version = json_i64(s, "/version").unwrap_or(2);
    let mut q: Vec<(&str, String)> = Vec::new();

    if let Some(sni) = json_str(s, "/tls/server_name") {
        q.push(("sni", sni.to_string()));
    }
    let insecure = if json_bool(s, "/tls/allow_insecure") {
        "1"
    } else {
        "0"
    };
    q.push(("insecure", insecure.to_string()));
    if let Some(alpn) = quic_alpn(s) {
        q.push(("alpn", alpn.join(",")));
    }

    if version == 2 {
        if json_bool(s, "/obfs/open") {
            let obfs_type = json_str(s, "/obfs/type").unwrap_or("salamander");
            q.push(("obfs", obfs_type.to_string()));
            if let Some(obfs_pw) = json_str(s, "/obfs/password") {
                q.push(("obfs-password", obfs_pw.to_string()));
            }
        }
        // ECH: `ech=<base64 ECHConfigList>` per the official Hysteria2 URI
        // scheme (v2 only; Hysteria 1 has no ECH).
        if let Some(ech) = ech_config_list_param(s.pointer("/tls/ech")) {
            q.push(("ech", ech));
        }
        if let Some(ref ports) = node.ports {
            q.push(("mport", ports.clone()));
        }
        format!(
            "hysteria2://{password}@{addr}:{}?{}#{name}\r\n",
            node.port,
            build_query_rfc1738(&q)
        )
    } else {
        q.push(("protocol", "udp".to_string()));
        q.push(("auth", password.to_string()));
        if let Some(up) = json_i64(s, "/bandwidth/up") {
            q.push(("upmbps", up.to_string()));
        }
        if let Some(down) = json_i64(s, "/bandwidth/down") {
            q.push(("downmbps", down.to_string()));
        }
        if json_bool(s, "/obfs/open")
            && let Some(obfs_pw) = json_str(s, "/obfs/password")
        {
            q.push(("obfs", "xplus".to_string()));
            q.push(("obfsParam", obfs_pw.to_string()));
        }
        format!(
            "hysteria://{addr}:{}?{}#{name}\r\n",
            node.port,
            build_query_rfc1738(&q)
        )
    }
}

fn build_tuic(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let mut q: Vec<(&str, String)> = Vec::new();

    if let Some(sni) = json_str(s, "/tls/server_name") {
        q.push(("sni", sni.to_string()));
    }
    if let Some(alpn) = quic_alpn(s) {
        q.push(("alpn", alpn.join(",")));
    }
    let cc = json_str(s, "/congestion_control").unwrap_or("cubic");
    q.push(("congestion_control", cc.to_string()));
    let udp_mode = json_str(s, "/udp_relay_mode").unwrap_or("native");
    q.push(("udp-relay-mode", udp_mode.to_string()));
    if json_bool(s, "/tls/allow_insecure") {
        q.push(("insecure", "1".to_string()));
    }

    let query = build_query_rfc1738(&q);
    if query.is_empty() {
        format!(
            "tuic://{password}:{password}@{addr}:{}#{name}\r\n",
            node.port
        )
    } else {
        format!(
            "tuic://{password}:{password}@{addr}:{}?{query}#{name}\r\n",
            node.port
        )
    }
}

fn build_anytls(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let mut q: Vec<(&str, String)> = Vec::new();
    if let Some(sni) = json_str(s, "/tls/server_name") {
        q.push(("sni", sni.to_string()));
    }
    let insecure = if json_bool(s, "/tls/allow_insecure") {
        "1"
    } else {
        "0"
    };
    q.push(("insecure", insecure.to_string()));
    if let Some(fp) = get_tls_fingerprint(s) {
        q.push(("fp", fp));
    }
    if let Some(alpn) = extract_alpn(s) {
        q.push(("alpn", alpn.join(",")));
    }

    format!(
        "anytls://{password}@{addr}:{}?{}#{name}\r\n",
        node.port,
        build_query_rfc1738(&q)
    )
}

fn build_socks(password: &str, node: &NodeConfig) -> String {
    let name = raw_urlencode(&node.name);
    let credentials = raw_urlencode(&b64_std(format!("{password}:{password}").as_bytes()));
    let addr = wrap_ipv6(&node.host);
    format!("socks://{credentials}@{addr}:{}#{name}\r\n", node.port)
}

fn build_http(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let credentials = raw_urlencode(&b64_std(format!("{password}:{password}").as_bytes()));

    let mut q: Vec<(&str, String)> = Vec::new();
    if json_bool(s, "/tls") {
        q.push(("security", "tls".to_string()));
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            q.push(("sni", sni.to_string()));
        }
        let insecure = if json_bool(s, "/tls_settings/allow_insecure") {
            "1"
        } else {
            "0"
        };
        q.push(("allowInsecure", insecure.to_string()));
    }

    let mut uri = format!("http://{credentials}@{addr}:{}", node.port);
    if !q.is_empty() {
        uri.push('?');
        uri.push_str(&build_query_rfc1738(&q));
    }
    format!("{uri}#{name}\r\n")
}
