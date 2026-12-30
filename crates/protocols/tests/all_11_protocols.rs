use base64::Engine;
use base64::engine::general_purpose::{
    STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL_NOPAD,
};
use serde_json::{Value, json};
use url::Url;
use xboard_protocols::helpers::derive_node_password;
use xboard_protocols::{
    ClientProtocolFlag, NodeConfig, UserSubscriptionInfo, render_subscription,
    render_subscription_structured, resolve_client_info,
};

const USER_UUID: &str = "550e8400-e29b-41d4-a716-446655440000";
const USER_TOKEN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
const GIB: i64 = 1_073_741_824;

fn sample_user() -> UserSubscriptionInfo {
    UserSubscriptionInfo {
        uuid: USER_UUID.to_string(),
        token: USER_TOKEN.to_string(),
        upload_bytes: 5 * GIB,
        download_bytes: 15 * GIB,
        total_bytes: 100 * GIB,
        // 2027-01-01 00:00:00 UTC
        expired_at: Some(1_798_761_600),
        reset_day: Some(12),
        app_name: "XBoardPro".to_string(),
        app_url: Some("https://panel.xboard.test".to_string()),
        subscribe_url: None,
        subscribe_domain: Some("sub.xboard.test".to_string()),
        show_info_to_server: true,
        show_protocol_to_server: false,
        types_filter: None,
        keywords_filter: None,
        custom_templates: Default::default(),
    }
}

/// Builds a comprehensive multi-protocol node list exercising VLESS (Reality/WS/gRPC),
/// VMess (WS/gRPC), Trojan (WS/Reality-gRPC), Shadowsocks (AEAD+obfs & SS2022),
/// Hysteria2 (Salamander obfs + port hopping), TUIC v5, AnyTLS (ECH + uTLS + ALPN),
/// Socks5 TLS, HTTP TLS, Mieru, and IPv6 host handling.
fn full_protocol_nodes() -> Vec<NodeConfig> {
    vec![
        NodeConfig {
            id: 1,
            name: "HK-VLESS-Reality".to_string(),
            node_type: "vless".to_string(),
            host: "hk-reality.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["HK".to_string(), "IEPL".to_string()],
            protocol_settings: json!({
                "tls": 2,
                "network": "tcp",
                "flow": "xtls-rprx-vision",
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "public_key": "REALITY_PUB_KEY_12345",
                    "short_id": "a1b2c3d4",
                    "allow_insecure": false
                },
                "utls": {
                    "enabled": true,
                    "fingerprint": "chrome"
                },
                "multiplex": {
                    "enabled": true,
                    "protocol": "smux",
                    "max_connections": 4,
                    "padding": true,
                    "brutal": {
                        "enabled": true,
                        "up_mbps": 100,
                        "down_mbps": 300
                    }
                }
            }),
        },
        NodeConfig {
            id: 2,
            name: "SG-VLESS-WS".to_string(),
            node_type: "vless".to_string(),
            host: "sg-vless.xboard.test".to_string(),
            port: 8443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["SG".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "network": "ws",
                "tls_settings": {
                    "server_name": "sg-sni.xboard.test",
                    "allow_insecure": false,
                    "alpn": ["h2", "http/1.1"],
                    "ech": {
                        "enabled": true,
                        "config": "-----BEGIN ECH CONFIGS-----\nQUFCQkNDRERFRUZG\n-----END ECH CONFIGS-----",
                        "query_server_name": "cloudflare-ech.com"
                    }
                },
                "network_settings": {
                    "path": "/vless-ws",
                    "headers": {
                        "Host": "cdn-sg.xboard.test"
                    }
                },
                "utls": {
                    "enabled": true,
                    "fingerprint": "firefox"
                }
            }),
        },
        NodeConfig {
            id: 3,
            name: "JP-VLESS-gRPC".to_string(),
            node_type: "vless".to_string(),
            host: "2001:db8::8888".to_string(),
            port: 2053,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["JP".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "network": "grpc",
                "tls_settings": {
                    "server_name": "jp-grpc.xboard.test",
                    "allow_insecure": true
                },
                "network_settings": {
                    "serviceName": "vlessGrpcSvc"
                }
            }),
        },
        NodeConfig {
            id: 4,
            name: "US-VMess-WS".to_string(),
            node_type: "vmess".to_string(),
            host: "us-vmess.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["US".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "network": "ws",
                "tls_settings": {
                    "server_name": "us-vmess-sni.xboard.test",
                    "allow_insecure": false,
                    "alpn": ["h2", "http/1.1"]
                },
                "network_settings": {
                    "path": "/vmess-ws",
                    "headers": {
                        "Host": "us-cdn.xboard.test"
                    }
                },
                "utls": {
                    "enabled": true,
                    "fingerprint": "safari"
                }
            }),
        },
        NodeConfig {
            id: 5,
            name: "DE-VMess-gRPC".to_string(),
            node_type: "vmess".to_string(),
            host: "de-vmess.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["DE".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "network": "grpc",
                "tls_settings": {
                    "server_name": "de-vmess.xboard.test",
                    "allow_insecure": false
                },
                "network_settings": {
                    "serviceName": "vmessGrpcSvc"
                }
            }),
        },
        NodeConfig {
            id: 6,
            name: "TW-Trojan-WS".to_string(),
            node_type: "trojan".to_string(),
            host: "tw-trojan.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["TW".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "network": "ws",
                "tls_settings": {
                    "server_name": "tw-trojan-sni.xboard.test",
                    "allow_insecure": false,
                    "alpn": ["http/1.1"]
                },
                "network_settings": {
                    "path": "/trojan-ws",
                    "headers": {
                        "Host": "tw-cdn.xboard.test"
                    }
                },
                "utls": {
                    "enabled": true,
                    "fingerprint": "ios"
                }
            }),
        },
        NodeConfig {
            id: 7,
            name: "KR-Trojan-Reality".to_string(),
            node_type: "trojan".to_string(),
            host: "kr-trojan.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["KR".to_string()],
            protocol_settings: json!({
                "tls": 2,
                "network": "grpc",
                "reality_settings": {
                    "server_name": "itunes.apple.com",
                    "public_key": "TROJAN_REALITY_PBK",
                    "short_id": "deadbeef",
                    "allow_insecure": false
                },
                "network_settings": {
                    "serviceName": "trojanGrpcSvc"
                }
            }),
        },
        NodeConfig {
            id: 8,
            name: "HK-SS-Obfs".to_string(),
            node_type: "shadowsocks".to_string(),
            host: "hk-ss.xboard.test".to_string(),
            port: 8388,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["HK".to_string()],
            protocol_settings: json!({
                "cipher": "aes-256-gcm",
                "plugin": "obfs",
                "plugin_opts": "obfs=tls;obfs-host=www.bing.com;path=/ss"
            }),
        },
        NodeConfig {
            id: 9,
            name: "SG-SS2022".to_string(),
            node_type: "shadowsocks".to_string(),
            host: "sg-ss2022.xboard.test".to_string(),
            port: 9388,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["SG".to_string()],
            protocol_settings: json!({
                "cipher": "2022-blake3-aes-256-gcm"
            }),
        },
        NodeConfig {
            id: 10,
            name: "JP-Hysteria2".to_string(),
            node_type: "hysteria".to_string(),
            host: "jp-hy2.xboard.test".to_string(),
            port: 443,
            ports: Some("20000-30000".to_string()),
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["JP".to_string()],
            protocol_settings: json!({
                "version": 2,
                "hop_interval": 30,
                "bandwidth": {
                    "up": 100,
                    "down": 500
                },
                "obfs": {
                    "open": true,
                    "type": "salamander",
                    "password": "hy2_obfs_password_99"
                },
                "tls": {
                    "server_name": "jp-hy2-sni.xboard.test",
                    "allow_insecure": false,
                    "alpn": ["h3"]
                }
            }),
        },
        NodeConfig {
            id: 11,
            name: "UK-TUIC-v5".to_string(),
            node_type: "tuic".to_string(),
            host: "uk-tuic.xboard.test".to_string(),
            port: 8443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["UK".to_string()],
            protocol_settings: json!({
                "version": 5,
                "congestion_control": "bbr",
                "udp_relay_mode": "quic",
                "alpn": ["h3"],
                "tls": {
                    "server_name": "uk-tuic-sni.xboard.test",
                    "allow_insecure": false
                }
            }),
        },
        NodeConfig {
            id: 12,
            name: "US-AnyTLS".to_string(),
            node_type: "anytls".to_string(),
            host: "us-anytls.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["US".to_string()],
            protocol_settings: json!({
                "tls": {
                    "server_name": "us-anytls-sni.xboard.test",
                    "allow_insecure": false,
                    "alpn": ["h2"],
                    "ech": {
                        "enabled": true,
                        "config": "RUVGRjAwMTE=",
                        "query_server_name": "ech.xboard.test"
                    }
                },
                "utls": {
                    "enabled": true,
                    "fingerprint": "edge"
                }
            }),
        },
        NodeConfig {
            id: 13,
            name: "HK-Socks5".to_string(),
            node_type: "socks".to_string(),
            host: "hk-socks.xboard.test".to_string(),
            port: 1080,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["HK".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "tls_settings": {
                    "server_name": "hk-socks-sni.xboard.test",
                    "allow_insecure": false
                }
            }),
        },
        NodeConfig {
            id: 14,
            name: "HK-HTTP-TLS".to_string(),
            node_type: "http".to_string(),
            host: "hk-http.xboard.test".to_string(),
            port: 8080,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["HK".to_string()],
            protocol_settings: json!({
                "tls": 1,
                "tls_settings": {
                    "server_name": "hk-http-sni.xboard.test",
                    "allow_insecure": false
                }
            }),
        },
        NodeConfig {
            id: 15,
            name: "JP-Mieru".to_string(),
            node_type: "mieru".to_string(),
            host: "jp-mieru.xboard.test".to_string(),
            port: 2012,
            ports: Some("2012-2020".to_string()),
            password: None,
            created_at: 1_700_000_000,
            tags: vec!["JP".to_string()],
            protocol_settings: json!({
                "transport": "udp"
            }),
        },
    ]
}

fn assert_userinfo_header(headers: &std::collections::BTreeMap<String, String>) {
    let expected = format!(
        "upload={}; download={}; total={}; expire=1798761600",
        5 * GIB,
        15 * GIB,
        100 * GIB
    );
    assert_eq!(headers.get("subscription-userinfo"), Some(&expected));
}

#[test]
fn test_01_clash_classic_yaml_and_fields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "ClashForWindows/0.20.39").unwrap();

    assert_eq!(content_type, "text/yaml");
    assert_userinfo_header(&headers);
    assert_eq!(
        headers.get("profile-web-page-url").map(String::as_str),
        Some("https://panel.xboard.test")
    );

    let parsed: Value = serde_saphyr::from_str(&body).expect("Clash YAML must parse cleanly");
    let proxies = parsed["proxies"].as_array().expect("proxies array");

    // Virtual nodes must exist at the top (cloned from first Clash-compatible node `US-VMess-WS`)
    assert_eq!(proxies[0]["name"], "剩余流量：80 GB");
    assert_eq!(proxies[1]["name"], "距离下次重置剩余：12 天");
    assert_eq!(proxies[2]["name"], "套餐到期：2027-01-01");

    let by_name = |name: &str| {
        proxies
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("missing proxy {name}"))
    };

    // Classic SS + obfs
    let ss = by_name("HK-SS-Obfs");
    assert_eq!(ss["type"], "ss");
    assert_eq!(ss["cipher"], "aes-256-gcm");
    assert_eq!(ss["plugin"], "obfs");
    assert_eq!(ss["plugin-opts"]["mode"], "tls");
    assert_eq!(ss["plugin-opts"]["host"], "www.bing.com");
    assert_eq!(ss["plugin-opts"]["path"], "/ss");

    // SS2022 & VLESS & Hysteria2 must NOT be emitted in Classic Clash
    assert!(proxies.iter().all(|p| p["name"] != "SG-SS2022"));
    assert!(proxies.iter().all(|p| p["name"] != "HK-VLESS-Reality"));
    assert!(proxies.iter().all(|p| p["name"] != "JP-Hysteria2"));

    // VMess WS + TLS + ALPN
    let vmess_ws = by_name("US-VMess-WS");
    assert_eq!(vmess_ws["tls"], true);
    assert_eq!(vmess_ws["servername"], "us-vmess-sni.xboard.test");
    assert_eq!(vmess_ws["alpn"], json!(["h2", "http/1.1"]));
    assert_eq!(vmess_ws["ws-opts"]["path"], "/vmess-ws");
    assert_eq!(vmess_ws["ws-opts"]["headers"]["Host"], "us-cdn.xboard.test");

    // VMess gRPC
    let vmess_grpc = by_name("DE-VMess-gRPC");
    assert_eq!(vmess_grpc["grpc-opts"]["grpc-service-name"], "vmessGrpcSvc");

    // Trojan WS
    let trojan = by_name("TW-Trojan-WS");
    assert_eq!(trojan["sni"], "tw-trojan-sni.xboard.test");
    assert_eq!(trojan["ws-opts"]["path"], "/trojan-ws");

    // Direct rule for subscribe_domain prepended
    let rules = parsed["rules"].as_array().expect("rules array");
    assert_eq!(rules[0], "DOMAIN,sub.xboard.test,DIRECT");
}

#[test]
fn test_02_clash_meta_mihomo_yaml_and_all_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Clash.Meta/v1.19.10").unwrap();

    assert_eq!(content_type, "text/yaml");
    assert_userinfo_header(&headers);

    let parsed: Value = serde_saphyr::from_str(&body).expect("Mihomo YAML must parse cleanly");
    let proxies = parsed["proxies"].as_array().expect("proxies array");
    let by_name = |name: &str| {
        proxies
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("missing proxy {name}"))
    };

    // VLESS Reality + Vision + uTLS; stored mux+brutal is dirty
    // (Vision+mux, Brutal rejected) and must not render (V4).
    let vless_reality = by_name("HK-VLESS-Reality");
    assert_eq!(vless_reality["type"], "vless");
    assert_eq!(vless_reality["flow"], "xtls-rprx-vision");
    assert_eq!(vless_reality["servername"], "www.microsoft.com");
    assert_eq!(
        vless_reality["reality-opts"]["public-key"],
        "REALITY_PUB_KEY_12345"
    );
    assert_eq!(vless_reality["reality-opts"]["short-id"], "a1b2c3d4");
    assert_eq!(vless_reality["client-fingerprint"], "chrome");
    assert!(vless_reality.get("smux").is_none());

    // VLESS WS + TLS + ALPN + ECH (PEM stripped)
    let vless_ws = by_name("SG-VLESS-WS");
    assert_eq!(vless_ws["network"], "ws");
    assert_eq!(vless_ws["servername"], "sg-sni.xboard.test");
    assert_eq!(vless_ws["client-fingerprint"], "firefox");
    assert_eq!(vless_ws["alpn"], json!(["h2", "http/1.1"]));
    assert_eq!(vless_ws["ech-opts"]["enable"], true);
    assert_eq!(vless_ws["ech-opts"]["config"], "QUFCQkNDRERFRUZG");
    assert_eq!(
        vless_ws["ech-opts"]["query-server-name"],
        "cloudflare-ech.com"
    );

    // VLESS gRPC
    let vless_grpc = by_name("JP-VLESS-gRPC");
    assert_eq!(vless_grpc["grpc-opts"]["grpc-service-name"], "vlessGrpcSvc");
    assert_eq!(vless_grpc["skip-cert-verify"], true);

    // SS2022 derived `{serverKey}:{userKey}`
    let ss2022 = by_name("SG-SS2022");
    let expected_ss2022_pw = derive_node_password(
        "shadowsocks",
        Some("2022-blake3-aes-256-gcm"),
        1_700_000_000,
        USER_UUID,
    );
    assert!(expected_ss2022_pw.contains(':'));
    assert_eq!(ss2022["password"], expected_ss2022_pw);

    // Hysteria2 Salamander obfs + mport + hop-interval + bandwidth + ALPN
    let hy2 = by_name("JP-Hysteria2");
    assert_eq!(hy2["type"], "hysteria2");
    assert_eq!(hy2["sni"], "jp-hy2-sni.xboard.test");
    assert_eq!(hy2["obfs"], "salamander");
    assert_eq!(hy2["obfs-password"], "hy2_obfs_password_99");
    assert_eq!(hy2["ports"], "20000-30000");
    assert_eq!(hy2["hop-interval"], 30);
    assert_eq!(hy2["up"], 100);
    assert_eq!(hy2["down"], 500);
    assert_eq!(hy2["alpn"], json!(["h3"]));

    // TUIC v5
    let tuic = by_name("UK-TUIC-v5");
    assert_eq!(tuic["type"], "tuic");
    assert_eq!(tuic["uuid"], USER_UUID);
    assert_eq!(tuic["password"], USER_UUID);
    assert_eq!(tuic["sni"], "uk-tuic-sni.xboard.test");
    assert_eq!(tuic["alpn"], json!(["h3"]));
    assert_eq!(tuic["congestion-controller"], "bbr");
    assert_eq!(tuic["udp-relay-mode"], "quic");

    // AnyTLS + ECH + uTLS + ALPN
    let anytls = by_name("US-AnyTLS");
    assert_eq!(anytls["type"], "anytls");
    assert_eq!(anytls["sni"], "us-anytls-sni.xboard.test");
    assert_eq!(anytls["alpn"], json!(["h2"]));
    assert_eq!(anytls["client-fingerprint"], "edge");
    assert_eq!(anytls["ech-opts"]["config"], "RUVGRjAwMTE=");

    // Mieru
    let mieru = by_name("JP-Mieru");
    assert_eq!(mieru["type"], "mieru");
    assert_eq!(mieru["transport"], "UDP");
    assert_eq!(mieru["port-range"], "2012-2020");

    // Pre-1.19.9 Mihomo/Verge filters out ECH-enabled nodes cleanly
    let (_, _, old_meta_body) =
        render_subscription(&user, full_protocol_nodes(), "clash-verge/v1.7.7").unwrap();
    let old_parsed: Value = serde_saphyr::from_str(&old_meta_body).unwrap();
    assert!(
        old_parsed["proxies"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["name"] != "SG-VLESS-WS")
    );
}

