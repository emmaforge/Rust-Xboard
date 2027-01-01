//! WS5 Worker A — integration tests for the self-update engine.
//!
//! All HTTP goes to a local stub server (tiny `TcpListener` HTTP/1.1
//! responder); `api.github.com` is never touched. Keypairs are throwaway,
//! generated per test, never committed as production keys.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify, oneshot};
use xboard_core::error::AppResult;
use xboard_core::services::update::{
    DEFAULT_UPDATE_SIGNING_PUBLIC_KEY, ReleaseAsset, SHA256SUMS_NAME, SHA256SUMS_SIG_NAME,
    StagedUpdate, UpdateConfig, UpdateError, UpdateInfo, UpdateService, UpdateState,
    acquire_update_lock, current_version, decode_public_key, read_update_state, sha256_hex,
};
use xboard_core::settings::{SettingService, SettingStore};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// --- minimal in-memory SettingStore (same shape as settings.rs tests) ---

#[derive(Default)]
struct MockSettingStore {
    db_rows: Mutex<HashMap<String, Option<String>>>,
}

impl SettingStore for MockSettingStore {
    fn load_from_cache(&self) -> BoxFuture<'_, AppResult<Option<HashMap<String, String>>>> {
        Box::pin(async move { Ok(None) })
    }

    fn save_to_cache(&self, _raw: &HashMap<String, String>) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn invalidate_cache(&self) -> BoxFuture<'_, AppResult<()>> {
        Box::pin(async move { Ok(()) })
    }

    fn load_all_from_db(&self) -> BoxFuture<'_, AppResult<HashMap<String, Option<String>>>> {
        Box::pin(async move { Ok(self.db_rows.lock().await.clone()) })
    }

    fn upsert_entries(&self, entries: &[(String, Option<String>)]) -> BoxFuture<'_, AppResult<()>> {
        let owned = entries.to_vec();
        Box::pin(async move {
            let mut db = self.db_rows.lock().await;
            for (k, v) in owned {
                db.insert(k, v);
            }
            Ok(())
        })
    }

    fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
        let key = name.to_ascii_lowercase();
        Box::pin(async move {
            self.db_rows.lock().await.remove(&key);
            Ok(())
        })
    }
}

fn test_settings() -> SettingService {
    SettingService::with_store(
        Arc::new(MockSettingStore::default()),
        Duration::from_secs(60),
    )
}

// --- stub GitHub server ---

struct StubState {
    releases_json: Mutex<String>,
    releases_status: Mutex<u16>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    releases_hits: AtomicUsize,
    download_hits: AtomicUsize,
    pause_asset_once: Mutex<Option<oneshot::Receiver<()>>>,
}

impl StubState {
    fn new(releases_json: String) -> Self {
        Self {
            releases_json: Mutex::new(releases_json),
            releases_status: Mutex::new(200),
            files: Mutex::new(HashMap::new()),
            releases_hits: AtomicUsize::new(0),
            download_hits: AtomicUsize::new(0),
            pause_asset_once: Mutex::new(None),
        }
    }
}

async fn serve_stub(listener: TcpListener, state: Arc<StubState>) {
    loop {
        let Ok((mut socket, _)) = listener.accept().await else {
            break;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            let Ok(n) = socket.read(&mut buf).await else {
                return;
            };
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = req
                .lines()
                .next()
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let (status, content_type, body): (u16, &str, Vec<u8>) = if path.starts_with("/repos/")
            {
                state.releases_hits.fetch_add(1, Ordering::SeqCst);
                let code = *state.releases_status.lock().await;
                if code != 200 {
                    (code, "application/json", b"{}".to_vec())
                } else {
                    (
                        200,
                        "application/json",
                        state.releases_json.lock().await.clone().into_bytes(),
                    )
                }
            } else if let Some(name) = path.strip_prefix("/dl/") {
                state.download_hits.fetch_add(1, Ordering::SeqCst);
                match state.files.lock().await.get(name) {
                    Some(bytes) => (200, "application/octet-stream", bytes.clone()),
                    None => (404, "text/plain", b"not found".to_vec()),
                }
            } else {
                (404, "text/plain", b"not found".to_vec())
            };
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let header = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            if path.ends_with(".tar.gz") {
                let pause = state.pause_asset_once.lock().await.take();
                if let Some(resume) = pause {
                    socket.write_all(&body[..1]).await.unwrap();
                    if resume.await.is_ok() {
                        let _ = socket.write_all(&body[1..]).await;
                    }
                    return;
                }
            }
            let _ = socket.write_all(&body).await;
        });
    }
}

