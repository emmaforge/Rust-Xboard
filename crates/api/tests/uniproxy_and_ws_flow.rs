use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::types::Json;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as TungsteniteMsg;
use tower::ServiceExt;
use uuid::Uuid;
use xboard_api::build_router;
use xboard_api::state::AppState;
use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
use xboard_core::crypto::constant_time_eq_str;
use xboard_core::error::AppResult;
use xboard_core::models::{Server, ServerMachine, ServerType};
use xboard_core::services::device::{DeviceStateService, InMemoryDeviceStore};
use xboard_core::services::node_registry::NodeRegistry;
use xboard_core::services::server::{
    MachineStatusReport, NodeAvailableUser, NodeRouteItem, ServerNodeService, ServerNodeStore,
    UserTrafficDelta,
};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// =============================================================================
// In-Memory Server Node & Auth Test Backend
// =============================================================================

struct NodeTestBackend {
    settings_db: Mutex<HashMap<String, Option<String>>>,
    settings_cache: Mutex<Option<HashMap<String, String>>>,
    kv_cache: DashMap<String, Value>,
    servers: Vec<Server>,
    machines: Vec<ServerMachine>,
    routes: Vec<NodeRouteItem>,
    users: Mutex<Vec<(NodeAvailableUser, i64, i64, i64)>>, // (user, u, d, transfer_enable)
    server_traffic: DashMap<i64, (i64, i64)>,
    traffic_dedup: DashMap<(i64, String), ()>,
    fetch_users_calls: std::sync::atomic::AtomicUsize,
}

impl SettingStore for NodeTestBackend {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async move { Ok(self.settings_cache.lock().await.clone()) })
    }

    fn save_to_cache(&self, raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        let cloned = raw.clone();
        Box::pin(async move {
            *self.settings_cache.lock().await = Some(cloned);
            Ok(())
        })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move {
            *self.settings_cache.lock().await = None;
            Ok(())
        })
    }

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move { Ok(self.settings_db.lock().await.clone()) })
    }

    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            let mut db = self.settings_db.lock().await;
            for (k, v) in owned {
                db.insert(k, v);
            }
            Ok(())
        })
    }

    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = name.to_ascii_lowercase();
        Box::pin(async move {
            self.settings_db.lock().await.remove(&key);
            Ok(())
        })
    }
}

impl AuthRepository for NodeTestBackend {
    fn find_user_by_id(
        &self,
        _user_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async { Ok(None) })
    }

    fn find_user_by_sanctum_hash(
        &self,
        _token_sha256_hex: &str,
    ) -> BoxFuture<'_, AppResult<Option<AuthenticatedUser>>> {
        Box::pin(async { Ok(None) })
    }

    fn get_server_token(&self) -> BoxFuture<'_, AppResult<Option<String>>> {
        Box::pin(async { Ok(Some("secret-node-token-2026".to_string())) })
    }

    fn find_server(
        &self,
        node_id_or_code: &str,
        node_type: Option<ServerType>,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let parsed_id = node_id_or_code.parse::<i64>().ok();
        let found = self
            .servers
            .iter()
            .filter(|s| node_type.is_none_or(|nt| s.server_type == nt.as_str()))
            .find(|s| s.code.as_deref() == Some(node_id_or_code) || parsed_id == Some(s.id))
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn find_machine(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Option<ServerMachine>>> {
        let found = self.machines.iter().find(|m| m.id == machine_id).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn find_machine_node(
        &self,
        machine_id: i64,
        node_id: i64,
    ) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let found = self
            .servers
            .iter()
            .find(|s| s.id == node_id && s.machine_id == Some(machine_id))
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn touch_machine_seen(&self, _machine_id: i64) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

impl ServerNodeStore for NodeTestBackend {
    fn find_server_by_id(&self, node_id: i64) -> BoxFuture<'_, AppResult<Option<Server>>> {
        let found = self.servers.iter().find(|s| s.id == node_id).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn list_servers_by_group(&self, _group_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let all = self.servers.clone();
        Box::pin(async move { Ok(all) })
    }

    fn list_machine_nodes(&self, machine_id: i64) -> BoxFuture<'_, AppResult<Vec<Server>>> {
        let list = self
            .servers
            .iter()
            .filter(|s| s.machine_id == Some(machine_id) && s.enabled.unwrap_or(true))
            .cloned()
            .collect();
        Box::pin(async move { Ok(list) })
    }

    fn authenticate_machine<'a>(
        &'a self,
        machine_id: i64,
        token: &'a str,
    ) -> BoxFuture<'a, AppResult<Option<ServerMachine>>> {
        let found = self
            .machines
            .iter()
            .find(|m| m.id == machine_id && m.is_active && constant_time_eq_str(token, &m.token))
            .cloned();
        Box::pin(async move { Ok(found) })
    }

    fn fetch_routes(&self, route_ids: &[i64]) -> BoxFuture<'_, AppResult<Vec<NodeRouteItem>>> {
        let list = self
            .routes
            .iter()
            .filter(|r| route_ids.contains(&r.id))
            .cloned()
            .collect();
        Box::pin(async move { Ok(list) })
    }

    fn fetch_available_users(
        &self,
        _group_ids: &[i64],
    ) -> BoxFuture<'_, AppResult<Vec<NodeAvailableUser>>> {
        self.fetch_users_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            let guard = self.users.lock().await;
            Ok(guard
                .iter()
                .filter(|(_, u, d, quota)| u + d < *quota)
                .map(|(usr, _, _, _)| usr.clone())
                .collect())
        })
    }

    fn commit_traffic_batch<'a>(
        &'a self,
        node: &'a Server,
        _rate_bps: i64,
        raw_total_u: i64,
        raw_total_d: i64,
        deltas: &'a [UserTrafficDelta],
        _day_start_utc: DateTime<Utc>,
        batch_id: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<bool>> {
        Box::pin(async move {
            let node_groups = xboard_core::services::server::extract_server_group_ids(node);
            if node_groups.is_empty() || deltas.is_empty() {
                return Ok(false);
            }
            if let Some(bid) = xboard_core::services::server::normalize_traffic_batch_id(batch_id)
                && self.traffic_dedup.insert((node.id, bid), ()).is_some()
            {
                return Ok(false);
            }
            let mut guard = self.users.lock().await;
            for delta in deltas {
                if let Some((_, u, d, _)) = guard
                    .iter_mut()
                    .find(|(usr, _, _, _)| usr.id == delta.user_id)
                {
                    *u += delta.charged_u;
                    *d += delta.charged_d;
                }
            }
            let mut srv_entry = self.server_traffic.entry(node.id).or_insert((0, 0));
            srv_entry.0 += raw_total_u;
            srv_entry.1 += raw_total_d;
            Ok(true)
        })
    }

    fn set_cache_json<'a>(
        &'a self,
        key: &'a str,
        val: &'a Value,
        _ttl_secs: u64,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.kv_cache.insert(key.to_string(), val.clone());
        Box::pin(async { Ok(()) })
    }

    fn save_machine_status<'a>(
        &'a self,
        machine_id: i64,
        load_status: &'a Value,
        _cpu_bps: i32,
        _report: &'a MachineStatusReport,
    ) -> BoxFuture<'a, AppResult<()>> {
        self.kv_cache
            .insert(format!("machine_load:{machine_id}"), load_status.clone());
        Box::pin(async { Ok(()) })
    }
}

