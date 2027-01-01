use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock};

use dashmap::DashMap;
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};

use crate::helpers::{
    b64_std, compare_versions, extract_alpn, first_str, get_reality_fingerprint,
    get_tls_fingerprint, is_vless_pq_encryption, json_bool, json_i64, json_str, normalize_ech,
    normalize_vless_flow_standard, quic_alpn, singbox_pattern, subscription_userinfo_value,
    template_content_key,
};
use crate::templates::DEFAULT_SINGBOX_JSON;
use crate::{
    ClientInfo, ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription,
    UserSubscriptionInfo,
};

const MAX_SINGBOX_TEMPLATE_CACHE: usize = 64;
static SINGBOX_TEMPLATE_CACHE: LazyLock<DashMap<[u8; 16], Arc<Value>>> =
    LazyLock::new(DashMap::new);
static SINGBOX_VER_RE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"sing-box[/\s]+v?(\d+(?:\.\d+){0,2})")
        .case_insensitive(true)
        .build()
        .expect("static sing-box version regex must compile")
});

fn parse_singbox_template_cached(template: &str) -> Result<Value, ProtocolError> {
    let key = template_content_key(template);
    if let Some(cached) = SINGBOX_TEMPLATE_CACHE.get(&key) {
        return Ok((**cached).clone());
    }
    let parsed: Value = serde_json::from_str(template)
        .map_err(|err| ProtocolError::TemplateParse(format!("Sing-box JSON parse error: {err}")))?;
    if SINGBOX_TEMPLATE_CACHE.len() >= MAX_SINGBOX_TEMPLATE_CACHE {
        SINGBOX_TEMPLATE_CACHE.clear();
    }
    SINGBOX_TEMPLATE_CACHE.insert(key, Arc::new(parsed.clone()));
    Ok(parsed)
}

const SINGBOX_VLESS_NETWORKS: &[&str] = &["tcp", "ws", "grpc", "http", "h2", "quic", "httpupgrade"];

pub fn render_sing_box(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
    client: &ClientInfo,
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .singbox
        .as_deref()
        .unwrap_or(DEFAULT_SINGBOX_JSON);

    let mut config: Value = parse_singbox_template_cached(template)?;

    let core_version = resolve_singbox_core_version(client);
    let supports_1_11 = core_version
        .as_deref()
        .is_none_or(|ver| compare_versions(ver, "1.11.0") != Ordering::Less);

    let mut proxies = Vec::new();
    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let built = match node.node_type.as_str() {
            "shadowsocks" => Some(build_shadowsocks(&password, node)),
            // D-31: pass the resolved node password (not the raw user UUID) to
            // every builder. Behaviour-identical today — `resolved_password`
            // returns the UUID for every non-SS2022 type — but fixes the latent
            // bug if a pre-computed node password is ever supplied.
            "trojan" => Some(build_trojan(&password, node)),
            "vmess" => Some(build_vmess(&password, node)),
            "vless" => {
                let net = json_str(&node.protocol_settings, "/network").unwrap_or("tcp");
                // F-03: sing-box has no VLESS `encryption` field at all, so a PQ
                // node is excluded here (the lib.rs compatibility gate does the
                // same for the structured render path; this is defense in depth
                // for direct `render_sing_box` callers).
                if SINGBOX_VLESS_NETWORKS.contains(&net)
                    && !is_vless_pq_encryption(&node.protocol_settings)
                {
                    Some(build_vless(&password, node))
                } else {
                    None
                }
            }
            "hysteria" => Some(build_hysteria(&password, node, supports_1_11)),
            "tuic" => Some(build_tuic(&password, node)),
            "anytls" => Some(build_anytls(&password, node)),
            "socks" => Some(build_socks(&password, node)),
            "http" => Some(build_http(&password, node)),
            _ => None,
        };
        if let Some(p) = built {
            proxies.push(p);
        }
    }

    inject_outbounds(&mut config, proxies);

    if let Some(ref ver) = core_version {
        adapt_config_for_version(&mut config, ver);
    }

    let body = serde_json::to_string_pretty(&config)
        .map_err(|err| ProtocolError::Serialize(format!("Sing-box JSON encode error: {err}")))?;

    let mut headers = BTreeMap::new();
    headers.insert(
        "profile-title".to_string(),
        format!("base64:{}", b64_std(user.app_name.as_bytes())),
    );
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

    Ok(RenderedSubscription {
        protocol: ClientProtocolFlag::SingBox,
        content_type: "application/json".to_string(),
        headers,
        body,
    })
}

