use std::collections::BTreeMap;

use crate::helpers::{
    b64_std, b64_url_nopad, build_query_rfc1738, build_query_rfc3986, bytes_to_gb_hundredths,
    ech_config_list_param, extract_alpn, extract_finalmask_json, extract_reality_mldsa65_verify,
    extract_xhttp_extra, extract_xhttp_host, first_str, format_date_ymd, format_hundredths,
    get_tls_fingerprint, json_bool, json_i64, json_str, quic_alpn, raw_urlencode,
    sanitize_xhttp_extra, subscription_userinfo_value, wrap_ipv6,
};
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

pub fn render_shadowrocket(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let upload = format_hundredths(bytes_to_gb_hundredths(user.upload_bytes));
    let download = format_hundredths(bytes_to_gb_hundredths(user.download_bytes));
    let total = format_hundredths(bytes_to_gb_hundredths(user.total_bytes));
    let expires = user
        .expired_at
        .map(format_date_ymd)
        .unwrap_or_else(|| "N/A".to_string());

    let mut uri_buf =
        format!("STATUS=🚀↑:{upload}GB,↓:{download}GB,TOT:{total}GB💡Expires:{expires}\r\n");

    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let line = match node.node_type.as_str() {
            "shadowsocks" => build_shadowsocks(&password, node),
            "vmess" => build_vmess(&password, node),
            "vless" => build_vless(&password, node),
            "trojan" => build_trojan(&password, node),
            "hysteria" => build_hysteria(&password, node),
            "tuic" => build_tuic(&password, node),
            "anytls" => build_anytls(&password, node),
            "socks" => build_socks(&password, node),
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
        protocol: ClientProtocolFlag::Shadowrocket,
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
    if let (Some(raw_plugin), Some(plugin_opts)) =
        (json_str(s, "/plugin"), json_str(s, "/plugin_opts"))
    {
        let plugin = if raw_plugin == "obfs" {
            "obfs-local"
        } else {
            raw_plugin
        };
        uri.push_str(&format!(
            "/?plugin={};{}",
            raw_urlencode(plugin),
            raw_urlencode(plugin_opts)
        ));
    }
    format!("{uri}#{name}\r\n")
}

fn build_vmess(uuid: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let addr = wrap_ipv6(&node.host);
    let userinfo = b64_std(format!("auto:{uuid}@{addr}:{}", node.port).as_bytes());

    let mut q: Vec<(&str, String)> = vec![
        ("tfo", "1".to_string()),
        ("remark", node.name.clone()),
        ("alterId", "0".to_string()),
    ];

    if json_bool(s, "/tls") {
        q.push(("tls", "1".to_string()));
        if json_bool(s, "/tls_settings/allow_insecure") {
            q.push(("allowInsecure", "1".to_string()));
        }
        if let Some(peer) = json_str(s, "/tls_settings/server_name") {
            q.push(("peer", peer.to_string()));
        }
        if let Some(alpn) = extract_alpn(s) {
            q.push(("alpn", alpn.join(",")));
        }
        if let Some(fp) = get_tls_fingerprint(s) {
            q.push(("fp", fp));
        }
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            if ht != "none" {
                q.push(("obfs", ht.to_string()));
                let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
                q.push(("path", path.to_string()));
                // Empty Host stays empty: never fabricate a domain here. When
                // the admin leaves the camouflage Host blank, no `obfsParam`
                // is emitted at all (previously this hardcoded
                // `www.example.com`, which then showed up in Shadowrocket's
                // transport page as if the admin had set it).
                if let Some(obfs_param) =
                    first_str(s, "/network_settings/header/request/headers/Host")
                {
                    q.push(("obfsParam", obfs_param.to_string()));
                }
            }
        }
        Some("ws") => {
            q.push(("obfs", "websocket".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                q.push(("obfsParam", host.to_string()));
            }
        }
        Some("grpc") => {
            q.push(("obfs", "grpc".to_string()));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                q.push(("path", sn.to_string()));
            }
            let host = if json_bool(s, "/tls") {
                json_str(s, "/tls_settings/server_name").unwrap_or(&node.host)
            } else {
                &node.host
            };
            q.push(("host", host.to_string()));
        }
        Some("httpupgrade") => {
            q.push(("obfs", "httpupgrade".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
        }
        Some("h2") => {
            q.push(("obfs", "h2".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            if let Some(host) = first_str(s, "/network_settings/host") {
                q.push(("obfsParam", host.to_string()));
                q.push(("peer", host.to_string()));
            }
        }
        Some("xhttp") => {
            q.push(("obfs", "xhttp".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
            let mode = json_str(s, "/network_settings/mode").unwrap_or("auto");
            q.push(("mode", mode.to_string()));
        }
        _ => {}
    }

    format!("vmess://{userinfo}?{}\r\n", build_query_rfc3986(&q))
}

fn build_vless(uuid: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;

    // v3 patch parity (`Shadowrocket.php` `buildVless`, 2026-11-22 bind-mount
    // patch): a VLESS node with VLESS Encryption enabled MUST NOT be rendered
    // in Shadowrocket's own `auto:` form — Shadowrocket only reads the
    // `auto:` userinfo as "no encryption" and ignores the `encryption`
    // query param there, so the node's 加密 field stays empty even though
    // the subscription carries the key. Delegate to the standard
    // General-style URI (`vless://uuid@host:port?...`), which Shadowrocket
    // parses including `encryption`. Node storage is untouched; only the
    // rendered form changes.
    if json_bool(s, "/encryption/enabled") {
        return crate::general::build_vless(uuid, node);
    }

    let addr = wrap_ipv6(&node.host);
    let userinfo = b64_std(format!("auto:{uuid}@{addr}:{}", node.port).as_bytes());

    // v3 parity: the Shadowrocket-format path always carries
    // `encryption=none` (the PHP `$config` sets it unconditionally; the
    // enabled case returns early above). The fork used to omit it.
    let mut q: Vec<(&str, String)> = vec![
        ("tfo", "1".to_string()),
        ("remark", node.name.clone()),
        ("encryption", "none".to_string()),
    ];

    let mut tls_added = false;
    if let Some(flow) = json_str(s, "/flow") {
        let xtls_val = match flow {
            "none" => Some("0"),
            "xtls-rprx-direct" => Some("1"),
            "xtls-rprx-vision" | "xtls-rprx-vision-udp443" => Some("2"),
            _ => None,
        };
        if let Some(xv) = xtls_val {
            q.push(("tls", "1".to_string()));
            tls_added = true;
            q.push(("xtls", xv.to_string()));
        }
    }
    match json_i64(s, "/tls").unwrap_or(0) {
        1 => {
            if !tls_added {
                q.push(("tls", "1".to_string()));
            }
            let insecure = if json_bool(s, "/tls_settings/allow_insecure") {
                "1"
            } else {
                "0"
            };
            q.push(("allowInsecure", insecure.to_string()));
            if let Some(peer) = json_str(s, "/tls_settings/server_name") {
                q.push(("peer", peer.to_string()));
            }
            if let Some(alpn) = extract_alpn(s) {
                q.push(("alpn", alpn.join(",")));
            }
            if let Some(fp) = get_tls_fingerprint(s) {
                q.push(("fp", fp));
            }
            // ECH: `ech=<base64 ECHConfigList>` (official Hysteria2 URI
            // scheme; same param is read by the Xray-panel ecosystem on
            // VLESS/Trojan share links). Only in the TLS arm — REALITY
            // (tls=2) is a different handshake and takes no ECH.
            if let Some(ech) = ech_config_list_param(s.pointer("/tls_settings/ech")) {
                q.push(("ech", ech));
            }
        }
        2 => {
            if !tls_added {
                q.push(("tls", "1".to_string()));
            }
            if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                q.push(("sni", sni.to_string()));
            }
            if let Some(pbk) = json_str(s, "/reality_settings/public_key") {
                q.push(("pbk", pbk.to_string()));
            }
            if let Some(sid) = json_str(s, "/reality_settings/short_id") {
                q.push(("sid", sid.to_string()));
            }
            if let Some(pqv) = extract_reality_mldsa65_verify(s) {
                q.push(("pqv", pqv.to_string()));
            }
            if let Some(fp) = get_tls_fingerprint(s) {
                q.push(("fp", fp));
            }
        }
        _ => {}
    }

    match json_str(s, "/network") {
        Some("tcp") => {
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            if ht != "none" {
                q.push(("obfs", ht.to_string()));
                let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
                q.push(("path", path.to_string()));
                // Empty Host stays empty: never fabricate a domain here. When
                // the admin leaves the camouflage Host blank, no `obfsParam`
                // is emitted at all (previously this hardcoded
                // `www.example.com`, which then showed up in Shadowrocket's
                // transport page as if the admin had set it).
                if let Some(obfs_param) =
                    first_str(s, "/network_settings/header/request/headers/Host")
                {
                    q.push(("obfsParam", obfs_param.to_string()));
                }
            }
        }
        Some("ws") => {
            q.push(("obfs", "websocket".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                q.push(("obfsParam", host.to_string()));
            }
        }
        Some("grpc") => {
            q.push(("obfs", "grpc".to_string()));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                q.push(("path", sn.to_string()));
            }
            let host = match json_i64(s, "/tls").unwrap_or(0) {
                2 => json_str(s, "/reality_settings/server_name").unwrap_or(&node.host),
                1 => json_str(s, "/tls_settings/server_name").unwrap_or(&node.host),
                _ => &node.host,
            };
            q.push(("host", host.to_string()));
        }
        Some("kcp") => {
            q.push(("obfs", "kcp".to_string()));
            if let Some(seed) = json_str(s, "/network_settings/seed") {
                q.push(("path", seed.to_string()));
            }
            let ht = json_str(s, "/network_settings/header/type").unwrap_or("none");
            q.push(("type", ht.to_string()));
        }
        Some("h2") => {
            q.push(("obfs", "h2".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = first_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
        }
        Some("httpupgrade") => {
            q.push(("obfs", "httpupgrade".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
        }
        Some("xhttp") => {
            q.push(("obfs", "xhttp".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = extract_xhttp_host(s).unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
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

    format!("vless://{userinfo}?{}\r\n", build_query_rfc3986(&q))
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
        }
        _ => {
            let insecure = if json_bool(s, "/tls_settings/allow_insecure") {
                "1"
            } else {
                "0"
            };
            q.push(("allowInsecure", insecure.to_string()));
            if let Some(peer) = json_str(s, "/tls_settings/server_name") {
                q.push(("peer", peer.to_string()));
            }
            if let Some(alpn) = extract_alpn(s) {
                q.push(("alpn", alpn.join(",")));
            }
            // ECH: `ech=<base64 ECHConfigList>` — see build_vless. Only in
            // the TLS arm; REALITY (tls=2) takes no ECH.
            if let Some(ech) = ech_config_list_param(s.pointer("/tls_settings/ech")) {
                q.push(("ech", ech));
            }
        }
    }

    if let Some(fp) = get_tls_fingerprint(s) {
        q.push(("fp", fp));
    }

    match json_str(s, "/network") {
        // R-L11: TCP with an HTTP camouflage header, mirroring General Trojan
        // (F-17, `general.rs`): `type=tcp` + `headerType` + path + host.
        // Plain TCP (header type "none") gains nothing. Shadowrocket was the
        // only Trojan builder without a `tcp` arm (PHP lacks it too); a live
        // Shadowrocket import is still needed to prove it honours
        // `headerType` on `trojan://` links.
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
        Some("grpc") => {
            q.push(("obfs", "grpc".to_string()));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                q.push(("path", sn.to_string()));
            }
        }
        Some("ws") => {
            let host = json_str(s, "/network_settings/headers/Host").unwrap_or("");
            let path = json_str(s, "/network_settings/path").unwrap_or("");
            q.push((
                "plugin",
                format!("obfs-local;obfs=websocket;obfs-host={host};obfs-uri={path}"),
            ));
        }
        Some("h2") => {
            q.push(("obfs", "h2".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = first_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
        }
        Some("httpupgrade") => {
            q.push(("obfs", "httpupgrade".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
        }
        Some("xhttp") => {
            q.push(("obfs", "xhttp".to_string()));
            if let Some(path) = json_str(s, "/network_settings/path") {
                q.push(("path", path.to_string()));
            }
            let host = extract_xhttp_host(s).unwrap_or(&node.host);
            q.push(("obfsParam", host.to_string()));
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

    let query = build_query_rfc1738(&q);
    if query.is_empty() {
        format!("trojan://{password}@{addr}:{}?tfo=1#{name}\r\n", node.port)
    } else {
        format!(
            "trojan://{password}@{addr}:{}?{query}&tfo=1#{name}\r\n",
            node.port
        )
    }
}

fn build_hysteria(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let addr = wrap_ipv6(&node.host);
    let name = raw_urlencode(&node.name);
    let insecure = if json_bool(s, "/tls/allow_insecure") {
        "1"
    } else {
        "0"
    };

    match json_i64(s, "/version").unwrap_or(2) {
        1 => {
            let mut q: Vec<(&str, String)> = vec![("auth", password.to_string())];
            if let Some(up) = json_i64(s, "/bandwidth/up") {
                q.push(("upmbps", up.to_string()));
            }
            if let Some(down) = json_i64(s, "/bandwidth/down") {
                q.push(("downmbps", down.to_string()));
            }
            q.push(("protocol", "udp".to_string()));
            q.push(("fastopen", "1".to_string()));
            if let Some(peer) = json_str(s, "/tls/server_name") {
                q.push(("peer", peer.to_string()));
            }
            if json_bool(s, "/obfs/open")
                && let Some(obfs_pw) = json_str(s, "/obfs/password")
            {
                q.push(("obfs", "xplus".to_string()));
                q.push(("obfsParam", obfs_pw.to_string()));
            }
            q.push(("insecure", insecure.to_string()));
            if let Some(ref ports) = node.ports {
                q.push(("mport", ports.clone()));
            }
            format!(
                "hysteria://{addr}:{}?{}#{name}\r\n",
                node.port,
                build_query_rfc1738(&q)
            )
        }
        _ => {
            let mut q: Vec<(&str, String)> = Vec::new();
            let obfs_mode = if json_bool(s, "/obfs/open") {
                json_str(s, "/obfs/type").unwrap_or("salamander")
            } else {
                "none"
            };
            q.push(("obfs", obfs_mode.to_string()));
            q.push(("fastopen", "1".to_string()));
            if let Some(up) = json_i64(s, "/bandwidth/up")
                && up > 0
            {
                q.push(("upmbps", up.to_string()));
            }
            if let Some(down) = json_i64(s, "/bandwidth/down")
                && down > 0
            {
                q.push(("downmbps", down.to_string()));
            }
            if let Some(peer) = json_str(s, "/tls/server_name") {
                q.push(("peer", peer.to_string()));
            }
            if json_bool(s, "/obfs/open")
                && let Some(obfs_pw) = json_str(s, "/obfs/password")
            {
                q.push(("obfs-password", obfs_pw.to_string()));
            }
            q.push(("insecure", insecure.to_string()));
            if let Some(alpn) = quic_alpn(s) {
                q.push(("alpn", alpn.join(",")));
            }
            // ECH: `ech=<base64 ECHConfigList>` per the official Hysteria2
            // URI scheme (`ech` is a hy2-only param there; Hysteria 1 has
            // no ECH, so the v1 branch above emits none).
            if let Some(ech) = ech_config_list_param(s.pointer("/tls/ech")) {
                q.push(("ech", ech));
            }
            if let Some(hop) = json_i64(s, "/hop_interval")
                && hop > 0
            {
                q.push(("keepalive", hop.to_string()));
            }
            if let Some(ref ports) = node.ports {
                q.push(("mport", ports.clone()));
            }
            format!(
                "hysteria2://{password}@{addr}:{}?{}#{name}\r\n",
                node.port,
                build_query_rfc1738(&q)
            )
        }
    }
}

fn build_tuic(password: &str, node: &NodeConfig) -> String {
    let s = &node.protocol_settings;
    let name = raw_urlencode(&node.name);
    let addr = wrap_ipv6(&node.host);
    let mut q: Vec<(&str, String)> = Vec::new();

    if let Some(alpn) = quic_alpn(s) {
        q.push(("alpn", alpn.join(",")));
    }
    if let Some(sni) = json_str(s, "/tls/server_name") {
        q.push(("sni", sni.to_string()));
    }
    let insecure = if json_bool(s, "/tls/allow_insecure") {
        "1"
    } else {
        "0"
    };
    q.push(("insecure", insecure.to_string()));
    let cc = json_str(s, "/congestion_control").unwrap_or("cubic");
    q.push(("congestion_control", cc.to_string()));

    if json_i64(s, "/version") == Some(4) {
        q.push(("token", password.to_string()));
    } else {
        q.push(("uuid", password.to_string()));
        q.push(("password", password.to_string()));
    }

    format!(
        "tuic://{addr}:{}?{}#{name}\r\n",
        node.port,
        build_query_rfc1738(&q)
    )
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
    let addr = wrap_ipv6(&node.host);
    let userinfo = b64_std(format!("{password}:{password}@{addr}:{}", node.port).as_bytes());
    format!("socks://{userinfo}?method=auto#{name}\r\n")
}
