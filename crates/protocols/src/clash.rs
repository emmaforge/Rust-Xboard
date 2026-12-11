use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::helpers::{
    extract_alpn, json_bool, json_str, parse_plugin_opts, raw_urlencode, render_clash_family_yaml,
    subscription_userinfo_value,
};
use crate::templates::{APP_CLASH_YAML, DEFAULT_CLASH_YAML};
use crate::{
    ClientProtocolFlag, NodeConfig, ProtocolError, RenderedSubscription, UserSubscriptionInfo,
};

const CLASSIC_SS_CIPHERS: &[&str] = &[
    "aes-128-gcm",
    "aes-192-gcm",
    "aes-256-gcm",
    "chacha20-ietf-poly1305",
];

pub fn render_clash(
    user: &UserSubscriptionInfo,
    nodes: &[NodeConfig],
) -> Result<RenderedSubscription, ProtocolError> {
    let template = user
        .custom_templates
        .clash
        .as_deref()
        .unwrap_or(DEFAULT_CLASH_YAML);

    let mut proxies = Vec::new();
    let mut proxy_names = Vec::new();

    for node in nodes {
        let password = node.resolved_password(&user.uuid);
        let built = match node.node_type.as_str() {
            "shadowsocks" => {
                let cipher = json_str(&node.protocol_settings, "/cipher").unwrap_or("");
                if CLASSIC_SS_CIPHERS.contains(&cipher) {
                    Some(build_shadowsocks(&password, node))
                } else {
                    None
                }
            }
            "vmess" => Some(build_vmess(&password, node)),
            "trojan" => Some(build_trojan(&password, node)),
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
    if let Some(ref app_url) = user.app_url
        && !app_url.trim().is_empty()
    {
        headers.insert("profile-web-page-url".to_string(), app_url.clone());
    }

    Ok(RenderedSubscription {
        protocol: ClientProtocolFlag::Clash,
        content_type: "text/yaml".to_string(),
        headers,
        body,
    })
}

/// Renders legacy `GET /api/v1/client/app/getConfig` YAML (`resources/rules/app.clash.yaml`).
pub fn render_app_clash_config(
    user_uuid: &str,
    nodes: &[NodeConfig],
    custom_template: Option<&str>,
) -> Result<String, ProtocolError> {
    let template = custom_template.unwrap_or(APP_CLASH_YAML);
    let mut proxies = Vec::new();
    let mut proxy_names = Vec::new();

    for node in nodes {
        let built = match node.node_type.as_str() {
            "shadowsocks" => {
                let cipher = json_str(&node.protocol_settings, "/cipher").unwrap_or("");
                if CLASSIC_SS_CIPHERS.contains(&cipher) {
                    Some(build_shadowsocks(user_uuid, node))
                } else {
                    None
                }
            }
            "vmess" => Some(build_vmess(user_uuid, node)),
            "trojan" => Some(build_trojan(user_uuid, node)),
            _ => None,
        };
        if let Some(p) = built {
            proxy_names.push(node.name.clone());
            proxies.push(p);
        }
    }

    render_clash_family_yaml(template, "XBoard", None, proxies, &proxy_names)
}

pub fn build_shadowsocks(password: &str, node: &NodeConfig) -> Value {
    build_shadowsocks_inner(password, node, true)
}

/// Stash variant of [`build_shadowsocks`]: no `mode`/`host` defaults for the
/// simple-obfs plugin (D-32). PHP Stash emits null when `obfs`/`obfs-host` are
/// missing; this builder omits the keys instead, which Mihomo treats the same.
pub fn build_shadowsocks_no_obfs_defaults(password: &str, node: &NodeConfig) -> Value {
    build_shadowsocks_inner(password, node, false)
}

fn build_shadowsocks_inner(password: &str, node: &NodeConfig, obfs_defaults: bool) -> Value {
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
        obj.insert("plugin".to_string(), json!(plugin));
        let parsed = parse_plugin_opts(plugin_opts, false);
        let opts_val = match plugin {
            "obfs" => {
                // D-32: Clash keeps its historic defaults (`mode: http`,
                // `host: ""`, incl. the `/obfs` + `/obfs_settings/host`
                // fallbacks); Stash omits both keys when absent.
                let mode: Option<&str> = if obfs_defaults {
                    Some(
                        parsed
                            .get("obfs")
                            .and_then(Value::as_str)
                            .or_else(|| json_str(s, "/obfs"))
                            .unwrap_or("http"),
                    )
                } else {
                    parsed.get("obfs").and_then(Value::as_str)
                };
                let host: Option<&str> = if obfs_defaults {
                    Some(
                        parsed
                            .get("obfs-host")
                            .and_then(Value::as_str)
                            .or_else(|| json_str(s, "/obfs_settings/host"))
                            .unwrap_or(""),
                    )
                } else {
                    parsed.get("obfs-host").and_then(Value::as_str)
                };
                let mut m = Map::new();
                if let Some(mode) = mode {
                    m.insert("mode".to_string(), json!(mode));
                }
                if let Some(host) = host {
                    m.insert("host".to_string(), json!(host));
                }
                if let Some(path) = parsed.get("path").and_then(Value::as_str) {
                    m.insert("path".to_string(), json!(path));
                }
                Value::Object(m)
            }
            "v2ray-plugin" => {
                let mode = parsed
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("websocket");
                let tls = parsed
                    .get("tls")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v == "true");
                let host = parsed.get("host").and_then(Value::as_str).unwrap_or("");
                let path = parsed.get("path").and_then(Value::as_str).unwrap_or("/");
                json!({
                    "mode": mode,
                    "tls": tls,
                    "host": host,
                    "path": path,
                })
            }
            _ => Value::Object(parsed),
        };
        obj.insert("plugin-opts".to_string(), opts_val);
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
    }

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
        _ => {}
    }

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
        _ => {
            obj.insert("network".to_string(), json!("tcp"));
        }
    }

    Value::Object(obj)
}

pub fn build_socks5(password: &str, node: &NodeConfig) -> Value {
    let s = &node.protocol_settings;
    let mut obj = Map::new();
    obj.insert("name".to_string(), json!(node.name));
    obj.insert("type".to_string(), json!("socks5"));
    obj.insert("server".to_string(), json!(node.host));
    obj.insert("port".to_string(), json!(node.port));
    obj.insert("udp".to_string(), json!(true));
    obj.insert("username".to_string(), json!(password));
    obj.insert("password".to_string(), json!(password));
    if json_bool(s, "/tls") {
        obj.insert("tls".to_string(), json!(true));
        obj.insert(
            "skip-cert-verify".to_string(),
            json!(json_bool(s, "/tls_settings/allow_insecure")),
        );
    }
    Value::Object(obj)
}

pub fn build_http(password: &str, node: &NodeConfig) -> Value {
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
    }
    Value::Object(obj)
}