fn setup_node_router() -> (Router, Arc<NodeTestBackend>) {
    let now = Utc::now();
    let node_1 = Server {
        id: 1,
        server_type: "vless".to_string(),
        code: Some("hk-vless".to_string()),
        parent_id: None,
        machine_id: None,
        group_ids: Json(vec![json!(1)]),
        route_ids: Json(vec![5]),
        name: "HK VLESS Reality".to_string(),
        rate_bps: 15_000, // 1.50x multiplier
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 0,
        d: 0,
        tags: Json(vec!["HK".to_string()]),
        excludes: None,
        ips: None,
        host: "hk.example.com".to_string(),
        port: "443".to_string(),
        server_port: 443,
        protocol_settings: Json(json!({
            "tls": 2,
            "flow": "xtls-rprx-vision",
            "reality_settings": {
                "server_name": "www.microsoft.com",
                "public_key": "pub_key_demo",
                "private_key": "priv_key_demo",
                "short_id": "a1b2"
            }
        })),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(1),
        config_version: 1,
        created_at: now,
        updated_at: now,
    };

    let node_2 = Server {
        id: 2,
        server_type: "hysteria".to_string(),
        code: Some("jp-hy2".to_string()),
        parent_id: None,
        machine_id: Some(3),
        group_ids: Json(vec![json!("1")]),
        route_ids: Json(vec![]),
        name: "JP Hysteria2".to_string(),
        rate_bps: 10_000,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 0,
        d: 0,
        tags: Json(vec!["JP".to_string()]),
        excludes: None,
        ips: None,
        host: "jp.example.com".to_string(),
        port: "20000-30000".to_string(),
        server_port: 20443,
        protocol_settings: Json(json!({
            "version": 2,
            "bandwidth": { "up": 200, "down": 1000 },
            "obfs": { "open": true, "type": "salamander", "password": "salamander-pass" },
            "tls": { "server_name": "jp.example.com", "allow_insecure": false }
        })),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(2),
        config_version: 1,
        created_at: now,
        updated_at: now,
    };

    let machine_3 = ServerMachine {
        id: 3,
        name: "Tokyo Baremetal".to_string(),
        token: "machine-3-secret-token".to_string(),
        notes: None,
        is_active: true,
        last_seen_at: None,
        load_status: None,
        created_at: now,
        updated_at: now,
    };

    let user_101 = NodeAvailableUser {
        id: 101,
        uuid: Uuid::new_v4(),
        speed_limit: Some(500),
        device_limit: Some(3),
        near_quota: false,
    };

    // R-L2: the handshake `ws_url` is derived from the operator-configured
    // `app_url`, never from the request's Host / X-Forwarded-Proto.
    let mut settings_map = HashMap::new();
    settings_map.insert(
        "app_url".to_string(),
        Some("https://panel.example.com".to_string()),
    );
    let backend = Arc::new(NodeTestBackend {
        settings_db: Mutex::new(settings_map),
        settings_cache: Mutex::new(None),
        kv_cache: DashMap::new(),
        servers: vec![node_1, node_2],
        machines: vec![machine_3],
        routes: vec![NodeRouteItem {
            id: 5,
            matches: vec!["geosite:category-ads-all".to_string()],
            action: "block".to_string(),
            action_value: None,
        }],
        users: Mutex::new(vec![(user_101, 0, 0, 100 * 1_073_741_824)]),
        server_traffic: DashMap::new(),
        traffic_dedup: DashMap::new(),
        fetch_users_calls: std::sync::atomic::AtomicUsize::new(0),
    });

    let settings = SettingService::with_store(backend.clone(), Duration::from_secs(60));
    let jwt = JwtManager::new("node-integration-jwt-secret-key!", 3600).unwrap();
    let auth = AuthService::new(backend.clone(), jwt);
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let registry = NodeRegistry::new();
    let server_node = ServerNodeService::new(settings, devices, registry, backend.clone());

    let state = AppState::from_auth_only(auth).with_server_node(server_node);
    (build_router(state), backend)
}