#[test]
fn test_03_sing_box_json_and_version_adaptation() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "SFA/1.2 sing-box 1.13.0").unwrap();

    assert_eq!(content_type, "application/json");
    assert_userinfo_header(&headers);
    assert_eq!(
        headers.get("profile-title").map(String::as_str),
        Some("base64:WEJvYXJkUHJv")
    );

    let parsed: Value = serde_json::from_str(&body).expect("Sing-box JSON must parse cleanly");
    let outbounds = parsed["outbounds"].as_array().expect("outbounds array");
    let by_tag = |tag: &str| {
        outbounds
            .iter()
            .find(|o| o["tag"] == tag)
            .unwrap_or_else(|| panic!("missing outbound {tag}"))
    };

    // >= 1.13.0 upgrades `dns-out`/`block` outbounds to route rule actions
    assert!(
        outbounds
            .iter()
            .all(|o| o["type"] != "dns" && o["type"] != "block")
    );
    assert_eq!(parsed["route"]["rules"][0]["action"], "hijack-dns");

    // VLESS Reality + uTLS + Multiplex
    let vless_reality = by_tag("HK-VLESS-Reality");
    assert_eq!(vless_reality["tls"]["reality"]["enabled"], true);
    assert_eq!(
        vless_reality["tls"]["reality"]["public_key"],
        "REALITY_PUB_KEY_12345"
    );
    assert_eq!(vless_reality["tls"]["utls"]["fingerprint"], "chrome");
    assert!(vless_reality.get("multiplex").is_none());

    // Hysteria2 (`server_ports` uses colon `20000:30000` & `hop_interval` `"30s"`)
    let hy2 = by_tag("JP-Hysteria2");
    assert_eq!(hy2["type"], "hysteria2");
    assert_eq!(hy2["server_ports"], json!(["20000:30000"]));
    assert_eq!(hy2["hop_interval"], "30s");
    assert_eq!(hy2["obfs"]["type"], "salamander");
    assert_eq!(hy2["obfs"]["password"], "hy2_obfs_password_99");
    assert_eq!(hy2["tls"]["alpn"], json!(["h3"]));

    // TUIC v5 & AnyTLS
    let tuic = by_tag("UK-TUIC-v5");
    assert_eq!(tuic["congestion_control"], "bbr");
    assert_eq!(tuic["tls"]["alpn"], json!(["h3"]));

    let anytls = by_tag("US-AnyTLS");
    assert_eq!(anytls["tls"]["server_name"], "us-anytls-sni.xboard.test");
    assert_eq!(anytls["tls"]["utls"]["fingerprint"], "edge");
    assert_eq!(anytls["tls"]["ech"]["enabled"], true);

    // Legacy sing-box 1.9.0 downgrades tun `address` -> `inet4_address`/`inet6_address` & filters Reality (<1.6.0 kept for 1.9, <1.5 for Hy2)
    let (_, _, legacy_body) =
        render_subscription(&user, full_protocol_nodes(), "sing-box/1.5.0").unwrap();
    let legacy: Value = serde_json::from_str(&legacy_body).unwrap();
    assert!(legacy["inbounds"][0].get("inet4_address").is_some());
    assert!(
        legacy["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .all(|o| o["tag"] != "HK-VLESS-Reality")
    );
}

#[test]
fn test_04_surge_ini_conf_and_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Surge iOS/2600").unwrap();

    assert_eq!(content_type, "application/octet-stream");
    assert_userinfo_header(&headers);
    assert!(body.starts_with("#!MANAGED-CONFIG https://sub.xboard.test/s/"));
    assert!(body.contains("[General]"));
    assert!(body.contains("上传流量：5GB\\n下载流量：15GB\\n剩余流量：80GB\\n套餐流量：100GB"));
    assert!(body.contains("[Proxy]"));
    assert!(body.contains("[Proxy Group]"));
    assert!(body.contains("DOMAIN,sub.xboard.test,DIRECT"));

    assert!(body.contains(
        "HK-SS-Obfs = ss,hk-ss.xboard.test,8388,encrypt-method=aes-256-gcm,password=550e8400-e29b-41d4-a716-446655440000,tfo=true,udp-relay=true,obfs=tls,obfs-host=www.bing.com,obfs-uri=/ss"
    ));
    assert!(body.contains(
        "SG-SS2022 = ss,sg-ss2022.xboard.test,9388,encrypt-method=2022-blake3-aes-256-gcm"
    ));
    assert!(body.contains(
        "US-VMess-WS = vmess,us-vmess.xboard.test,443,username=550e8400-e29b-41d4-a716-446655440000,vmess-aead=true,tfo=true,udp-relay=true,tls=true,sni=us-vmess-sni.xboard.test,ws=true,ws-path=/vmess-ws,ws-headers=Host:us-cdn.xboard.test"
    ));
    assert!(body.contains(
        // F-16: Surge Hysteria2 uses `salamander-password` (no `obfs` /
        // `obfs-password` params exist for Surge hysteria2).
        "JP-Hysteria2 = hysteria2,jp-hy2.xboard.test,443,password=550e8400-e29b-41d4-a716-446655440000,sni=jp-hy2-sni.xboard.test,udp-relay=true,upload-bandwidth=100,download-bandwidth=500,salamander-password=hy2_obfs_password_99,port-hopping=20000-30000"
    ));
    assert!(body.contains(
        "US-AnyTLS = anytls,us-anytls.xboard.test,443,password=550e8400-e29b-41d4-a716-446655440000,sni=us-anytls-sni.xboard.test"
    ));
}

#[test]
fn test_05_surfboard_ini_conf_and_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Surfboard/2.24.0").unwrap();

    assert_eq!(content_type, "text/plain");
    assert_userinfo_header(&headers);
    assert!(body.starts_with("#!MANAGED-CONFIG https://sub.xboard.test/s/"));
    assert!(body.contains("[Proxy]"));
    assert!(body.contains("HK-SS-Obfs=ss,hk-ss.xboard.test,8388"));
    assert!(body.contains("SG-SS2022=ss,sg-ss2022.xboard.test,9388"));
    assert!(body.contains("US-VMess-WS=vmess,us-vmess.xboard.test,443"));
    assert!(body.contains("TW-Trojan-WS=trojan,tw-trojan.xboard.test,443"));
    assert!(body.contains(
        "US-AnyTLS=anytls,us-anytls.xboard.test,443,password=550e8400-e29b-41d4-a716-446655440000,tfo=true,udp-relay=true,sni=us-anytls-sni.xboard.test"
    ));
}

#[test]
fn test_06_stash_yaml_and_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Stash/3.4.0").unwrap();

    assert_eq!(content_type, "text/yaml");
    assert_userinfo_header(&headers);

    let parsed: Value = serde_saphyr::from_str(&body).expect("Stash YAML must parse cleanly");
    let proxies = parsed["proxies"].as_array().expect("proxies array");
    let by_name = |name: &str| {
        proxies
            .iter()
            .find(|p| p["name"] == name)
            .unwrap_or_else(|| panic!("missing Stash proxy {name}"))
    };

    // Trojan Reality is globally excluded in Stash
    assert!(proxies.iter().all(|p| p["name"] != "KR-Trojan-Reality"));

    // VLESS Reality in Stash sets both `servername` and `sni`, plus `flow` & `client-fingerprint`
    let vless = by_name("HK-VLESS-Reality");
    assert_eq!(vless["servername"], "www.microsoft.com");
    assert_eq!(vless["sni"], "www.microsoft.com");
    assert_eq!(vless["flow"], "xtls-rprx-vision");
    assert_eq!(vless["client-fingerprint"], "chrome");

    // Stash Hysteria2 uses `up-speed`, `down-speed`, `auth`, `obfs`, `obfs-password`
    let hy2 = by_name("JP-Hysteria2");
    assert_eq!(hy2["type"], "hysteria2");
    assert_eq!(hy2["up-speed"], 100);
    assert_eq!(hy2["down-speed"], 500);
    assert_eq!(hy2["auth"], USER_UUID);
    assert_eq!(hy2["obfs"], "salamander");
    assert_eq!(hy2["obfs-password"], "hy2_obfs_password_99");

    // Stash TUIC
    let tuic = by_name("UK-TUIC-v5");
    assert_eq!(tuic["reduce-rtt"], true);
    assert_eq!(tuic["heartbeat-interval"], 10000);
}

#[test]
fn test_07_quantumult_x_base64_lines_and_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Quantumult%20X/1.5.2").unwrap();

    assert_eq!(content_type, "text/plain");
    assert_userinfo_header(&headers);

    let decoded = String::from_utf8(BASE64_STD.decode(body.trim()).expect("valid Base64")).unwrap();
    let lines: Vec<&str> = decoded.lines().collect();

    assert!(lines.iter().any(|l| l.contains("tag=剩余流量：80 GB")));
    assert!(lines.iter().any(|l| {
        l.starts_with("vless=hk-reality.xboard.test:443")
            && l.contains("reality-base64-pubkey=REALITY_PUB_KEY_12345")
            && l.contains("reality-hex-shortid=a1b2c3d4")
            && l.contains("obfs-host=www.microsoft.com")
            && l.contains("vless-flow=xtls-rprx-vision")
    }));
    assert!(lines.iter().any(|l| {
        l.starts_with("vless=sg-vless.xboard.test:8443")
            && l.contains("obfs=wss")
            && l.contains("obfs-uri=/vless-ws")
            && l.contains("tls-verification=true")
            && l.contains("obfs-host=cdn-sg.xboard.test")
    }));
    assert!(lines.iter().any(|l| {
        l.starts_with("anytls=us-anytls.xboard.test:443")
            && l.contains("over-tls=true")
            && l.contains("tls-verification=true")
            && l.contains("tls-host=us-anytls-sni.xboard.test")
    }));
    // HTTP line must NOT contain `udp-relay=true`
    let http_line = lines
        .iter()
        .find(|l| l.starts_with("http=hk-http.xboard.test:8080"))
        .expect("QX http line");
    assert!(!http_line.contains("udp-relay=true"));
}

#[test]
fn test_08_shadowrocket_base64_uris_and_status_line() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Shadowrocket/2650").unwrap();

    assert_eq!(content_type, "text/plain");
    assert_userinfo_header(&headers);

    let decoded = String::from_utf8(BASE64_STD.decode(body.trim()).expect("valid Base64")).unwrap();
    let lines: Vec<&str> = decoded.lines().collect();
    assert_eq!(
        lines[0],
        "STATUS=🚀↑:5GB,↓:15GB,TOT:100GB💡Expires:2027-01-01"
    );

    // Check VLESS Reality URI
    let vless_reality_line = lines
        .iter()
        .find(|l| l.starts_with("vless://") && l.contains("pbk=REALITY_PUB_KEY_12345"))
        .expect("Shadowrocket VLESS Reality line");
    assert!(vless_reality_line.contains("xtls=2"));
    assert!(vless_reality_line.contains("sni=www.microsoft.com"));
    assert!(vless_reality_line.contains("sid=a1b2c3d4"));
    assert!(vless_reality_line.contains("fp=chrome"));

    // Check Hysteria2 URI
    let hy2_line = lines
        .iter()
        .find(|l| l.starts_with("hysteria2://"))
        .expect("Shadowrocket Hysteria2 line");
    let hy2_url = Url::parse(hy2_line).expect("valid hysteria2 URL");
    let hy2_q: std::collections::HashMap<_, _> = hy2_url.query_pairs().into_owned().collect();
    assert_eq!(hy2_q.get("obfs").map(String::as_str), Some("salamander"));
    assert_eq!(
        hy2_q.get("obfs-password").map(String::as_str),
        Some("hy2_obfs_password_99")
    );
    assert_eq!(hy2_q.get("mport").map(String::as_str), Some("20000-30000"));
    assert_eq!(hy2_q.get("keepalive").map(String::as_str), Some("30"));
    assert_eq!(
        hy2_q.get("peer").map(String::as_str),
        Some("jp-hy2-sni.xboard.test")
    );
    assert_eq!(hy2_q.get("alpn").map(String::as_str), Some("h3"));

    // Check TUIC & AnyTLS URIs parse cleanly
    let tuic_line = lines
        .iter()
        .find(|l| l.starts_with("tuic://"))
        .expect("Shadowrocket TUIC line");
    let tuic_url = Url::parse(tuic_line).expect("valid tuic URL");
    let tuic_q: std::collections::HashMap<_, _> = tuic_url.query_pairs().into_owned().collect();
    assert_eq!(
        tuic_q.get("congestion_control").map(String::as_str),
        Some("bbr")
    );

    let anytls_line = lines
        .iter()
        .find(|l| l.starts_with("anytls://"))
        .expect("Shadowrocket AnyTLS line");
    let anytls_url = Url::parse(anytls_line).expect("valid anytls URL");
    let anytls_q: std::collections::HashMap<_, _> = anytls_url.query_pairs().into_owned().collect();
    assert_eq!(anytls_q.get("fp").map(String::as_str), Some("edge"));
    assert_eq!(anytls_q.get("alpn").map(String::as_str), Some("h2"));
}

#[test]
fn test_09_loon_lines_and_subfields() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "Loon/680").unwrap();

    assert_eq!(content_type, "text/plain");
    assert_userinfo_header(&headers);

    let lines: Vec<&str> = body.lines().collect();
    // Trojan Reality filtered out in Loon (`999.9.9`)
    assert!(lines.iter().all(|l| !l.starts_with("KR-Trojan-Reality=")));

    assert!(lines.iter().any(|l| {
        l.starts_with("HK-VLESS-Reality=VLESS,hk-reality.xboard.test,443")
            && l.contains("flow=xtls-rprx-vision")
            && l.contains("public-key=REALITY_PUB_KEY_12345")
            && l.contains("short-id=a1b2c3d4")
            && l.contains("sni=www.microsoft.com")
    }));
    assert!(lines.iter().any(|l| {
        l.starts_with("JP-VLESS-gRPC=VLESS")
            && l.contains("transport=grpc")
            && l.contains("grpc-service-name=vlessGrpcSvc")
    }));
    assert!(lines.iter().any(|l| {
        l.starts_with("JP-Hysteria2=Hysteria2,jp-hy2.xboard.test,443")
            && l.contains("sni=jp-hy2-sni.xboard.test")
            && l.contains("salamander-password=hy2_obfs_password_99")
            && l.contains("download-bandwidth=500")
    }));
    assert!(lines.iter().any(|l| {
        l.starts_with("US-AnyTLS=anytls,us-anytls.xboard.test,443")
            && l.contains("sni=us-anytls-sni.xboard.test")
    }));
}

#[test]
fn test_10_shadowsocks_sip008_json() {
    let user = sample_user();
    let (content_type, headers, body) = render_subscription(
        &user,
        full_protocol_nodes(),
        ClientProtocolFlag::Shadowsocks,
    )
    .unwrap();

    assert_eq!(content_type, "application/json");
    assert_userinfo_header(&headers);

    let parsed: Value = serde_json::from_str(&body).expect("SIP008 JSON must parse cleanly");
    assert_eq!(parsed["version"], 1);
    assert_eq!(parsed["bytes_used"], 20 * GIB);
    assert_eq!(parsed["bytes_remaining"], 80 * GIB);

    let servers = parsed["servers"].as_array().expect("servers array");
    // 3 virtual info nodes + 1 reject-count node (R8: compatibility
    // exclusions count as rejected) + 2 real = 6 servers.
    assert_eq!(servers.len(), 6);
    assert_eq!(servers[0]["remarks"], "剩余流量：80 GB");
    assert!(
        servers[3]["remarks"]
            .as_str()
            .is_some_and(|r| r.starts_with("过滤掉")),
        "reject node: {}",
        servers[3]["remarks"]
    );
    assert_eq!(servers[4]["remarks"], "HK-SS-Obfs");
    assert_eq!(servers[4]["method"], "aes-256-gcm");
    assert_eq!(servers[4]["server_port"], 8388);
    assert_eq!(servers[5]["remarks"], "SG-SS2022");
    assert_eq!(servers[5]["method"], "2022-blake3-aes-256-gcm");
    assert_eq!(servers[5]["server_port"], 9388);
}

#[test]
fn test_11_general_base64_uris_and_url_validity() {
    let user = sample_user();
    let (content_type, headers, body) =
        render_subscription(&user, full_protocol_nodes(), "v2rayN/6.45").unwrap();

    assert_eq!(content_type, "text/plain");
    assert_userinfo_header(&headers);

    let decoded = String::from_utf8(BASE64_STD.decode(body.trim()).expect("valid Base64")).unwrap();
    let lines: Vec<&str> = decoded.lines().collect();
    assert!(!lines.is_empty());

    for line in &lines {
        if let Some(vmess_b64) = line.strip_prefix("vmess://") {
            let vmess_bytes = BASE64_STD
                .decode(vmess_b64)
                .expect("vmess:// payload must be valid Base64");
            let vmess_json: Value =
                serde_json::from_slice(&vmess_bytes).expect("vmess:// payload must be valid JSON");
            assert_eq!(vmess_json["v"], "2");
            if vmess_json["ps"] == "US-VMess-WS" {
                assert_eq!(vmess_json["tls"], "tls");
                assert_eq!(vmess_json["sni"], "us-vmess-sni.xboard.test");
                assert_eq!(vmess_json["fp"], "safari");
                assert_eq!(vmess_json["alpn"], "h2,http/1.1");
                assert_eq!(vmess_json["path"], "/vmess-ws");
                assert_eq!(vmess_json["host"], "us-cdn.xboard.test");
            }
        } else {
            let parsed_url =
                Url::parse(line).unwrap_or_else(|e| panic!("invalid URI `{line}`: {e}"));
            if line.starts_with("ss://") && line.contains("sg-ss2022") {
                let decoded_user = BASE64_URL_NOPAD
                    .decode(parsed_url.username())
                    .expect("valid URL-safe Base64 SS userinfo");
                let creds = String::from_utf8(decoded_user).unwrap();
                assert!(creds.starts_with("2022-blake3-aes-256-gcm:"));
            }
        }
    }

    // Verify IPv6 bracketed host in VLESS gRPC URI
    assert!(
        lines.iter().any(
            |l| l.contains("@[2001:db8::8888]:2053?") && l.contains("serviceName=vlessGrpcSvc")
        )
    );
}