async fn start_stub(state: StubState) -> (SocketAddr, Arc<StubState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(state);
    let s = Arc::clone(&state);
    tokio::spawn(serve_stub(listener, s));
    (addr, state)
}

// --- helpers ---

fn arch_suffix() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => panic!("unsupported test arch {other}"),
    }
}

fn other_arch_suffix() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "arm64",
        _ => "amd64",
    }
}

fn asset_name(tag: &str) -> String {
    format!("xboard-rust-{tag}-linux-{}.tar.gz", arch_suffix())
}

fn make_release(addr: SocketAddr, tag: &str, prerelease: bool, asset_names: &[String]) -> Value {
    let assets: Vec<Value> = asset_names
        .iter()
        .map(|n| {
            json!({
                "name": n,
                "browser_download_url": format!("http://{addr}/dl/{n}"),
                "size": 1024,
            })
        })
        .collect();
    json!({
        "tag_name": tag,
        "prerelease": prerelease,
        "draft": false,
        "body": format!("Release {tag} notes"),
        "published_at": "2026-12-07T00:00:00Z",
        "assets": assets,
    })
}

fn releases_body(entries: Vec<Value>) -> String {
    serde_json::to_string(&entries).unwrap()
}

fn service_for(
    addr: SocketAddr,
    pubkey_hex: &str,
    settings: Option<SettingService>,
) -> UpdateService {
    // Unique temp dir per service: integration tests run in parallel and
    // must never share an update dir (staged dirs + state.json).
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("xboard-update-it-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    UpdateService::new(
        UpdateConfig {
            repo: Some("owner/repo".to_string()),
            api_base_url: format!("http://{addr}"),
            update_dir: dir,
            signing_public_key_hex: pubkey_hex.to_string(),
            allow_prerelease: false,
        },
        settings,
    )
    .unwrap()
}

fn throwaway_keypair() -> (SigningKey, String) {
    // Deterministic throwaway keypair (fixed seed): rand 0.10 has no
    // `OsRng` in `rand::rngs`, and tests need no live RNG.
    let signing = SigningKey::from_bytes(&[0x42; 32]);
    let pubkey_hex = hex::encode(signing.verifying_key().to_bytes());
    (signing, pubkey_hex)
}

/// Serves a complete, correctly signed release for `tag` and returns the
/// service pointed at the stub plus the stub state.
async fn signed_release_setup(tag: &str, asset_bytes: &[u8]) -> (UpdateService, Arc<StubState>) {
    let (service, state, _) = signed_release_with_asset(tag, asset_name(tag), asset_bytes).await;
    (service, state)
}

async fn signed_release_with_asset(
    tag: &str,
    asset: String,
    asset_bytes: &[u8],
) -> (UpdateService, Arc<StubState>, SocketAddr) {
    let (signing, pubkey_hex) = throwaway_keypair();
    let sums_text = format!("{}  {asset}\n", sha256_hex(asset_bytes));
    let sig = signing.sign(sums_text.as_bytes());
    let mut state = StubState::new(String::new());
    state.files.get_mut().extend([
        (asset.clone(), asset_bytes.to_vec()),
        (SHA256SUMS_NAME.to_string(), sums_text.into_bytes()),
        (SHA256SUMS_SIG_NAME.to_string(), sig.to_bytes().to_vec()),
    ]);
    let (addr, state) = start_stub(state).await;
    let release = make_release(
        addr,
        tag,
        false,
        &[
            asset,
            SHA256SUMS_NAME.to_string(),
            SHA256SUMS_SIG_NAME.to_string(),
        ],
    );
    *state.releases_json.lock().await = releases_body(vec![release]);
    let service = service_for(addr, &pubkey_hex, Some(test_settings()));
    (service, state, addr)
}