#[tokio::test]
async fn uniproxy_etag_304_rate_push_and_alivelist_contracts_match_v2bx_and_xrayr() {
    let (app, backend) = setup_node_router();

    // 1. GET config -> raw top-level JSON (no `status`/`data` wrapper) + ETag -> 304 on If-None-Match
    let cfg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=1&node_type=vless")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_res.status(), StatusCode::OK);
    let etag = cfg_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(etag.starts_with('"') && etag.ends_with('"'));

    let cfg_json: Value =
        serde_json::from_slice(&to_bytes(cfg_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(cfg_json["protocol"], "vless");
    assert_eq!(cfg_json["server_port"], 443);
    assert_eq!(cfg_json["base_config"]["push_interval"], 60);
    assert_eq!(cfg_json["routes"][0]["id"], 5);
    assert!(cfg_json.get("status").is_none()); // Must NOT be wrapped in ApiEnvelope!

    let cfg_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=1")
                .header("if-none-match", &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_304.status(), StatusCode::NOT_MODIFIED);
    assert!(
        to_bytes(cfg_304.into_body(), 65536)
            .await
            .unwrap()
            .is_empty()
    );

    // 2. GET user -> raw `{"users": [...]}` + ETag 304
    let usr_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/user?token=secret-node-token-2026&node_id=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(usr_res.status(), StatusCode::OK);
    let usr_etag = usr_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let usr_json: Value =
        serde_json::from_slice(&to_bytes(usr_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(usr_json["users"].as_array().unwrap().len(), 1);
    assert_eq!(usr_json["users"][0]["id"], 101);

    let usr_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/user?token=secret-node-token-2026&node_id=1")
                .header("if-none-match", &usr_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(usr_304.status(), StatusCode::NOT_MODIFIED);

    // 3. GET alivelist when empty MUST return `{"alive":{}}` (JSON object, never `[]`)
    let empty_alive_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/alivelist?token=secret-node-token-2026&node_id=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let empty_alive_bytes = to_bytes(empty_alive_res.into_body(), 65536).await.unwrap();
    assert_eq!(
        std::str::from_utf8(&empty_alive_bytes).unwrap(),
        r#"{"alive":{}}"#
    );

    // 4. POST push with 1.50x rate: raw [1000, 2000] -> user charged [1500, 3000], server raw [1000, 2000]
    let push_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/server/UniProxy/push?token=secret-node-token-2026&node_id=1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"101": [1000, 2000]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(push_res.status(), StatusCode::OK);
    {
        let users = backend.users.lock().await;
        assert_eq!(users[0].1, 1500);
        assert_eq!(users[0].2, 3000);
        let srv_tot = *backend.server_traffic.get(&1).unwrap();
        assert_eq!(srv_tot, (1000, 2000));
    }

    // 5. POST alive deduplicates same IP with different source ports, and
    // dual-stack pairing counts one device's v4+v6 as one -> alivelist reports 1
    let alive_post = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/server/UniProxy/alive?token=secret-node-token-2026&node_id=1")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"101": ["203.0.113.9:51000", "203.0.113.9:51001", "[2001:db8::8]:443"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alive_post.status(), StatusCode::OK);

    let populated_alive_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/alivelist?token=secret-node-token-2026&node_id=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let populated_alive: Value = serde_json::from_slice(
        &to_bytes(populated_alive_res.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(populated_alive["alive"]["101"], 1);

    // 6. V2 handshake & machine nodes list
    let hs_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v2/server/handshake?token=secret-node-token-2026")
                .header("host", "panel.example.com")
                .header("x-forwarded-proto", "https")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let hs_json: Value =
        serde_json::from_slice(&to_bytes(hs_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(hs_json["websocket"]["enabled"], true);
    assert_eq!(hs_json["websocket"]["ws_url"], "wss://panel.example.com/ws");

    // R-L2: a forged Host / X-Forwarded-Proto must not move the URL —
    // it still comes from the configured `app_url`.
    let forged_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v2/server/handshake?token=secret-node-token-2026")
                .header("host", "evil.example.com")
                .header("x-forwarded-proto", "http")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let forged_json: Value =
        serde_json::from_slice(&to_bytes(forged_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(forged_json["websocket"]["enabled"], true);
    assert_eq!(
        forged_json["websocket"]["ws_url"],
        "wss://panel.example.com/ws"
    );

    let machine_nodes_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/machine/nodes")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"machine_id": 3, "token": "machine-3-secret-token"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(machine_nodes_res.status(), StatusCode::OK);
    let m_json: Value = serde_json::from_slice(
        &to_bytes(machine_nodes_res.into_body(), 65536)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(m_json["nodes"][0]["id"], 2);
    assert_eq!(m_json["nodes"][0]["type"], "hysteria");
}

#[tokio::test]
async fn live_axum_websocket_auth_full_sync_and_cross_node_device_broadcast_work() {
    let (app, _) = setup_node_router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. Connect Node #1 (single-node mode)
    let url_node1 = format!("ws://{addr}/ws?token=secret-node-token-2026&node_id=1");
    let (mut ws_node1, _) = connect_async(&url_node1).await.unwrap();

    // Expect `auth.success`, `sync.config`, `sync.users`
    let f1: Value =
        serde_json::from_str(&ws_node1.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    let f2: Value =
        serde_json::from_str(&ws_node1.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    let f3: Value =
        serde_json::from_str(&ws_node1.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    assert_eq!(f1["event"], "auth.success");
    assert_eq!(f1["data"]["node_id"], 1);
    assert_eq!(f2["event"], "sync.config");
    assert_eq!(f2["data"]["config"]["protocol"], "vless");
    assert_eq!(
        f2["data"]["config"]["base_config"]["push_interval"], 60,
        "WS sync.config must match HTTP /config base_config so Xboard-Node config hashes stay identical"
    );
    assert_eq!(f2["data"]["config"]["base_config"]["pull_interval"], 60);
    assert_eq!(f3["event"], "sync.users");
    assert_eq!(f3["data"]["users"][0]["id"], 101);

    // 2. Connect Machine #3 (multiplexing Node #2)
    let url_machine3 = format!("ws://{addr}/ws?machine_id=3&token=machine-3-secret-token");
    let (mut ws_machine3, _) = connect_async(&url_machine3).await.unwrap();

    let mf1: Value = serde_json::from_str(
        &ws_machine3
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
    )
    .unwrap();
    let mf2: Value = serde_json::from_str(
        &ws_machine3
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
    )
    .unwrap();
    let mf3: Value = serde_json::from_str(
        &ws_machine3
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mf1["event"], "auth.success");
    assert_eq!(mf1["data"]["machine_id"], 3);
    assert_eq!(mf1["data"]["node_ids"], json!([2]));
    assert_eq!(mf2["event"], "sync.config");
    assert_eq!(mf2["data"]["node_id"], 2); // Multiplexed machine socket carries `node_id`!
    assert_eq!(mf2["data"]["config"]["protocol"], "hysteria");
    assert_eq!(mf2["data"]["config"]["base_config"]["push_interval"], 60);
    assert_eq!(mf3["event"], "sync.users");
    // Round-10 B10-P2-4: full sync always ends with sync.devices
    // (empty map clears stale device counts on the node).
    let mf4: Value = serde_json::from_str(
        &ws_machine3
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mf4["event"], "sync.devices");
    assert_eq!(mf4["data"]["users"], json!({}));

    // 3. Node #1 reports active device IP -> Machine #3 receives real-time `sync.devices`!
    ws_node1
        .send(TungsteniteMsg::Text(
            r#"{"event":"report.devices","data":{"101":["198.51.100.42:12345"]}}"#.into(),
        ))
        .await
        .unwrap();

    let sync_dev_frame: Value = serde_json::from_str(
        &tokio::time::timeout(Duration::from_secs(3), ws_machine3.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sync_dev_frame["event"], "sync.devices");
    assert_eq!(sync_dev_frame["data"]["node_id"], 2);
    assert_eq!(
        sync_dev_frame["data"]["users"]["101"],
        json!(["198.51.100.42"])
    );

    // 4. H02: invalid WS token is rejected BEFORE upgrade with HTTP
    // 401 (counted by the IP-ban middleware), not a 101 + error frame.
    let bad = connect_async(format!("ws://{addr}/ws?token=bad-token&node_id=1")).await;
    match bad {
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
            assert_eq!(resp.status(), 401);
        }
        other => panic!("expected HTTP 401 for bad WS token, got {other:?}"),
    }

    server_handle.abort();
}

#[tokio::test]
async fn ws_device_sync_broadcast_is_group_scoped_and_deduplicated() {
    let now = Utc::now();
    let make_node = |id: i64, groups: Vec<Value>| Server {
        id,
        server_type: "vless".to_string(),
        code: None,
        parent_id: None,
        machine_id: None,
        group_ids: Json(groups),
        route_ids: Json(vec![]),
        name: format!("Node-{id}"),
        rate_bps: 10_000,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 0,
        d: 0,
        tags: Json(vec![]),
        excludes: None,
        ips: None,
        host: format!("n{id}.example.com"),
        port: "443".to_string(),
        server_port: 443,
        protocol_settings: Json(json!({})),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(id as i32),
        config_version: 1,
        created_at: now,
        updated_at: now,
    };

    let node1 = make_node(1, vec![json!(1)]);
    let node2 = make_node(2, vec![json!(1), json!(2)]);
    let node3_disjoint = make_node(3, vec![json!(99)]);

    let backend = Arc::new(NodeTestBackend {
        settings_db: Mutex::new(HashMap::new()),
        settings_cache: Mutex::new(None),
        kv_cache: DashMap::new(),
        servers: vec![node1.clone(), node2.clone(), node3_disjoint.clone()],
        machines: vec![],
        routes: vec![],
        users: Mutex::new(vec![(
            NodeAvailableUser {
                id: 501,
                uuid: Uuid::new_v4(),
                speed_limit: None,
                device_limit: Some(3),
                near_quota: false,
            },
            0,
            0,
            10_000_000,
        )]),
        server_traffic: DashMap::new(),
        traffic_dedup: DashMap::new(),
        fetch_users_calls: std::sync::atomic::AtomicUsize::new(0),
    });

    let settings = SettingService::with_store(backend.clone(), Duration::from_secs(60));
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    devices
        .set_devices(501, 1, &["198.51.100.77".to_string()])
        .await
        .unwrap();

    let registry = NodeRegistry::new();
    let (tx1, mut rx1) = tokio::sync::mpsc::channel(16);
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    let (tx3, mut rx3) = tokio::sync::mpsc::channel(16);
    registry.register_node(1, 1, tx1);
    registry.register_node(2, 2, tx2);
    registry.register_node(3, 3, tx3);

    let svc = ServerNodeService::new(settings, devices, registry, backend.clone());
    svc.broadcast_device_sync_for_node_groups(&node1)
        .await
        .unwrap();

    // Overlapping peers (Node 1 & Node 2) receive `sync.devices`
    let m1: Value = serde_json::from_str(&rx1.try_recv().expect("node1 frame")).unwrap();
    let m2: Value = serde_json::from_str(&rx2.try_recv().expect("node2 frame")).unwrap();
    assert_eq!(m1["event"], "sync.devices");
    assert_eq!(m2["event"], "sync.devices");
    assert_eq!(m2["data"]["users"]["501"], json!(["198.51.100.77"]));

    // Disjoint-group Node 3 (group 99) MUST NOT receive broadcasts from group 1
    assert!(
        rx3.try_recv().is_err(),
        "Disjoint-group node must not receive cross-group device broadcasts"
    );

    // Group user fetch was deduplicated across unique overlapping groups (groups 1 and 2 => 2 calls)
    assert_eq!(
        backend
            .fetch_users_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn uniproxy_traffic_push_dedup_and_empty_group_isolation() {
    let (app, backend) = setup_node_router();

    // 1. Retrying `/UniProxy/push` with the same `Idempotency-Key` MUST only charge once.
    let body_json = json!({ "101": [100, 200] }).to_string();
    let req1 = Request::builder()
        .method("POST")
        .uri("/api/v1/server/UniProxy/push?token=secret-node-token-2026&node_id=1&node_type=vless")
        .header("content-type", "application/json")
        .header("idempotency-key", "node1-batch-42")
        .body(Body::from(body_json.clone()))
        .unwrap();
    let res1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(res1.status(), StatusCode::OK);

    let req1_retry = Request::builder()
        .method("POST")
        .uri("/api/v1/server/UniProxy/push?token=secret-node-token-2026&node_id=1&node_type=vless")
        .header("content-type", "application/json")
        .header("idempotency-key", "node1-batch-42")
        .body(Body::from(body_json.clone()))
        .unwrap();
    let res1_retry = app.clone().oneshot(req1_retry).await.unwrap();
    assert_eq!(res1_retry.status(), StatusCode::OK);

    // Node 1 has rate 1.5x => 100*1.5 = 150 upload, 200*1.5 = 300 download (applied ONCE, not twice!)
    {
        let guard = backend.users.lock().await;
        assert_eq!(
            guard[0].1, 150,
            "duplicate push must not double-charge upload"
        );
        assert_eq!(
            guard[0].2, 300,
            "duplicate push must not double-charge download"
        );
    }

    // 2. A fresh `Idempotency-Key` charges cleanly a second time.
    let req2 = Request::builder()
        .method("POST")
        .uri("/api/v1/server/UniProxy/push?token=secret-node-token-2026&node_id=1&node_type=vless")
        .header("content-type", "application/json")
        .header("idempotency-key", "node1-batch-43")
        .body(Body::from(body_json))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req2).await.unwrap().status(),
        StatusCode::OK
    );
    {
        let guard = backend.users.lock().await;
        assert_eq!(guard[0].1, 300);
        assert_eq!(guard[0].2, 600);
    }

    // 3. Empty-group node MUST NOT mutate traffic, write user devices, or broadcast to peers.
    let now = Utc::now();
    let mut empty_group_node = backend.servers[0].clone();
    empty_group_node.id = 99;
    empty_group_node.group_ids = Json(vec![]);
    empty_group_node.created_at = now;

    let settings = SettingService::with_store(backend.clone(), Duration::from_secs(60));
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let registry = NodeRegistry::new();
    let (tx_peer, mut rx_peer) = tokio::sync::mpsc::channel(16);
    registry.register_node(1, 1, tx_peer);

    let svc = ServerNodeService::new(settings, devices.clone(), registry, backend.clone());
    let applied = svc
        .process_traffic_with_batch_id(
            &empty_group_node,
            &HashMap::from([("101".to_string(), json!([1000, 1000]))]),
            Some("empty-node-batch"),
        )
        .await
        .unwrap();
    assert!(!applied, "empty-group node must not commit traffic");

    let mut alive_map = std::collections::BTreeMap::new();
    alive_map.insert("101".to_string(), vec!["203.0.113.5".to_string()]);
    svc.process_alive(&empty_group_node, &alive_map)
        .await
        .unwrap();
    assert_eq!(
        devices.get_device_count(101).await.unwrap(),
        0,
        "empty-group node must not write user device presence"
    );
    assert!(
        rx_peer.try_recv().is_err(),
        "empty-group node must not broadcast sync.devices to online peer nodes"
    );
}

#[tokio::test]
async fn cached_uniproxy_pull_etag_invalidation_and_coalesced_ws_broadcast_work() {
    let (app, backend) = setup_node_router();

    // 1. Repeated /UniProxy/config & /UniProxy/user pulls hit Moka cache (0 extra store queries on 304)
    let cfg_1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_1.status(), StatusCode::OK);
    let cfg_etag = cfg_1
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let cfg_304 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=1")
                .header("if-none-match", &cfg_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cfg_304.status(), StatusCode::NOT_MODIFIED);

    // 2. Coalesced WS device broadcast collapses rapid bursts into a single peer push
    let settings = SettingService::with_store(backend.clone(), Duration::from_secs(60));
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    devices
        .set_devices(101, 1, &["203.0.113.10:443".to_string()])
        .await
        .unwrap();
    let registry = NodeRegistry::new();
    let (tx_peer, mut rx_peer) = tokio::sync::mpsc::channel(16);
    registry.register_node(1, 1, tx_peer);
    let svc = ServerNodeService::new(settings, devices, registry, backend.clone());

    for _ in 0..10 {
        svc.schedule_device_sync_broadcast(&[1]);
    }
    let first = tokio::time::timeout(Duration::from_secs(2), rx_peer.recv())
        .await
        .expect("coalesced broadcast should arrive")
        .expect("frame");
    let parsed: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(parsed["event"], "sync.devices");
    assert_eq!(parsed["data"]["users"]["101"][0], "203.0.113.10");

    // No 9 duplicate bursts immediately queued behind the single coalesced flush
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(
        rx_peer.try_recv().is_err(),
        "10 rapid triggers inside 120ms window must coalesce into 1 sync.devices broadcast"
    );
}

#[tokio::test]
async fn xboard_node_body_auth_inline_alive_and_ipv6_reality_dest_compat() {
    let (app, backend) = setup_node_router();

    // 1. POST /api/v2/server/handshake authenticates via JSON body (zero query params)
    let hs_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/handshake")
                .header("content-type", "application/json")
                .header("host", "panel.example.com")
                .header("x-forwarded-proto", "https")
                .body(Body::from(
                    r#"{"machine_id": 3, "token": "machine-3-secret-token"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hs_res.status(), StatusCode::OK);
    let hs_json: Value =
        serde_json::from_slice(&to_bytes(hs_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(hs_json["websocket"]["enabled"], true);

    // 2. POST /api/v2/server/report authenticates via JSON body + deduplicates `batch_id`
    let report_body = json!({
        "token": "secret-node-token-2026",
        "node_id": 1,
        "node_type": "vless",
        "batch_id": "v2-body-auth-batch-1",
        "traffic": { "101": [200, 400] },
        "alive": { "101": ["198.51.100.88:55555"] }
    })
    .to_string();
    for _ in 0..2 {
        let rep = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/server/report")
                    .header("content-type", "application/json")
                    .body(Body::from(report_body.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rep.status(), StatusCode::OK);
    }
    {
        let users = backend.users.lock().await;
        // 1.5x multiplier applied exactly once: [300, 600]
        assert_eq!(users[0].1, 300);
        assert_eq!(users[0].2, 600);
    }

    // 2b. An EMPTY traffic map must still refresh `last_push_at`:
    // an idle node reports every minute with no users, and the old
    // `!traffic.is_empty()` guard skipped the call entirely, so its
    // `last_push_at` went stale while `last_check_at` stayed fresh —
    // a permanent false "no push" alert for a node nobody uses.
    let empty_report = json!({
        "token": "secret-node-token-2026",
        "node_id": 1,
        "node_type": "vless",
        "traffic": {}
    })
    .to_string();
    let before = Utc::now().timestamp();
    let rep_empty = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/report")
                .header("content-type", "application/json")
                .body(Body::from(empty_report))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rep_empty.status(), StatusCode::OK);
    let pushed_at = backend
        .kv_cache
        .get("SERVER_VLESS_LAST_PUSH_AT_1")
        .and_then(|v| v.as_i64())
        .expect("empty-traffic report must refresh last_push_at");
    assert!(
        (before..=Utc::now().timestamp() + 5).contains(&pushed_at),
        "last_push_at must be fresh after an empty report, got {pushed_at}"
    );

    // 2c. The REAL wire shape of an idle node: the node's client
    // omits empty maps (`if len(traffic) > 0` in xboard-node
    // `Client.Report`), so the report carries NO `traffic` key at
    // all. That must refresh `last_push_at` too — the first version
    // of this fix only handled `"traffic": {}`, and live nodes 24/32
    // stayed stale for that reason.
    backend.kv_cache.remove("SERVER_VLESS_LAST_PUSH_AT_1");
    let no_key_report = json!({
        "token": "secret-node-token-2026",
        "node_id": 1,
        "node_type": "vless"
    })
    .to_string();
    let before = Utc::now().timestamp();
    let rep_no_key = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/report")
                .header("content-type", "application/json")
                .body(Body::from(no_key_report))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rep_no_key.status(), StatusCode::OK);
    let pushed_at = backend
        .kv_cache
        .get("SERVER_VLESS_LAST_PUSH_AT_1")
        .and_then(|v| v.as_i64())
        .expect("report without a traffic key must still refresh last_push_at");
    assert!(
        (before..=Utc::now().timestamp() + 5).contains(&pushed_at),
        "last_push_at must be fresh after a no-traffic-key report, got {pushed_at}"
    );

    // 3. POST /api/v1/server/UniProxy/alive accepts Xboard-Node inline auth metadata in JSON body
    let alive_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/server/UniProxy/alive")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"token":"secret-node-token-2026","node_id":1,"node_type":"vless","101":["203.0.113.55:443"]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(alive_res.status(), StatusCode::OK);

    let alivelist_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/alivelist?token=secret-node-token-2026&node_id=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let alivelist_json: Value =
        serde_json::from_slice(&to_bytes(alivelist_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(alivelist_json["alive"]["101"], 1);

    // 4. IPv6 REALITY dest formatting differentiates V2bX (`go-resty`) vs Xboard-Node V1 vs V2
    let now = Utc::now();
    let ipv6_node = Server {
        id: 77,
        server_type: "vless".to_string(),
        code: Some("ipv6-reality".to_string()),
        parent_id: None,
        machine_id: None,
        group_ids: Json(vec![json!(1)]),
        route_ids: Json(vec![]),
        name: "IPv6 REALITY".to_string(),
        rate_bps: 10_000,
        rate_time_enable: false,
        rate_time_ranges: None,
        transfer_enable: None,
        u: 0,
        d: 0,
        tags: Json(vec![]),
        excludes: None,
        ips: None,
        host: "ipv6.example.com".to_string(),
        port: "443".to_string(),
        server_port: 443,
        protocol_settings: Json(json!({
            "tls": 2,
            "flow": "xtls-rprx-vision-udp443",
            "reality_settings": {
                "dest": "[2001:db8::1]:8443",
                "server_port": "8443",
                "server_name": "www.microsoft.com",
                "public_key": "pub_v6",
                "private_key": "priv_v6",
                "short_id": "abcd"
            }
        })),
        custom_outbounds: None,
        custom_routes: None,
        cert_config: None,
        show: true,
        enabled: Some(true),
        sort: Some(1),
        config_version: 1,
        created_at: now,
        updated_at: now,
    };

    let v6_backend = Arc::new(NodeTestBackend {
        settings_db: Mutex::new(HashMap::new()),
        settings_cache: Mutex::new(None),
        kv_cache: DashMap::new(),
        servers: vec![ipv6_node],
        machines: vec![],
        routes: vec![],
        users: Mutex::new(vec![]),
        server_traffic: DashMap::new(),
        traffic_dedup: DashMap::new(),
        fetch_users_calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let settings = SettingService::with_store(v6_backend.clone(), Duration::from_secs(60));
    let jwt = JwtManager::new("node-integration-jwt-secret-key!", 3600).unwrap();
    let auth = AuthService::new(v6_backend.clone(), jwt);
    let devices = DeviceStateService::new(Arc::new(InMemoryDeviceStore::default()));
    let registry = NodeRegistry::new();
    let server_node = ServerNodeService::new(settings, devices, registry, v6_backend);
    let v6_app = build_router(AppState::from_auth_only(auth).with_server_node(server_node));

    // V2bX (`go-resty`) receives split bracketed IPv6 host + server_port + stripped server flow
    let v2bx_res = v6_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=77&node_type=vless")
                .header("user-agent", "go-resty/2.16.5 (https://github.com/go-resty/resty)")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v2bx_etag = v2bx_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let v2bx_json: Value =
        serde_json::from_slice(&to_bytes(v2bx_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(v2bx_json["tls_settings"]["dest"], "[2001:db8::1]");
    assert_eq!(v2bx_json["tls_settings"]["server_port"], "8443");
    assert_eq!(v2bx_json["flow"], "xtls-rprx-vision");

    // Xboard-Node V1 (`Content-Type` + `Accept: application/json`) receives combined `[host]:port`
    let xbn_res = v6_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/config?token=secret-node-token-2026&node_id=77&node_type=vless")
                .header("content-type", "application/json")
                .header("accept", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let xbn_etag = xbn_res
        .headers()
        .get("etag")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let xbn_json: Value =
        serde_json::from_slice(&to_bytes(xbn_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(xbn_json["tls_settings"]["dest"], "[2001:db8::1]:8443");
    assert_eq!(xbn_json["tls_settings"]["server_port"], "8443");
    assert_ne!(
        v2bx_etag, xbn_etag,
        "V2bX and Xboard-Node config cache entries must not collide on ETag"
    );

    // V2 `/api/v2/server/config` always uses combined `[host]:port`
    let v2_res = v6_app
        .oneshot(
            Request::builder()
                .uri(
                    "/api/v2/server/config?token=secret-node-token-2026&node_id=77&node_type=vless",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let v2_json: Value =
        serde_json::from_slice(&to_bytes(v2_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(v2_json["tls_settings"]["dest"], "[2001:db8::1]:8443");
}

#[tokio::test]
async fn form_encoded_node_bodies_online_count_and_duplicate_uid_aggregation_work() {
    let (app, backend) = setup_node_router();

    // 1. `POST /api/v1/server/UniProxy/push` with inline auth metadata AND duplicate UID string aliases
    //    (`"101"`, `" 101 "`, `"0101"`): auth fields MUST NOT count toward online users, and all three
    //    aliases must aggregate cleanly into a single user's traffic total (rate_bps = 15_000 -> 1.5x).
    let push_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/server/UniProxy/push")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"token":"secret-node-token-2026","node_id":1,"node_type":"vless","101":[1000,2000]," 101 ":[400,600],"0101":[600,400]}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(push_res.status(), StatusCode::OK);
    // Online user count must be 1 (only distinct valid UID 101; token/node_id/node_type excluded)
    assert_eq!(
        backend
            .kv_cache
            .get("SERVER_VLESS_ONLINE_USER_1")
            .map(|v| v.clone()),
        Some(json!(1)),
        "inline auth fields and duplicate UID aliases must not inflate online user count"
    );
    {
        let users = backend.users.lock().await;
        let u101 = users.iter().find(|u| u.0.id == 101).unwrap();
        // Raw total u = 1000 + 400 + 600 = 2000 -> 1.5x = 3000; d = 2000 + 600 + 400 = 3000 -> 1.5x = 4500
        assert_eq!(u101.1, 3_000);
        assert_eq!(u101.2, 4_500);
    }

    // 2. Legacy `application/x-www-form-urlencoded` body on `/api/v1/server/UniProxy/status`,
    //    `/api/v2/server/status`, `/api/v2/server/report`, `/api/v2/server/push`, `/api/v2/server/alive`,
    //    `/api/v2/server/machine/nodes`, and `/api/v2/server/machine/status`.
    let v1_status_form = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/server/UniProxy/status")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "token=secret-node-token-2026&node_id=1&node_type=vless&cpu=22.5&mem[total]=1024&mem[used]=512&swap[total]=256&swap[used]=64&disk[total]=4096&disk[used]=1024",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v1_status_form.status(), StatusCode::OK);

    let v2_status_form = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/status")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "token=secret-node-token-2026&node_id=1&cpu=33.0&mem[total]=2048&mem[used]=1024&swap[total]=0&swap[used]=0&disk[total]=8192&disk[used]=2048",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_status_form.status(), StatusCode::OK);

    let v2_report_form = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/report")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "token=secret-node-token-2026&node_id=1&batch_id=form-batch-1&traffic[101][0]=200&traffic[101][1]=400&alive[101][0]=198.51.100.77",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_report_form.status(), StatusCode::OK);
    {
        let users = backend.users.lock().await;
        let u101 = users.iter().find(|u| u.0.id == 101).unwrap();
        // Additional 200*1.5=300 up, 400*1.5=600 down
        assert_eq!(u101.1, 3_300);
        assert_eq!(u101.2, 5_100);
    }

    let v2_push_form = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/push")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "token=secret-node-token-2026&node_id=1&101[0]=100&101[1]=200",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_push_form.status(), StatusCode::OK);
    assert_eq!(
        backend
            .kv_cache
            .get("SERVER_VLESS_ONLINE_USER_1")
            .map(|v| v.clone()),
        Some(json!(1))
    );

    let v2_machine_nodes_form = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/machine/nodes")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("machine_id=3&token=machine-3-secret-token"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_machine_nodes_form.status(), StatusCode::OK);

    let v2_machine_status_form = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/machine/status")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(
                    "machine_id=3&token=machine-3-secret-token&cpu=18.5&mem[total]=4096&mem[used]=1024",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(v2_machine_status_form.status(), StatusCode::OK);
}

#[tokio::test]
async fn stale_single_node_ws_disconnect_does_not_clear_new_sessions_devices() {
    let (app, _) = setup_node_router();
    let app_http = app.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let url_node1 = format!("ws://{addr}/ws?token=secret-node-token-2026&node_id=1");
    // 1. Connect stale session #1 and consume initial handshake frames
    let (mut ws_old, _) = connect_async(&url_node1).await.unwrap();
    for _ in 0..3 {
        let _ = ws_old.next().await.unwrap().unwrap();
    }

    // 2. Connect newer replacement session #2 for the SAME node_id=1 before #1 closes
    let (mut ws_new, _) = connect_async(&url_node1).await.unwrap();
    for _ in 0..3 {
        let _ = ws_new.next().await.unwrap().unwrap();
    }

    // 3. Newer session #2 reports an active device for user 101
    ws_new
        .send(TungsteniteMsg::Text(
            r#"{"event":"report.devices","data":{"101":["203.0.113.55:443"]}}"#.into(),
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 4. Close stale session #1 and wait for its server-side cleanup task to complete
    let _ = ws_old.close(None).await;
    drop(ws_old);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // 5. Device reported by active session #2 MUST still be present in `/alivelist`!
    let res1 = app_http
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/alivelist?token=secret-node-token-2026&node_id=1&node_type=vless")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    let alive_after_old_close: Value =
        serde_json::from_slice(&to_bytes(res1.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        alive_after_old_close["alive"]["101"], 1,
        "closing stale single-node WS session must not wipe devices reported by the newer session"
    );

    // 6. Now close the active owning session #2 -> its devices MUST be cleared cleanly
    let _ = ws_new.close(None).await;
    drop(ws_new);
    tokio::time::sleep(Duration::from_millis(150)).await;

    let res2 = app_http
        .oneshot(
            Request::builder()
                .uri("/api/v1/server/UniProxy/alivelist?token=secret-node-token-2026&node_id=1&node_type=vless")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let alive_after_new_close: Value =
        serde_json::from_slice(&to_bytes(res2.into_body(), 65536).await.unwrap()).unwrap();
    assert!(
        alive_after_new_close["alive"].get("101").is_none(),
        "closing the owning WS session must clear its reported devices"
    );

    server_handle.abort();
}

#[tokio::test]
async fn v2_report_validates_before_charging_excludes_x_request_id_and_ignores_legacy_online() {
    let (app, backend) = setup_node_router();

    // 1. P1: `/api/v2/server/report` with valid `traffic` BUT invalid `status` (`cpu = 150.0`)
    //    must return 422 AND charge ZERO bytes even if retried twice!
    let invalid_body = r#"{
        "traffic": { "101": [100, 200] },
        "status": {
            "cpu": 150.0,
            "mem": { "total": 1000, "used": 500 },
            "swap": { "total": 0, "used": 0 },
            "disk": { "total": 1000, "used": 500 }
        }
    }"#;
    for attempt in 1..=2 {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/server/report?token=secret-node-token-2026&node_id=1")
                    .header("content-type", "application/json")
                    .body(Body::from(invalid_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "attempt {attempt} with cpu=150 must fail with 422"
        );
    }
    {
        let users = backend.users.lock().await;
        let u101 = users.iter().find(|u| u.0.id == 101).unwrap();
        assert_eq!(
            (u101.1, u101.2),
            (0, 0),
            "422 validation failure in /v2/server/report must never charge traffic"
        );
    }

    // 2. P1: `X-Request-ID` is strictly for request tracing and MUST NOT be used as a traffic
    //    deduplication key, whereas client-supplied `batch_id` / `Idempotency-Key` MUST deduplicate.
    for _ in 0..2 {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/server/report?token=secret-node-token-2026&node_id=1")
                    .header("content-type", "application/json")
                    .header("x-request-id", "trace-id-shared-123")
                    .body(Body::from(r#"{"traffic":{"101":[100,0]}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    {
        let users = backend.users.lock().await;
        let u101 = users.iter().find(|u| u.0.id == 101).unwrap();
        // Both requests applied (100 * 1.5 = 150 each -> 300 total); dedup map untouched by X-Request-ID
        assert_eq!(u101.1, 300);
        assert!(
            backend.traffic_dedup.is_empty(),
            "X-Request-ID must not populate traffic deduplication storage"
        );
    }

    // Now send with explicit `batch_id` twice -> must charge ONLY ONCE (+150 -> 450)
    for _ in 0..2 {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/server/report?token=secret-node-token-2026&node_id=1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"batch_id":"stable-client-batch-1","traffic":{"101":[100,0]}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    {
        let users = backend.users.lock().await;
        let u101 = users.iter().find(|u| u.0.id == 101).unwrap();
        assert_eq!(u101.1, 450);
    }

    // 3. P2: Legacy `online` field returns 200 OK without writing dead `USER_ONLINE_CONN_*` keys
    let online_only = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v2/server/report?token=secret-node-token-2026&node_id=1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"online":{"101":4}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(online_only.status(), StatusCode::OK);
    assert!(
        backend
            .kv_cache
            .iter()
            .all(|entry| !entry.key().starts_with("USER_ONLINE_CONN_")),
        "deprecated `online` field must not write dead USER_ONLINE_CONN_* keys"
    );
}