fn resolve_singbox_core_version(client: &ClientInfo) -> Option<String> {
    if !client.raw_flag.is_empty()
        && let Some(caps) = SINGBOX_VER_RE.captures(&client.raw_flag)
        && let Some(m) = caps.get(1)
    {
        return Some(m.as_str().to_string());
    }

    let ver = client.version.as_ref()?;
    if client.name.as_deref() == Some("sing-box") {
        Some(ver.clone())
    } else {
        Some("1.13.0".to_string())
    }
}

fn inject_outbounds(config: &mut Value, proxies: Vec<Value>) {
    if let Some(Value::Array(outbounds)) = config.get_mut("outbounds") {
        let all_tags: Vec<&str> = proxies
            .iter()
            .filter_map(|p| p.get("tag")?.as_str())
            .collect();
        let template_tags: Vec<String> = outbounds
            .iter()
            .filter_map(|o| o.get("tag")?.as_str().map(str::to_owned))
            .collect();

        for outbound in outbounds.iter_mut() {
            let Some(obj) = outbound.as_object_mut() else {
                continue;
            };
            let ob_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if !matches!(ob_type, "urltest" | "selector") {
                continue;
            }

            let include = obj.remove("include");
            let exclude = obj.remove("exclude");
            let fallback = obj.remove("fallback");

            let inc = include
                .as_ref()
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let include_re = inc.and_then(singbox_pattern);
            let exclude_re = exclude
                .as_ref()
                .and_then(Value::as_str)
                .and_then(singbox_pattern);
            // An invalid nonempty include matches nothing. An invalid exclude excludes nothing.
            let mut tags: Vec<String> = all_tags
                .iter()
                .copied()
                .filter(|t| inc.is_none() || include_re.as_ref().is_some_and(|re| re.is_match(t)))
                .filter(|t| !exclude_re.as_ref().is_some_and(|re| re.is_match(t)))
                .map(str::to_owned)
                .collect();

            if tags.is_empty()
                && let Some(ref fb) = fallback
            {
                tags = resolve_fallback(fb, &all_tags, &template_tags);
            }

            if !tags.is_empty() {
                let list = obj
                    .entry("outbounds".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Value::Array(arr) = list {
                    arr.extend(tags.into_iter().map(Value::String));
                }
            }
        }

        outbounds.extend(proxies);
    }
}

fn resolve_fallback(fallback: &Value, all_tags: &[&str], template_tags: &[String]) -> Vec<String> {
    let candidates: Vec<&str> = match fallback {
        Value::String(s) => vec![s.as_str()],
        Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };

    for cand in candidates {
        if cand.is_empty() {
            continue;
        }
        if all_tags.contains(&cand) || template_tags.iter().any(|t| t == cand) {
            return vec![cand.to_string()];
        }
        let Some(re) = singbox_pattern(cand) else {
            continue;
        };
        let matched: Vec<String> = all_tags
            .iter()
            .copied()
            .filter(|t| re.is_match(t))
            .map(str::to_owned)
            .collect();
        if !matched.is_empty() {
            return matched;
        }
    }

    Vec::new()
}

fn adapt_config_for_version(config: &mut Value, core_version: &str) {
    if compare_versions(core_version, "1.13.0") != Ordering::Less {
        upgrade_special_outbounds_to_actions(config);
    }
    if compare_versions(core_version, "1.11.0") == Ordering::Less {
        downgrade_actions_to_special_outbounds(config);
        restore_deprecated_inbound_fields(config);
    }
    if compare_versions(core_version, "1.12.0") == Ordering::Less {
        convert_dns_servers_to_legacy(config);
    }
    if compare_versions(core_version, "1.10.0") == Ordering::Less {
        convert_tun_address_to_legacy(config);
    }
}

fn upgrade_special_outbounds_to_actions(config: &mut Value) {
    let mut removed_tags: HashMap<String, String> = HashMap::new();
    if let Some(Value::Array(outbounds)) = config.get_mut("outbounds") {
        outbounds.retain(|ob| {
            let ob_type = ob.get("type").and_then(Value::as_str).unwrap_or("");
            if matches!(ob_type, "block" | "dns") {
                if let Some(tag) = ob.get("tag").and_then(Value::as_str) {
                    removed_tags.insert(tag.to_string(), ob_type.to_string());
                }
                false
            } else {
                true
            }
        });
    }

    if removed_tags.is_empty() {
        return;
    }

    if let Some(Value::Array(rules)) = config.pointer_mut("/route/rules") {
        for rule in rules {
            if let Some(obj) = rule.as_object_mut()
                && let Some(ob_tag) = obj
                    .get("outbound")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                && let Some(kind) = removed_tags.get(&ob_tag)
            {
                obj.remove("outbound");
                let action = if kind == "dns" {
                    "hijack-dns"
                } else {
                    "reject"
                };
                obj.insert("action".to_string(), json!(action));
            }
        }
    }
}

fn downgrade_actions_to_special_outbounds(config: &mut Value) {
    let mut needs_dns = false;
    let mut needs_block = false;

    if let Some(Value::Array(rules)) = config.pointer_mut("/route/rules") {
        for rule in rules {
            if let Some(obj) = rule.as_object_mut()
                && let Some(action) = obj
                    .get("action")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            {
                match action.as_str() {
                    "hijack-dns" => {
                        obj.remove("action");
                        obj.insert("outbound".to_string(), json!("dns-out"));
                        needs_dns = true;
                    }
                    "reject" => {
                        obj.remove("action");
                        obj.insert("outbound".to_string(), json!("block"));
                        needs_block = true;
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(Value::Array(outbounds)) = config.get_mut("outbounds") {
        if needs_block
            && !outbounds
                .iter()
                .any(|o| o.get("tag") == Some(&json!("block")))
        {
            outbounds.push(json!({ "type": "block", "tag": "block" }));
        }
        if needs_dns
            && !outbounds
                .iter()
                .any(|o| o.get("tag") == Some(&json!("dns-out")))
        {
            outbounds.push(json!({ "type": "dns", "tag": "dns-out" }));
        }
    }
}

fn restore_deprecated_inbound_fields(config: &mut Value) {
    if let Some(Value::Array(inbounds)) = config.get_mut("inbounds") {
        for inbound in inbounds {
            if let Some(obj) = inbound.as_object_mut() {
                if obj.get("type").and_then(Value::as_str) == Some("tun") {
                    obj.insert("endpoint_independent_nat".to_string(), json!(true));
                }
                if obj.get("sniff").and_then(Value::as_bool) == Some(true) {
                    obj.insert("sniff_override_destination".to_string(), json!(true));
                }
            }
        }
    }
}

fn convert_dns_servers_to_legacy(config: &mut Value) {
    if let Some(Value::Array(servers)) = config.pointer_mut("/dns/servers") {
        for srv in servers {
            let Some(obj) = srv.as_object_mut() else {
                continue;
            };
            let Some(srv_type) = obj
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            else {
                continue;
            };
            let host = obj
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let address = match srv_type.as_str() {
                "https" => format!("https://{host}/dns-query"),
                "tls" => format!("tls://{host}"),
                "tcp" => format!("tcp://{host}"),
                "quic" => format!("quic://{host}"),
                "block" => "rcode://refused".to_string(),
                "rcode" => {
                    let rcode = obj
                        .remove("rcode")
                        .and_then(|v| v.as_str().map(ToOwned::to_owned))
                        .unwrap_or_else(|| "success".to_string());
                    format!("rcode://{rcode}")
                }
                _ => host,
            };
            obj.remove("type");
            obj.remove("server");
            obj.insert("address".to_string(), json!(address));
        }
    }
}

fn convert_tun_address_to_legacy(config: &mut Value) {
    if let Some(Value::Array(inbounds)) = config.get_mut("inbounds") {
        for inbound in inbounds {
            let Some(obj) = inbound.as_object_mut() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("tun") {
                continue;
            }
            if let Some(Value::Array(addrs)) = obj.remove("address") {
                for addr in addrs.iter().filter_map(Value::as_str) {
                    if addr.contains(':') {
                        obj.insert("inet6_address".to_string(), json!(addr));
                    } else {
                        obj.insert("inet4_address".to_string(), json!(addr));
                    }
                }
            }
        }
    }
}

fn build_shadowsocks(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("shadowsocks"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert(
        "method".to_string(),
        json!(json_str(s, "/cipher").unwrap_or("")),
    );
    obj.insert("password".to_string(), json!(password));
    if let (Some(plugin), Some(plugin_opts)) = (json_str(s, "/plugin"), json_str(s, "/plugin_opts"))
    {
        obj.insert("plugin".to_string(), json!(plugin));
        obj.insert("plugin_opts".to_string(), json!(plugin_opts));
    }
    Value::Object(obj)
}

fn build_vmess(uuid: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("vmess"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("uuid".to_string(), json!(uuid));
    obj.insert("security".to_string(), json!("auto"));
    obj.insert("alter_id".to_string(), json!(0));

    if json_bool(s, "/tls") {
        let mut tls = Map::new();
        tls.insert("enabled".to_string(), json!(true));
        tls.insert(
            "insecure".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(alpn) = extract_alpn(s) {
            tls.insert("alpn".to_string(), json!(alpn));
        }
        append_utls(&mut tls, s);
        append_ech(&mut tls, s.pointer("/tls_settings/ech"));
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            tls.insert("server_name".to_string(), json!(sni));
        }
        obj.insert("tls".to_string(), Value::Object(tls));
    }

    append_multiplex(&mut obj, s);
    if let Some(transport) = build_transport(s, &node.host) {
        obj.insert("transport".to_string(), transport);
    }

    Value::Object(obj)
}

fn build_vless(uuid: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("vless"));
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("uuid".to_string(), json!(uuid));
    obj.insert("packet_encoding".to_string(), json!("xudp"));
    if let Some(flow) = json_str(s, "/flow") {
        obj.insert(
            "flow".to_string(),
            json!(normalize_vless_flow_standard(flow)),
        );
    }

    let tls_mode = json_i64(s, "/tls").unwrap_or(0);
    if tls_mode > 0 {
        let mut tls = Map::new();
        tls.insert("enabled".to_string(), json!(true));
        let insecure = if tls_mode == 2 {
            json_bool(s, "/reality_settings/allow_insecure")
        } else {
            json_bool(s, "/tls_settings/allow_insecure")
        };
        tls.insert("insecure".to_string(), json!(insecure));
        append_utls(&mut tls, s);

        match tls_mode {
            1 => {
                if let Some(alpn) = extract_alpn(s) {
                    tls.insert("alpn".to_string(), json!(alpn));
                }
                append_ech(&mut tls, s.pointer("/tls_settings/ech"));
                if let Some(sni) = json_str(s, "/tls_settings/server_name") {
                    tls.insert("server_name".to_string(), json!(sni));
                }
            }
            2 => {
                if let Some(sni) = json_str(s, "/reality_settings/server_name") {
                    tls.insert("server_name".to_string(), json!(sni));
                }
                tls.insert(
                    "reality".to_string(),
                    json!({
                        "enabled": true,
                        "public_key": json_str(s, "/reality_settings/public_key").unwrap_or(""),
                        "short_id": json_str(s, "/reality_settings/short_id").unwrap_or(""),
                    }),
                );
                tls.insert(
                    "utls".to_string(),
                    json!({
                        "enabled": true,
                        "fingerprint": get_reality_fingerprint(s),
                    }),
                );
            }
            _ => {}
        }

        obj.insert("tls".to_string(), Value::Object(tls));
    }

    append_multiplex(&mut obj, s);
    if let Some(transport) = build_transport(s, &node.host) {
        obj.insert("transport".to_string(), transport);
    }

    Value::Object(obj)
}

fn build_trojan(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("trojan"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("password".to_string(), json!(password));

    let tls_mode = json_i64(s, "/tls").unwrap_or(1);
    let mut tls = Map::new();
    tls.insert("enabled".to_string(), json!(true));
    if tls_mode == 2 {
        tls.insert(
            "insecure".to_string(),
            json!(json_bool(s, "/reality_settings/allow_insecure")),
        );
        if let Some(sni) = json_str(s, "/reality_settings/server_name") {
            tls.insert("server_name".to_string(), json!(sni));
        }
        tls.insert(
            "reality".to_string(),
            json!({
                "enabled": true,
                "public_key": json_str(s, "/reality_settings/public_key").unwrap_or(""),
                "short_id": json_str(s, "/reality_settings/short_id").unwrap_or(""),
            }),
        );
        tls.insert(
            "utls".to_string(),
            json!({
                "enabled": true,
                "fingerprint": get_reality_fingerprint(s),
            }),
        );
    } else {
        tls.insert(
            "insecure".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(alpn) = extract_alpn(s) {
            tls.insert("alpn".to_string(), json!(alpn));
        }
        append_ech(&mut tls, s.pointer("/tls_settings/ech"));
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            tls.insert("server_name".to_string(), json!(sni));
        }
        append_utls(&mut tls, s);
    }
    obj.insert("tls".to_string(), Value::Object(tls));

    append_multiplex(&mut obj, s);
    if let Some(transport) = build_transport(s, &node.host) {
        obj.insert("transport".to_string(), transport);
    }

    Value::Object(obj)
}

fn build_hysteria(password: &str, node: &NodeConfig, supports_1_11: bool) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("tag".to_string(), json!(node.name));

    if supports_1_11 {
        if let Some(ref ports) = node.ports {
            // R8: "20000-30000,40000-50000" -> one "a:b" entry per
            // segment; invalid segments are dropped, not passed raw.
            let ranges: Vec<String> = ports
                .split(',')
                .filter_map(|seg| {
                    let (a, b) = seg.trim().split_once('-')?;
                    let (a, b) = (a.trim().parse::<u32>().ok()?, b.trim().parse::<u32>().ok()?);
                    (a > 0 && b >= a && b <= 65535).then(|| format!("{a}:{b}"))
                })
                .collect();
            if !ranges.is_empty() {
                obj.insert("server_ports".to_string(), json!(ranges));
            }
        }
        if let Some(hop) = json_i64(s, "/hop_interval")
            && hop > 0
        {
            obj.insert("hop_interval".to_string(), json!(format!("{hop}s")));
        }
    }

    let mut tls = Map::new();
    tls.insert("enabled".to_string(), json!(true));
    tls.insert(
        "insecure".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    if let Some(sni) = json_str(s, "/tls/server_name") {
        tls.insert("server_name".to_string(), json!(sni));
    }
    if let Some(alpn) = quic_alpn(s) {
        tls.insert("alpn".to_string(), json!(alpn));
    }
    append_ech(&mut tls, s.pointer("/tls/ech"));
    obj.insert("tls".to_string(), Value::Object(tls));

    if let Some(up) = json_i64(s, "/bandwidth/up") {
        obj.insert("up_mbps".to_string(), json!(up));
    }
    if let Some(down) = json_i64(s, "/bandwidth/down") {
        obj.insert("down_mbps".to_string(), json!(down));
    }

    if json_i64(s, "/version").unwrap_or(2) == 2 {
        obj.insert("type".to_string(), json!("hysteria2"));
        obj.insert("password".to_string(), json!(password));
        if json_bool(s, "/obfs/open") {
            obj.insert(
                "obfs".to_string(),
                json!({
                    "type": json_str(s, "/obfs/type").unwrap_or("salamander"),
                    "password": json_str(s, "/obfs/password").unwrap_or(""),
                }),
            );
        }
    } else {
        obj.insert("type".to_string(), json!("hysteria"));
        obj.insert("auth_str".to_string(), json!(password));
        if let Some(obfs_pw) = json_str(s, "/obfs/password") {
            obj.insert("obfs".to_string(), json!(obfs_pw));
        }
        obj.insert("disable_mtu_discovery".to_string(), json!(true));
    }

    Value::Object(obj)
}

fn build_tuic(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let alpn = quic_alpn(s).unwrap_or_else(|| vec!["h3".to_string()]);
    let mut tls = Map::new();
    tls.insert("enabled".to_string(), json!(true));
    tls.insert(
        "insecure".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    tls.insert("alpn".to_string(), json!(alpn));
    if let Some(sni) = json_str(s, "/tls/server_name") {
        tls.insert("server_name".to_string(), json!(sni));
    }
    append_ech(&mut tls, s.pointer("/tls/ech"));

    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("tuic"));
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert(
        "congestion_control".to_string(),
        json!(json_str(s, "/congestion_control").unwrap_or("cubic")),
    );
    obj.insert(
        "udp_relay_mode".to_string(),
        json!(json_str(s, "/udp_relay_mode").unwrap_or("native")),
    );
    // R8: respect admin config; 0-RTT defaults off (replay risk),
    // heartbeat only when configured.
    if json_bool(s, "/zero_rtt_handshake") {
        obj.insert("zero_rtt_handshake".to_string(), json!(true));
    }
    if let Some(hb) = json_i64(s, "/heartbeat").filter(|v| *v > 0) {
        obj.insert("heartbeat".to_string(), json!(format!("{hb}s")));
    }
    obj.insert("tls".to_string(), Value::Object(tls));

    if json_i64(s, "/version") == Some(4) {
        obj.insert("token".to_string(), json!(password));
    } else {
        obj.insert("uuid".to_string(), json!(password));
        obj.insert("password".to_string(), json!(password));
    }

    Value::Object(obj)
}

fn build_anytls(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut tls = Map::new();
    tls.insert("enabled".to_string(), json!(true));
    tls.insert(
        "insecure".to_string(),
        json!(json_bool(s, "/tls/allow_insecure")),
    );
    // D-22: PHP's `buildAnyTLS` defaults ALPN to `["h3"]`, and TUIC in this
    // same file does the same. AnyTLS clients/servers in this ecosystem treat
    // h3 as the protocol's ALPN, so a node without explicit ALPN gets `["h3"]`
    // instead of no ALPN at all.
    let alpn = extract_alpn(s).unwrap_or_else(|| vec!["h3".to_string()]);
    tls.insert("alpn".to_string(), json!(alpn));
    if let Some(sni) = json_str(s, "/tls/server_name") {
        tls.insert("server_name".to_string(), json!(sni));
    }
    append_utls(&mut tls, s);
    append_ech(&mut tls, s.pointer("/tls/ech"));

    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("anytls"));
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("password".to_string(), json!(password));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("tls".to_string(), Value::Object(tls));
    // Round-4 T2 (E4-M1): NO `multiplex` block for AnyTLS. Real
    // sing-box AnyTLS outbound has no such field (native multiplexing
    // is tuned via idle-session pool fields, which do not map to the
    // panel switch); emitting it is at best ignored (fake-effective
    // switch) and at worst an unknown-field import failure. The panel
    // switch only caps server-side streams on RsNode nodes.
    Value::Object(obj)
}

fn build_socks(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("socks"));
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("version".to_string(), json!("5"));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    if json_bool(s, "/udp_over_tcp") {
        obj.insert("udp_over_tcp".to_string(), json!(true));
    }
    Value::Object(obj)
}

fn build_http(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("type".to_string(), json!("http"));
    obj.insert("tag".to_string(), json!(node.name));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("server_port".to_string(), json!(node.port));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    if let Some(path) = json_str(s, "/path") {
        obj.insert("path".to_string(), json!(path));
    }
    if let Some(headers) = s.get("headers")
        && !headers.is_null()
    {
        obj.insert("headers".to_string(), headers.clone());
    }
    if json_bool(s, "/tls") {
        let mut tls = Map::new();
        tls.insert("enabled".to_string(), json!(true));
        tls.insert(
            "insecure".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
        if let Some(sni) = json_str(s, "/tls_settings/server_name") {
            tls.insert("server_name".to_string(), json!(sni));
        }
        append_ech(&mut tls, s.pointer("/tls_settings/ech"));
        obj.insert("tls".to_string(), Value::Object(tls));
    }
    Value::Object(obj)
}

fn build_transport(s: &Value, server_host: &str) -> Option<Value> {
    let mut t = Map::new();
    match json_str(s, "/network")? {
        "tcp" => {
            if json_str(s, "/network_settings/header/type") != Some("http") {
                return None;
            }
            t.insert("type".to_string(), json!("http"));
            let path = first_str(s, "/network_settings/header/request/path").unwrap_or("/");
            t.insert("path".to_string(), json!(path));
            if let Some(host) = s.pointer("/network_settings/header/request/headers/Host")
                && !host.is_null()
            {
                t.insert("host".to_string(), host.clone());
            }
        }
        "ws" => {
            t.insert("type".to_string(), json!("ws"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                t.insert("path".to_string(), json!(path));
            }
            if let Some(host) = json_str(s, "/network_settings/headers/Host") {
                t.insert("headers".to_string(), json!({ "Host": host }));
            }
            t.insert("max_early_data".to_string(), json!(0));
        }
        "grpc" => {
            t.insert("type".to_string(), json!("grpc"));
            if let Some(sn) = json_str(s, "/network_settings/serviceName") {
                t.insert("service_name".to_string(), json!(sn));
            }
        }
        "h2" | "http" => {
            t.insert("type".to_string(), json!("http"));
            if let Some(host) = s.pointer("/network_settings/host")
                && !host.is_null()
            {
                t.insert("host".to_string(), host.clone());
            }
            if let Some(path) = json_str(s, "/network_settings/path") {
                t.insert("path".to_string(), json!(path));
            }
        }
        "httpupgrade" => {
            t.insert("type".to_string(), json!("httpupgrade"));
            if let Some(path) = json_str(s, "/network_settings/path") {
                t.insert("path".to_string(), json!(path));
            }
            let host = json_str(s, "/network_settings/host").unwrap_or(server_host);
            t.insert("host".to_string(), json!(host));
            if let Some(headers) = s.pointer("/network_settings/headers")
                && !headers.is_null()
            {
                t.insert("headers".to_string(), headers.clone());
            }
        }
        "quic" => {
            t.insert("type".to_string(), json!("quic"));
        }
        _ => return None,
    }
    Some(Value::Object(t))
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
    let mut m = Map::new();
    m.insert("enabled".to_string(), json!(true));
    // Round-4 T2 defensive render: legacy stored values that save
    // validation now rejects (unknown protocol, negatives) are
    // dropped instead of forwarded to clients verbatim.
    if let Some(p) = json_str(s, "/multiplex/protocol")
        .map(|p| p.trim().to_ascii_lowercase())
        .as_deref()
    {
        if matches!(p, "yamux" | "smux" | "h2mux") {
            m.insert("protocol".to_string(), json!(p));
        }
    } else {
        m.insert("protocol".to_string(), json!("yamux"));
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
        ("max_connections", mc),
        ("min_streams", if mc.is_some() { None } else { min_s }),
        ("max_streams", if mc.is_some() { None } else { max_s }),
    ];
    for (key, count) in counts {
        if let Some(v) = count {
            let cap = if key == "max_connections" {
                1024
            } else {
                65535
            };
            m.insert(key.to_string(), json!(v.min(cap)));
        }
    }
    m.insert(
        "padding".to_string(),
        json!(json_bool(s, "/multiplex/padding")),
    );
    // Brutal never renders (宝宝拍板全协议拒绝, round-6 V4).
    obj.insert("multiplex".to_string(), Value::Object(m));
}

fn append_utls(tls: &mut Map<String, Value>, s: &Value) {
    if let Some(fp) = get_tls_fingerprint(s) {
        tls.insert(
            "utls".to_string(),
            json!({
                "enabled": true,
                "fingerprint": fp,
            }),
        );
    }
}

fn append_ech(tls: &mut Map<String, Value>, ech_val: Option<&Value>) {
    if let Some(norm) = normalize_ech(ech_val) {
        let mut ech = Map::new();
        ech.insert("enabled".to_string(), json!(true));
        if let Some(cfg) = norm.config {
            ech.insert("config".to_string(), json!([cfg]));
        }
        if let Some(qsn) = norm.query_server_name {
            ech.insert("query_server_name".to_string(), json!(qsn));
        }
        tls.insert("ech".to_string(), Value::Object(ech));
    }
}

#[test]
fn selector_filters_fallbacks_and_order() {
    let mut config = json!({"outbounds":[
        {"tag":"direct","type":"direct"},
        {"type":"selector","outbounds":["direct"],"include":"/hk/i","exclude":"two"},
        {"type":"urltest","include":"[","fallback":["[","HK two","direct"]},
        {"type":"selector","include":"missing","fallback":"direct"},
        {"type":"selector","exclude":"["},
        {"type":"selector","include":"missing","fallback":"hk|SG"}
    ]});
    let nodes = ["HK one", "SG", "HK two"].map(|name| json!({"tag": name}));
    inject_outbounds(&mut config, nodes.into());
    let out = &config["outbounds"];
    assert_eq!(out[1]["outbounds"], json!(["direct", "HK one"]));
    assert_eq!(out[2]["outbounds"], json!(["HK two"]));
    assert_eq!(out[3]["outbounds"], json!(["direct"]));
    assert_eq!(out[4]["outbounds"], json!(["HK one", "SG", "HK two"]));
    assert_eq!(out[5]["outbounds"], out[4]["outbounds"]);
    assert_eq!(out[6]["tag"], "HK one");
}