#[test]
fn test_12_virtual_info_nodes_prefixes_filters_and_ua_matching() {
    // 1. User-Agent priority matching (`ClashMeta` before `Clash`)
    assert_eq!(
        resolve_client_info("Clash.Meta/v1.18.1".into()).protocol,
        ClientProtocolFlag::ClashMeta
    );
    assert_eq!(
        resolve_client_info("Mihomo/1.19.0".into()).protocol,
        ClientProtocolFlag::ClashMeta
    );
    assert_eq!(
        resolve_client_info("Clash/2023.08.17".into()).protocol,
        ClientProtocolFlag::Clash
    );
    assert_eq!(
        resolve_client_info("HiddifyNext/2.0.5".into()).protocol,
        ClientProtocolFlag::SingBox
    );
    assert_eq!(
        resolve_client_info("Mozilla/5.0 UnknownClient".into()).protocol,
        ClientProtocolFlag::General
    );

    // 2. `types_filter` + `keywords_filter` + `show_protocol_to_server` + `过滤掉N条线路`
    let mut user = sample_user();
    user.show_protocol_to_server = true;
    user.types_filter = Some("vless|hysteria".to_string());
    user.keywords_filter = Some("HK|JP".to_string());
    user.expired_at = None; // permanent (`长期有效`)

    let rendered =
        render_subscription_structured(&user, full_protocol_nodes(), ClientProtocolFlag::ClashMeta)
            .unwrap();
    let parsed: Value = serde_saphyr::from_str(&rendered.body).unwrap();
    let names: Vec<&str> = parsed["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();

    // 15 total nodes -> 3 matched (`HK-VLESS-Reality`, `JP-VLESS-gRPC`, `JP-Hysteria2`), 12 rejected
    assert_eq!(names[0], "[vless]剩余流量：80 GB");
    assert_eq!(names[1], "[vless]距离下次重置剩余：12 天");
    assert_eq!(names[2], "[vless]套餐到期：长期有效");
    assert_eq!(names[3], "[vless]过滤掉12条线路");
    assert_eq!(names[4], "[vless]HK-VLESS-Reality");
    assert_eq!(names[5], "[vless]JP-VLESS-gRPC");
    assert_eq!(names[6], "[Hy2]JP-Hysteria2");
}

#[test]
fn test_13_xray_v26_11_9_vless_xhttp_pqv_encryption_and_finalmask_alignment() {
    let mut user = sample_user();
    user.show_info_to_server = false;

    let v26_node = NodeConfig {
        id: 99,
        name: "US-VLESS-v26-XHTTP-PQ".to_string(),
        node_type: "vless".to_string(),
        host: "v26.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec!["v26".to_string()],
        protocol_settings: json!({
            "tls": 2,
            "network": "xhttp",
            "flow": "xtls-rprx-vision-udp443",
            "encryption": {
                "enabled": true,
                "encryption": "mlkem768x25519plus.native.0rtt.100-111-1111.75-0-111.MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY",
                "decryption": "mlkem768x25519plus.native.600s.serverPrivKey"
            },
            "network_settings": {
                "path": "/xhttp-v26",
                "host": "cdn.v26.test",
                "mode": "packet-up",
                "extra": {
                    "noGRPCHeader": true,
                    "xPaddingBytes": "100-1000",
                    "scMaxEachPostBytes": 1000000,
                    "scMinPostsIntervalMs": "30-60",
                    "headers": {
                        "User-Agent": "Mozilla/5.0",
                        "Host": "should-be-stripped.example.com"
                    },
                    "xmux": {
                        "maxConnections": "1-4",
                        "maxConcurrency": "16-32",
                        "cMaxReuseTimes": 64,
                        "hMaxRequestTimes": "600-900",
                        "hMaxReusableSecs": "1800-3000",
                        "hKeepAlivePeriod": 30
                    },
                    "downloadSettings": {
                        "address": "dl.v26.test",
                        "port": 8443,
                        "network": "xhttp",
                        "security": "reality",
                        "realitySettings": {
                            "serverName": "dl-sni.v26.test",
                            "publicKey": "DL_REALITY_PUB_KEY",
                            "shortId": "11223344",
                            "fingerprint": "chrome",
                            "support_x25519mlkem768": true
                        },
                        "xhttpSettings": {
                            "path": "/xhttp-dl",
                            "host": "dl-cdn.v26.test",
                            "xmux": {
                                "maxConnections": "2",
                                "hKeepAlivePeriod": 45
                            }
                        }
                    }
                }
            },
            "reality_settings": {
                "server_name": "www.microsoft.com",
                "public_key": "REALITY_PUB_V26",
                "short_id": "a1b2c3d4",
                "spider_x": "/v26-spx",
                "mldsa65Verify": "MLDSA65_VERIFY_PUB_KEY",
                "allow_insecure": false
            },
            "utls": {
                "enabled": true,
                "fingerprint": "chrome"
            },
            "finalmask": {
                "tcp": [{
                    "type": "fragment",
                    "settings": { "packets": "tlshello" }
                }]
            }
        }),
    };

    // 1. General (Xray / v2rayN / V2Box share link): keeps `-udp443`, pqv, encryption, xhttp mode/extra, spx, fm
    let general_sub =
        render_subscription_structured(&user, vec![v26_node.clone()], ClientProtocolFlag::General)
            .unwrap();
    let gen_decoded =
        String::from_utf8(BASE64_STD.decode(general_sub.body.trim()).unwrap()).unwrap();
    let gen_line = gen_decoded.lines().next().unwrap();
    let parsed_url = Url::parse(gen_line).expect("valid vless share URI");
    let qmap: std::collections::HashMap<_, _> = parsed_url.query_pairs().into_owned().collect();
    assert_eq!(qmap.get("type").map(String::as_str), Some("xhttp"));
    assert_eq!(qmap.get("mode").map(String::as_str), Some("packet-up"));
    assert_eq!(qmap.get("security").map(String::as_str), Some("reality"));
    assert_eq!(
        qmap.get("encryption").map(String::as_str),
        Some(
            "mlkem768x25519plus.native.0rtt.100-111-1111.75-0-111.MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY"
        )
    );
    assert_eq!(
        qmap.get("flow").map(String::as_str),
        Some("xtls-rprx-vision-udp443")
    );
    assert_eq!(
        qmap.get("pqv").map(String::as_str),
        Some("MLDSA65_VERIFY_PUB_KEY")
    );
    assert_eq!(qmap.get("spx").map(String::as_str), Some("/v26-spx"));
    assert_eq!(qmap.get("host").map(String::as_str), Some("cdn.v26.test"));
    assert_eq!(qmap.get("path").map(String::as_str), Some("/xhttp-v26"));
    let extra_val: Value = serde_json::from_str(qmap.get("extra").unwrap()).unwrap();
    assert_eq!(extra_val["noGRPCHeader"], true);
    let fm_val: Value = serde_json::from_str(qmap.get("fm").unwrap()).unwrap();
    assert_eq!(fm_val["tcp"][0]["type"], "fragment");

    // 2. ClashMeta / Mihomo:
    //    - flow normalized to `xtls-rprx-vision`
    //    - `mldsa65Verify` does NOT silently flip `support-x25519mlkem768`
    //    - `xmux` -> `reuse-settings` inner kebab-case keys
    //    - `downloadSettings` -> `download-settings` inner Mihomo keys (`server`, `servername`, `reality-opts`, `reuse-settings`)
    let cm = render_subscription_structured(
        &user,
        vec![v26_node.clone()],
        ClientProtocolFlag::ClashMeta,
    )
    .unwrap();
    let cm_yaml: Value = serde_saphyr::from_str(&cm.body).expect("valid Mihomo YAML");
    let proxy = &cm_yaml["proxies"][0];
    assert_eq!(proxy["flow"], "xtls-rprx-vision");
    assert_eq!(
        proxy["encryption"],
        "mlkem768x25519plus.native.0rtt.100-111-1111.75-0-111.MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY"
    );
    assert_eq!(proxy["network"], "xhttp");
    assert_eq!(proxy["xhttp-opts"]["path"], "/xhttp-v26");
    assert_eq!(proxy["xhttp-opts"]["host"], "cdn.v26.test");
    assert_eq!(proxy["xhttp-opts"]["mode"], "packet-up");
    assert_eq!(proxy["xhttp-opts"]["no-grpc-header"], true);
    assert_eq!(proxy["xhttp-opts"]["x-padding-bytes"], "100-1000");
    assert_eq!(proxy["xhttp-opts"]["sc-max-each-post-bytes"], "1000000");
    assert_eq!(proxy["xhttp-opts"]["sc-min-posts-interval-ms"], "30-60");
    assert_eq!(proxy["xhttp-opts"]["headers"]["User-Agent"], "Mozilla/5.0");
    assert!(proxy["xhttp-opts"]["headers"].get("Host").is_none());
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["max-connections"],
        "1-4"
    );
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["max-concurrency"],
        "16-32"
    );
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["c-max-reuse-times"],
        "64"
    );
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["h-max-request-times"],
        "600-900"
    );
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["h-max-reusable-secs"],
        "1800-3000"
    );
    assert_eq!(
        proxy["xhttp-opts"]["reuse-settings"]["h-keep-alive-period"],
        30
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["server"],
        "dl.v26.test"
    );
    assert_eq!(proxy["xhttp-opts"]["download-settings"]["port"], 8443);
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["path"],
        "/xhttp-dl"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["host"],
        "dl-cdn.v26.test"
    );
    assert_eq!(proxy["xhttp-opts"]["download-settings"]["tls"], true);
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["servername"],
        "dl-sni.v26.test"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["client-fingerprint"],
        "chrome"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["reality-opts"]["public-key"],
        "DL_REALITY_PUB_KEY"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["reality-opts"]["short-id"],
        "11223344"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["reality-opts"]["support-x25519mlkem768"],
        true
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["reuse-settings"]["max-connections"],
        "2"
    );
    assert_eq!(
        proxy["xhttp-opts"]["download-settings"]["reuse-settings"]["h-keep-alive-period"],
        45
    );
    // Crucial: `mldsa65Verify` alone MUST NOT turn on `support-x25519mlkem768`
    assert!(
        proxy["reality-opts"]
            .get("support-x25519mlkem768")
            .is_none()
    );

    // Explicit `support_x25519mlkem768: true` enables `support-x25519mlkem768` in Mihomo & Stash
    let mut pq_kex_node = v26_node.clone();
    pq_kex_node.protocol_settings["reality_settings"]["support_x25519mlkem768"] = json!(true);
    let cm_pq = render_subscription_structured(
        &user,
        vec![pq_kex_node.clone()],
        ClientProtocolFlag::ClashMeta,
    )
    .unwrap();
    let cm_pq_yaml: Value = serde_saphyr::from_str(&cm_pq.body).unwrap();
    assert_eq!(
        cm_pq_yaml["proxies"][0]["reality-opts"]["support-x25519mlkem768"],
        true
    );

    // 3. Shadowrocket: an encrypted VLESS node is delegated to the standard
    // General-style URI (v3 patch parity, `Shadowrocket.php` buildVless) —
    // Shadowrocket ignores `encryption` on its own `auto:` form, so the
    // `auto:` form with an `encryption` param is exactly the old bug. The
    // delegated line carries the full `encryption` value plus the standard
    // `security`/`type`/`flow` params, and none of the Shadowrocket-dialect
    // params (`xtls`, `tfo`, `remark`, `obfs`).
    let sr = render_subscription_structured(
        &user,
        vec![v26_node.clone()],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_decoded = String::from_utf8(BASE64_STD.decode(sr.body.trim()).unwrap()).unwrap();
    let sr_vless = sr_decoded
        .lines()
        .find(|l| l.starts_with("vless://"))
        .expect("shadowrocket vless line");
    let sr_url = Url::parse(sr_vless).expect("valid shadowrocket URI");
    // Plain `uuid@host:port` userinfo — NOT the base64 `auto:` form.
    assert_eq!(sr_url.username(), USER_UUID);
    assert_eq!(sr_url.host_str(), Some("v26.xboard.test"));
    assert_eq!(sr_url.port(), Some(443));
    let sr_q: std::collections::HashMap<_, _> = sr_url.query_pairs().into_owned().collect();
    assert_eq!(sr_q.get("security").map(String::as_str), Some("reality"));
    assert_eq!(sr_q.get("type").map(String::as_str), Some("xhttp"));
    assert_eq!(
        sr_q.get("flow").map(String::as_str),
        Some("xtls-rprx-vision-udp443")
    );
    assert_eq!(
        sr_q.get("encryption").map(String::as_str),
        Some(
            "mlkem768x25519plus.native.0rtt.100-111-1111.75-0-111.MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY"
        )
    );
    assert_eq!(
        sr_q.get("pqv").map(String::as_str),
        Some("MLDSA65_VERIFY_PUB_KEY")
    );
    assert_eq!(sr_q.get("spx").map(String::as_str), Some("/v26-spx"));
    assert_eq!(sr_q.get("host").map(String::as_str), Some("cdn.v26.test"));
    assert_eq!(sr_q.get("path").map(String::as_str), Some("/xhttp-v26"));
    assert_eq!(sr_q.get("mode").map(String::as_str), Some("packet-up"));
    assert!(sr_q.contains_key("extra"));
    assert!(sr_q.contains_key("fm"));
    assert!(
        !sr_q.contains_key("xtls")
            && !sr_q.contains_key("tfo")
            && !sr_q.contains_key("remark")
            && !sr_q.contains_key("obfs"),
        "encrypted node must not carry Shadowrocket-dialect params: {sr_vless}"
    );

    // Shadowrocket Trojan XHTTP MUST NOT be dropped by subscription filter
    let trojan_xhttp = NodeConfig {
        id: 100,
        name: "HK-Trojan-XHTTP".to_string(),
        node_type: "trojan".to_string(),
        host: "tr-xhttp.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "xhttp",
            "tls_settings": { "server_name": "tr-xhttp.xboard.test", "allow_insecure": false },
            "network_settings": { "path": "/tr-xhttp", "host": "tr-cdn.xboard.test", "mode": "stream-up" }
        }),
    };
    let sr_tr =
        render_subscription_structured(&user, vec![trojan_xhttp], ClientProtocolFlag::Shadowrocket)
            .unwrap();
    let sr_tr_decoded = String::from_utf8(BASE64_STD.decode(sr_tr.body.trim()).unwrap()).unwrap();
    assert!(
        sr_tr_decoded.contains("trojan://") && sr_tr_decoded.contains("obfs=xhttp"),
        "Shadowrocket must retain and render Trojan XHTTP node"
    );

    // 4. Stash: normalized flow, complete xhttp-opts + reuse-settings + download-settings (`sni` key)
    let stash = render_subscription_structured(&user, vec![pq_kex_node], ClientProtocolFlag::Stash)
        .unwrap();
    let stash_yaml: Value = serde_saphyr::from_str(&stash.body).expect("valid Stash YAML");
    let sp = &stash_yaml["proxies"][0];
    assert_eq!(sp["flow"], "xtls-rprx-vision");
    assert_eq!(sp["network"], "xhttp");
    assert_eq!(sp["xhttp-opts"]["mode"], "packet-up");
    assert_eq!(sp["xhttp-opts"]["no-grpc-header"], true);
    assert_eq!(sp["xhttp-opts"]["sc-max-each-post-bytes"], "1000000");
    assert_eq!(sp["xhttp-opts"]["reuse-settings"]["max-connections"], "1-4");
    assert_eq!(
        sp["xhttp-opts"]["download-settings"]["server"],
        "dl.v26.test"
    );
    assert_eq!(
        sp["xhttp-opts"]["download-settings"]["sni"],
        "dl-sni.v26.test"
    );
    assert_eq!(sp["reality-opts"]["support-x25519mlkem768"], true);
    assert_eq!(
        sp["encryption"],
        "mlkem768x25519plus.native.0rtt.100-111-1111.75-0-111.MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY"
    );

    // 5. Loon: `xhttp-mode=` (NOT `mode=`), VLESS Encryption discrete fields, XMUX + downlink, preserves `-udp443`
    let loon =
        render_subscription_structured(&user, vec![v26_node], ClientProtocolFlag::Loon).unwrap();
    assert!(loon.body.contains("transport=xhttp"));
    assert!(loon.body.contains("xhttp-mode=packet-up"));
    assert!(!loon.body.contains(",mode=packet-up"));
    assert!(loon.body.contains("flow=xtls-rprx-vision-udp443"));
    assert!(loon.body.contains("encryption-mode=native"));
    assert!(loon.body.contains("encryption-rtt=0rtt"));
    // F-14: Loon docs require `encryption-public-keys` UNQUOTED (keys separated
    // by periods); the old quoted form is rejected by Loon.
    assert!(
        loon.body
            .contains("encryption-public-keys=MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY")
    );
    assert!(
        !loon.body.contains("encryption-public-keys=\""),
        "Loon must not quote encryption-public-keys"
    );
    assert!(
        loon.body
            .contains("encryption-padding=100-111-1111.75-0-111")
    );
    assert!(loon.body.contains("xhttp-no-grpc-header=true"));
    assert!(loon.body.contains("xhttp-padding-bytes=100-1000"));
    assert!(loon.body.contains("xhttp-max-post-bytes=1000000"));
    assert!(loon.body.contains("xhttp-xmux-max-connections=1-4"));
    assert!(loon.body.contains("xhttp-download-server=dl.v26.test"));
    assert!(loon.body.contains("xhttp-download-port=8443"));
    assert!(
        loon.body
            .contains("xhttp-download-public-key=\"DL_REALITY_PUB_KEY\"")
    );

    // 6. Sing-box & Quantumult X normalize `xtls-rprx-vision-udp443` -> `xtls-rprx-vision` (TCP Reality)
    let tcp_udp443_node = NodeConfig {
        id: 101,
        name: "US-VLESS-TCP-UDP443".to_string(),
        node_type: "vless".to_string(),
        host: "tcp443.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 2,
            "network": "tcp",
            "flow": "xtls-rprx-vision-udp443",
            "reality_settings": {
                "server_name": "www.microsoft.com",
                "public_key": "REALITY_PUB_TCP",
                "short_id": "abcd"
            }
        }),
    };
    let sb = render_subscription_structured(
        &user,
        vec![tcp_udp443_node.clone()],
        ClientProtocolFlag::SingBox,
    )
    .unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let sb_node = sb_json["outbounds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["tag"] == "US-VLESS-TCP-UDP443")
        .expect("sing-box TCP VLESS node");
    assert_eq!(sb_node["flow"], "xtls-rprx-vision");

    let qx = render_subscription_structured(
        &user,
        vec![tcp_udp443_node],
        ClientProtocolFlag::QuantumultX,
    )
    .unwrap();
    let qx_decoded = String::from_utf8(BASE64_STD.decode(qx.body.trim()).unwrap()).unwrap();
    assert!(qx_decoded.contains("vless-flow=xtls-rprx-vision,"));
    assert!(!qx_decoded.contains("xtls-rprx-vision-udp443"));
}