// --- check tests ---

#[tokio::test]
async fn check_returns_latest_stable_and_skips_prerelease() {
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    let newest_prerelease = make_release(addr, "v9.9.9", true, &[asset_name("v9.9.9")]);
    let stable = make_release(addr, "v0.4.0", false, &[asset_name("v0.4.0")]);
    let older = make_release(addr, "v0.2.0", false, &[asset_name("v0.2.0")]);
    *state.releases_json.lock().await = releases_body(vec![newest_prerelease, stable, older]);
    let service = service_for(addr, "", None);
    let info = service.check_for_updates(false).await.unwrap();
    assert_eq!(info.latest_version, "0.4.0");
    assert_eq!(info.tag, "v0.4.0");
    assert!(info.has_update, "current is {}", current_version());
    assert!(!info.is_local_newer);
    assert!(!info.from_cache);
    assert_eq!(info.release_notes.as_deref(), Some("Release v0.4.0 notes"));
    assert_eq!(info.published_at.as_deref(), Some("2026-12-07T00:00:00Z"));
}

#[tokio::test]
async fn check_reports_local_newer_and_equal() {
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    // Older release: local version is newer.
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        "v0.1.0",
        false,
        &[asset_name("v0.1.0")],
    )]);
    let service = service_for(addr, "", None);
    let info = service.check_for_updates(false).await.unwrap();
    assert!(!info.has_update);
    assert!(info.is_local_newer);
    assert_eq!(info.latest_version, "0.1.0");

    // Same version: neither.
    let current_tag = format!("v{}", current_version());
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        &current_tag,
        false,
        &[asset_name(&current_tag)],
    )]);
    let service2 = service_for(addr, "", None);
    let info2 = service2.check_for_updates(false).await.unwrap();
    assert!(!info2.has_update);
    assert!(!info2.is_local_newer);
}

#[tokio::test]
async fn check_reports_not_configured_without_repo() {
    let service = UpdateService::new(
        UpdateConfig {
            repo: None,
            api_base_url: "http://127.0.0.1:1".to_string(),
            update_dir: std::env::temp_dir(),
            signing_public_key_hex: String::new(),
            allow_prerelease: false,
        },
        None,
    )
    .unwrap();
    assert!(!service.is_configured());
    assert!(matches!(
        service.check_for_updates(false).await,
        Err(UpdateError::NotConfigured)
    ));
    // The compiled-in default is the operator's real release key
    // (committed 2026-12-11): 64 lowercase hex chars decoding to a
    // valid Ed25519 public key (mirrors the update.rs unit test).
    assert_eq!(DEFAULT_UPDATE_SIGNING_PUBLIC_KEY.len(), 64);
    assert!(
        DEFAULT_UPDATE_SIGNING_PUBLIC_KEY
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "compiled-in pubkey must be lowercase hex: {DEFAULT_UPDATE_SIGNING_PUBLIC_KEY}"
    );
    assert!(decode_public_key(DEFAULT_UPDATE_SIGNING_PUBLIC_KEY).is_ok());
}