#[test]
fn test_14_v2bx_e2e_regressions_default_tcp_reality_utls_and_anytls_alpn() {
    let user = sample_user();
    let nodes = vec![
        // 1. Default-TCP Trojan (omitted `network`) must not be filtered out of Clash Meta
        NodeConfig {
            id: 201,
            name: "Default-TCP-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tr.e2e.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "tls_settings": { "server_name": "tr.e2e.test", "allow_insecure": true }
            }),
        },
        // 2. REALITY node without explicit `utls` block must still emit default uTLS fingerprint `"chrome"`
        NodeConfig {
            id: 202,
            name: "Reality-No-UTLS".to_string(),
            node_type: "vless".to_string(),
            host: "rl.e2e.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "public_key": "PUB_KEY_E2E",
                    "short_id": "a1b2"
                }
            }),
        },
        // 3. AnyTLS without explicit ALPN defaults to `["h3"]` in Sing-Box
        // (D-22: PHP parity + the TUIC pattern in the same builder)
        NodeConfig {
            id: 203,
            name: "AnyTLS-No-ALPN".to_string(),
            node_type: "anytls".to_string(),
            host: "any.e2e.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": { "server_name": "any.e2e.test", "allow_insecure": true }
            }),
        },
        // 4. Trojan REALITY without explicit `utls` block must also emit default `fp=chrome`
        NodeConfig {
            id: 204,
            name: "Trojan-Reality-No-UTLS".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-rl.e2e.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 2,
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "public_key": "TR_PUB_KEY_E2E",
                    "short_id": "c3d4"
                }
            }),
        },
    ];

    // Clash Meta keeps default-TCP Trojan + default-TCP VLESS Reality with `client-fingerprint: chrome`
    let cm = render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::ClashMeta)
        .unwrap();
    let cm_yaml: Value = serde_saphyr::from_str(&cm.body).expect("valid Mihomo YAML");
    let proxies = cm_yaml["proxies"].as_array().unwrap();
    assert!(proxies.iter().any(|p| p["name"] == "Default-TCP-Trojan"));
    let rl_cm = proxies
        .iter()
        .find(|p| p["name"] == "Reality-No-UTLS")
        .expect("Reality node in Mihomo");
    assert_eq!(rl_cm["client-fingerprint"], "chrome");

    // Sing-Box sets `tls.utls.fingerprint = chrome` on REALITY and defaults AnyTLS ALPN to `["h3"]`
    let sb =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::SingBox).unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let outbounds = sb_json["outbounds"].as_array().unwrap();
    let rl_sb = outbounds
        .iter()
        .find(|o| o["tag"] == "Reality-No-UTLS")
        .expect("Reality node in Sing-Box");
    assert_eq!(rl_sb["tls"]["utls"]["enabled"], true);
    assert_eq!(rl_sb["tls"]["utls"]["fingerprint"], "chrome");
    let any_sb = outbounds
        .iter()
        .find(|o| o["tag"] == "AnyTLS-No-ALPN")
        .expect("AnyTLS node in Sing-Box");
    assert_eq!(any_sb["tls"]["alpn"], json!(["h3"]));

    // Stash sets `client-fingerprint: chrome` on REALITY
    let stash =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Stash).unwrap();
    let stash_yaml: Value = serde_saphyr::from_str(&stash.body).expect("valid Stash YAML");
    let rl_stash = stash_yaml["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Reality-No-UTLS")
        .expect("Reality node in Stash");
    assert_eq!(rl_stash["client-fingerprint"], "chrome");

    // General share URIs include `fp=chrome` on BOTH VLESS REALITY and Trojan REALITY
    let gen_sub =
        render_subscription_structured(&user, nodes, ClientProtocolFlag::General).unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(gen_sub.body.trim()).unwrap()).unwrap();
    let rl_line = gen_decoded
        .lines()
        .find(|l| l.starts_with("vless://"))
        .expect("VLESS URI");
    let rl_url = Url::parse(rl_line).unwrap();
    let q: std::collections::HashMap<_, _> = rl_url.query_pairs().into_owned().collect();
    assert_eq!(q.get("fp").map(String::as_str), Some("chrome"));

    let tr_rl_line = gen_decoded
        .lines()
        .find(|l| l.starts_with("trojan://") && l.contains("security=reality"))
        .expect("Trojan REALITY URI");
    let tr_rl_url = Url::parse(tr_rl_line).unwrap();
    let tr_q: std::collections::HashMap<_, _> = tr_rl_url.query_pairs().into_owned().collect();
    assert_eq!(tr_q.get("fp").map(String::as_str), Some("chrome"));
}

#[test]
fn test_15_tcp_http_camouflage_header_vless_trojan() {
    // F-01 / F-02 / F-17: a TCP node with an HTTP camouflage header must carry the
    // header through General (VLESS + Trojan), Loon (VLESS + Trojan) and ClashMeta (Trojan).
    // Before the fix this test FAILS: the header is silently dropped everywhere.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let tcp_http_settings = json!({
        "tls": 1,
        "network": "tcp",
        "network_settings": {
            "header": {
                "type": "http",
                "request": {
                    "path": ["/camouflage"],
                    "headers": { "Host": ["camouflage.example.com"] }
                }
            }
        },
        "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
    });
    let nodes = vec![
        NodeConfig {
            id: 301,
            name: "TCP-HTTP-VLESS".to_string(),
            node_type: "vless".to_string(),
            host: "tcp-http-vless.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings.clone(),
        },
        NodeConfig {
            id: 302,
            name: "TCP-HTTP-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tcp-http-trojan.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings.clone(),
        },
        // Control: plain TCP (header type "none") must NOT gain header params.
        NodeConfig {
            id: 303,
            name: "TCP-Plain-VLESS".to_string(),
            node_type: "vless".to_string(),
            host: "tcp-plain-vless.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "network_settings": { "header": { "type": "none" } },
                "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
            }),
        },
    ];

    // --- General: VLESS keeps `headerType=http` + path + host; plain TCP gains nothing.
    let gen_sub =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::General).unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(gen_sub.body.trim()).unwrap()).unwrap();
    let vless_line = gen_decoded
        .lines()
        .find(|l| l.contains("TCP-HTTP-VLESS"))
        .expect("General VLESS TCP+HTTP line");
    let vless_url = Url::parse(vless_line).unwrap();
    let vq: std::collections::HashMap<_, _> = vless_url.query_pairs().into_owned().collect();
    assert_eq!(vq.get("type").map(String::as_str), Some("tcp"));
    assert_eq!(vq.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(vq.get("path").map(String::as_str), Some("/camouflage"));
    assert_eq!(
        vq.get("host").map(String::as_str),
        Some("camouflage.example.com")
    );
    let plain_line = gen_decoded
        .lines()
        .find(|l| l.contains("TCP-Plain-VLESS"))
        .expect("General plain TCP VLESS line");
    let plain_url = Url::parse(plain_line).unwrap();
    let pq: std::collections::HashMap<_, _> = plain_url.query_pairs().into_owned().collect();
    assert!(
        !pq.contains_key("headerType"),
        "plain TCP must not gain headerType"
    );
    assert!(!pq.contains_key("path"), "plain TCP must not gain path");

    // --- General: Trojan keeps `type=tcp` + `headerType=http` + path + host.
    let trojan_line = gen_decoded
        .lines()
        .find(|l| l.contains("TCP-HTTP-Trojan"))
        .expect("General Trojan TCP+HTTP line");
    let trojan_url = Url::parse(trojan_line).unwrap();
    let tq: std::collections::HashMap<_, _> = trojan_url.query_pairs().into_owned().collect();
    assert_eq!(tq.get("type").map(String::as_str), Some("tcp"));
    assert_eq!(tq.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(tq.get("path").map(String::as_str), Some("/camouflage"));
    assert_eq!(
        tq.get("host").map(String::as_str),
        Some("camouflage.example.com")
    );

    // --- Loon: VLESS `transport=http` + path + host; Trojan `transport=tcp` + path + host.
    // (Loon docs: Trojan `transport=http` is handled as WebSocket, so Trojan keeps
    // `transport=tcp` and preserves the header info in path/host instead.)
    let loon =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Loon).unwrap();
    let loon_vless = loon
        .body
        .lines()
        .find(|l| l.starts_with("TCP-HTTP-VLESS="))
        .expect("Loon VLESS TCP+HTTP line");
    assert!(
        loon_vless.contains("transport=http"),
        "Loon VLESS: {loon_vless}"
    );
    assert!(
        loon_vless.contains("path=/camouflage"),
        "Loon VLESS: {loon_vless}"
    );
    assert!(
        loon_vless.contains("host=camouflage.example.com"),
        "Loon VLESS: {loon_vless}"
    );
    let loon_trojan = loon
        .body
        .lines()
        .find(|l| l.starts_with("TCP-HTTP-Trojan="))
        .expect("Loon Trojan TCP+HTTP line");
    assert!(
        loon_trojan.contains("transport=tcp"),
        "Loon Trojan: {loon_trojan}"
    );
    assert!(
        !loon_trojan.contains("transport=http"),
        "Loon Trojan: {loon_trojan}"
    );
    assert!(
        loon_trojan.contains("path=/camouflage"),
        "Loon Trojan: {loon_trojan}"
    );
    assert!(
        loon_trojan.contains("host=camouflage.example.com"),
        "Loon Trojan: {loon_trojan}"
    );
    let loon_plain = loon
        .body
        .lines()
        .find(|l| l.starts_with("TCP-Plain-VLESS="))
        .expect("Loon plain TCP VLESS line");
    assert!(
        loon_plain.contains("transport=tcp"),
        "Loon plain: {loon_plain}"
    );
    assert!(!loon_plain.contains("path="), "Loon plain: {loon_plain}");

    // --- ClashMeta: Trojan TCP+HTTP becomes `network=http` + `http-opts` (path + Host header).
    let cm = render_subscription_structured(&user, nodes, ClientProtocolFlag::ClashMeta).unwrap();
    let cm_yaml: Value = serde_saphyr::from_str(&cm.body).expect("valid Mihomo YAML");
    let proxies = cm_yaml["proxies"].as_array().unwrap();
    let trojan_cm = proxies
        .iter()
        .find(|p| p["name"] == "TCP-HTTP-Trojan")
        .expect("ClashMeta Trojan TCP+HTTP proxy");
    assert_eq!(trojan_cm["network"], "http");
    assert_eq!(trojan_cm["http-opts"]["path"][0], "/camouflage");
    assert_eq!(
        trojan_cm["http-opts"]["headers"]["Host"][0],
        "camouflage.example.com"
    );
}

#[test]
fn test_15b_tcp_http_form_shape_round_trip() {
    // The node form serializes TCP+HTTP exactly like the original `tcp-http`
    // preset (version/method/path/headers + the fixed 200 OK response block).
    // This test pins that exact shape through General (VLESS), Loon (VLESS)
    // and SingBox so a form-saved node never silently loses its header.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let form_shape_settings = json!({
        "tls": 1,
        "network": "tcp",
        "network_settings": {
            "header": {
                "type": "http",
                "request": {
                    "version": "1.1",
                    "method": "GET",
                    "path": ["/"],
                    "headers": { "Host": ["www.example.com"] }
                },
                "response": { "version": "1.1", "status": "200", "reason": "OK" }
            }
        },
        "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
    });
    let nodes = vec![NodeConfig {
        id: 311,
        name: "TCP-HTTP-Form".to_string(),
        node_type: "vless".to_string(),
        host: "tcp-http-form.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: form_shape_settings,
    }];

    // --- General: VLESS keeps `headerType=http` + path `/` + host.
    let gen_sub =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::General).unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(gen_sub.body.trim()).unwrap()).unwrap();
    let vless_line = gen_decoded
        .lines()
        .find(|l| l.contains("TCP-HTTP-Form"))
        .expect("General VLESS TCP+HTTP line");
    let vless_url = Url::parse(vless_line).unwrap();
    let vq: std::collections::HashMap<_, _> = vless_url.query_pairs().into_owned().collect();
    assert_eq!(vq.get("type").map(String::as_str), Some("tcp"));
    assert_eq!(vq.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(vq.get("path").map(String::as_str), Some("/"));
    assert_eq!(vq.get("host").map(String::as_str), Some("www.example.com"));

    // --- Loon: VLESS `transport=http` + path + host.
    let loon =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Loon).unwrap();
    let loon_vless = loon
        .body
        .lines()
        .find(|l| l.starts_with("TCP-HTTP-Form="))
        .expect("Loon VLESS TCP+HTTP line");
    assert!(
        loon_vless.contains("transport=http"),
        "Loon VLESS: {loon_vless}"
    );
    assert!(loon_vless.contains("path=/"), "Loon VLESS: {loon_vless}");
    assert!(
        loon_vless.contains("host=www.example.com"),
        "Loon VLESS: {loon_vless}"
    );

    // --- SingBox: TCP+HTTP becomes the `http` transport with path + host.
    let sb = render_subscription_structured(&user, nodes, ClientProtocolFlag::SingBox).unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let outbounds = sb_json["outbounds"].as_array().unwrap();
    let vless_sb = outbounds
        .iter()
        .find(|o| o["tag"] == "TCP-HTTP-Form")
        .expect("SingBox TCP+HTTP outbound");
    assert_eq!(vless_sb["transport"]["type"], "http");
    assert_eq!(vless_sb["transport"]["path"], "/");
    assert_eq!(vless_sb["transport"]["host"][0], "www.example.com");
}

#[test]
fn test_16_pq_vless_nodes_excluded_from_singbox_and_qx_kept_by_loon() {
    // F-03/F-04: a VLESS node with ML-KEM encryption must be ABSENT from SingBox
    // and Quantumult X output (neither supports VLESS encryption at all) — not
    // present-but-broken. Loon KEEPS it: Loon documents VLESS Encryption and
    // decomposes the string into its discrete `encryption-*` parameters.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let pq_node = NodeConfig {
        id: 401,
        name: "PQ-VLESS".to_string(),
        node_type: "vless".to_string(),
        host: "pq.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "tcp",
            "encryption": {
                "enabled": true,
                "encryption": "mlkem768x25519plus.random.1rtt.100-50-200.QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo.R0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWY"
            },
            "tls_settings": { "server_name": "pq.xboard.test", "allow_insecure": false }
        }),
    };

    // SingBox: absent (checked both via the compatibility gate and the builder).
    let sb =
        render_subscription_structured(&user, vec![pq_node.clone()], ClientProtocolFlag::SingBox)
            .unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let outbounds = sb_json["outbounds"].as_array().unwrap();
    assert!(
        outbounds.iter().all(|o| o["tag"] != "PQ-VLESS"),
        "PQ node must be absent from SingBox output"
    );

    // Quantumult X: absent from the decoded lines.
    let qx = render_subscription_structured(
        &user,
        vec![pq_node.clone()],
        ClientProtocolFlag::QuantumultX,
    )
    .unwrap();
    let qx_decoded = String::from_utf8(BASE64_STD.decode(qx.body.trim()).unwrap()).unwrap();
    assert!(
        !qx_decoded.contains("PQ-VLESS"),
        "PQ node must be absent from Quantumult X output"
    );

    // Loon: present, with the multi-key + padding string decomposed (unquoted keys).
    let loon =
        render_subscription_structured(&user, vec![pq_node], ClientProtocolFlag::Loon).unwrap();
    let loon_line = loon
        .body
        .lines()
        .find(|l| l.starts_with("PQ-VLESS="))
        .expect("Loon keeps the PQ node");
    assert!(
        loon_line.contains("encryption-mode=random"),
        "Loon: {loon_line}"
    );
    assert!(
        loon_line.contains("encryption-rtt=1rtt"),
        "Loon: {loon_line}"
    );
    assert!(
        loon_line.contains(
            "encryption-public-keys=QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVo.R0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWY"
        ),
        "Loon: {loon_line}"
    );
    assert!(
        loon_line.contains("encryption-padding=100-50-200"),
        "Loon: {loon_line}"
    );

    // F-15: a malformed PQ string fails the Loon render LOUDLY (Err), instead of
    // silently dropping the encryption and emitting a plain VLESS node.
    for bad in [
        "mlkem768x25519plus.bogusmode.0rtt.SOMEPUBKEY",
        "mlkem768x25519plus.native.2rtt.SOMEPUBKEY",
        "mlkem768x25519plus.native.0rtt",
        "not-a-pq-scheme.native.0rtt.SOMEPUBKEY",
    ] {
        let bad_node = NodeConfig {
            id: 402,
            name: "Bad-PQ-VLESS".to_string(),
            node_type: "vless".to_string(),
            host: "bad-pq.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "encryption": { "enabled": true, "encryption": bad },
                "tls_settings": { "server_name": "bad-pq.xboard.test", "allow_insecure": false }
            }),
        };
        // R8: one malformed node is excluded; the subscription
        // itself must not fail.
        let rendered =
            render_subscription_structured(&user, vec![bad_node], ClientProtocolFlag::Loon)
                .expect("malformed PQ node must not fail the whole Loon render");
        assert!(
            !rendered.body.contains("Bad-PQ-VLESS"),
            "malformed PQ node `{bad}` must be excluded: {}",
            rendered.body
        );
    }
}