#[tokio::test]
async fn check_honors_24h_cache_and_refreshes_after_expiry() {
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        "v0.4.0",
        false,
        &[asset_name("v0.4.0")],
    )]);
    let settings = test_settings();
    let service = service_for(addr, "", Some(settings.clone()));
    let first = service.check_for_updates(false).await.unwrap();
    assert!(!first.from_cache);
    assert_eq!(state.releases_hits.load(Ordering::SeqCst), 1);

    // Second check within 24 h: no second HTTP hit.
    let second = service.check_for_updates(false).await.unwrap();
    assert!(second.from_cache);
    assert_eq!(second.latest_version, "0.4.0");
    assert_eq!(state.releases_hits.load(Ordering::SeqCst), 1);

    // Manual (forced) check bypasses the fresh cache and sees a
    // just-published release immediately.
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        "v0.5.0",
        false,
        &[asset_name("v0.5.0")],
    )]);
    let forced = service.check_for_updates(true).await.unwrap();
    assert!(!forced.from_cache);
    assert_eq!(forced.latest_version, "0.5.0");
    assert_eq!(state.releases_hits.load(Ordering::SeqCst), 2);

    // Age the cache past 24 h (timestamp lives in update.check_cached_at):
    // the next check must refetch.
    let stale = chrono::Utc::now().timestamp() - 25 * 3600;
    settings
        .set("update.check_cached_at", json!(stale))
        .await
        .unwrap();
    let third = service.check_for_updates(false).await.unwrap();
    assert!(!third.from_cache);
    assert_eq!(state.releases_hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn check_api_failure_returns_cached_info() {
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        "v0.4.0",
        false,
        &[asset_name("v0.4.0")],
    )]);
    let settings = test_settings();
    let service = service_for(addr, "", Some(settings.clone()));
    let ok = service.check_for_updates(false).await.unwrap();
    assert_eq!(ok.latest_version, "0.4.0");

    // Age the cache so the next check must go live, then break upstream:
    // the stale cached info must come back, flagged with the live error.
    let stale = chrono::Utc::now().timestamp() - 25 * 3600;
    settings
        .set("update.check_cached_at", json!(stale))
        .await
        .unwrap();
    *state.releases_status.lock().await = 500;
    let fallback = service.check_for_updates(false).await.unwrap();
    assert!(fallback.from_cache);
    assert_eq!(fallback.latest_version, "0.4.0");
    assert!(fallback.has_update);
    assert!(fallback.check_error.is_some());
}

#[tokio::test]
async fn check_api_failure_without_cache_returns_default_info() {
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    *state.releases_status.lock().await = 500;
    let service = service_for(addr, "", None);
    let info = service.check_for_updates(false).await.unwrap();
    assert!(!info.has_update);
    assert!(!info.is_local_newer);
    assert_eq!(info.latest_version, current_version());
    assert_eq!(info.current_version, current_version());
    assert!(info.check_error.is_some());
}

// --- download tests ---