#[test]
fn test_16b_qx_grpc_h2_xhttp_nodes_excluded_not_rendered_bare() {
    // D-34 (audit pass 1 L10 / pass 2 M-3 / pass 3 D-34): QX has no verified
    // grpc/h2/xhttp syntax, so such nodes must be ABSENT from QX output —
    // not emitted as bare lines with the transport silently dropped.
    // A ws node stays; a grpc node stays in SingBox (which supports grpc).
    let user = sample_user();
    let mk = |id: i64, name: &str, network: &str| NodeConfig {
        id,
        name: name.to_string(),
        node_type: "vless".to_string(),
        host: "qx.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: Some("uuid-1".to_string()),
        protocol_settings: json!({
            "tls": 1,
            "network": network,
            "tls_settings": { "server_name": "qx.xboard.test", "allow_insecure": false }
        }),
        created_at: 1_700_000_000,
        tags: vec![],
    };
    let nodes = vec![
        mk(501, "QX-WS", "ws"),
        mk(502, "QX-GRPC", "grpc"),
        mk(503, "QX-H2", "h2"),
        mk(504, "QX-XHTTP", "xhttp"),
        mk(505, "QX-TCP", "tcp"),
        // R-L1: http/httpupgrade have no verified QX syntax either, so
        // they are excluded too (defensive: T-2 never confirmed such a
        // node in production, but the whitelist must fail safe).
        mk(506, "QX-HTTP", "http"),
        mk(507, "QX-HTTPUPGRADE", "httpupgrade"),
    ];
    let qx = render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::QuantumultX)
        .unwrap();
    let qx_decoded = String::from_utf8(BASE64_STD.decode(qx.body.trim()).unwrap()).unwrap();
    assert!(
        qx_decoded.contains("QX-WS"),
        "ws node stays in QX: {qx_decoded}"
    );
    assert!(
        qx_decoded.contains("QX-TCP"),
        "tcp node stays in QX: {qx_decoded}"
    );
    for dropped in ["QX-GRPC", "QX-H2", "QX-XHTTP", "QX-HTTP", "QX-HTTPUPGRADE"] {
        assert!(
            !qx_decoded.contains(dropped),
            "{dropped} must be absent from QX output: {qx_decoded}"
        );
    }
    // SingBox keeps the grpc node (it renders grpc-opts).
    let sb = render_subscription_structured(&user, nodes, ClientProtocolFlag::SingBox).unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let outbounds = sb_json["outbounds"].as_array().unwrap();
    assert!(
        outbounds.iter().any(|o| o["tag"] == "QX-GRPC"),
        "grpc node stays in SingBox output"
    );
}

#[test]
fn test_17_loon_xhttp_quoting_and_downlink_stash_ss_defaults_ua_fixtures() {
    let mut user = sample_user();
    user.show_info_to_server = false;

    // --- F-14: Loon XHTTP quoting, main-endpoint ALPN, downlink padding/session.
    let xhttp_node = NodeConfig {
        id: 501,
        name: "Loon-XHTTP-14".to_string(),
        node_type: "vless".to_string(),
        host: "x14.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "xhttp",
            "tls_settings": {
                "server_name": "x14.xboard.test",
                "allow_insecure": false,
                "alpn": ["h2", "http/1.1"]
            },
            "network_settings": {
                "path": "/xhttp-14",
                "host": "cdn.x14.test",
                "mode": "packet-up",
                "extra": {
                    "xPaddingKey": "PadKeyABC",
                    "sessionIDKey": "SessKeyDEF",
                    "sessionIDTable": "SessTableGHI",
                    "seqKey": "SeqKeyJKL",
                    "downloadSettings": {
                        "address": "dl14.xboard.test",
                        "port": 8443,
                        "security": "tls",
                        "tlsSettings": {
                            "serverName": "dl14-sni.xboard.test",
                            "alpn": ["h3", "h2"]
                        },
                        "xhttpSettings": {
                            "path": "/xhttp-dl14",
                            "host": "dl14-cdn.xboard.test",
                            "extra": {
                                "xPaddingBytes": "50-500",
                                "xPaddingPlacement": "before",
                                "xPaddingKey": "DLPadKey123",
                                "xPaddingHeader": "X-DL-Pad",
                                "xPaddingMethod": "append",
                                "sessionIDPlacement": "header",
                                "sessionIDKey": "DLSessionKey456"
                            }
                        }
                    }
                }
            }
        }),
    };
    let loon =
        render_subscription_structured(&user, vec![xhttp_node], ClientProtocolFlag::Loon).unwrap();
    let line = loon
        .body
        .lines()
        .find(|l| l.starts_with("Loon-XHTTP-14="))
        .expect("Loon XHTTP line");
    // Key parameters are double-quoted per Loon's "Double Quotes" table.
    assert!(line.contains("alpn=\"h2,http/1.1\""), "Loon: {line}");
    assert!(
        line.contains("xhttp-padding-key=\"PadKeyABC\""),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-session-id-key=\"SessKeyDEF\""),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-session-id-table=\"SessTableGHI\""),
        "Loon: {line}"
    );
    assert!(line.contains("xhttp-seq-key=\"SeqKeyJKL\""), "Loon: {line}");
    assert!(
        !line.contains("xhttp-padding-key=PadKeyABC"),
        "Loon: {line}"
    );
    // Downlink padding + session groups.
    assert!(
        line.contains("xhttp-download-padding-bytes=50-500"),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-padding-placement=before"),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-padding-key=\"DLPadKey123\""),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-padding-header=X-DL-Pad"),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-padding-method=append"),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-session-id-placement=header"),
        "Loon: {line}"
    );
    assert!(
        line.contains("xhttp-download-session-id-key=\"DLSessionKey456\""),
        "Loon: {line}"
    );
    // Downlink ALPN is the FULL list, quoted (not just the first value).
    assert!(
        line.contains("xhttp-download-alpn=\"h3,h2\""),
        "Loon: {line}"
    );
    assert!(!line.contains("xhttp-download-alpn=h3,"), "Loon: {line}");

    // --- D-32: Stash SS omits `mode`/`host` when the keys are absent; Clash keeps defaults.
    let ss_no_host = NodeConfig {
        id: 502,
        name: "SS-No-Host".to_string(),
        node_type: "shadowsocks".to_string(),
        host: "ss-no-host.xboard.test".to_string(),
        port: 8388,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "cipher": "aes-256-gcm",
            "plugin": "obfs",
            "plugin_opts": "obfs=tls"
        }),
    };
    let ss_no_mode = NodeConfig {
        id: 503,
        name: "SS-No-Mode".to_string(),
        node_type: "shadowsocks".to_string(),
        host: "ss-no-mode.xboard.test".to_string(),
        port: 8388,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "cipher": "aes-256-gcm",
            "plugin": "obfs",
            "plugin_opts": "obfs-host=h.example.com"
        }),
    };
    let stash = render_subscription_structured(
        &user,
        vec![ss_no_host.clone(), ss_no_mode.clone()],
        ClientProtocolFlag::Stash,
    )
    .unwrap();
    let stash_yaml: Value = serde_saphyr::from_str(&stash.body).expect("valid Stash YAML");
    let stash_proxies = stash_yaml["proxies"].as_array().unwrap();
    let stash_no_host = stash_proxies
        .iter()
        .find(|p| p["name"] == "SS-No-Host")
        .expect("Stash SS-No-Host");
    assert_eq!(stash_no_host["plugin-opts"]["mode"], "tls");
    assert!(
        stash_no_host["plugin-opts"].get("host").is_none(),
        "Stash must omit plugin-opts.host when absent"
    );
    let stash_no_mode = stash_proxies
        .iter()
        .find(|p| p["name"] == "SS-No-Mode")
        .expect("Stash SS-No-Mode");
    assert!(
        stash_no_mode["plugin-opts"].get("mode").is_none(),
        "Stash must omit plugin-opts.mode when absent"
    );
    assert_eq!(stash_no_mode["plugin-opts"]["host"], "h.example.com");
    let clash = render_subscription_structured(
        &user,
        vec![ss_no_host, ss_no_mode],
        ClientProtocolFlag::Clash,
    )
    .unwrap();
    let clash_yaml: Value = serde_saphyr::from_str(&clash.body).expect("valid Clash YAML");
    let clash_proxies = clash_yaml["proxies"].as_array().unwrap();
    let clash_no_host = clash_proxies
        .iter()
        .find(|p| p["name"] == "SS-No-Host")
        .expect("Clash SS-No-Host");
    assert_eq!(clash_no_host["plugin-opts"]["mode"], "tls");
    assert_eq!(clash_no_host["plugin-opts"]["host"], "");
    let clash_no_mode = clash_proxies
        .iter()
        .find(|p| p["name"] == "SS-No-Mode")
        .expect("Clash SS-No-Mode");
    assert_eq!(clash_no_mode["plugin-opts"]["mode"], "http");
    assert_eq!(clash_no_mode["plugin-opts"]["host"], "h.example.com");

    // --- D-35: UA name/version resolution fixtures (rust keeps the flag's own
    // version when an earlier generic token carries a different one, and adds
    // the space-form `quantumult x` flag PHP lacks).
    let ua_cases: &[(&str, ClientProtocolFlag, Option<&str>, Option<&str>)] = &[
        (
            "ClashX Meta 1.3.5",
            ClientProtocolFlag::ClashMeta,
            Some("meta"),
            Some("1.3.5"),
        ),
        (
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_1 like Mac OS X) clashmeta/2.9.0",
            ClientProtocolFlag::ClashMeta,
            Some("clashmeta"),
            Some("2.9.0"),
        ),
        (
            "clashmetaforandroid/2.9.0",
            ClientProtocolFlag::ClashMeta,
            Some("clashmetaforandroid"),
            Some("2.9.0"),
        ),
        (
            "sing-box/1.12.0",
            ClientProtocolFlag::SingBox,
            Some("sing-box"),
            Some("1.12.0"),
        ),
        ("stash", ClientProtocolFlag::Stash, Some("stash"), None),
        (
            "Shadowrocket/1993",
            ClientProtocolFlag::Shadowrocket,
            Some("shadowrocket"),
            Some("1993"),
        ),
        (
            "Quantumult X/1.0",
            ClientProtocolFlag::QuantumultX,
            Some("quantumult x"),
            Some("1.0"),
        ),
    ];
    for (ua, proto, name, ver) in ua_cases {
        let info = resolve_client_info((*ua).into());
        assert_eq!(info.protocol, *proto, "UA `{ua}`");
        assert_eq!(info.name.as_deref(), *name, "UA `{ua}`");
        assert_eq!(info.version.as_deref(), *ver, "UA `{ua}`");
    }

    // --- F-16: Surge port-hopping uses semicolons; no `obfs=` param on Hy2.
    let hy2_ports = NodeConfig {
        id: 504,
        name: "Hy2-Ports".to_string(),
        node_type: "hysteria".to_string(),
        host: "hy2-ports.xboard.test".to_string(),
        port: 443,
        ports: Some("443,8443-8450".to_string()),
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "version": 2,
            "tls": { "server_name": "hy2-ports.xboard.test", "allow_insecure": false },
            "obfs": { "open": true, "type": "salamander", "password": "hy2_salamander_pw" }
        }),
    };
    let surge =
        render_subscription_structured(&user, vec![hy2_ports], ClientProtocolFlag::Surge).unwrap();
    let hy2_line = surge
        .body
        .lines()
        .find(|l| l.starts_with("Hy2-Ports = hysteria2"))
        .expect("Surge Hy2 line");
    assert!(
        hy2_line.contains("salamander-password=hy2_salamander_pw"),
        "Surge: {hy2_line}"
    );
    assert!(!hy2_line.contains("obfs=salamander"), "Surge: {hy2_line}");
    assert!(!hy2_line.contains("obfs-password="), "Surge: {hy2_line}");
    assert!(
        hy2_line.contains("port-hopping=443;8443-8450"),
        "Surge: {hy2_line}"
    );
}

#[test]
fn test_18_ws6_loon_vmess_plain_tcp_shadowrocket_trojan_tcp_hostile_values() {
    let mut user = sample_user();
    user.show_info_to_server = false;

    // --- R-M2: Loon VMess plain TCP (header type "none") is `transport=tcp`,
    // NOT `transport=none` (Loon docs: transport is tcp/ws/http/grpc/xhttp).
    let vmess_plain = NodeConfig {
        id: 601,
        name: "Loon-VMess-PlainTCP".to_string(),
        node_type: "vmess".to_string(),
        host: "vm-plain.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 0,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "none",
                    "request": {
                        "path": ["/should-not-appear"],
                        "headers": { "Host": ["no-host.example.com"] }
                    }
                }
            }
        }),
    };
    // Control: an HTTP camouflage header keeps `transport=http` + path/host.
    let vmess_http = NodeConfig {
        id: 602,
        name: "Loon-VMess-HTTPCamo".to_string(),
        node_type: "vmess".to_string(),
        host: "vm-http.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 0,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/camo"],
                        "headers": { "Host": ["camo.example.com"] }
                    }
                }
            }
        }),
    };
    let loon = render_subscription_structured(
        &user,
        vec![vmess_plain, vmess_http],
        ClientProtocolFlag::Loon,
    )
    .unwrap();
    let plain_line = loon
        .body
        .lines()
        .find(|l| l.starts_with("Loon-VMess-PlainTCP="))
        .expect("Loon plain VMess line");
    assert!(plain_line.contains("transport=tcp"), "R-M2: {plain_line}");
    assert!(!plain_line.contains("transport=none"), "R-M2: {plain_line}");
    assert!(
        !plain_line.contains("path="),
        "R-M2 plain TCP must not gain path: {plain_line}"
    );
    assert!(
        !plain_line.contains("host="),
        "R-M2 plain TCP must not gain host: {plain_line}"
    );
    let http_line = loon
        .body
        .lines()
        .find(|l| l.starts_with("Loon-VMess-HTTPCamo="))
        .expect("Loon HTTP-camo VMess line");
    assert!(http_line.contains("transport=http"), "R-M2: {http_line}");
    assert!(http_line.contains("path=/camo"), "R-M2: {http_line}");
    assert!(
        http_line.contains("host=camo.example.com"),
        "R-M2: {http_line}"
    );

    // --- R-L11: Shadowrocket Trojan TCP+HTTP keeps type/headerType/path/host.
    let trojan_tcp_http = NodeConfig {
        id: 603,
        name: "SR-Trojan-TCPHTTP".to_string(),
        node_type: "trojan".to_string(),
        host: "sr-trojan.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/camouflage"],
                        "headers": { "Host": ["camouflage.example.com"] }
                    }
                }
            },
            "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
        }),
    };
    // Control: plain TCP Trojan gains no header params.
    let trojan_plain = NodeConfig {
        id: 604,
        name: "SR-Trojan-PlainTCP".to_string(),
        node_type: "trojan".to_string(),
        host: "sr-trojan-plain.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": { "header": { "type": "none" } },
            "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
        }),
    };
    let sr = render_subscription_structured(
        &user,
        vec![trojan_tcp_http, trojan_plain],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_decoded = String::from_utf8(BASE64_STD.decode(sr.body.trim()).unwrap()).unwrap();
    let sr_line = sr_decoded
        .lines()
        .find(|l| l.contains("SR-Trojan-TCPHTTP"))
        .expect("SR Trojan TCP+HTTP line");
    let sr_url = Url::parse(sr_line).unwrap();
    let sq: std::collections::HashMap<_, _> = sr_url.query_pairs().into_owned().collect();
    assert_eq!(sq.get("type").map(String::as_str), Some("tcp"));
    assert_eq!(sq.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(sq.get("path").map(String::as_str), Some("/camouflage"));
    assert_eq!(
        sq.get("host").map(String::as_str),
        Some("camouflage.example.com")
    );
    let sr_plain_line = sr_decoded
        .lines()
        .find(|l| l.contains("SR-Trojan-PlainTCP"))
        .expect("SR plain Trojan line");
    let sr_plain_url = Url::parse(sr_plain_line).unwrap();
    let spq: std::collections::HashMap<_, _> = sr_plain_url.query_pairs().into_owned().collect();
    assert_eq!(spq.get("type").map(String::as_str), Some("tcp"));
    assert!(
        !spq.contains_key("headerType"),
        "plain TCP must not gain headerType"
    );
    assert!(!spq.contains_key("path"), "plain TCP must not gain path");

    // --- R-L12 (C-L1 residual): hostile Hy2 values cannot break out of
    // Surge / Loon lines (semicolons, commas, quotes, CRLF all neutralised).
    let hostile_pw = "pw;injected=1,evil\r\nnewparam=x";
    let hy2_hostile = NodeConfig {
        id: 605,
        name: "Hy2-Hostile".to_string(),
        node_type: "hysteria".to_string(),
        host: "hy2-hostile.xboard.test".to_string(),
        port: 443,
        ports: Some("443,8443-8450;injected=1,evil".to_string()),
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "version": 2,
            "tls": { "server_name": "hy2-hostile.xboard.test", "allow_insecure": false },
            "obfs": { "open": true, "type": "salamander", "password": hostile_pw }
        }),
    };
    let surge =
        render_subscription_structured(&user, vec![hy2_hostile.clone()], ClientProtocolFlag::Surge)
            .unwrap();
    let surge_line = surge
        .body
        .lines()
        .find(|l| l.starts_with("Hy2-Hostile = hysteria2"))
        .expect("Surge hostile Hy2 line");
    // `sanitize_conf_token` strips `;` `,` CR LF: the password collapses to
    // one inert token and no new parameter can be smuggled in.
    assert!(
        surge_line.contains("salamander-password=pwinjected=1evilnewparam=x"),
        "R-L12 Surge: {surge_line}"
    );
    // The collapsed token still literally contains the substring, but it is
    // one inert value now: no `,`/`;` boundary may precede it, so it can
    // never be parsed as a separate parameter.
    assert!(
        !surge_line.contains(",newparam=") && !surge_line.contains(";newparam="),
        "R-L12 Surge: {surge_line}"
    );
    // Port-hopping is sanitized per comma-segment, then joined with `;`.
    assert!(
        surge_line.contains("port-hopping=443;8443-8450injected=1;evil"),
        "R-L12 Surge: {surge_line}"
    );
    let loon_hy2 =
        render_subscription_structured(&user, vec![hy2_hostile], ClientProtocolFlag::Loon).unwrap();
    let loon_hy2_line = loon_hy2
        .body
        .lines()
        .find(|l| l.starts_with("Hy2-Hostile="))
        .expect("Loon hostile Hy2 line");
    assert!(
        loon_hy2_line.contains("salamander-password=pwinjected=1evilnewparam=x"),
        "R-L12 Loon: {loon_hy2_line}"
    );
    assert!(
        !loon_hy2_line.contains(",newparam=") && !loon_hy2_line.contains(";newparam="),
        "R-L12 Loon: {loon_hy2_line}"
    );

    // --- R-L12 quoted Loon XHTTP values: a `"` inside the value must be
    // escaped, never terminate the quotes.
    let xhttp_hostile = NodeConfig {
        id: 606,
        name: "Loon-XHTTP-Hostile".to_string(),
        node_type: "vless".to_string(),
        host: "x-hostile.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "xhttp",
            "tls_settings": {
                "server_name": "x-hostile.xboard.test",
                "allow_insecure": false,
                "alpn": ["h2\";bad=1", "http/1.1"]
            },
            "network_settings": {
                "path": "/xhttp-hostile",
                "host": "cdn.x-hostile.test",
                "mode": "auto",
                "extra": {
                    "downloadSettings": {
                        "address": "dl-hostile.xboard.test",
                        "port": 8443,
                        "security": "reality",
                        "realitySettings": {
                            "serverName": "dl-sni.xboard.test",
                            "publicKey": "pbk\";injected=1",
                            "shortId": "ab"
                        },
                        "tlsSettings": { "alpn": ["h3", "h2\";injected=1"] },
                        "xhttpSettings": { "path": "/dl", "host": "dl-cdn.xboard.test" }
                    }
                }
            }
        }),
    };
    let loon_x =
        render_subscription_structured(&user, vec![xhttp_hostile], ClientProtocolFlag::Loon)
            .unwrap();
    let x_line = loon_x
        .body
        .lines()
        .find(|l| l.starts_with("Loon-XHTTP-Hostile="))
        .expect("Loon hostile XHTTP line");
    assert!(
        x_line.contains("alpn=\"h2\\\";bad=1,http/1.1\""),
        "R-L12 main-endpoint ALPN: {x_line}"
    );
    assert!(
        x_line.contains("xhttp-download-public-key=\"pbk\\\";injected=1\""),
        "R-L12 download public key: {x_line}"
    );
    assert!(
        x_line.contains("xhttp-download-alpn=\"h3,h2\\\";injected=1\""),
        "R-L12 download ALPN: {x_line}"
    );
    // No unescaped quote may terminate a value early.
    assert!(!x_line.contains("alpn=\"h2\""), "R-L12: {x_line}");
    assert!(
        !x_line.contains("xhttp-download-public-key=\"pbk\""),
        "R-L12: {x_line}"
    );

    // --- F-10 / P3-N7: the Hy2 gates exist in the builder layer, but no
    // current UA resolves to the gated names — D-35 (UA mapping) is a
    // separate open decision, recorded here so the gates are not mistaken
    // for live-reachable. (The "ClashX Meta" case is also locked in test_17.)
    let nekoray = resolve_client_info("nekoray 3.20".into());
    assert_eq!(nekoray.protocol, ClientProtocolFlag::General);
    assert_eq!(nekoray.name.as_deref(), None);
    assert_eq!(nekoray.version.as_deref(), None);
    let clashx = resolve_client_info("ClashX Meta 1.3.5".into());
    assert_eq!(clashx.protocol, ClientProtocolFlag::ClashMeta);
    assert_eq!(clashx.name.as_deref(), Some("meta"));
    assert_eq!(clashx.version.as_deref(), Some("1.3.5"));
}