#[tokio::test]
async fn download_happy_path_verifies_hash_and_signature() {
    let asset_bytes = b"fake release tarball bytes v0.4.0";
    let (service, state) = signed_release_setup("v0.4.0", asset_bytes).await;
    let info = service.check_for_updates(false).await.unwrap();
    assert!(info.has_update);

    let mut seen: Vec<(u64, u64)> = vec![];
    let staged: StagedUpdate = service
        .download_release(
            &info,
            Some(&mut |written, total| {
                seen.push((written, total));
            }),
        )
        .await
        .unwrap();
    assert_eq!(staged.tag, "v0.4.0");
    assert_eq!(staged.asset_name, asset_name("v0.4.0"));
    assert_eq!(staged.sha256, sha256_hex(asset_bytes));
    assert_eq!(staged.binaries.len(), 1);
    assert!(staged.binaries[0].exists());
    assert!(!staged.verified_at.is_empty());
    assert!(!seen.is_empty(), "progress callback must be invoked");
    assert_eq!(seen.last().unwrap().0, asset_bytes.len() as u64);
    assert_eq!(seen.last().unwrap().1, 1024); // size reported by the stub release

    // staged.json + state.json on disk.
    let manifest = std::fs::read_to_string(staged.staged_dir.join("staged.json")).unwrap();
    let parsed: StagedUpdate = serde_json::from_str(&manifest).unwrap();
    assert_eq!(parsed, staged);
    let state_json = std::fs::read_to_string(service.update_dir().join("state.json")).unwrap();
    let state_rec: Value = serde_json::from_str(&state_json).unwrap();
    assert_eq!(state_rec["state"], "staged");
    assert_eq!(state_rec["tag"], "v0.4.0");
    assert_eq!(state.download_hits.load(Ordering::SeqCst), 3);
    let files = state.files.lock().await;
    for name in [SHA256SUMS_NAME, SHA256SUMS_SIG_NAME] {
        let path = staged.staged_dir.join(name);
        assert!(path.is_file(), "published Staged without {name}");
        assert_eq!(std::fs::read(&path).unwrap(), files[name]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
    let _ = std::fs::remove_dir_all(service.update_dir());
}

#[tokio::test]
async fn download_interrupted_checksum_write_cleans_stage_and_allows_retry() {
    let (service, _) = signed_release_setup("v0.4.0", b"verified fixture").await;
    let info = service.check_for_updates(false).await.unwrap();
    let stage = service.update_dir().join(&info.tag);
    for name in [SHA256SUMS_NAME, SHA256SUMS_SIG_NAME] {
        let mut block_publish = |_, _| std::fs::create_dir_all(stage.join(name)).unwrap();
        let result = service
            .download_release(&info, Some(&mut block_publish))
            .await;
        assert!(
            matches!(result, Err(UpdateError::Io(_))),
            "{name}: {result:?}"
        );
        assert!(!stage.exists());
        let record = read_update_state(service.update_dir()).unwrap().unwrap();
        assert_eq!(record.state, UpdateState::Failed);
    }
    service.download_release(&info, None).await.unwrap();
    assert!(stage.join(SHA256SUMS_SIG_NAME).is_file());
    std::fs::remove_dir_all(service.update_dir()).unwrap();
}

#[tokio::test]
async fn download_interrupted_cancellation_cleans_partial_and_allows_retry() {
    check_inflight_download(true).await;
}

#[tokio::test]
async fn download_interrupted_concurrent_call_keeps_first_owner() {
    check_inflight_download(false).await;
}

async fn check_inflight_download(cancel: bool) {
    let bytes = b"two part fixture";
    let (service, state) = signed_release_setup("v0.4.0", bytes).await;
    let info = service.check_for_updates(false).await.unwrap();
    let dir = service.update_dir();
    let stage = dir.join(&info.tag);
    let (resume, pause) = oneshot::channel();
    *state.pause_asset_once.lock().await = Some(pause);
    let first_byte = Notify::new();
    let mut progress = |_, _| first_byte.notify_one();
    let mut pending = Box::pin(service.download_release(&info, Some(&mut progress)));
    tokio::select! {
        result = &mut pending => panic!("expected a partial download, got {result:?}"),
        _ = first_byte.notified() => {},
        _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("first byte did not arrive"),
    }
    let asset = stage.join(asset_name(&info.tag));
    assert_eq!(std::fs::read(&asset).unwrap(), &bytes[..1]);
    assert!(dir.join("update.lock").is_file());
    let complete = if cancel {
        drop(pending);
        drop(resume);
        assert!(!dir.join("update.lock").exists());
        assert!(!dir.join("download.lock").exists());
        assert!(!stage.exists(), "cancellation left a partial release");
        let failed = read_update_state(dir).unwrap().unwrap();
        assert_eq!(failed.state, UpdateState::Failed);
        assert_eq!(failed.tag.as_deref(), Some(info.tag.as_str()));
        assert_eq!(failed.detail.as_deref(), Some("download cancelled"));
        service.download_release(&info, None).await.unwrap()
    } else {
        let other = UpdateService::new(service.config().clone(), None).unwrap();
        let second = other.download_release(&info, None).await;
        assert!(
            matches!(second, Err(UpdateError::UpdateInProgress { .. })),
            "concurrent call must not replace an active download, got {second:?}"
        );
        assert_eq!(state.download_hits.load(Ordering::SeqCst), 3);
        assert_eq!(std::fs::read(&asset).unwrap(), &bytes[..1]);
        resume.send(()).unwrap();
        pending.await.unwrap()
    };
    assert_eq!(std::fs::read(&asset).unwrap(), bytes);
    assert_eq!(complete.sha256, sha256_hex(bytes));
    assert_eq!(
        read_update_state(dir).unwrap().unwrap().state,
        UpdateState::Staged
    );
    assert!(!dir.join("update.lock").exists());
    assert!(!dir.join("download.lock").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn download_interrupted_state_publish_failure_must_not_report_staged() {
    let (service, state) = signed_release_setup("v0.4.0", b"verified local fixture").await;
    let info = service.check_for_updates(false).await.unwrap();
    let dir = service.update_dir();
    let blocker = dir.join("state.json");
    std::fs::create_dir_all(&blocker).unwrap();
    let result = service.download_release(&info, None).await;
    assert!(
        matches!(result, Err(UpdateError::Io(_))),
        "expected a write failure, got {result:?}"
    );
    assert!(blocker.is_dir());
    assert!(!dir.join(&info.tag).exists());
    assert!(!dir.join("update.lock").exists());
    state
        .files
        .lock()
        .await
        .insert(asset_name(&info.tag), b"changed".to_vec());
    let err = service.download_release(&info, None).await.unwrap_err();
    assert!(matches!(err, UpdateError::HashMismatch { .. }));
    assert!(!dir.join(&info.tag).exists());
    assert!(blocker.is_dir());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn download_interrupted_transport_preserves_outer_apply_lock_and_allows_retry() {
    let (service, state) = signed_release_setup("v0.4.0", b"short read").await;
    let info = service.check_for_updates(false).await.unwrap();
    let dir = service.update_dir();
    let outer = acquire_update_lock(dir).unwrap();
    let (close, pause) = oneshot::channel();
    *state.pause_asset_once.lock().await = Some(pause);
    drop(close);
    let err = service.download_release(&info, None).await.unwrap_err();
    assert!(matches!(err, UpdateError::Http(_)));
    assert_eq!(
        read_update_state(dir).unwrap().unwrap().state,
        UpdateState::Failed
    );
    assert!(!dir.join(&info.tag).exists());
    assert!(!dir.join("download.lock").exists());
    assert!(outer.path().is_file());
    service.download_release(&info, None).await.unwrap();
    assert!(outer.path().is_file());
    drop(outer);
    assert!(!dir.join("update.lock").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn download_tampered_asset_fails_hash_and_cleans_up() {
    let (service, state) = signed_release_setup("v0.4.0", b"real release bytes").await;
    state
        .files
        .lock()
        .await
        .insert(asset_name("v0.4.0"), b"tampered bytes".to_vec());
    let info = service.check_for_updates(false).await.unwrap();
    let staged_dir = service.update_dir().join("v0.4.0");
    let err = service.download_release(&info, None).await.unwrap_err();
    assert!(
        matches!(err, UpdateError::HashMismatch { .. }),
        "expected HashMismatch, got {err}"
    );
    assert!(
        !staged_dir.exists(),
        "staged dir must be deleted after a failed check"
    );
    let _ = std::fs::remove_dir_all(service.update_dir());
}

#[tokio::test]
async fn download_tampered_sums_fails_signature_and_cleans_up() {
    let (service, state) = signed_release_setup("v0.4.0", b"real release bytes").await;
    // A blank line leaves the checksum entry intact but changes the signed bytes.
    state
        .files
        .lock()
        .await
        .get_mut(SHA256SUMS_NAME)
        .unwrap()
        .push(b'\n');
    let info = service.check_for_updates(false).await.unwrap();
    let staged_dir = service.update_dir().join("v0.4.0");
    let err = service.download_release(&info, None).await.unwrap_err();
    assert!(
        matches!(err, UpdateError::SignatureInvalid),
        "expected SignatureInvalid, got {err}"
    );
    assert!(!staged_dir.exists());
    let _ = std::fs::remove_dir_all(service.update_dir());
}

#[tokio::test]
async fn download_wrong_arch_asset_rejected() {
    let other_asset = format!("xboard-rust-v0.4.0-linux-{}.tar.gz", other_arch_suffix());
    let (service, stub, addr) =
        signed_release_with_asset("v0.4.0", other_asset.clone(), b"release bytes").await;
    // The check layer (R-M14) now skips a release with no asset for this
    // host's architecture, so the live check falls back to the "no update"
    // default instead of surfacing the wrong-arch release.
    let info = service.check_for_updates(false).await.unwrap();
    assert!(!info.has_update);
    assert_eq!(info.latest_version, current_version());
    // `download_release`, handed such a release's info directly (as the
    // CLI does for an explicit `--tag`), must still reject it as
    // WrongArch before fetching any bytes — never download the other
    // arch's asset.
    let direct = UpdateInfo {
        has_update: true,
        is_local_newer: false,
        current_version: current_version().to_string(),
        latest_version: "0.4.0".to_string(),
        tag: "v0.4.0".to_string(),
        prerelease: false,
        html_url: None,
        release_notes: None,
        published_at: None,
        assets: vec![
            ReleaseAsset {
                name: other_asset.clone(),
                download_url: format!("http://{addr}/dl/{other_asset}"),
                size: 1024,
            },
            ReleaseAsset {
                name: SHA256SUMS_NAME.to_string(),
                download_url: format!("http://{addr}/dl/{SHA256SUMS_NAME}"),
                size: 64,
            },
            ReleaseAsset {
                name: SHA256SUMS_SIG_NAME.to_string(),
                download_url: format!("http://{addr}/dl/{SHA256SUMS_SIG_NAME}"),
                size: 64,
            },
        ],
        from_cache: false,
        check_error: None,
    };
    let dl_before = stub.download_hits.load(Ordering::SeqCst);
    let err = service.download_release(&direct, None).await.unwrap_err();
    assert!(
        matches!(err, UpdateError::WrongArch { .. }),
        "expected WrongArch, got {err}"
    );
    assert_eq!(
        stub.download_hits.load(Ordering::SeqCst),
        dl_before,
        "no download may happen for a wrong-arch release"
    );
    assert!(!service.update_dir().join("v0.4.0").exists());
    let _ = std::fs::remove_dir_all(service.update_dir());
}

#[tokio::test]
async fn download_missing_pubkey_fails_closed_without_network() {
    let asset_bytes = b"release bytes";
    let (service, state) = signed_release_setup("v0.4.0", asset_bytes).await;
    let info = service.check_for_updates(false).await.unwrap();
    // Same release, but a service with no pubkey configured.
    let unconfigured = UpdateService::new(
        UpdateConfig {
            repo: Some("owner/repo".to_string()),
            api_base_url: service.config().api_base_url.clone(),
            update_dir: service.update_dir().to_path_buf(),
            signing_public_key_hex: String::new(),
            allow_prerelease: false,
        },
        None,
    )
    .unwrap();
    let dl_before = state.download_hits.load(Ordering::SeqCst);
    let err = unconfigured
        .download_release(&info, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, UpdateError::MissingPublicKey),
        "expected MissingPublicKey, got {err}"
    );
    assert_eq!(
        state.download_hits.load(Ordering::SeqCst),
        dl_before,
        "no download may happen before the pubkey check"
    );
    let _ = std::fs::remove_dir_all(service.update_dir());
}

#[tokio::test]
async fn check_info_round_trips_through_settings_cache() {
    // The cached JSON must deserialize back into the same UpdateInfo
    // (covers the serde alias on release_notes/body).
    let state = StubState::new(String::new());
    let (addr, state) = start_stub(state).await;
    *state.releases_json.lock().await = releases_body(vec![make_release(
        addr,
        "v0.4.0",
        false,
        &[asset_name("v0.4.0")],
    )]);
    let settings = test_settings();
    let service = service_for(addr, "", Some(settings.clone()));
    let first = service.check_for_updates(false).await.unwrap();
    let second = service.check_for_updates(false).await.unwrap();
    assert_eq!(first.latest_version, second.latest_version);
    assert_eq!(first.assets, second.assets);
    assert_eq!(
        first.release_notes, second.release_notes,
        "release notes must survive the cache round-trip"
    );
    let _ = std::fs::remove_dir_all(service.update_dir());
}