#[test]
fn test_19_vlessenc_generated_keypair_parses_and_renders_in_loon() {
    // Cross-crate proof: a pair freshly generated by the admin endpoint's
    // generator (`xboard_core::crypto::vlessenc`, the `xray vlessenc`
    // equivalent) must pass this crate's own VLESS-encryption parser and
    // render in Loon with its encryption-* parameters. This pins the
    // generator and the parser to the same shape; a drift on either side
    // fails here instead of on a real node.
    use xboard_core::crypto::vlessenc::{VlessencAuth, generate_vlessenc_key_pair};
    use xboard_protocols::helpers::parse_vless_encryption_parts;

    let mut user = sample_user();
    user.show_info_to_server = false;

    for (auth, seed_bytes, ek_bytes) in [
        (VlessencAuth::Mlkem768, 64usize, 1184usize),
        (VlessencAuth::X25519, 32usize, 32usize),
    ] {
        let pair = generate_vlessenc_key_pair(auth).expect("key generation must succeed");
        // Parser: the generated client string passes with mode native / 0rtt.
        let parts = parse_vless_encryption_parts(&pair.encryption)
            .expect("generated encryption must parse")
            .expect("generated encryption must be PQ");
        assert_eq!(parts.mode, "native");
        assert_eq!(parts.rtt, "0rtt");
        assert_eq!(parts.public_keys.len(), 1);
        let pub_bytes = BASE64_URL_NOPAD.decode(&parts.public_keys[0]).unwrap();
        assert_eq!(pub_bytes.len(), ek_bytes, "auth={auth:?}");
        // The decryption string carries the matching seed / private key.
        let dec_segs: Vec<&str> = pair.decryption.split('.').collect();
        assert_eq!(dec_segs.len(), 4, "auth={auth:?}");
        assert_eq!(dec_segs[..3], ["mlkem768x25519plus", "native", "600s"]);
        let seed = BASE64_URL_NOPAD.decode(dec_segs[3]).unwrap();
        assert_eq!(seed.len(), seed_bytes, "auth={auth:?}");

        // Loon: the node renders with encryption-mode/rtt/public-keys
        // (a malformed string would fail the whole render, F-15).
        let node = NodeConfig {
            id: 500,
            name: "Vlessenc-Generated".to_string(),
            node_type: "vless".to_string(),
            host: "gen.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "encryption": { "enabled": true, "encryption": pair.encryption },
                "tls_settings": { "server_name": "gen.xboard.test", "allow_insecure": false }
            }),
        };
        let loon = render_subscription_structured(&user, vec![node], ClientProtocolFlag::Loon)
            .expect("Loon render must accept a generated pair");
        let line = loon
            .body
            .lines()
            .find(|l| l.starts_with("Vlessenc-Generated="))
            .expect("Loon keeps the generated-PQ node");
        assert!(line.contains("encryption-mode=native"), "Loon: {line}");
        assert!(line.contains("encryption-rtt=0rtt"), "Loon: {line}");
        assert!(line.contains("encryption-public-keys="), "Loon: {line}");
    }
}
#[test]
fn test_19_shadowrocket_vless_encryption_delegates_to_general_and_tcp_camo() {
    // v3 patch parity (`Shadowrocket.php` buildVless + `General.php`
    // buildVless, 2026-11-22 bind-mount patch): an encrypted VLESS node in
    // a Shadowrocket subscription is rendered as the standard General-style
    // URI; a plain node keeps Shadowrocket's own `auto:` form (with
    // `encryption=none`, exactly as the PHP `$config` emits). The tcp half
    // of the same patch (TCP + HTTP camouflage header) is already aligned
    // in the fork — this test pins it for VLESS in both builders.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let enc_node = NodeConfig {
        id: 701,
        name: "SR-VLESS-Enc".to_string(),
        node_type: "vless".to_string(),
        host: "sr-enc.xboard.test".to_string(),
        port: 998,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 2,
            "network": "xhttp",
            "encryption": {
                "enabled": true,
                "encryption": "mlkem768x25519plus.native.0rtt.TESTPUBKEY",
                "decryption": "mlkem768x25519plus.native.600s.TESTSEED"
            },
            "network_settings": { "path": "/xhttp", "mode": "auto" },
            "reality_settings": {
                "server_name": "www.microsoft.com",
                "public_key": "SR_ENC_PBK",
                "short_id": "4c02b071539b257a",
                "allow_insecure": false
            },
            "utls": { "enabled": false, "fingerprint": "chrome" }
        }),
    };
    let plain_node = NodeConfig {
        id: 702,
        name: "SR-VLESS-Plain".to_string(),
        node_type: "vless".to_string(),
        host: "sr-plain.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 2,
            "network": "tcp",
            "flow": "xtls-rprx-vision",
            "reality_settings": {
                "server_name": "www.microsoft.com",
                "public_key": "SR_PLAIN_PBK",
                "short_id": "a1b2c3d4",
                "allow_insecure": false
            },
            "utls": { "enabled": true, "fingerprint": "chrome" }
        }),
    };

    let sr = render_subscription_structured(
        &user,
        vec![enc_node, plain_node],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_decoded = String::from_utf8(BASE64_STD.decode(sr.body.trim()).unwrap()).unwrap();

    // Encrypted node: standard URI, plain uuid userinfo, full seed in
    // `encryption`, standard `security`/`type` params — no `auto:` form.
    let enc_line = sr_decoded
        .lines()
        .find(|l| l.starts_with("vless://") && l.contains("sr-enc.xboard.test"))
        .expect("SR encrypted vless line");
    let enc_url = Url::parse(enc_line).expect("valid standard vless URI");
    assert_eq!(enc_url.username(), USER_UUID);
    assert!(
        !enc_line.contains("auto:"),
        "must not use auto: form: {enc_line}"
    );
    let enc_q: std::collections::HashMap<_, _> = enc_url.query_pairs().into_owned().collect();
    assert_eq!(
        enc_q.get("encryption").map(String::as_str),
        Some("mlkem768x25519plus.native.0rtt.TESTPUBKEY")
    );
    assert_eq!(enc_q.get("security").map(String::as_str), Some("reality"));
    assert_eq!(enc_q.get("type").map(String::as_str), Some("xhttp"));
    assert_eq!(enc_q.get("pbk").map(String::as_str), Some("SR_ENC_PBK"));
    assert_eq!(
        enc_q.get("sid").map(String::as_str),
        Some("4c02b071539b257a")
    );

    // Plain node: Shadowrocket's own form — base64 `auto:` userinfo,
    // `encryption=none`, `tfo`/`remark`/`xtls` present. (The line carries no
    // plaintext host — the userinfo is base64 — so match on the remark and
    // split the userinfo out by hand instead of `Url::username()`, which
    // percent-encodes the trailing `=` padding.)
    let plain_line = sr_decoded
        .lines()
        .find(|l| l.starts_with("vless://") && l.contains("SR-VLESS-Plain"))
        .expect("SR plain vless line");
    let plain_url = Url::parse(plain_line).expect("valid SR vless URI");
    let plain_userinfo_b64 = plain_line
        .strip_prefix("vless://")
        .unwrap()
        .split('?')
        .next()
        .unwrap();
    let plain_userinfo = String::from_utf8(BASE64_STD.decode(plain_userinfo_b64).unwrap()).unwrap();
    assert_eq!(
        plain_userinfo,
        format!("auto:{USER_UUID}@sr-plain.xboard.test:443")
    );
    let plain_q: std::collections::HashMap<_, _> = plain_url.query_pairs().into_owned().collect();
    assert_eq!(
        plain_q.get("encryption").map(String::as_str),
        Some("none"),
        "plain node keeps encryption=none in SR form: {plain_line}"
    );
    assert_eq!(plain_q.get("tfo").map(String::as_str), Some("1"));
    assert_eq!(plain_q.get("xtls").map(String::as_str), Some("2"));
    assert_eq!(
        plain_q.get("remark").map(String::as_str),
        Some("SR-VLESS-Plain")
    );

    // --- TCP + HTTP camouflage header (other half of the v3 patch) ---
    let tcp_camo = NodeConfig {
        id: 703,
        name: "VLESS-TCPCamo".to_string(),
        node_type: "vless".to_string(),
        host: "vless-tcp.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/camo"],
                        "headers": { "Host": ["camo.example.com"] }
                    }
                }
            },
            "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false },
            "utls": { "enabled": true, "fingerprint": "chrome" }
        }),
    };
    let tcp_plain = NodeConfig {
        id: 704,
        name: "VLESS-TCPPlain".to_string(),
        node_type: "vless".to_string(),
        host: "vless-tcp-plain.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": { "header": { "type": "none" } },
            "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false },
            "utls": { "enabled": true, "fingerprint": "chrome" }
        }),
    };

    // General: headerType/path/host.
    let general = render_subscription_structured(
        &user,
        vec![tcp_camo.clone(), tcp_plain.clone()],
        ClientProtocolFlag::General,
    )
    .unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(general.body.trim()).unwrap()).unwrap();
    let gen_line = gen_decoded
        .lines()
        .find(|l| l.contains("vless-tcp.xboard.test"))
        .expect("General VLESS TCP+camo line");
    let gen_url = Url::parse(gen_line).expect("valid General vless URI");
    let gen_q: std::collections::HashMap<_, _> = gen_url.query_pairs().into_owned().collect();
    assert_eq!(gen_q.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(gen_q.get("path").map(String::as_str), Some("/camo"));
    assert_eq!(
        gen_q.get("host").map(String::as_str),
        Some("camo.example.com")
    );
    let gen_plain_line = gen_decoded
        .lines()
        .find(|l| l.contains("vless-tcp-plain.xboard.test"))
        .expect("General VLESS plain TCP line");
    let gen_plain_url = Url::parse(gen_plain_line).expect("valid General vless URI");
    let gen_plain_q: std::collections::HashMap<_, _> =
        gen_plain_url.query_pairs().into_owned().collect();
    assert!(
        !gen_plain_q.contains_key("headerType"),
        "plain TCP must not gain headerType"
    );
    assert!(
        !gen_plain_q.contains_key("path"),
        "plain TCP must not gain path"
    );
    assert!(
        !gen_plain_q.contains_key("host"),
        "plain TCP must not gain host"
    );

    // Shadowrocket: obfs/path/obfsParam (its own dialect, same fields).
    let sr_tcp = render_subscription_structured(
        &user,
        vec![tcp_camo, tcp_plain],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_tcp_decoded = String::from_utf8(BASE64_STD.decode(sr_tcp.body.trim()).unwrap()).unwrap();
    let sr_tcp_line = sr_tcp_decoded
        .lines()
        .find(|l| l.contains("VLESS-TCPCamo"))
        .expect("SR VLESS TCP+camo line");
    let sr_tcp_url = Url::parse(sr_tcp_line).expect("valid SR vless URI");
    let sr_tcp_q: std::collections::HashMap<_, _> = sr_tcp_url.query_pairs().into_owned().collect();
    assert_eq!(sr_tcp_q.get("obfs").map(String::as_str), Some("http"));
    assert_eq!(sr_tcp_q.get("path").map(String::as_str), Some("/camo"));
    assert_eq!(
        sr_tcp_q.get("obfsParam").map(String::as_str),
        Some("camo.example.com")
    );
    let sr_tcp_plain_line = sr_tcp_decoded
        .lines()
        .find(|l| l.contains("VLESS-TCPPlain"))
        .expect("SR VLESS plain TCP line");
    let sr_tcp_plain_url = Url::parse(sr_tcp_plain_line).expect("valid SR vless URI");
    let sr_tcp_plain_q: std::collections::HashMap<_, _> =
        sr_tcp_plain_url.query_pairs().into_owned().collect();
    assert!(
        !sr_tcp_plain_q.contains_key("obfs"),
        "plain TCP must not gain obfs"
    );
    assert!(
        !sr_tcp_plain_q.contains_key("path"),
        "plain TCP must not gain path"
    );
}

#[test]
fn test_20_empty_camo_host_stays_blank() {
    // Empty TCP+HTTP camouflage Host stays blank in every subscription
    // format: no server-address default, never a fabricated domain
    // (`www.example.com` is still forbidden anywhere). Blank Host was
    // proven to connect on a real phone (2026-12-09, xbnode v1.0.9 now
    // applies the TCP+HTTP header on the server, which accepts any client
    // Host — the 免流 use case: the admin swaps the client Host to
    // different zero-rated domains at will). A Host that IS set is still
    // emitted verbatim.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let vmess_no_host = NodeConfig {
        id: 801,
        name: "SR-VMess-TCPCamo-NoHost".to_string(),
        node_type: "vmess".to_string(),
        host: "vm-nohost.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 0,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": { "path": ["/"] }
                }
            }
        }),
    };
    let vless_no_host = NodeConfig {
        id: 802,
        name: "SR-VLESS-TCPCamo-NoHost".to_string(),
        node_type: "vless".to_string(),
        host: "vl-nohost.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "tls": 0,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/"],
                        "headers": { "Host": [] }
                    }
                }
            }
        }),
    };
    let sr = render_subscription_structured(
        &user,
        vec![vmess_no_host, vless_no_host],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_decoded = String::from_utf8(BASE64_STD.decode(sr.body.trim()).unwrap()).unwrap();
    assert!(
        !sr_decoded.contains("www.example.com"),
        "no fabricated example host may appear: {sr_decoded}"
    );
    for (name, server) in [
        ("SR-VMess-TCPCamo-NoHost", "vm-nohost.xboard.test"),
        ("SR-VLESS-TCPCamo-NoHost", "vl-nohost.xboard.test"),
    ] {
        let line = sr_decoded
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("SR line for {name}"));
        let url = Url::parse(line).expect("valid SR URI");
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(q.get("obfs").map(String::as_str), Some("http"));
        assert_eq!(q.get("path").map(String::as_str), Some("/"));
        assert!(
            !q.contains_key("obfsParam"),
            "empty Host must stay blank (no obfsParam) in Shadowrocket: {line}"
        );
        assert!(
            !line.contains(server),
            "no server address in SR line: {line}"
        );
    }

    // Same nodes through General: no `host` param when blank.
    let general = render_subscription_structured(
        &user,
        vec![NodeConfig {
            id: 803,
            name: "Gen-VLESS-TCPCamo-NoHost".to_string(),
            node_type: "vless".to_string(),
            host: "vl-gen-nohost.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 0,
                "network": "tcp",
                "network_settings": {
                    "header": {
                        "type": "http",
                        "request": { "path": ["/"] }
                    }
                }
            }),
        }],
        ClientProtocolFlag::General,
    )
    .unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(general.body.trim()).unwrap()).unwrap();
    let gen_line = gen_decoded.lines().next().expect("General vless line");
    let gen_url = Url::parse(gen_line).expect("valid General vless URI");
    let gen_q: std::collections::HashMap<_, _> = gen_url.query_pairs().into_owned().collect();
    assert_eq!(gen_q.get("headerType").map(String::as_str), Some("http"));
    assert_eq!(gen_q.get("path").map(String::as_str), Some("/"));
    assert!(
        !gen_q.contains_key("host"),
        "empty Host must stay blank (no host param) in General: {gen_line}"
    );

    // ClashMeta SS obfs: no host in plugin_opts -> no `host` key (was
    // `www.bing.com`); a host that IS set is still emitted verbatim.
    let ss_no_host = NodeConfig {
        id: 804,
        name: "SS-No-Host".to_string(),
        node_type: "shadowsocks".to_string(),
        host: "ss-no-host.xboard.test".to_string(),
        port: 8388,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "cipher": "aes-256-gcm",
            "plugin": "obfs",
            "plugin_opts": "obfs=tls"
        }),
    };
    let ss_with_host = NodeConfig {
        id: 805,
        name: "SS-With-Host".to_string(),
        node_type: "shadowsocks".to_string(),
        host: "ss-with-host.xboard.test".to_string(),
        port: 8388,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: json!({
            "cipher": "aes-256-gcm",
            "plugin": "obfs",
            "plugin_opts": "obfs=tls;obfs-host=h.example.com"
        }),
    };
    let cm = render_subscription_structured(
        &user,
        vec![ss_no_host, ss_with_host],
        ClientProtocolFlag::ClashMeta,
    )
    .unwrap();
    let cm_yaml: Value = serde_saphyr::from_str(&cm.body).expect("valid ClashMeta YAML");
    let proxies = cm_yaml["proxies"].as_array().unwrap();
    let no_host = proxies
        .iter()
        .find(|p| p["name"] == "SS-No-Host")
        .expect("ClashMeta SS-No-Host");
    assert_eq!(no_host["plugin-opts"]["mode"], "tls");
    assert!(
        no_host["plugin-opts"].get("host").is_none(),
        "ClashMeta must not invent www.bing.com for an empty obfs host"
    );
    let with_host = proxies
        .iter()
        .find(|p| p["name"] == "SS-With-Host")
        .expect("ClashMeta SS-With-Host");
    assert_eq!(with_host["plugin-opts"]["host"], "h.example.com");

    // Control: a Host that IS set is still emitted verbatim (only a
    // blank Host stays blank).
    let sr_set = render_subscription_structured(
        &user,
        vec![NodeConfig {
            id: 806,
            name: "SR-VLESS-TCPCamo-SetHost".to_string(),
            node_type: "vless".to_string(),
            host: "vl-set-host.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 0,
                "network": "tcp",
                "network_settings": {
                    "header": {
                        "type": "http",
                        "request": {
                            "path": ["/"],
                            "headers": { "Host": ["set.example.com"] }
                        }
                    }
                }
            }),
        }],
        ClientProtocolFlag::Shadowrocket,
    )
    .unwrap();
    let sr_set_decoded = String::from_utf8(BASE64_STD.decode(sr_set.body.trim()).unwrap()).unwrap();
    let set_line = sr_set_decoded
        .lines()
        .find(|l| l.contains("SR-VLESS-TCPCamo-SetHost"))
        .expect("SR line for set-Host node");
    let set_url = Url::parse(set_line).expect("valid SR URI");
    let set_q: std::collections::HashMap<_, _> = set_url.query_pairs().into_owned().collect();
    assert_eq!(
        set_q.get("obfsParam").map(String::as_str),
        Some("set.example.com"),
        "a configured Host must be emitted verbatim: {set_line}"
    );
}

#[test]
fn test_21_empty_camo_host_stays_blank_in_all_builders() {
    // Same empty-Host TCP+HTTP nodes through every other builder that emits
    // the camouflage Host: Loon, Quantumult X, SingBox, ClashMeta, Stash,
    // Clash, and General Trojan. The stored shape mirrors the real panel
    // data (`"headers": {}` — no Host key at all). Blank stays blank
    // everywhere: no server-address default, no `www.example.com` anywhere.
    let mut user = sample_user();
    user.show_info_to_server = false;

    let empty_camo = |tls: i64| {
        json!({
            "tls": tls,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/"],
                        "method": "GET",
                        "headers": {},
                        "version": "1.1"
                    }
                }
            }
        })
    };
    let nodes = vec![
        NodeConfig {
            id: 901,
            name: "LOON-VMess-NoHost".to_string(),
            node_type: "vmess".to_string(),
            host: "vm-all-nohost.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: empty_camo(0),
        },
        NodeConfig {
            id: 902,
            name: "LOON-VLESS-NoHost".to_string(),
            node_type: "vless".to_string(),
            host: "vl-all-nohost.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: empty_camo(0),
        },
        NodeConfig {
            id: 903,
            name: "LOON-Trojan-NoHost".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-all-nohost.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: empty_camo(1),
        },
    ];

    // --- Loon: VMess/VLESS `transport=http` + path, no `host=`; Trojan
    // `transport=tcp` + path, no `host=`.
    let loon =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Loon).unwrap();
    for name in ["LOON-VMess-NoHost", "LOON-VLESS-NoHost"] {
        let line = loon
            .body
            .lines()
            .find(|l| l.starts_with(&format!("{name}=")))
            .unwrap_or_else(|| panic!("Loon line for {name}"));
        assert!(line.contains("transport=http"), "Loon: {line}");
        assert!(line.contains("path=/"), "Loon: {line}");
        assert!(
            !line.contains("host="),
            "Loon empty Host must stay blank (no host=): {line}"
        );
        assert!(!line.contains("www.example.com"), "Loon: {line}");
    }
    let loon_trojan = loon
        .body
        .lines()
        .find(|l| l.starts_with("LOON-Trojan-NoHost="))
        .expect("Loon Trojan line");
    assert!(
        loon_trojan.contains("transport=tcp"),
        "Loon Trojan: {loon_trojan}"
    );
    assert!(
        !loon_trojan.contains("host="),
        "Loon Trojan empty Host must stay blank (no host=): {loon_trojan}"
    );

    // --- Quantumult X: VMess/VLESS `obfs=http`, no `obfs-host`; Trojan
    // no `tls-host` (no SNI configured on these nodes either).
    let qx = render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::QuantumultX)
        .unwrap();
    let qx_decoded = String::from_utf8(BASE64_STD.decode(qx.body.trim()).unwrap()).unwrap();
    assert!(
        !qx_decoded.contains("www.example.com"),
        "no fabricated host in QX: {qx_decoded}"
    );
    for name in [
        "LOON-VMess-NoHost",
        "LOON-VLESS-NoHost",
        "LOON-Trojan-NoHost",
    ] {
        let line = qx_decoded
            .lines()
            .find(|l| l.contains(name))
            .unwrap_or_else(|| panic!("QX line for {name}"));
        assert!(line.contains("obfs=http"), "QX: {line}");
        assert!(
            !line.contains("obfs-host=") && !line.contains("tls-host="),
            "QX empty Host must stay blank (no obfs-host/tls-host): {line}"
        );
    }

    // --- SingBox: `transport` is `http` with path `/`, no `host` key.
    let sb =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::SingBox).unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let outbounds = sb_json["outbounds"].as_array().unwrap();
    for tag in [
        "LOON-VMess-NoHost",
        "LOON-VLESS-NoHost",
        "LOON-Trojan-NoHost",
    ] {
        let ob = outbounds
            .iter()
            .find(|o| o["tag"] == tag)
            .unwrap_or_else(|| panic!("SingBox outbound for {tag}"));
        assert_eq!(ob["transport"]["type"], "http", "SingBox: {tag}");
        assert_eq!(ob["transport"]["path"], "/", "SingBox: {tag}");
        assert!(
            ob["transport"].get("host").is_none(),
            "SingBox empty Host must stay blank (no transport.host): {tag}"
        );
    }

    // --- ClashMeta / Stash / Clash: `http-opts.headers` carries no Host
    // (absent, or the stored empty object — the stored headers were `{}`).
    // Classic Clash has a TCP+HTTP arm only for VMess (no VLESS builder,
    // and its Trojan builder has no TCP arm), so only VMess is checked
    // there; ClashMeta and Stash cover all three protocols.
    for (flag, expected) in [
        (
            ClientProtocolFlag::ClashMeta,
            [
                "LOON-VMess-NoHost",
                "LOON-VLESS-NoHost",
                "LOON-Trojan-NoHost",
            ]
            .as_slice(),
        ),
        (
            ClientProtocolFlag::Stash,
            [
                "LOON-VMess-NoHost",
                "LOON-VLESS-NoHost",
                "LOON-Trojan-NoHost",
            ]
            .as_slice(),
        ),
        (ClientProtocolFlag::Clash, ["LOON-VMess-NoHost"].as_slice()),
    ] {
        let sub = render_subscription_structured(&user, nodes.clone(), flag).unwrap();
        let yaml: Value = serde_saphyr::from_str(&sub.body).expect("valid YAML");
        let proxies = yaml["proxies"].as_array().unwrap();
        for name in expected {
            let proxy = proxies
                .iter()
                .find(|p| p["name"] == *name)
                .unwrap_or_else(|| panic!("{flag:?} proxy for {name}"));
            assert!(
                proxy["http-opts"]["headers"].get("Host").is_none(),
                "{flag:?} empty Host must stay blank (no Host in http-opts.headers): {name}"
            );
        }
    }

    // --- General Trojan: no `host` param when blank.
    let gen_sub =
        render_subscription_structured(&user, nodes, ClientProtocolFlag::General).unwrap();
    let gen_decoded = String::from_utf8(BASE64_STD.decode(gen_sub.body.trim()).unwrap()).unwrap();
    let tr_line = gen_decoded
        .lines()
        .find(|l| l.contains("LOON-Trojan-NoHost"))
        .expect("General Trojan line");
    let tr_url = Url::parse(tr_line).expect("valid General trojan URI");
    let tr_q: std::collections::HashMap<_, _> = tr_url.query_pairs().into_owned().collect();
    assert!(
        !tr_q.contains_key("host"),
        "General Trojan empty Host must stay blank (no host param): {tr_line}"
    );
}

#[test]
fn test_22_tcp_camo_host_edge_shapes() {
    // Edge shapes for the TCP+HTTP camouflage Host (blank stays blank):
    // empty string, whitespace-only, empty array, empty-first-element
    // array (I2-M2: the first non-empty element wins), IPv6 server
    // host (no server address is ever emitted), configured-array
    // preservation, and the QX TLS-SNI behaviour (blank Host keeps the
    // SNI; configured Host > SNI).
    let mut user = sample_user();
    user.show_info_to_server = false;

    let camo_with_host = |tls: i64, host: Value| {
        json!({
            "tls": tls,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/"],
                        "method": "GET",
                        "headers": { "Host": host },
                        "version": "1.1"
                    }
                }
            }
        })
    };
    let node = |id: i64, name: &str, node_type: &str, host: &str, settings: Value| NodeConfig {
        id,
        name: name.to_string(),
        node_type: node_type.to_string(),
        host: host.to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: settings,
    };

    // --- Empty-string / whitespace / empty-array Host all stay blank
    // (General VLESS emits no `host` query param).
    for (label, host_val) in [
        ("empty-string", json!("")),
        ("whitespace", json!("   ")),
        ("empty-array", json!([""])),
        ("whitespace-array", json!(["  "])),
    ] {
        let nodes = vec![node(
            910,
            "EDGE-VLESS",
            "vless",
            "edge.xboard.test",
            camo_with_host(0, host_val),
        )];
        let r#gen =
            render_subscription_structured(&user, nodes, ClientProtocolFlag::General).unwrap();
        let decoded = String::from_utf8(BASE64_STD.decode(r#gen.body.trim()).unwrap()).unwrap();
        let line = decoded
            .lines()
            .find(|l| l.contains("EDGE-VLESS"))
            .unwrap_or_else(|| panic!("General VLESS line for {label}"));
        let url = Url::parse(line).expect("valid General vless URI");
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert!(
            !q.contains_key("host"),
            "General VLESS {label} Host must stay blank (no host param): {line}"
        );
        assert!(
            !line.contains("www.example.com"),
            "General VLESS {label}: {line}"
        );
    }

    // --- Empty-first-element array keeps the configured Host (I2-M2).
    let nodes = vec![node(
        911,
        "EDGE-VLESS-Arr",
        "vless",
        "edge.xboard.test",
        camo_with_host(0, json!(["", "real.example.com"])),
    )];
    let r#gen =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::General).unwrap();
    let decoded = String::from_utf8(BASE64_STD.decode(r#gen.body.trim()).unwrap()).unwrap();
    let line = decoded
        .lines()
        .find(|l| l.contains("EDGE-VLESS-Arr"))
        .expect("General VLESS array line");
    let url = Url::parse(line).expect("valid General vless URI");
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(
        q.get("host").map(String::as_str),
        Some("real.example.com"),
        "General VLESS empty-first array must keep the configured Host: {line}"
    );
    // SingBox keeps the same array verbatim in `transport.host`.
    let sb = render_subscription_structured(&user, nodes, ClientProtocolFlag::SingBox).unwrap();
    let sb_json: Value = serde_json::from_str(&sb.body).unwrap();
    let ob = sb_json["outbounds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["tag"] == "EDGE-VLESS-Arr")
        .expect("SingBox outbound");
    assert_eq!(
        ob["transport"]["host"],
        json!(["", "real.example.com"]),
        "SingBox empty-first array must keep the configured Host verbatim"
    );

    // --- IPv6 server host: blank stays blank — the server address is
    // never emitted as Host (not even bracketed).
    let nodes = vec![node(
        912,
        "EDGE-V6",
        "vless",
        "2001:db8::1",
        json!({
            "tls": 0,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/"],
                        "method": "GET",
                        "headers": {},
                        "version": "1.1"
                    }
                }
            }
        }),
    )];
    let r#gen =
        render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::General).unwrap();
    let decoded = String::from_utf8(BASE64_STD.decode(r#gen.body.trim()).unwrap()).unwrap();
    let line = decoded
        .lines()
        .find(|l| l.contains("EDGE-V6"))
        .expect("General IPv6 line");
    let url = Url::parse(line).expect("valid General vless URI");
    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert!(
        !q.contains_key("host"),
        "General IPv6 blank Host must stay blank: {line}"
    );
    let cm = render_subscription_structured(&user, nodes, ClientProtocolFlag::ClashMeta).unwrap();
    let yaml: Value = serde_saphyr::from_str(&cm.body).expect("valid YAML");
    let proxy = yaml["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "EDGE-V6")
        .expect("ClashMeta IPv6 proxy");
    assert!(
        proxy["http-opts"]["headers"]
            .as_object()
            .is_some_and(|o| o.is_empty()),
        "ClashMeta IPv6 blank Host must stay blank (empty headers)"
    );

    // --- QX TLS-SNI behaviour: blank Host + distinct SNI keeps the
    // SNI in `tls-host` (Trojan) / `obfs-host` (VMess). There is no
    // server-address fallback, so the SNI is never displaced.
    let tls_camo = |server_name: &str| {
        json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/"],
                        "method": "GET",
                        "headers": {},
                        "version": "1.1"
                    }
                }
            },
            "tls_settings": {
                "server_name": server_name,
                "allow_insecure": false
            }
        })
    };
    let nodes = vec![
        node(
            914,
            "QX-Trojan-SNI",
            "trojan",
            "tr-sni.xboard.test",
            tls_camo("sni.example.com"),
        ),
        node(
            915,
            "QX-VMess-SNI",
            "vmess",
            "vm-sni.xboard.test",
            tls_camo("sni.example.com"),
        ),
    ];
    let qx = render_subscription_structured(&user, nodes, ClientProtocolFlag::QuantumultX).unwrap();
    let qx_decoded = String::from_utf8(BASE64_STD.decode(qx.body.trim()).unwrap()).unwrap();
    let tr_line = qx_decoded
        .lines()
        .find(|l| l.contains("QX-Trojan-SNI"))
        .expect("QX Trojan SNI line");
    assert!(
        tr_line.contains("tls-host=sni.example.com"),
        "QX TLS Trojan blank Host must keep the SNI in tls-host: {tr_line}"
    );
    assert!(
        !tr_line.contains("tls-host=tr-sni.xboard.test"),
        "QX TLS Trojan must not present the server address as SNI: {tr_line}"
    );
    let vm_line = qx_decoded
        .lines()
        .find(|l| l.contains("QX-VMess-SNI"))
        .expect("QX VMess SNI line");
    assert!(
        vm_line.contains("obfs-host=sni.example.com"),
        "QX TLS VMess blank Host must keep the SNI in obfs-host: {vm_line}"
    );
}

/// Real ECHConfigList (public_name `qq.com`, config_id 0x2a) built per
/// `crates/core/src/crypto/ech.rs` layout, standard base64 with padding.
/// Contains a `+`, so it also pins the query percent-encoding round-trip
/// (`%2B` on the wire, `+` after parsing).
const ECH_CONFIG_B64: &str =
    "AD3+DQA5KgAgACAAAQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHwAIAAEAAQABAAMABnFxLmNvbQAA";

fn ech_pem() -> String {
    format!(
        "-----BEGIN ECH CONFIGS-----\n{}\n{}\n-----END ECH CONFIGS-----",
        &ECH_CONFIG_B64[..64],
        &ECH_CONFIG_B64[64..]
    )
}

#[test]
fn test_20_shadowrocket_and_general_ech_params() {
    // ECH gap: node storage carries `tls.ech` (hy2) / `tls_settings.ech`
    // (VLESS/Trojan) but the Shadowrocket and General URI builders dropped
    // it entirely, so the client's TLS page showed no ECH. Verified wire
    // form: `ech=<base64 ECHConfigList>` — official Hysteria2 URI scheme
    // for hy2; same param generated/parsed by 3x-ui for VLESS/Trojan share
    // links and listed by the Chute import manual for every TLS query link.
    // Only the config list is emitted: no private key, no invented
    // public_name (qq.com is encoded inside the config itself).
    let user = sample_user();
    let ech_pem = ech_pem();
    let nodes = vec![
        NodeConfig {
            id: 801,
            name: "SR-Hy2-ECH".to_string(),
            node_type: "hysteria".to_string(),
            host: "sr-hy2-ech.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "version": 2,
                "tls": {
                    "server_name": "qq.com",
                    "allow_insecure": false,
                    "alpn": ["h2", "http/1.1"],
                    "ech": { "enabled": true, "config": ech_pem }
                }
            }),
        },
        NodeConfig {
            id: 802,
            name: "SR-Hy2-NoECH".to_string(),
            node_type: "hysteria".to_string(),
            host: "sr-hy2-noech.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "version": 2,
                "tls": {
                    "server_name": "qq.com",
                    "allow_insecure": false,
                    "ech": { "enabled": false }
                }
            }),
        },
        NodeConfig {
            id: 803,
            name: "SR-VLESS-ECH".to_string(),
            node_type: "vless".to_string(),
            host: "sr-vless-ech.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "tls_settings": {
                    "server_name": "sr-vless-ech.xboard.test",
                    "allow_insecure": false,
                    "ech": { "enabled": true, "config": ech_pem }
                }
            }),
        },
        NodeConfig {
            id: 804,
            name: "SR-VLESS-Reality".to_string(),
            node_type: "vless".to_string(),
            host: "sr-vless-reality.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 2,
                "network": "tcp",
                "flow": "xtls-rprx-vision",
                "tls_settings": {
                    "server_name": "sr-vless-reality.xboard.test",
                    "ech": { "enabled": true, "config": ech_pem }
                },
                "reality_settings": {
                    "server_name": "www.microsoft.com",
                    "public_key": "SR_REALITY_PBK",
                    "short_id": "a1b2c3d4"
                }
            }),
        },
        NodeConfig {
            id: 805,
            name: "SR-Trojan-ECH".to_string(),
            node_type: "trojan".to_string(),
            host: "sr-trojan-ech.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "tls_settings": {
                    "server_name": "sr-trojan-ech.xboard.test",
                    "allow_insecure": false,
                    "ech": { "enabled": true, "config": ech_pem }
                }
            }),
        },
        NodeConfig {
            id: 806,
            name: "SR-Trojan-NoECH".to_string(),
            node_type: "trojan".to_string(),
            host: "sr-trojan-noech.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "tls_settings": {
                    "server_name": "sr-trojan-noech.xboard.test",
                    "allow_insecure": false
                }
            }),
        },
    ];

    let query_map = |line: &str| -> std::collections::HashMap<String, String> {
        let url = Url::parse(line).expect("valid URI");
        url.query_pairs().into_owned().collect()
    };
    // The emitted value must decode to a genuine ECHConfigList (version
    // 0xfe0d) whose embedded public_name is qq.com — proving the config
    // itself carries the name and no separate public_name was invented.
    let assert_ech_value = |q: &std::collections::HashMap<String, String>| {
        let ech = q.get("ech").expect("ech param present");
        assert_eq!(ech, ECH_CONFIG_B64);
        let decoded = BASE64_STD.decode(ech).expect("ech is valid base64");
        assert_eq!(&decoded[2..4], &[0xfe, 0x0d], "ECHConfig version");
        assert!(
            decoded.windows(6).any(|w| w == b"qq.com"),
            "public_name qq.com embedded in the config list"
        );
    };

    // Versioned UAs: the node filter drops hy2 for unversioned/old clients
    // (Shadowrocket < 1993, v2rayN < 6.31), so render through the same UAs
    // the other protocol tests use.
    for ua in ["Shadowrocket/2650", "v2rayN/6.45"] {
        let (_ct, _headers, body) = render_subscription(&user, nodes.clone(), ua).unwrap();
        // Both UAs get a base64 subscription body (Shadowrocket always;
        // v2rayN's General list too).
        let body = String::from_utf8(BASE64_STD.decode(body.trim()).unwrap()).unwrap();

        let hy2_ech = body
            .lines()
            .find(|l| l.starts_with("hysteria2://") && l.contains("sr-hy2-ech.xboard.test"))
            .expect("hy2 ECH line");
        // QUIC protocols emit ECH (Aerion core supports server ECH)
        // and ALPN is forced to h3 for QUIC.
        assert_ech_value(&query_map(hy2_ech));
        assert_eq!(
            query_map(hy2_ech).get("alpn").map(String::as_str),
            Some("h3"),
            "hy2 alpn must be h3: {hy2_ech}"
        );
        assert!(
            !hy2_ech.contains("BEGIN ECH"),
            "subscription must never carry PEM markers or the private key: {hy2_ech}"
        );
        assert!(!hy2_ech.contains("ECH KEYS"), "no private key: {hy2_ech}");

        let hy2_noech = body
            .lines()
            .find(|l| l.starts_with("hysteria2://") && l.contains("sr-hy2-noech.xboard.test"))
            .expect("hy2 no-ECH line");
        assert!(
            !query_map(hy2_noech).contains_key("ech"),
            "disabled ECH must emit no ech param: {hy2_noech}"
        );

        let vless_ech = body
            .lines()
            .find(|l| l.starts_with("vless://") && l.contains("SR-VLESS-ECH"))
            .expect("vless ECH line");
        assert_ech_value(&query_map(vless_ech));

        let vless_reality = body
            .lines()
            .find(|l| l.starts_with("vless://") && l.contains("SR-VLESS-Reality"))
            .expect("vless reality line");
        assert!(
            !query_map(vless_reality).contains_key("ech"),
            "REALITY takes no ECH: {vless_reality}"
        );

        let trojan_ech = body
            .lines()
            .find(|l| l.starts_with("trojan://") && l.contains("sr-trojan-ech.xboard.test"))
            .expect("trojan ECH line");
        assert_ech_value(&query_map(trojan_ech));

        let trojan_noech = body
            .lines()
            .find(|l| l.starts_with("trojan://") && l.contains("sr-trojan-noech.xboard.test"))
            .expect("trojan no-ECH line");
        assert!(
            !query_map(trojan_noech).contains_key("ech"),
            "node without ECH must emit no ech param: {trojan_noech}"
        );
    }
}

#[test]
fn test_23_stash_and_clash_trojan_tcp_http_host() {
    // F-M2 / F-M3: a TCP+HTTP Trojan must carry its camouflage Host through
    // Stash and Classic Clash as `network: http` + `http-opts` (path + Host
    // header). Before the fix Stash dropped the Host silently (path-only
    // `http-opts`, breaking 免流) and Classic Clash had no TCP arm at all
    // (fell through to bare `network: tcp` with no `http-opts`).
    let mut user = sample_user();
    user.show_info_to_server = false;

    let tcp_http_settings = |host: Option<&str>| {
        let headers = match host {
            Some(h) => json!({ "Host": [h] }),
            // Same stored shape as test_21: `"headers": {}` — no Host key.
            None => json!({}),
        };
        json!({
            "tls": 1,
            "network": "tcp",
            "network_settings": {
                "header": {
                    "type": "http",
                    "request": {
                        "path": ["/camouflage"],
                        "headers": headers
                    }
                }
            },
            "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
        })
    };
    let nodes = vec![
        NodeConfig {
            id: 1001,
            name: "TCP-HTTP-Trojan-Host".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-host.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings(Some("camouflage.example.com")),
        },
        NodeConfig {
            id: 1002,
            name: "TCP-HTTP-Trojan-NoHost".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-nohost.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings(None),
        },
        // Control: plain TCP (header type "none") must stay plain TCP.
        NodeConfig {
            id: 1003,
            name: "TCP-Plain-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-plain.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: json!({
                "tls": 1,
                "network": "tcp",
                "network_settings": { "header": { "type": "none" } },
                "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
            }),
        },
    ];

    for flag in [ClientProtocolFlag::Stash, ClientProtocolFlag::Clash] {
        let sub = render_subscription_structured(&user, nodes.clone(), flag).unwrap();
        let yaml: Value = serde_saphyr::from_str(&sub.body).expect("valid YAML");
        let proxies = yaml["proxies"].as_array().unwrap();

        let with_host = proxies
            .iter()
            .find(|p| p["name"] == "TCP-HTTP-Trojan-Host")
            .unwrap_or_else(|| panic!("{flag:?} proxy for TCP-HTTP-Trojan-Host"));
        assert_eq!(with_host["network"], "http", "{flag:?}: {with_host}");
        assert_eq!(with_host["http-opts"]["path"][0], "/camouflage");
        assert_eq!(
            with_host["http-opts"]["headers"]["Host"][0], "camouflage.example.com",
            "{flag:?} configured Host must reach http-opts.headers.Host"
        );

        let no_host = proxies
            .iter()
            .find(|p| p["name"] == "TCP-HTTP-Trojan-NoHost")
            .unwrap_or_else(|| panic!("{flag:?} proxy for TCP-HTTP-Trojan-NoHost"));
        assert_eq!(no_host["network"], "http", "{flag:?}: {no_host}");
        assert_eq!(no_host["http-opts"]["path"][0], "/camouflage");
        assert!(
            no_host["http-opts"]["headers"].get("Host").is_none(),
            "{flag:?} blank Host must stay blank (no Host in http-opts.headers): {no_host}"
        );

        let plain = proxies
            .iter()
            .find(|p| p["name"] == "TCP-Plain-Trojan")
            .unwrap_or_else(|| panic!("{flag:?} proxy for TCP-Plain-Trojan"));
        assert_eq!(plain["network"], "tcp", "{flag:?}: {plain}");
        assert!(
            plain.get("http-opts").is_none(),
            "{flag:?} plain TCP must gain no http-opts: {plain}"
        );
    }
}

#[test]
fn test_24_surge_surfboard_exclude_tcp_http_vmess_trojan() {
    // F-M1: Surge/Surfboard have no verified TCP+HTTP syntax for VMess or
    // Trojan, so such nodes are EXCLUDED from both outputs (a missing node
    // is diagnosable, a broken bare line is not). WS and plain-TCP nodes
    // still render. Both levels are checked: the lib.rs compatibility gate
    // (structured render) and the builders themselves (direct render).
    let mut user = sample_user();
    user.show_info_to_server = false;

    let tcp_http_settings = json!({
        "tls": 1,
        "network": "tcp",
        "network_settings": {
            "header": {
                "type": "http",
                "request": {
                    "path": ["/camouflage"],
                    "headers": { "Host": ["camouflage.example.com"] }
                }
            }
        },
        "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
    });
    let ws_settings = json!({
        "tls": 1,
        "network": "ws",
        "network_settings": {
            "path": "/ws",
            "headers": { "Host": "ws.example.com" }
        },
        "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
    });
    let plain_tcp_settings = json!({
        "tls": 1,
        "network": "tcp",
        "network_settings": { "header": { "type": "none" } },
        "tls_settings": { "server_name": "tls.example.com", "allow_insecure": false }
    });
    let nodes = vec![
        NodeConfig {
            id: 1101,
            name: "TCP-HTTP-VMess".to_string(),
            node_type: "vmess".to_string(),
            host: "vm-tcphttp.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings.clone(),
        },
        NodeConfig {
            id: 1102,
            name: "TCP-HTTP-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-tcphttp.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: tcp_http_settings.clone(),
        },
        NodeConfig {
            id: 1103,
            name: "WS-VMess".to_string(),
            node_type: "vmess".to_string(),
            host: "vm-ws.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: ws_settings.clone(),
        },
        NodeConfig {
            id: 1104,
            name: "WS-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-ws.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: ws_settings.clone(),
        },
        NodeConfig {
            id: 1105,
            name: "TCP-Plain-VMess".to_string(),
            node_type: "vmess".to_string(),
            host: "vm-plain.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: plain_tcp_settings.clone(),
        },
        NodeConfig {
            id: 1106,
            name: "TCP-Plain-Trojan".to_string(),
            node_type: "trojan".to_string(),
            host: "tr-plain.xboard.test".to_string(),
            port: 443,
            ports: None,
            password: None,
            created_at: 1_700_000_000,
            tags: vec![],
            protocol_settings: plain_tcp_settings.clone(),
        },
    ];

    // Structured render (lib.rs gate) and direct render (builder-level
    // exclusion) must agree: no TCP+HTTP node anywhere, WS + plain TCP kept.
    let bodies = [
        (
            "Surge-structured",
            render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Surge)
                .unwrap()
                .body,
        ),
        (
            "Surfboard-structured",
            render_subscription_structured(&user, nodes.clone(), ClientProtocolFlag::Surfboard)
                .unwrap()
                .body,
        ),
        (
            "Surge-direct",
            xboard_protocols::surge::render_surge(&user, &nodes)
                .unwrap()
                .body,
        ),
        (
            "Surfboard-direct",
            xboard_protocols::surfboard::render_surfboard(&user, &nodes)
                .unwrap()
                .body,
        ),
    ];
    for (label, body) in bodies {
        for excluded in ["TCP-HTTP-VMess", "TCP-HTTP-Trojan"] {
            assert!(
                !body.contains(excluded),
                "{label}: TCP+HTTP node {excluded} must be excluded entirely (no proxy line, no group entry)"
            );
        }
        for kept in [
            "WS-VMess",
            "WS-Trojan",
            "TCP-Plain-VMess",
            "TCP-Plain-Trojan",
        ] {
            assert!(body.contains(kept), "{label}: {kept} must still render");
        }
        // Exactly the 4 kept nodes render as proxy lines — no blank line
        // left behind by the exclusion, no extra line either.
        let proxy_lines = body
            .lines()
            .filter(|l| {
                l.contains("= vmess")
                    || l.contains("=vmess")
                    || l.contains("= trojan")
                    || l.contains("=trojan")
            })
            .count();
        // R8: structured path adds a reject-count virtual node
        // (compatibility exclusions counted); direct render does not.
        let expected = if label.contains("structured") { 5 } else { 4 };
        assert_eq!(
            proxy_lines, expected,
            "{label}: kept nodes (+reject node on structured path)"
        );
    }
}

#[test]
fn anytls_multiplex_subscription_on_and_off() {
    // Round-4 T2 (E4-M1): the panel `multiplex` switch on AnyTLS is
    // server-side only (RsNode stream cap). Subscriptions must NEVER
    // carry mihomo `smux` (sing-mux wrapper = wire-protocol change,
    // node breaks) or sing-box `multiplex` (no such field on a real
    // AnyTLS outbound) -- on, off, or absent alike.
    let user = sample_user();
    let node = |settings: Value| NodeConfig {
        id: 99,
        name: "AnyTLS-Mux".to_string(),
        node_type: "anytls".to_string(),
        host: "anytls.xboard.test".to_string(),
        port: 443,
        ports: None,
        password: None,
        created_at: 1_700_000_000,
        tags: vec![],
        protocol_settings: settings,
    };
    let on = json!({
        "tls": {"server_name": "anytls-sni.xboard.test", "allow_insecure": false},
        "multiplex": {
            "enabled": true,
            "protocol": "yamux",
            "max_connections": 2,
            "min_streams": 4,
            "max_streams": 16,
            "padding": true,
            "brutal": {"enabled": false, "up_mbps": 0, "down_mbps": 0}
        }
    });
    let off = json!({
        "tls": {"server_name": "anytls-sni.xboard.test", "allow_insecure": false},
        "multiplex": {"enabled": false, "protocol": "yamux", "max_streams": 16}
    });
    let absent = json!({
        "tls": {"server_name": "anytls-sni.xboard.test", "allow_insecure": false}
    });

    // Mihomo (Clash.Meta): node renders, never with smux.
    for settings in [on.clone(), off.clone(), absent.clone()] {
        let (_, _, body) =
            render_subscription(&user, vec![node(settings)], "Clash.Meta/v1.19.10").unwrap();
        let parsed: Value = serde_saphyr::from_str(&body).unwrap();
        assert_eq!(parsed["proxies"][0]["type"], "anytls");
        assert!(
            parsed["proxies"][0].get("smux").is_none(),
            "mihomo anytls must never carry smux (round-4 T2)"
        );
    }

    // sing-box: node renders, never with multiplex.
    for settings in [on, off, absent] {
        let (_, _, body) =
            render_subscription(&user, vec![node(settings)], "SFA/1.2 sing-box 1.13.0").unwrap();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        let outbound = parsed["outbounds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["type"] == "anytls")
            .expect("anytls outbound");
        assert!(
            outbound.get("multiplex").is_none(),
            "sing-box anytls must never carry multiplex (round-4 T2)"
        );
    }
}
