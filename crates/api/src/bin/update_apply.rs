//! WS5-B — Detached self-update orchestration for `xboard-cli update`.
//!
//! This module owns the CLI side of the self-update contract (see
//! `docs/self-update.md` for the operator runbook):
//!
//! * `update check` — compare the workspace Cargo version against the GitHub
//!   Releases of the *configured* repo (`UPDATE_REPO`).
//! * `update download [--tag <tag>]` — stage a release tarball after verifying
//!   its SHA-256 against `SHA256SUMS.txt` **and** the Ed25519 signature on
//!   `SHA256SUMS.txt` itself.
//! * `update apply [--tag <tag>]` — the detached step: the API spawns this
//!   command and detaches from it. It stays alive across the API restart,
//!   supervises the health gate, and rolls back on failure.
//! * `update rollback` — manual rollback to the last backup.
//! * `update status` — print the on-disk state JSON plus the `update.*` settings keys.
//!
//! # Engine (Worker A)
//!
//! All release-channel work — check, download, SHA-256 + Ed25519
//! verification, preflight helpers, lock, `pg_dump` command builder — comes
//! from `xboard_core::services::update` (Worker A's engine). This module
//! only adds what the engine deliberately does not own: tarball extraction,
//! the atomic swap, snapshot/restore, restart strategies, the health gate,
//! and the apply/rollback orchestration. Where the engine's API has no
//! by-tag fetch, the CLI fetches the releases list itself (see
//! [`fetch_release_by_tag`]); that is the one seam the coordinator may
//! want to move into the engine later.
//!
//! # State files
//!
//! * Shared `<update_dir>/state.json` — Worker A's [`UpdateStateRecord`]
//!   (`state`/`tag`/`detail`), written by both the API and this CLI.
//! * CLI-owned `<update_dir>/apply.json` — rollback-critical detail the
//!   shared record does not carry (swap steps with per-step backups, PG
//!   backup path). `update rollback` reads this file.
//! * Settings mirror (`update.state`, `update.current_version`,
//!   `update.target_tag`, `update.error`, `update.updated_at`) — best-effort
//!   raw-SQL upsert into `v2_settings`; the on-disk files are the source of
//!   truth. Worker A's engine owns `update.check_cache` /
//!   `update.check_cached_at`; this CLI never writes those.
//!
//! # Tarball layout (grounded in `.github/workflows/release.yml`)
//!
//! Each release carries `xboard-rust-<tag>-linux-amd64.tar.gz` /
//! `linux-arm64.tar.gz` plus `SHA256SUMS.txt` and `SHA256SUMS.txt.sig`. The
//! tarball contains ONE top-level directory `xboard-rust-<tag>-<arch>/` with
//! `xboard-api`, `xboard-cli`, `web-user/dist/`, `web-admin/dist/`,
//! `migrations/`, `rules/`, `deploy/`, `install.sh`, `docker-compose.yml`,
//! `.env.example`, `README.md`, `LICENSE`. Only the first five entries are
//! swapped (see [`SWAP_ENTRIES`]): `rules/` is compile-time embedded
//! (`crates/protocols/src/templates.rs` `include_str!`), `deploy/` is
//! first-boot-only, and the operator files are never touched by an
//! automated update.
//!
//! # Safety invariants
//!
//! * Never trust a staged directory blindly: `apply` re-verifies hashes +
//!   signature before touching the install tree (the checksum files are
//!   saved into the staged dir at download time for exactly this purpose).
//! * `pg_dump` runs FIRST and a missing/failed backup fails the apply CLOSED.
//! * The swap is all-or-nothing per file with a recorded plan (persisted in
//!   `apply.json` after every step) so `update rollback` can invert it even
//!   if this process dies mid-swap. Swap moves go through [`move_path`]:
//!   rename on the fast path, copy-then-rename within the target
//!   filesystem when the staged payload and the target live on different
//!   filesystems (the Docker layout: staged payload in the `updates_data`
//!   volume, targets in `bin_data` and the image layer) — a rename-only
//!   swap fails there with `EXDEV`.
//! * A rollback verifies every completed step's backup exists (and is
//!   non-empty for files) BEFORE moving any target aside, and consumes
//!   each step (marks it not-completed) the moment it is inverted — a
//!   second rollback with no intervening apply is refused, never retried
//!   against consumed backups.
//! * The API is never killed before the swap is complete and verified.
//! * Linux allows renaming a running executable, so the swap is safe while the
//!   API is still serving; the old binary keeps running from its renamed inode
//!   until the restart.
//! * The workspace forbids `unsafe_code`, so signals are sent via the `sh`
//!   builtin `kill` and liveness is checked via `/proc/<pid>` — no `libc::kill`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use xboard_core::services::update as upd;

/// Health-gate defaults from the shared contract: poll `/api/v1/health`,
/// ~120 s timeout, require 3 consecutive successes.
pub const HEALTH_TIMEOUT_SECS: u64 = 120;
pub const HEALTH_REQUIRED_CONSECUTIVE: u32 = 3;

/// CLI-local errors. Engine failures surface as [`upd::UpdateError`] via
/// `#[from]`; the swap/migration/health/rollback steps have no engine
/// equivalent, so they get their own variants.
#[derive(Debug, Error)]
pub enum ApplyError {
    #[error(transparent)]
    Engine(#[from] upd::UpdateError),
    #[error("swap failed: {0}")]
    SwapFailed(String),
    #[error("migration failed: {0}")]
    MigrationFailed(String),
    #[error("health gate failed: {0}")]
    HealthGateFailed(String),
    #[error("rollback failed: {0}")]
    RollbackFailed(String),
    #[error("backup failed: {0}")]
    BackupFailed(String),
    #[error("io error: {0}")]
    Io(String),
}

impl From<std::io::Error> for ApplyError {
    fn from(err: std::io::Error) -> Self {
        ApplyError::Io(err.to_string())
    }
}

impl From<serde_json::Error> for ApplyError {
    fn from(err: serde_json::Error) -> Self {
        ApplyError::Io(format!("json error: {err}"))
    }
}

impl From<anyhow::Error> for ApplyError {
    fn from(err: anyhow::Error) -> Self {
        ApplyError::Io(err.to_string())
    }
}

/// How the API process is restarted after the swap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStrategy {
    /// The API runs under the entrypoint supervisor (PID 1) in the Docker
    /// container: SIGTERM the API pid; the supervisor relaunches it on the new
    /// binary. The container itself is NOT restarted — a container restart
    /// would kill this CLI's own `docker exec` session, which is the
    /// supervisor that must stay alive across the restart.
    Docker,
    /// `systemctl restart <unit>` (bare metal).
    Systemd,
    /// Stop the old process via its pidfile, then spawn the new binary
    /// directly (bare metal without systemd, dev).
    Direct,
}

impl RestartStrategy {
    pub fn from_env() -> Self {
        match std::env::var("UPDATE_RESTART_STRATEGY")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "systemd" => RestartStrategy::Systemd,
            "direct" => RestartStrategy::Direct,
            "docker" => RestartStrategy::Docker,
            _ => {
                // Auto-detect: `/.dockerenv` exists only inside a container.
                if Path::new("/.dockerenv").exists() {
                    RestartStrategy::Docker
                } else {
                    RestartStrategy::Direct
                }
            }
        }
    }
}

/// CLI-side configuration: Worker A's engine config plus everything only
/// the detached updater needs (install layout, pidfile, restart, health).
#[derive(Debug, Clone)]
pub struct UpdateCliConfig {
    pub engine: upd::UpdateConfig,
    /// Install root: `/app` in Docker, else the parent of the parent of
    /// the running CLI binary (`/opt/xboard-rust` when the CLI lives at
    /// `/opt/xboard-rust/bin/xboard-cli`).
    pub install_root: PathBuf,
    /// Directory holding the runtime binaries (`/app/bin` in Docker,
    /// `<install_root>/bin` on host).
    pub bin_dir: PathBuf,
    /// API pidfile written by `xboard-api` on startup. Env
    /// `XBOARD_PID_FILE` wins (the systemd unit sets it); the built-in
    /// default is `<install_root>/run/xboard-api.pid`, never a hardcoded
    /// Docker path.
    pub pid_file: PathBuf,
    /// Restart strategy after the swap.
    pub restart: RestartStrategy,
    /// systemd unit for the Systemd strategy.
    pub systemd_unit: String,
    /// Health-gate timeout / required consecutive successes.
    pub health_timeout_secs: u64,
    pub health_required_consecutive: u32,
    /// Optional GitHub token (avoids the unauthenticated rate limit).
    pub github_token: Option<String>,
    /// `APP_PORT` for the health URL (the CLI always polls loopback).
    pub app_port: u16,
}

impl UpdateCliConfig {
    pub fn from_env() -> Self {
        let engine = upd::UpdateConfig::from_env();
        // Empty env values count as unset (same rule as main.rs and
        // UpdateConfig::from_env): an empty XBOARD_INSTALL_ROOT must not
        // yield relative paths like `bin` / `run/...` (re-audit L-HOST-5).
        let install_root = std::env::var("XBOARD_INSTALL_ROOT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().and_then(|d| d.parent().map(PathBuf::from)))
                    .unwrap_or_else(|| PathBuf::from("/app"))
            });
        let bin_dir = std::env::var("XBOARD_BIN_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| install_root.join("bin"));
        // No hardcoded Docker path: the pidfile defaults under the
        // install root (/app/run/... in Docker, /opt/xboard-rust/run/...
        // on host). The systemd unit sets XBOARD_PID_FILE explicitly, so
        // this default is only the fallback when the env var is absent.
        let pid_file = std::env::var("XBOARD_PID_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| install_root.join("run").join("xboard-api.pid"));
        let app_port = std::env::var("APP_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(7001);
        let health_timeout_secs = std::env::var("UPDATE_HEALTH_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(HEALTH_TIMEOUT_SECS);
        UpdateCliConfig {
            engine,
            install_root,
            bin_dir,
            pid_file,
            restart: RestartStrategy::from_env(),
            systemd_unit: std::env::var("UPDATE_SYSTEMD_UNIT")
                .unwrap_or_else(|_| "xboard-api".to_string()),
            health_timeout_secs,
            health_required_consecutive: HEALTH_REQUIRED_CONSECUTIVE,
            github_token: std::env::var("UPDATE_GITHUB_TOKEN")
                .ok()
                .filter(|v| !v.is_empty()),
            app_port,
        }
    }

    pub fn update_dir(&self) -> &Path {
        &self.engine.update_dir
    }

    pub fn repo_or_err(&self) -> Result<&str, ApplyError> {
        self.engine
            .repo
            .as_deref()
            .ok_or_else(|| upd::UpdateError::NotConfigured.into())
    }

    /// Staged release directory (Worker A's layout: `<update_dir>/<tag>/`).
    pub fn staged_dir(&self, tag: &str) -> PathBuf {
        self.update_dir().join(tag)
    }

    /// Backup directory. Deliberately NOT `<update_dir>/<tag>/`: Worker A's
    /// `download_release` deletes that directory on a re-download, which
    /// would wipe the PG backup and the snapshot. Backups live under
    /// `<update_dir>/backup/<tag>/` where no download ever writes.
    pub fn backup_dir(&self, tag: &str) -> PathBuf {
        self.update_dir().join("backup").join(tag)
    }

    pub fn apply_state_path(&self) -> PathBuf {
        self.update_dir().join("apply.json")
    }

    pub fn health_url(&self) -> String {
        format!("http://127.0.0.1:{}/api/v1/health", self.app_port)
    }

    /// Web dist roots, honouring the same env vars the API uses.
    pub fn web_user_dist(&self) -> PathBuf {
        std::env::var("WEB_USER_DIST")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.install_root.join("web-user").join("dist"))
    }

    pub fn web_admin_dist(&self) -> PathBuf {
        std::env::var("WEB_ADMIN_DIST")
            .map(PathBuf::from)
            .unwrap_or_else(|_| self.install_root.join("web-admin").join("dist"))
    }

    pub fn engine_service(&self) -> Result<upd::UpdateService, ApplyError> {
        // No SettingService: the CLI has no CoreContext bootstrap, so the
        // 24 h check cache lives only in the API. CLI checks are live.
        Ok(upd::UpdateService::new(self.engine.clone(), None)?)
    }
}

/// CLI-owned apply detail (`<update_dir>/apply.json`). Written atomically
/// (tmp file + rename) after every swap step, so a crash mid-swap still
/// leaves an invertible record for `update rollback`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyStateFile {
    pub state: upd::UpdateState,
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg_backup: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub swap_steps: Vec<SwapStepRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg_restored: Option<bool>,
    pub updated_at: String,
}

impl ApplyStateFile {
    pub fn new(state: upd::UpdateState, current_version: String) -> Self {
        ApplyStateFile {
            state,
            current_version,
            target_tag: None,
            staged_dir: None,
            backup_dir: None,
            pg_backup: None,
            error: None,
            swap_steps: Vec::new(),
            pg_restored: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, ApplyError> {
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn load_or_default(path: &Path) -> Self {
        Self::load(path).unwrap_or_else(|_| {
            Self::new(upd::UpdateState::Idle, upd::current_version().to_string())
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), ApplyError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut state = self.clone();
        state.updated_at = chrono::Utc::now().to_rfc3339();
        fs::write(&tmp, serde_json::to_string_pretty(&state)?)?;
        fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// Record the shared state (Worker A's `state.json`, read by the API too).
fn record_shared_state(
    config: &UpdateCliConfig,
    state: upd::UpdateState,
    tag: Option<String>,
    detail: Option<String>,
) {
    let record = upd::UpdateStateRecord::new(state, tag, detail);
    if let Err(err) = upd::write_update_state(config.update_dir(), &record) {
        eprintln!("warning: could not write shared update state: {err}");
    }
}

/// Record an in-flight progress step for the admin panel (detail = step id,
/// mapped to i18n labels + a progress bar by the frontend).
fn record_progress(config: &UpdateCliConfig, tag: Option<&str>, step: &str) {
    record_shared_state(
        config,
        upd::UpdateState::Applying,
        tag.map(str::to_string),
        Some(step.to_string()),
    );
}

/// Mirror the state into the settings store (`update.*` keys in
/// `v2_settings`, the same table `SettingService` reads). Best-effort: a
/// missing/unreachable database must never fail an update command — the
/// on-disk state files are the source of truth.
pub async fn persist_update_settings(state: &ApplyStateFile) {
    let Ok(db_url) = std::env::var("DATABASE_URL") else {
        eprintln!("warning: DATABASE_URL unset; update state not mirrored to settings");
        return;
    };
    if db_url.trim().is_empty() {
        eprintln!("warning: DATABASE_URL empty; update state not mirrored to settings");
        return;
    }
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&db_url)
        .await
    {
        Ok(p) => p,
        Err(err) => {
            eprintln!("warning: could not mirror update state to settings: {err}");
            return;
        }
    };
    let pairs: Vec<(String, String)> = vec![
        (
            "update.state".to_string(),
            serde_json::to_string(&state.state.as_str()).unwrap_or_default(),
        ),
        (
            "update.current_version".to_string(),
            serde_json::to_string(&state.current_version).unwrap_or_default(),
        ),
        (
            "update.target_tag".to_string(),
            serde_json::to_string(&state.target_tag).unwrap_or_default(),
        ),
        (
            "update.error".to_string(),
            serde_json::to_string(&state.error).unwrap_or_default(),
        ),
        (
            "update.updated_at".to_string(),
            serde_json::to_string(&state.updated_at).unwrap_or_default(),
        ),
    ];
    let names: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
    let values: Vec<String> = pairs.iter().map(|(_, v)| v.clone()).collect();
    // Same upsert shape as `SettingService` (`crates/core/src/settings.rs`).
    let res = sqlx::query(
        r#"
        INSERT INTO v2_settings (name, value, created_at, updated_at)
        SELECT u.name, u.value, NOW(), NOW()
        FROM UNNEST($1::text[], $2::text[]) AS u(name, value)
        ON CONFLICT (name)
        DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()
        "#,
    )
    .bind(&names)
    .bind(&values)
    .execute(&pool)
    .await;
    if let Err(err) = res {
        eprintln!("warning: could not mirror update state to settings: {err}");
    }
    pool.close().await;
}

/// Best-effort read of the `update.*` settings keys (for `update status`).
pub async fn read_update_settings() -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(db_url) = std::env::var("DATABASE_URL") else {
        return out;
    };
    let Ok(pool) = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&db_url)
        .await
    else {
        return out;
    };
    if let Ok(rows) = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT name, value FROM v2_settings WHERE name LIKE 'update.%'",
    )
    .fetch_all(&pool)
    .await
    {
        for (name, value) in rows {
            out.insert(name, value.unwrap_or_default());
        }
    }
    pool.close().await;
    out
}

// =============================================================================
// Engine glue: check / by-tag fetch / download+stage / re-verify
// =============================================================================

#[derive(Debug, serde::Deserialize)]
struct GithubReleaseJson {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GithubAssetJson>,
}

#[derive(Debug, serde::Deserialize)]
struct GithubAssetJson {
    name: String,
    #[serde(default, rename = "browser_download_url")]
    download_url: String,
    #[serde(default)]
    size: u64,
}

fn github_client() -> Result<reqwest::Client, ApplyError> {
    // Explicit redirect policy (R-L14), same as the engine's client:
    // `Policy::limited(5)` — GitHub release-asset downloads legitimately
    // 302 once to object storage, so `Policy::none()` would break
    // downloads; five bounds redirect loops.
    reqwest::Client::builder()
        .user_agent(format!("xboard-update-checker/{}", upd::current_version()))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| ApplyError::Engine(upd::UpdateError::Http(e.to_string())))
}

fn release_list_url(config: &UpdateCliConfig) -> Result<String, ApplyError> {
    let repo = config.repo_or_err()?;
    Ok(format!(
        "{}/repos/{}/releases?per_page=50",
        config.engine.api_base_url.trim_end_matches('/'),
        repo
    ))
}

fn info_from_github_release(
    rel: GithubReleaseJson,
    current: &str,
) -> Result<upd::UpdateInfo, ApplyError> {
    let latest = upd::parse_release_version(&rel.tag_name)
        .ok_or_else(|| upd::UpdateError::InvalidTag(rel.tag_name.clone()))?;
    let current_v = upd::parse_release_version(current)
        .ok_or_else(|| upd::UpdateError::InvalidVersion(current.to_string()))?;
    Ok(upd::UpdateInfo {
        has_update: latest > current_v,
        is_local_newer: current_v > latest,
        current_version: current.to_string(),
        latest_version: latest.to_string(),
        tag: rel.tag_name,
        release_notes: rel.body,
        html_url: rel.html_url,
        prerelease: rel.prerelease,
        published_at: rel.published_at,
        assets: rel
            .assets
            .into_iter()
            .filter(|a| !a.download_url.is_empty())
            .map(|a| upd::ReleaseAsset {
                name: a.name,
                download_url: a.download_url,
                size: a.size,
            })
            .collect(),
        from_cache: false,
        check_error: None,
    })
}

/// Fetch one explicit release by tag. Worker A's engine has no by-tag
/// fetch (its check only ever returns the newest applicable release), so
/// the CLI lists releases and picks the tag — same API, same asset rules.
/// A draft is never a candidate; a prerelease needs `UPDATE_ALLOW_PRERELEASE=1`.
async fn fetch_release_by_tag(
    config: &UpdateCliConfig,
    want: &str,
) -> Result<upd::UpdateInfo, ApplyError> {
    upd::validate_tag(want)?;
    let client = github_client()?;
    let mut req = client
        .get(release_list_url(config)?)
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = &config.github_token {
        req = req.bearer_auth(token);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| upd::UpdateError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(upd::UpdateError::Http(format!(
            "GitHub API returned {} for {}",
            resp.status(),
            config.repo_or_err().unwrap_or("")
        ))
        .into());
    }
    let releases: Vec<GithubReleaseJson> = resp
        .json()
        .await
        .map_err(|e| upd::UpdateError::Http(e.to_string()))?;
    let rel = releases
        .into_iter()
        .find(|r| r.tag_name == want)
        .ok_or(upd::UpdateError::NoReleaseFound)?;
    if rel.draft {
        return Err(upd::UpdateError::NoReleaseFound.into());
    }
    if rel.prerelease && !config.engine.allow_prerelease {
        return Err(upd::UpdateError::NoReleaseFound.into());
    }
    info_from_github_release(rel, upd::current_version())
}

async fn download_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, ApplyError> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| upd::UpdateError::Http(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(upd::UpdateError::Http(format!("GET {url} -> HTTP {}", resp.status())).into());
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(upd::UpdateError::DownloadTooLarge(len).into());
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| upd::UpdateError::Http(e.to_string()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(upd::UpdateError::DownloadTooLarge(bytes.len() as u64).into());
    }
    Ok(bytes.to_vec())
}

/// Re-verify a staged directory: the tarball hash must match its entry in
/// the saved `SHA256SUMS.txt`, and that file's signature must verify.
/// Never trust a staged dir blindly — `apply` calls this even when
/// `download` already verified, because the staged dir may have been
/// sitting on disk (or hand-placed) since then.
pub fn verify_staged_dir(
    config: &UpdateCliConfig,
    staged_dir: &Path,
    asset_name: &str,
) -> Result<upd::StagedUpdate, ApplyError> {
    let sums_path = staged_dir.join(upd::SHA256SUMS_NAME);
    let sig_path = staged_dir.join(upd::SHA256SUMS_SIG_NAME);
    let tarball_path = staged_dir.join(asset_name);
    let sums_bytes = fs::read(&sums_path).map_err(|_| upd::UpdateError::MissingChecksumFiles)?;
    let sig_bytes = fs::read(&sig_path).map_err(|_| upd::UpdateError::MissingChecksumFiles)?;
    upd::verify_signature(
        &sums_bytes,
        &sig_bytes,
        &config.engine.signing_public_key_hex,
    )?;
    let sums_text = String::from_utf8(sums_bytes).map_err(|_| {
        upd::UpdateError::InvalidChecksumFile("SHA256SUMS.txt is not valid UTF-8".to_string())
    })?;
    let sha256 = upd::verify_asset_hash(&fs::read(&tarball_path)?, &sums_text, asset_name)?;
    let tag = staged_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(upd::StagedUpdate {
        tag,
        asset_name: asset_name.to_string(),
        sha256,
        staged_dir: staged_dir.to_path_buf(),
        binaries: vec![tarball_path],
        verified_at: chrono::Utc::now().to_rfc3339(),
    })
}

/// Counts bytes read from a decompressed stream, so the 1 GiB cap can be
/// enforced on actual decompressed bytes rather than on the header-declared
/// sizes (R-L26): a header size is only a claim, and the gzip stream is
/// what actually lands on disk.
struct CountingReader<R: Read> {
    inner: R,
    bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

/// Extract a release tarball into `dest`.
///
/// The tarball has ONE top-level directory (`xboard-rust-<tag>-<arch>/`);
/// that prefix is stripped. Entries are validated before any write:
/// absolute paths, `..` components, symlinks/hardlinks and device nodes are
/// rejected — a malicious tarball must not write outside `dest`.
/// Extraction additionally refuses when the unpacked total exceeds 1 GiB
/// (zip-bomb guard in the same spirit as the theme system's caps).
/// A failed extraction removes `dest` again, so a mid-archive rejection
/// never leaves a partial payload dir behind for the next step to trust.
pub fn extract_tarball(tarball: &Path, dest: &Path) -> Result<(), ApplyError> {
    extract_tarball_with_cap(tarball, dest, MAX_UNPACKED_BYTES)
}

/// Maximum decompressed bytes a release tarball may expand to.
pub const MAX_UNPACKED_BYTES: u64 = 1024 * 1024 * 1024;

pub fn extract_tarball_with_cap(
    tarball: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), ApplyError> {
    let res = extract_tarball_inner(tarball, dest, max_bytes);
    if res.is_err() {
        // Best-effort: a partial payload must not survive a failed extract.
        let _ = fs::remove_dir_all(dest);
    }
    res
}

fn extract_tarball_inner(tarball: &Path, dest: &Path, max_bytes: u64) -> Result<(), ApplyError> {
    let file = File::open(tarball)?;
    let gz = flate2::read::GzDecoder::new(file);
    let unpacked = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counting = CountingReader {
        inner: gz,
        bytes: unpacked.clone(),
    };
    let mut archive = tar::Archive::new(counting);
    fs::create_dir_all(dest)?;
    let mut prefix: Option<PathBuf> = None;
    for entry in archive.entries().map_err(|e| {
        ApplyError::Engine(upd::UpdateError::InvalidResponse(format!(
            "tarball does not read: {e}"
        )))
    })? {
        let mut entry = entry.map_err(|e| {
            ApplyError::Engine(upd::UpdateError::InvalidResponse(format!(
                "tarball entry does not read: {e}"
            )))
        })?;
        let entry_path = entry.path().map_err(|e| {
            ApplyError::Engine(upd::UpdateError::InvalidResponse(format!(
                "tarball entry has a bad path: {e}"
            )))
        })?;
        if entry_path.is_absolute()
            || entry_path.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            })
        {
            return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                format!("tarball entry escapes the payload: {entry_path:?}"),
            )));
        }
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Directory => {}
            other => {
                return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                    format!(
                        "tarball entry {entry_path:?} has unsupported type {other:?} (no symlinks/devices)"
                    ),
                )));
            }
        }
        let first = entry_path.components().next().ok_or_else(|| {
            ApplyError::Engine(upd::UpdateError::InvalidResponse(
                "tarball has an empty entry path".to_string(),
            ))
        })?;
        let first = PathBuf::from(first.as_os_str());
        match &prefix {
            None => prefix = Some(first.clone()),
            Some(p) if *p != first => {
                return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                    format!("tarball has more than one top-level directory: {p:?} and {first:?}"),
                )));
            }
            _ => {}
        }
        let rel: PathBuf = entry_path.components().skip(1).collect();
        if rel.as_os_str().is_empty() {
            continue; // the top-level directory entry itself
        }
        let target = dest.join(&rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        entry.unpack(&target).map_err(|e| {
            ApplyError::Engine(upd::UpdateError::InvalidResponse(format!(
                "could not extract {rel:?}: {e}"
            )))
        })?;
        // Enforce the cap on decompressed bytes actually read (headers,
        // padding and file bodies all count), checked after every entry
        // so a bomb is stopped mid-archive instead of after the fact.
        if unpacked.load(std::sync::atomic::Ordering::Relaxed) > max_bytes {
            return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                format!("tarball unpacks to more than {max_bytes} bytes"),
            )));
        }
    }
    if prefix.is_none() {
        return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
            "tarball is empty".to_string(),
        )));
    }
    Ok(())
}

/// Download a release (latest applicable, or `--tag`), verify it via the
/// engine, save the checksum files into the staged dir (so `apply` can
/// re-verify later without network), and extract the payload. Idempotent:
/// an already-staged bundle is re-verified and re-extracted, not
/// re-downloaded.
pub async fn download_and_stage(
    config: &UpdateCliConfig,
    tag: Option<&str>,
) -> Result<upd::StagedUpdate, ApplyError> {
    let service = config.engine_service()?;
    let info = match tag {
        Some(want) => fetch_release_by_tag(config, want).await?,
        None => {
            let info = service.check_for_updates(false).await?;
            if !info.has_update {
                if let Some(err) = info.check_error {
                    return Err(ApplyError::Engine(upd::UpdateError::Http(format!(
                        "live check failed and no cached info exists: {err}"
                    ))));
                }
                return Err(ApplyError::Engine(upd::UpdateError::NoReleaseFound));
            }
            info
        }
    };
    upd::validate_tag(&info.tag)?;
    let staged_dir = config.staged_dir(&info.tag);
    let asset_name = upd::expected_asset_name(&info.tag, std::env::consts::ARCH)?;
    let tarball_path = staged_dir.join(&asset_name);
    let manifest_path = staged_dir.join(upd::STAGED_MANIFEST_NAME);
    if tarball_path.exists() && manifest_path.exists() {
        // Already staged: re-verify (never trust it blindly) and re-extract.
        eprintln!("re-verifying previously staged bundle for {}...", info.tag);
        record_progress(config, Some(&info.tag), "verifying");
        let staged = verify_staged_dir(config, &staged_dir, &asset_name)?;
        let payload_dir = staged_dir.join("payload");
        let _ = fs::remove_dir_all(&payload_dir);
        extract_tarball(&tarball_path, &payload_dir)?;
        let mut staged = staged;
        staged.binaries = vec![
            payload_dir.join("xboard-api"),
            payload_dir.join("xboard-cli"),
        ];
        upd::write_staged_manifest(&staged_dir, &staged)?;
        return Ok(staged);
    }

    record_progress(config, Some(&info.tag), "downloading");
    service.download_release(&info, None).await?;
    // The engine verifies in memory but does not persist the checksum
    // files; save them so `apply` can re-verify offline later.
    let sums_asset = info
        .assets
        .iter()
        .find(|a| a.name == upd::SHA256SUMS_NAME)
        .ok_or(upd::UpdateError::MissingChecksumFiles)?;
    let sig_asset = info
        .assets
        .iter()
        .find(|a| a.name == upd::SHA256SUMS_SIG_NAME)
        .ok_or(upd::UpdateError::MissingChecksumFiles)?;
    let client = github_client()?;
    let sums_bytes = download_bytes(
        &client,
        &sums_asset.download_url,
        upd::MAX_CHECKSUM_FILE_BYTES,
    )
    .await?;
    let sig_bytes = download_bytes(
        &client,
        &sig_asset.download_url,
        upd::MAX_CHECKSUM_FILE_BYTES,
    )
    .await?;
    fs::write(staged_dir.join(upd::SHA256SUMS_NAME), &sums_bytes)?;
    fs::write(staged_dir.join(upd::SHA256SUMS_SIG_NAME), &sig_bytes)?;
    // Re-verify from the files just written (proves the on-disk state).
    record_progress(config, Some(&info.tag), "verifying");
    let staged = verify_staged_dir(config, &staged_dir, &asset_name)?;
    let payload_dir = staged_dir.join("payload");
    extract_tarball(&tarball_path, &payload_dir)?;
    let mut staged = staged;
    staged.binaries = vec![
        payload_dir.join("xboard-api"),
        payload_dir.join("xboard-cli"),
    ];
    upd::write_staged_manifest(&staged_dir, &staged)?;
    Ok(staged)
}

// =============================================================================
// PG backup (engine command builder + CLI password handling)
// =============================================================================

/// Split a Postgres URL into (URL without password, percent-decoded
/// password). Worker A's `build_pg_backup_command` takes the URL as the
/// `--dbname` argument — passing a URL that still contains the password
/// would expose it in `ps` output, so the CLI strips it here and hands the
/// password to `pg_dump` via the `PGPASSWORD` environment variable instead.
pub fn split_db_url_password(db_url: &str) -> Result<(String, String), ApplyError> {
    let mut url = url::Url::parse(db_url)
        .map_err(|e| ApplyError::BackupFailed(format!("database URL does not parse: {e}")))?;
    if url.scheme() != "postgres" && url.scheme() != "postgresql" {
        return Err(ApplyError::BackupFailed(format!(
            "unsupported database URL scheme {:?}",
            url.scheme()
        )));
    }
    if url.username().is_empty() {
        return Err(ApplyError::BackupFailed(
            "database URL has no username".to_string(),
        ));
    }
    if url.path().trim_start_matches('/').is_empty() {
        return Err(ApplyError::BackupFailed(
            "database URL has no database name".to_string(),
        ));
    }
    let password = percent_decode(url.password().unwrap_or(""));
    url.set_password(None).map_err(|_| {
        ApplyError::BackupFailed("could not strip password from database URL".to_string())
    })?;
    Ok((url.to_string(), password))
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// True when a `pg_dump` binary is runnable. Checked before any backup is
/// attempted; a missing binary fails the apply CLOSED.
pub fn pg_dump_available() -> bool {
    Command::new("pg_dump")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn db_url_for_backup() -> Result<String, ApplyError> {
    std::env::var("MIGRATION_DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            ApplyError::BackupFailed(
                "neither MIGRATION_DATABASE_URL nor DATABASE_URL is set".to_string(),
            )
        })
}

/// Fail-closed error for a missing `pg_dump`. The remediation is
/// deployment-specific: on a host install the operator installs the
/// PostgreSQL client package, while in Docker the binary comes from the
/// image (or `pg_dump` is run from the postgres container). A single
/// Docker-flavoured message would send a host operator down the wrong
/// path, so the strategy picks the wording.
pub fn pg_dump_missing_error(restart: RestartStrategy) -> ApplyError {
    match restart {
        RestartStrategy::Docker => ApplyError::BackupFailed(
            "pg_dump is not available in this image/container — refusing to \
             apply without a database backup (install postgresql-client or \
             run pg_dump from the postgres container)"
                .to_string(),
        ),
        RestartStrategy::Systemd | RestartStrategy::Direct => ApplyError::BackupFailed(
            "pg_dump is not available — refusing to apply without a database \
             backup. On a host install, install the PostgreSQL client \
             package (Debian/Ubuntu: `apt install postgresql-client`) so \
             `pg_dump` is on PATH for the update user"
                .to_string(),
        ),
    }
}

/// Run the pre-update `pg_dump` (custom format) into `output_path`.
/// Fails CLOSED when `pg_dump` is missing or the dump fails.
fn run_pg_backup(config: &UpdateCliConfig, output_path: &Path) -> Result<(), ApplyError> {
    if !pg_dump_available() {
        return Err(pg_dump_missing_error(config.restart));
    }
    let db_url = db_url_for_backup()?;
    let (clean_url, password) = split_db_url_password(&db_url)?;
    let mut cmd = upd::build_pg_backup_command(&clean_url, output_path);
    cmd.env("PGPASSWORD", password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| ApplyError::BackupFailed(format!("could not execute pg_dump: {e}")))?;
    if !out.status.success() {
        return Err(ApplyError::BackupFailed(format!(
            "pg_dump failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

// =============================================================================
// Atomic swap
// =============================================================================

/// One recorded swap step. `backup` is `None` when the target did not exist
/// before the swap (fresh file — rollback deletes the target instead).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapStepRecord {
    pub staged: PathBuf,
    pub target: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
    #[serde(default)]
    pub completed: bool,
    pub is_dir: bool,
}

/// Entries the updater swaps, relative to the extracted payload (source) and
/// to the install root (target). `rules/` is compile-time embedded and
/// `deploy/` is first-boot-only, so neither is swapped; operator files
/// (`install.sh`, `docker-compose.yml`, `.env.example`, `README.md`,
/// `LICENSE`) are never touched by an automated update.
pub const SWAP_ENTRIES: &[(&str, &str)] = &[
    // (payload-relative source, install-root-relative target)
    ("xboard-api", "bin/xboard-api"),
    ("xboard-cli", "bin/xboard-cli"),
    ("web-user/dist", "web-user/dist"),
    ("web-admin/dist", "web-admin/dist"),
    ("migrations", "migrations"),
];

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), target)?;
        }
        // Symlinks and special files are never copied (a snapshot must be a
        // plain tree the updater itself can restore).
    }
    Ok(())
}

fn resolve_swap_target(config: &UpdateCliConfig, rel: &str) -> PathBuf {
    match rel {
        "bin/xboard-api" => config.bin_dir.join("xboard-api"),
        "bin/xboard-cli" => config.bin_dir.join("xboard-cli"),
        "web-user/dist" => config.web_user_dist(),
        "web-admin/dist" => config.web_admin_dist(),
        "migrations" => config.install_root.join("migrations"),
        other => config.install_root.join(other),
    }
}

/// Move `src` onto `dst`, across filesystems when necessary (R-H1).
///
/// Plain `fs::rename` first (atomic, same-filesystem fast path). When the
/// kernel refuses with `EXDEV` — the documented Docker layout stages the
/// payload in the `updates_data` volume while targets live in `bin_data`
/// and the image layer, so a rename-only swap can never succeed there —
/// fall back to copy-then-rename *within the target filesystem*: copy to
/// a temp name next to `dst`, rename the temp onto `dst` (same filesystem,
/// so rename works), then remove `src`. A failed fallback removes the temp
/// so a half-copied move never leaves a stray file behind. Symlinks are
/// never moved (swap inputs are regular files/dirs by construction:
/// tarball extraction rejects symlinks and snapshots only copy files).
pub fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
        Err(e) => return Err(e),
    }
    // Cross-device fallback: stage the copy next to the destination so
    // the final rename stays on the destination filesystem.
    let parent = dst.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination has no parent directory",
        )
    })?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".move-tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let res = move_path_copy_then_rename(src, dst, &tmp);
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&tmp);
    }
    res
}

fn move_path_copy_then_rename(src: &Path, dst: &Path, tmp: &Path) -> std::io::Result<()> {
    if let Some(parent) = tmp.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = fs::metadata(src)?;
    if meta.is_dir() {
        copy_dir_recursive(src, tmp)?;
    } else if meta.is_file() {
        // `fs::copy` preserves the source's permission bits, so a copied
        // binary stays executable; `execute_swap_step` still chmods 0755
        // defensively after the move.
        fs::copy(src, tmp)?;
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cannot move non-file non-directory {}", src.display()),
        ));
    }
    fs::rename(tmp, dst)?;
    // `dst` now holds the copy; remove the source. A failure here must be
    // reported, not swallowed: the caller rolls back, and a duplicate
    // target would break the next step.
    if meta.is_dir() {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

/// Build the swap plan for a staged payload. Validates BEFORE any rename:
/// every payload entry must exist, and every target's parent must exist (or
/// be creatable). A validation failure leaves the install tree untouched.
pub fn build_swap_plan(
    config: &UpdateCliConfig,
    payload_dir: &Path,
    backup_dir: &Path,
) -> Result<Vec<SwapStepRecord>, ApplyError> {
    let mut steps = Vec::new();
    for (src_rel, target_rel) in SWAP_ENTRIES {
        let staged = payload_dir.join(src_rel);
        let meta = fs::metadata(&staged).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "staged payload is missing {src_rel}: {e} (release bundle incomplete?)"
            ))
        })?;
        let target = resolve_swap_target(config, target_rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let backup = if target.exists() {
            Some(backup_dir.join(target_rel))
        } else {
            None
        };
        if let Some(b) = &backup
            && let Some(parent) = b.parent()
        {
            fs::create_dir_all(parent)?;
        }
        steps.push(SwapStepRecord {
            staged,
            target,
            backup,
            completed: false,
            is_dir: meta.is_dir(),
        });
    }
    Ok(steps)
}

/// Execute one step: `target -> backup` (when it exists), then
/// `staged -> target`, then fsync the target's parent directory.
/// Renaming a running executable is safe on Linux: the old process keeps
/// running from its renamed inode until it exits. Both moves go through
/// [`move_path`], so a cross-device layout (staged payload in the updates
/// volume, targets in the bin/image volumes) copies instead of failing
/// with `EXDEV` (R-H1).
fn execute_swap_step(step: &mut SwapStepRecord) -> Result<(), ApplyError> {
    if let Some(backup) = &step.backup {
        if let Some(parent) = backup.parent() {
            fs::create_dir_all(parent)?;
        }
        // The snapshot taken earlier in this apply already copied the
        // live tree into the same backup path (notably `migrations/`):
        // renaming a directory onto that non-empty copy fails with
        // ENOTEMPTY, so a real apply could never get past the
        // migrations step. The snapshot copy and the live target hold
        // the same content — nothing writes the install tree between
        // the snapshot and the swap under the update lock — so drop
        // the snapshot's copy first; the target moved aside below
        // becomes the backup. Files need no such step: rename replaces
        // an existing file. (Found by the host rollback test, which is
        // the first test to snapshot before swapping, as apply does.)
        if backup.is_dir() {
            fs::remove_dir_all(backup).map_err(|e| {
                ApplyError::SwapFailed(format!(
                    "could not clear snapshot copy at {}: {e}",
                    backup.display()
                ))
            })?;
        }
        move_path(&step.target, backup).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not move {} aside to {}: {e}",
                step.target.display(),
                backup.display()
            ))
        })?;
    }
    move_path(&step.staged, &step.target).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not install {} to {}: {e}",
            step.staged.display(),
            step.target.display()
        ))
    })?;
    if let Some(parent) = step.target.parent() {
        fsync_dir(parent).map_err(|e| {
            ApplyError::SwapFailed(format!("could not fsync {}: {e}", parent.display()))
        })?;
    }
    // Binaries must stay executable after the rename (tar preserves modes,
    // but a defensive chmod costs nothing and a non-executable API is a
    // bricked panel).
    if !step.is_dir {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&step.target, fs::Permissions::from_mode(0o755));
        }
    }
    step.completed = true;
    Ok(())
}

/// Whether a step's backup can actually be restored (R-H2). A missing or
/// zero-byte backup must be caught BEFORE the target is moved aside —
/// otherwise the target ends up in `*.rollback-trash` with nothing to
/// restore from and the panel is bricked. A directory backup only needs
/// to exist (an empty directory legitimately restores an empty tree, e.g.
/// a `migrations/` dir with no files yet); a file backup must be
/// non-empty (a zero-byte binary could never execute).
pub fn backup_usable(step: &SwapStepRecord) -> Result<(), ApplyError> {
    let Some(backup) = &step.backup else {
        // Fresh file: the target did not exist before the swap, so there
        // is nothing to restore — inverting just removes the target.
        return Ok(());
    };
    let meta = fs::metadata(backup).map_err(|_| {
        ApplyError::RollbackFailed(format!(
            "backup {} for {} no longer exists; refusing to move the live \
             target aside (it would be stranded in *.rollback-trash)",
            backup.display(),
            step.target.display()
        ))
    })?;
    if meta.is_file() && meta.len() == 0 {
        return Err(ApplyError::RollbackFailed(format!(
            "backup {} for {} is empty (0 bytes); refusing to restore it",
            backup.display(),
            step.target.display()
        )));
    }
    Ok(())
}

/// Invert one completed step: remove the newly installed target, move the
/// backup back. Used by rollback; never leaves both a target and a backup
/// behind for the same step. The backup is verified BEFORE the target is
/// touched (see [`backup_usable`]); both moves go through [`move_path`]
/// so a cross-device layout works here too (R-H1).
fn invert_swap_step(step: &SwapStepRecord) -> Result<(), ApplyError> {
    backup_usable(step)?;
    // Move the new target out of the way first (to a trash name that cannot
    // collide with a real path), then restore the backup.
    let trash = step.target.with_extension("rollback-trash");
    let _ = fs::remove_file(&trash);
    let _ = fs::remove_dir_all(&trash);
    if step.target.exists() {
        move_path(&step.target, &trash).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not move {} aside during rollback: {e}",
                step.target.display()
            ))
        })?;
    }
    if let Some(backup) = &step.backup {
        move_path(backup, &step.target).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not restore {} from {}: {e}",
                step.target.display(),
                backup.display()
            ))
        })?;
        // A restored binary must stay executable (same defensive chmod as
        // the forward swap; the copy fallback preserves modes, but a
        // non-executable API is a bricked panel).
        if !step.is_dir {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&step.target, fs::Permissions::from_mode(0o755));
            }
        }
    }
    if trash.exists() {
        if trash.is_dir() {
            fs::remove_dir_all(&trash).ok();
        } else {
            fs::remove_file(&trash).ok();
        }
    }
    if let Some(parent) = step.target.parent() {
        fsync_dir(parent).ok();
    }
    Ok(())
}

/// Snapshot the current install tree into `backup_dir`: both binaries,
/// `.env` when present, the `.version` marker when present (R-M3: the
/// marker is what the entrypoint compares on the next boot, so a rollback
/// must restore it too), and the `migrations/` directory. The snapshot is
/// the operator's safety net and the source of the per-step backups (the
/// swap moves targets into `backup_dir/<rel>`, the same tree).
pub fn snapshot_current(
    config: &UpdateCliConfig,
    backup_dir: &Path,
) -> Result<Vec<PathBuf>, ApplyError> {
    fs::create_dir_all(backup_dir)?;
    let mut snapshotted = Vec::new();
    for name in ["xboard-api", "xboard-cli"] {
        let src = config.bin_dir.join(name);
        if src.exists() {
            let dst = backup_dir.join("bin").join(name);
            fs::create_dir_all(dst.parent().unwrap())?;
            fs::copy(&src, &dst)?;
            snapshotted.push(dst);
        }
    }
    let version_src = config.bin_dir.join(VERSION_MARKER_NAME);
    if version_src.exists() {
        let dst = backup_dir.join("bin").join(VERSION_MARKER_NAME);
        fs::create_dir_all(dst.parent().unwrap())?;
        fs::copy(&version_src, &dst)?;
        snapshotted.push(dst);
    }
    let env_src = config.install_root.join(".env");
    if env_src.exists() {
        let dst = backup_dir.join(".env");
        fs::copy(&env_src, &dst)?;
        snapshotted.push(dst);
    }
    let mig_src = config.install_root.join("migrations");
    if mig_src.is_dir() {
        copy_dir_recursive(&mig_src, &backup_dir.join("migrations"))?;
        snapshotted.push(backup_dir.join("migrations"));
    }
    let mut manifest = String::new();
    for path in &snapshotted {
        if path.is_file()
            && let Ok(hash) = upd::sha256_file(path)
        {
            manifest.push_str(&format!("{}  {}\n", hash, path.display()));
        }
    }
    // The `migrations/` entry above is a directory, so its files were not
    // hashed by the loop: hash every file under the snapshotted migrations
    // tree explicitly (R-L26), sorted for a deterministic manifest.
    append_dir_hashes(&backup_dir.join("migrations"), &mut manifest);
    fs::write(backup_dir.join("snapshot-manifest.txt"), manifest)?;
    Ok(snapshotted)
}

/// Append `"<sha256>  <path>"` lines for every regular file under `dir`
/// (recursive, sorted) to `manifest`. No-op when `dir` does not exist.
fn append_dir_hashes(dir: &Path, manifest: &mut String) {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => collect(&path, out),
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }
    let mut files = Vec::new();
    collect(dir, &mut files);
    files.sort();
    for path in files {
        if let Ok(hash) = upd::sha256_file(&path) {
            manifest.push_str(&format!("{}  {}\n", hash, path.display()));
        }
    }
}

/// Name of the entrypoint's version marker inside the binary volume
/// (`/app/bin/.version`). The entrypoint copies image binaries over the
/// volume only when the image version is strictly newer than this marker,
/// so a self-update MUST keep it in step with the installed binaries
/// (R-M3) or the next image deploy silently downgrades them with no DB
/// rollback.
pub const VERSION_MARKER_NAME: &str = ".version";

/// Atomically write the version marker (`tmp file + rename` in the same
/// directory, then fsync) so a crash mid-write never leaves a torn marker.
pub fn write_version_marker(bin_dir: &Path, version: &str) -> Result<(), ApplyError> {
    fs::create_dir_all(bin_dir)?;
    let path = bin_dir.join(VERSION_MARKER_NAME);
    let tmp = bin_dir.join(".version.tmp");
    fs::write(&tmp, version.trim()).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not write version marker {}: {e}",
            tmp.display()
        ))
    })?;
    fs::rename(&tmp, &path).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not publish version marker {}: {e}",
            path.display()
        ))
    })?;
    fsync_dir(bin_dir).ok();
    Ok(())
}

/// Restore the version marker after a rollback: the snapshot's copy when
/// one was taken, else the version recorded as running before this apply
/// (`state.current_version` — still the pre-apply version at this point,
/// because `apply_update` only advances it on success). Best-effort: a
/// stale marker is corrected by the next successful apply, but a missing
/// marker would make the entrypoint re-copy the image binaries on boot.
fn restore_version_marker(config: &UpdateCliConfig, state: &ApplyStateFile) {
    if let Some(backup_dir) = &state.backup_dir {
        let snap = backup_dir.join("bin").join(VERSION_MARKER_NAME);
        if snap.exists() && fs::copy(&snap, config.bin_dir.join(VERSION_MARKER_NAME)).is_ok() {
            return;
        }
    }
    if !state.current_version.trim().is_empty() {
        let _ = write_version_marker(&config.bin_dir, &state.current_version);
    }
}

/// How many `backup/<tag>/` trees to keep (R-L26). The newest backups are
/// kept; older ones are pruned at the start of each apply so the updates
/// volume cannot grow without bound. The backup referenced by the current
/// `apply.json` is always protected, even if it is not among the newest.
pub const BACKUP_RETENTION_COUNT: usize = 3;

/// Delete old `backup/<tag>/` trees under `update_dir`, keeping the
/// `keep` most recently modified plus `protect` (never deleted, typically
/// the backup the current `apply.json` references). Returns how many
/// trees were removed. Missing backup root is not an error.
pub fn prune_old_backups(
    update_dir: &Path,
    keep: usize,
    protect: Option<&Path>,
) -> Result<usize, ApplyError> {
    let backup_root = update_dir.join("backup");
    let Ok(rd) = fs::read_dir(&backup_root) else {
        return Ok(0);
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if let Some(p) = protect
            && path == *p
        {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        dirs.push((mtime, path));
    }
    // Newest first; a name tiebreak keeps the order deterministic.
    dirs.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let mut removed = 0;
    for (_, path) in dirs.iter().skip(keep) {
        if fs::remove_dir_all(path).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Preserve the previous apply's rollback record before a new apply
/// overwrites `apply.json` (R-L26). When the existing record has completed
/// swap steps, copy it to `apply-<tag>.json` so a second apply no longer
/// destroys the first (failed) apply's rollback record — the old backup
/// stays on disk under its tag and the archived record still references
/// it. Returns the archive path, or `None` when there was nothing to
/// preserve.
pub fn archive_previous_apply_record(
    config: &UpdateCliConfig,
) -> Result<Option<PathBuf>, ApplyError> {
    let path = config.apply_state_path();
    let Ok(state) = ApplyStateFile::load(&path) else {
        return Ok(None);
    };
    if !state.swap_steps.iter().any(|s| s.completed) {
        return Ok(None);
    }
    let Some(tag) = state.target_tag.clone() else {
        return Ok(None);
    };
    upd::validate_tag(&tag)?;
    let dest = config.update_dir().join(format!("apply-{tag}.json"));
    fs::copy(&path, &dest)?;
    Ok(Some(dest))
}

// =============================================================================
// Restart + health gate
// =============================================================================

fn read_pid_file(pid_file: &Path) -> Result<u32, ApplyError> {
    let raw = fs::read_to_string(pid_file).map_err(|e| {
        ApplyError::Io(format!(
            "could not read API pidfile {}: {e} (is the API running under the \
             entrypoint supervisor? check XBOARD_PID_FILE)",
            pid_file.display()
        ))
    })?;
    raw.trim().parse::<u32>().map_err(|_| {
        ApplyError::Io(format!(
            "pidfile {} does not contain a pid: {raw:?}",
            pid_file.display()
        ))
    })
}

/// Whether a pid is still a live process. A zombie still has a `/proc`
/// entry until its parent reaps it, but it has already exited — treating
/// it as alive would make `wait_pid_gone` (and therefore `stop_api`)
/// time out on an unreaped child: in the test the updater's own `sleep`
/// child is reaped only after `stop_api` returns, and in production the
/// API's parent (the entrypoint supervisor) may not have reaped it yet
/// when the updater checks. State `Z` in `/proc/<pid>/stat` is gone.
fn pid_alive(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(after) = stat.rsplit_once(") ") else {
        return true; // Unparseable stat: assume alive, fail closed.
    };
    after.1.split_whitespace().next() != Some("Z")
}

/// Send a signal with the `sh` builtin `kill`. The workspace forbids
/// `unsafe_code`, and calling `libc::kill` needs an `unsafe` block under
/// edition 2024, so the shell builtin is used instead (`/bin/sh` exists in
/// the Debian runtime image and in any bare-metal Linux host).
fn signal_pid(pid: u32, sig: &str) -> Result<(), ApplyError> {
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -{sig} {pid}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if !status.success() && pid_alive(pid) {
        return Err(ApplyError::Io(format!(
            "could not signal pid {pid} (kill -{sig} failed and the process is still alive)"
        )));
    }
    Ok(())
}

fn wait_pid_gone(pid: u32, timeout: Duration) -> Result<(), ApplyError> {
    let start = Instant::now();
    while pid_alive(pid) {
        if start.elapsed() > timeout {
            return Err(ApplyError::HealthGateFailed(format!(
                "API pid {pid} did not exit within {}s",
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Path of the supervisor-pause marker (`deploy/entrypoint.sh` honours
/// it): written next to the API pidfile, i.e. `/app/run/api-paused` in
/// Docker. While a fresh marker exists the entrypoint does not relaunch
/// the API, so a PG restore runs with no writer. A stale marker (> 10 min)
/// is removed by the entrypoint itself, so an updater that dies
/// mid-restore cannot wedge the panel forever.
fn supervisor_pause_marker(config: &UpdateCliConfig) -> PathBuf {
    config
        .pid_file
        .parent()
        .map(|d| d.join("api-paused"))
        .unwrap_or_else(|| PathBuf::from("/app/run/api-paused"))
}

/// Pause the entrypoint supervisor before a PG restore (Docker only).
/// Returns true when a marker was written (the caller must resume it).
/// Other strategies have no supervisor loop, so nothing is paused.
fn pause_supervisor_for_restore(config: &UpdateCliConfig) -> bool {
    if !matches!(config.restart, RestartStrategy::Docker) {
        return false;
    }
    let marker = supervisor_pause_marker(config);
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let content = format!(
        "{}\n{}",
        std::process::id(),
        chrono::Utc::now().to_rfc3339()
    );
    fs::write(&marker, content).is_ok()
}

/// Remove a pause marker written by [`pause_supervisor_for_restore`].
fn resume_supervisor(config: &UpdateCliConfig) {
    let _ = fs::remove_file(supervisor_pause_marker(config));
}

/// Stop the API (SIGTERM the pidfile pid and wait for exit; `systemctl
/// stop` for the systemd strategy). A missing pidfile means the API is
/// not running under a supervisor and counts as already stopped. Used
/// before a PG restore (R-L21) so no writer is live during the restore.
pub fn stop_api(config: &UpdateCliConfig) -> Result<(), ApplyError> {
    match config.restart {
        RestartStrategy::Docker | RestartStrategy::Direct => {
            let raw = match fs::read_to_string(&config.pid_file) {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    eprintln!("warning: no API pidfile; assuming the API is not running");
                    return Ok(());
                }
                Err(e) => {
                    return Err(ApplyError::Io(format!(
                        "could not read API pidfile {}: {e}",
                        config.pid_file.display()
                    )));
                }
            };
            let pid: u32 = raw.trim().parse().map_err(|_| {
                ApplyError::Io(format!(
                    "pidfile {} does not contain a pid: {raw:?}",
                    config.pid_file.display()
                ))
            })?;
            if pid == 1 {
                return Err(ApplyError::Io(
                    "API pid is 1: the API is PID 1, so stopping it would kill \
                     this container. Run the container with the entrypoint \
                     supervisor (deploy/entrypoint.sh) so the API is a \
                     supervised child, not PID 1."
                        .to_string(),
                ));
            }
            if !pid_alive(pid) {
                return Ok(());
            }
            eprintln!("stopping API pid {pid}...");
            signal_pid(pid, "TERM")?;
            wait_pid_gone(pid, Duration::from_secs(30))
        }
        RestartStrategy::Systemd => {
            let status = Command::new("systemctl")
                .arg("stop")
                .arg(&config.systemd_unit)
                .status()
                .map_err(|e| ApplyError::Io(format!("could not run systemctl: {e}")))?;
            if !status.success() {
                return Err(ApplyError::Io(format!(
                    "systemctl stop {} failed",
                    config.systemd_unit
                )));
            }
            Ok(())
        }
    }
}

/// Restart the API after the swap, per strategy. Returns once the new
/// process is believed to be running (health is gated separately).
pub fn restart_api(config: &UpdateCliConfig) -> Result<(), ApplyError> {
    match config.restart {
        RestartStrategy::Docker => {
            let pid = read_pid_file(&config.pid_file)?;
            if pid == 1 {
                return Err(ApplyError::Io(
                    "API pid is 1: the API is PID 1, so killing it would kill \
                     this container and the detached updater with it. Run the \
                     container with the entrypoint supervisor \
                     (deploy/entrypoint.sh) so the API is a supervised child, \
                     not PID 1."
                        .to_string(),
                ));
            }
            eprintln!("stopping API pid {pid} (supervisor will relaunch it)...");
            signal_pid(pid, "TERM")?;
            wait_pid_gone(pid, Duration::from_secs(30))?;
            // The supervisor relaunches; wait for a fresh pidfile.
            let start = Instant::now();
            loop {
                if let Ok(new_pid) = read_pid_file(&config.pid_file)
                    && new_pid != pid
                    && pid_alive(new_pid)
                {
                    eprintln!("API relaunched as pid {new_pid}");
                    return Ok(());
                }
                if start.elapsed() > Duration::from_secs(30) {
                    // Fall through to the health gate: the supervisor may
                    // write the pidfile a moment after the socket opens.
                    eprintln!("warning: no fresh pidfile within 30s; proceeding to health gate");
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        RestartStrategy::Systemd => {
            let status = Command::new("systemctl")
                .arg("restart")
                .arg(&config.systemd_unit)
                .status()
                .map_err(|e| ApplyError::Io(format!("could not run systemctl: {e}")))?;
            if !status.success() {
                return Err(ApplyError::Io(format!(
                    "systemctl restart {} failed",
                    config.systemd_unit
                )));
            }
            Ok(())
        }
        RestartStrategy::Direct => {
            if let Ok(pid) = read_pid_file(&config.pid_file)
                && pid_alive(pid)
            {
                eprintln!("stopping API pid {pid}...");
                signal_pid(pid, "TERM")?;
                wait_pid_gone(pid, Duration::from_secs(30))?;
            }
            let api = config.bin_dir.join("xboard-api");
            let log = File::options()
                .create(true)
                .append(true)
                .open(config.update_dir().join("xboard-api.log"))
                .unwrap_or_else(|_| File::create("/dev/null").expect("dev null"));
            let stdout = log
                .try_clone()
                .unwrap_or_else(|_| File::create("/dev/null").expect("dev null"));
            Command::new(&api)
                .stdin(Stdio::null())
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(log))
                .spawn()
                .map_err(|e| ApplyError::Io(format!("could not start {}: {e}", api.display())))?;
            Ok(())
        }
    }
}

/// Poll `GET <health_url>` until `required_consecutive` HTTP 200s in a row
/// arrive, or `timeout` elapses. Plain-HTTP over a raw TCP socket (the
/// health endpoint is loopback HTTP; no TLS client needed).
pub fn poll_health(
    health_url: &str,
    timeout: Duration,
    required_consecutive: u32,
) -> Result<(), ApplyError> {
    let url = health_url
        .strip_prefix("http://")
        .ok_or_else(|| ApplyError::HealthGateFailed("health URL must be http://".to_string()))?;
    let (hostport, path) = match url.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (url, "/".to_string()),
    };
    let start = Instant::now();
    let mut consecutive = 0u32;
    let mut last_err = "no attempt made".to_string();
    while start.elapsed() < timeout {
        match std::net::TcpStream::connect(hostport) {
            Ok(mut stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                let req =
                    format!("GET {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
                if stream.write_all(req.as_bytes()).is_ok() {
                    let mut buf = [0u8; 4096];
                    match stream.read(&mut buf) {
                        Ok(n) => {
                            let head = String::from_utf8_lossy(&buf[..n]);
                            if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
                            {
                                consecutive += 1;
                                if consecutive >= required_consecutive {
                                    return Ok(());
                                }
                            } else {
                                consecutive = 0;
                                last_err =
                                    head.lines().next().unwrap_or("empty response").to_string();
                            }
                        }
                        Err(e) => {
                            consecutive = 0;
                            last_err = format!("read failed: {e}");
                        }
                    }
                } else {
                    consecutive = 0;
                    last_err = "write failed".to_string();
                }
            }
            Err(e) => {
                consecutive = 0;
                last_err = format!("connect failed: {e}");
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(ApplyError::HealthGateFailed(format!(
        "no {required_consecutive} consecutive healthy responses within {}s (last: {last_err})",
        timeout.as_secs()
    )))
}

/// Run migrations with the NEW binary (it carries the new embedded
/// migrations). The CLI's own `__run-migrations` hidden subcommand does the
/// work; this spawns it and fails closed on any non-zero exit.
fn run_migrations_with_new_binary(config: &UpdateCliConfig) -> Result<(), ApplyError> {
    let new_cli = config.bin_dir.join("xboard-cli");
    let out = Command::new(&new_cli)
        .arg("__run-migrations")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            ApplyError::MigrationFailed(format!("could not execute {}: {e}", new_cli.display()))
        })?;
    if !out.status.success() {
        return Err(ApplyError::MigrationFailed(format!(
            "new xboard-cli __run-migrations failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    eprintln!(
        "migrations ok: {}",
        String::from_utf8_lossy(&out.stdout).trim()
    );
    Ok(())
}

/// Run migrations with the current process's embedded set (used by the hidden
/// `__run-migrations` subcommand itself).
pub async fn run_migrations_now() -> anyhow::Result<()> {
    let db_url = std::env::var("MIGRATION_DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .context("neither MIGRATION_DATABASE_URL nor DATABASE_URL is set")?;
    let pool = xboard_core::db::create_migration_pg_pool(&db_url).await?;
    let res = xboard_core::db::run_migrations(&pool).await;
    pool.close().await;
    res?;
    println!("migrations applied");
    Ok(())
}

// =============================================================================
// Orchestration: apply / rollback
// =============================================================================

/// Resolve (and if necessary download) the staged bundle for `tag`.
async fn resolve_staged(
    config: &UpdateCliConfig,
    tag: Option<&str>,
) -> Result<upd::StagedUpdate, ApplyError> {
    if let Some(want) = tag {
        upd::validate_tag(want)?;
        let staged_dir = config.staged_dir(want);
        let asset = upd::expected_asset_name(want, std::env::consts::ARCH)?;
        if staged_dir.join(&asset).exists() && staged_dir.join(upd::STAGED_MANIFEST_NAME).exists() {
            eprintln!("re-verifying previously staged bundle for {want}...");
            record_progress(config, Some(want), "verifying");
            let staged = verify_staged_dir(config, &staged_dir, &asset)?;
            let payload_dir = staged_dir.join("payload");
            let _ = fs::remove_dir_all(&payload_dir);
            extract_tarball(&staged_dir.join(&asset), &payload_dir)?;
            let mut staged = staged;
            staged.binaries = vec![
                payload_dir.join("xboard-api"),
                payload_dir.join("xboard-cli"),
            ];
            upd::write_staged_manifest(&staged_dir, &staged)?;
            return Ok(staged);
        }
        return download_and_stage(config, Some(want)).await;
    }
    download_and_stage(config, None).await
}

/// `update apply`: the full detached sequence. On any failure at or after
/// the swap, roll back (restore backups, restart, health-gate again) and
/// record `RolledBack` (or `Failed` if rollback itself cannot get healthy).
pub async fn apply_update(
    config: &UpdateCliConfig,
    tag: Option<&str>,
    restore_db: bool,
) -> Result<(), ApplyError> {
    config.repo_or_err()?;
    fs::create_dir_all(config.update_dir())?;
    let _lock = upd::acquire_update_lock(config.update_dir())?;
    let mut state = ApplyStateFile::load_or_default(&config.apply_state_path());
    // Preserve the previous apply's rollback record before this apply
    // overwrites it (R-L26), and prune old backups (bounded retention).
    // The backup the current record references is protected from pruning.
    if let Ok(Some(archived)) = archive_previous_apply_record(config) {
        eprintln!("preserved previous apply record at {}", archived.display());
    }
    if let Ok(pruned) = prune_old_backups(
        config.update_dir(),
        BACKUP_RETENTION_COUNT,
        state.backup_dir.as_deref(),
    ) && pruned > 0
    {
        eprintln!("pruned {pruned} old update backup(s)");
    }
    state.state = upd::UpdateState::Applying;
    state.error = None;
    state.swap_steps = Vec::new();
    state.pg_restored = None;
    state.save(&config.apply_state_path())?;
    record_shared_state(
        config,
        upd::UpdateState::Applying,
        tag.map(str::to_string),
        None,
    );

    let result = apply_update_inner(config, tag, restore_db, &mut state).await;
    match &result {
        Ok(()) => {
            state.state = upd::UpdateState::Applied;
            state.error = None;
            // The new version is now the running version: advance the
            // record so a later rollback's version-marker fallback (and
            // `update status`) reports the right pre-apply version.
            if let Some(target) = &state.target_tag
                && let Some(v) = upd::parse_release_version(target)
            {
                state.current_version = v.to_string();
            }
        }
        Err(err) => {
            // apply_update_inner already attempted rollback where relevant
            // and recorded the final state; keep its verdict, only fill in
            // the error text if it is still blank.
            if state.state != upd::UpdateState::RolledBack {
                state.state = upd::UpdateState::Failed;
            }
            if state.error.is_none() {
                state.error = Some(err.to_string());
            }
        }
    }
    state.save(&config.apply_state_path())?;
    record_shared_state(
        config,
        state.state,
        state.target_tag.clone(),
        state.error.clone(),
    );
    persist_update_settings(&state).await;
    result
}

async fn apply_update_inner(
    config: &UpdateCliConfig,
    tag: Option<&str>,
    restore_db: bool,
    state: &mut ApplyStateFile,
) -> Result<(), ApplyError> {
    // 1. Resolve + re-verify the staged bundle.
    let staged = resolve_staged(config, tag).await?;
    state.target_tag = Some(staged.tag.clone());
    state.staged_dir = Some(staged.staged_dir.clone());
    state.save(&config.apply_state_path())?;

    // 2. Preflight: disk space for the staged asset (3x + 64 MiB slack, the
    // engine's rule) and a runnable pg_dump.
    let tarball_bytes = fs::metadata(staged.staged_dir.join(&staged.asset_name))
        .map(|m| m.len())
        .unwrap_or(0);
    upd::check_free_disk_space(
        config.update_dir(),
        upd::required_bytes_for_asset(tarball_bytes),
    )?;
    if !pg_dump_available() {
        return Err(pg_dump_missing_error(config.restart));
    }

    // 3. PG backup FIRST. A failed backup fails the apply CLOSED.
    let backup_dir = config.backup_dir(&staged.tag);
    fs::create_dir_all(&backup_dir)?;
    let pg_backup_path = backup_dir.join("db-backup.dump");
    eprintln!("backing up PostgreSQL to {}...", pg_backup_path.display());
    record_progress(config, Some(&staged.tag), "backing_up_db");
    run_pg_backup(config, &pg_backup_path)?;
    state.pg_backup = Some(pg_backup_path.clone());
    state.backup_dir = Some(backup_dir.clone());
    state.save(&config.apply_state_path())?;

    // 4. Snapshot current binaries + .env (+ migrations dir).
    eprintln!(
        "snapshotting current install tree to {}...",
        backup_dir.display()
    );
    record_progress(config, Some(&staged.tag), "snapshotting");
    snapshot_current(config, &backup_dir)?;

    // 5. Atomic swap (all-or-nothing per file, plan recorded per step so a
    // crash mid-swap is still invertible via `update rollback`).
    let payload_dir = staged.staged_dir.join("payload");
    let mut steps = build_swap_plan(config, &payload_dir, &backup_dir)?;
    state.swap_steps = steps.clone();
    state.save(&config.apply_state_path())?;
    eprintln!("swapping in {} ...", staged.tag);
    record_progress(config, Some(&staged.tag), "swapping");
    // Index loop (not `for step in steps.iter_mut()`): the loop body
    // calls `steps.clone()` below, which cannot borrow `steps` mutably
    // for the whole loop (E0502).
    for i in 0..steps.len() {
        if let Err(err) = execute_swap_step(&mut steps[i]) {
            state.swap_steps = steps.clone();
            state.save(&config.apply_state_path()).ok();
            // Invert what already swapped, then restart the OLD tree.
            rollback_swap_steps(config, &steps, restore_db, state).await;
            return Err(err);
        }
        state.swap_steps = steps.clone();
        state.save(&config.apply_state_path())?;
    }

    // 5b. Version marker (R-M3): the entrypoint compares /app/bin/.version
    // against the image version on the next boot and would silently
    // downgrade these binaries if the marker still named the old release
    // (no DB rollback). Write it now that the new binaries are in place;
    // a failure here rolls back like any other swap failure.
    if let Some(v) = upd::parse_release_version(&staged.tag)
        && let Err(err) = write_version_marker(&config.bin_dir, &v.to_string())
    {
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }

    // 6. Migrations AFTER the swap, with the NEW binary's embedded set.
    // A migration failure rolls back BEFORE the API is restarted.
    record_progress(config, Some(&staged.tag), "migrating");
    if let Err(err) = run_migrations_with_new_binary(config) {
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }

    // 7. Restart the API, then health-gate as the supervisor.
    record_progress(config, Some(&staged.tag), "restarting");
    if let Err(err) = restart_api(config) {
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }
    record_progress(config, Some(&staged.tag), "health_check");
    match poll_health(
        &config.health_url(),
        Duration::from_secs(config.health_timeout_secs),
        config.health_required_consecutive,
    ) {
        Ok(()) => {
            eprintln!("update applied: {} is healthy", staged.tag);
            Ok(())
        }
        Err(err) => {
            eprintln!("health gate failed after apply ({err}); rolling back...");
            rollback_swap_steps(config, &steps, restore_db, state).await;
            Err(err)
        }
    }
}

/// Invert completed swap steps (reverse order), optionally restore the PG
/// backup (only when `restore_db` — default policy is NOT to restore PG),
/// restart the API and health-gate it. Records `RolledBack` on success.
///
/// Rollback hardening (R-H2): every completed step's backup is verified
/// BEFORE any target is moved, and each step is marked not-completed in
/// the persisted state the moment it is inverted — so a second rollback
/// (or a retry after a crash mid-invert) finds no consumable backup and
/// refuses instead of stranding a target in `*.rollback-trash`.
/// The invert itself is still not transactional across steps (each step
/// is individually atomic); a crash mid-invert leaves a mix that a retry
/// finishes, because already-inverted steps are already marked consumed.
///
/// PG restore ordering (R-L21): when `restore_db`, the old API is
/// stopped BEFORE `pg_restore` runs — restoring while the API serves can
/// lose or conflict with concurrent writes. In Docker the entrypoint
/// supervisor would relaunch the API within ~2 s, so the updater pauses
/// the supervisor first via the marker `deploy/entrypoint.sh` honours.
async fn rollback_swap_steps(
    config: &UpdateCliConfig,
    steps: &[SwapStepRecord],
    restore_db: bool,
    state: &mut ApplyStateFile,
) {
    record_progress(config, state.target_tag.as_deref(), "rolling_back");
    let mut invert_err: Option<String> = None;
    // Pre-verify ALL backups before moving ANY target: a missing backup
    // must fail the rollback with the install tree untouched.
    let mut precheck_ok = true;
    for step in steps.iter().filter(|s| s.completed) {
        if let Err(err) = backup_usable(step) {
            invert_err = Some(err.to_string());
            precheck_ok = false;
            break;
        }
    }
    if precheck_ok {
        for idx in (0..steps.len()).rev() {
            let step = &steps[idx];
            if !step.completed {
                continue;
            }
            match invert_swap_step(step) {
                Ok(()) => {
                    // Consume the step immediately: its backup no longer
                    // exists (it was renamed back), so no later rollback
                    // may try to invert it again.
                    if let Some(rec) = state.swap_steps.get_mut(idx) {
                        rec.completed = false;
                    }
                    state.save(&config.apply_state_path()).ok();
                }
                Err(err) => {
                    invert_err = Some(err.to_string());
                    break;
                }
            }
        }
    }
    // Restore .env and the version marker from the snapshot when one was
    // taken (the marker keeps the entrypoint from downgrading the
    // restored binaries on the next boot — R-M3) — but ONLY when the
    // invert actually ran. If pre-verification refused, the install tree
    // is untouched and the current marker/.env already match the running
    // binaries; restoring the snapshot's older marker (or an older PG
    // backup below) would corrupt that pairing.
    if precheck_ok {
        if let Some(backup_dir) = &state.backup_dir {
            let env_backup = backup_dir.join(".env");
            if env_backup.exists() {
                let _ = fs::copy(&env_backup, config.install_root.join(".env"));
            }
        }
        restore_version_marker(config, state);
    }
    if restore_db && precheck_ok {
        // Stop the old API before the restore (R-L21). A stop failure
        // fails the restore CLOSED — restoring under a live API is worse
        // than skipping the restore — but the (already inverted) old
        // binaries are still restarted below.
        let paused = pause_supervisor_for_restore(config);
        let stopped = stop_api(config);
        let res = match stopped {
            Ok(()) => restore_pg_backup(config, state).await,
            Err(err) => Err(ApplyError::RollbackFailed(format!(
                "could not stop the API before PG restore: {err}"
            ))),
        };
        if paused {
            resume_supervisor(config);
        }
        match res {
            Ok(()) => state.pg_restored = Some(true),
            Err(err) => {
                let msg = format!("PG restore requested but failed: {err}");
                eprintln!("{msg}");
                invert_err = Some(match invert_err {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
    }
    match restart_api(config) {
        Ok(()) => match poll_health(
            &config.health_url(),
            Duration::from_secs(config.health_timeout_secs),
            config.health_required_consecutive,
        ) {
            Ok(()) => {
                state.state = upd::UpdateState::RolledBack;
                if state.error.is_none() {
                    state.error = invert_err.clone();
                }
                eprintln!("rollback complete: old version is healthy again");
            }
            Err(err) => {
                state.state = upd::UpdateState::Failed;
                state.error = Some(format!(
                    "rollback restarted the old binary but the health gate failed: {err}"
                ));
                eprintln!("CRITICAL: rollback completed but the old version is NOT healthy: {err}");
            }
        },
        Err(err) => {
            state.state = upd::UpdateState::Failed;
            state.error = Some(format!("rollback could not restart the API: {err}"));
            eprintln!("CRITICAL: rollback could not restart the API: {err}");
        }
    }
    state.save(&config.apply_state_path()).ok();
}

/// Restore the recorded PG backup with `pg_restore`. Only invoked when the
/// operator passes `--restore-db` (new migration not backwards-compatible).
/// UNVERIFIED in the sandbox: never executed against a real database.
async fn restore_pg_backup(
    config: &UpdateCliConfig,
    state: &ApplyStateFile,
) -> Result<(), ApplyError> {
    let Some(backup) = &state.pg_backup else {
        return Err(ApplyError::RollbackFailed(
            "no PG backup recorded in the state file".to_string(),
        ));
    };
    let db_url = db_url_for_backup()?;
    let (clean_url, password) = split_db_url_password(&db_url)?;
    let url = url::Url::parse(&clean_url)
        .map_err(|e| ApplyError::RollbackFailed(format!("database URL does not parse: {e}")))?;
    let mut cmd = Command::new("pg_restore");
    cmd.arg("--clean")
        .arg("--if-exists")
        .arg("--dbname")
        .arg(url.path().trim_start_matches('/'))
        .arg("--host")
        .arg(url.host_str().unwrap_or("localhost"))
        .arg("--port")
        .arg(url.port().unwrap_or(5432).to_string())
        .arg("--username")
        .arg(url.username())
        .arg(backup)
        .stdin(Stdio::null())
        .env("PGPASSWORD", password);
    let out = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            // Same host-vs-Docker wording problem as pg_dump: tell a host
            // operator to install the client package instead of pointing
            // them at a container that does not exist on their host.
            let hint = match config.restart {
                RestartStrategy::Docker => "install postgresql-client in the image or run pg_restore from the postgres container",
                RestartStrategy::Systemd | RestartStrategy::Direct => {
                    "on a host install, install the PostgreSQL client package (Debian/Ubuntu: `apt install postgresql-client`)"
                }
            };
            return ApplyError::RollbackFailed(format!(
                "pg_restore is not available ({hint}): {e}"
            ));
        }
        ApplyError::RollbackFailed(format!("could not execute pg_restore: {e}"))
    })?;
    if !out.status.success() {
        return Err(ApplyError::RollbackFailed(format!(
            "pg_restore failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let _ = config;
    Ok(())
}

/// Guards for a manual `update rollback` (R-H2). A rollback is refused
/// when the record already says `RolledBack` with no intervening apply
/// (a second rollback would find consumed backups), when no swap was ever
/// recorded, when no step completed, or when any completed step's backup
/// is missing/empty — all checked BEFORE anything is moved, so a refused
/// rollback leaves the install tree untouched.
pub fn rollback_preconditions(state: &ApplyStateFile) -> Result<(), ApplyError> {
    if state.state == upd::UpdateState::RolledBack {
        return Err(ApplyError::RollbackFailed(
            "this update was already rolled back (state is rolled_back) and \
             no apply has happened since; the backups were consumed by the \
             first rollback"
                .to_string(),
        ));
    }
    if state.swap_steps.is_empty() {
        return Err(ApplyError::RollbackFailed(
            "no swap recorded in the apply state file — nothing to roll back to".to_string(),
        ));
    }
    if !state.swap_steps.iter().any(|s| s.completed) {
        return Err(ApplyError::RollbackFailed(
            "apply state records a swap but no step completed — nothing to restore".to_string(),
        ));
    }
    for step in state.swap_steps.iter().filter(|s| s.completed) {
        backup_usable(step)?;
    }
    Ok(())
}

/// `update rollback`: manual rollback to the last backup recorded in
/// `apply.json`. Same restore path as the automatic rollback.
pub async fn rollback_last(config: &UpdateCliConfig, restore_db: bool) -> Result<(), ApplyError> {
    fs::create_dir_all(config.update_dir())?;
    let _lock = upd::acquire_update_lock(config.update_dir())?;
    let mut state = ApplyStateFile::load_or_default(&config.apply_state_path());
    rollback_preconditions(&state)?;
    rollback_swap_steps(config, &state.swap_steps.clone(), restore_db, &mut state).await;
    state.save(&config.apply_state_path())?;
    record_shared_state(
        config,
        state.state,
        state.target_tag.clone(),
        state.error.clone(),
    );
    persist_update_settings(&state).await;
    match state.state {
        upd::UpdateState::RolledBack => Ok(()),
        _ => Err(ApplyError::RollbackFailed(
            state
                .error
                .clone()
                .unwrap_or_else(|| "rollback did not reach a healthy state".to_string()),
        )),
    }
}

// =============================================================================
// CLI entry points (called from `xboard-cli.rs`, no CoreContext bootstrap)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAction {
    Check,
    Download {
        tag: Option<String>,
    },
    Apply {
        tag: Option<String>,
        restore_db: bool,
    },
    Rollback {
        restore_db: bool,
    },
    Status,
}

pub async fn run_update_command(action: UpdateAction) -> anyhow::Result<()> {
    let config = UpdateCliConfig::from_env();
    match action {
        UpdateAction::Check => {
            if config.engine.repo.is_none() {
                println!("self-update: not configured (set UPDATE_REPO to \"owner/repo\")");
                return Ok(());
            }
            let service = config.engine_service()?;
            match service.check_for_updates(true).await {
                Ok(info) => {
                    println!("{}", serde_json::to_string_pretty(&info)?);
                    if let Some(err) = &info.check_error {
                        if info.tag.is_empty() {
                            return Err(anyhow::anyhow!(
                                "live check failed and no cached info exists: {err}"
                            ));
                        }
                        println!("warning: live check failed ({err}); showing cached info");
                    }
                    if info.has_update {
                        println!(
                            "update available: {} -> {} ({})",
                            info.current_version, info.latest_version, info.tag
                        );
                    } else {
                        println!("already on the latest version ({})", info.current_version);
                    }
                    Ok(())
                }
                Err(upd::UpdateError::NotConfigured) => {
                    println!("self-update: not configured (set UPDATE_REPO to \"owner/repo\")");
                    Ok(())
                }
                Err(err) => Err(anyhow::anyhow!("{err}")),
            }
        }
        UpdateAction::Download { tag } => {
            if config.engine.repo.is_none() {
                return Err(anyhow::anyhow!(
                    "self-update is not configured: set UPDATE_REPO to \"owner/repo\""
                ));
            }
            let staged = download_and_stage(&config, tag.as_deref()).await?;
            println!("staged {} (sha256 {})", staged.tag, staged.sha256);
            println!("staged dir: {}", staged.staged_dir.display());
            Ok(())
        }
        UpdateAction::Apply { tag, restore_db } => {
            apply_update(&config, tag.as_deref(), restore_db)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("update applied and healthy");
            Ok(())
        }
        UpdateAction::Rollback { restore_db } => {
            rollback_last(&config, restore_db)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("rollback complete: previous version is healthy");
            Ok(())
        }
        UpdateAction::Status => {
            match upd::read_update_state(config.update_dir()) {
                Ok(Some(record)) => {
                    println!("shared state.json:");
                    println!("{}", serde_json::to_string_pretty(&record)?);
                }
                Ok(None) => println!("shared state.json: (none written yet)"),
                Err(err) => println!("shared state.json: unreadable: {err}"),
            }
            let apply = ApplyStateFile::load_or_default(&config.apply_state_path());
            println!("apply state (apply.json):");
            println!("{}", serde_json::to_string_pretty(&apply)?);
            let settings = read_update_settings().await;
            if settings.is_empty() {
                println!("settings: (unavailable — no DATABASE_URL or database unreachable)");
            } else {
                println!("settings:");
                let mut keys: Vec<&String> = settings.keys().collect();
                keys.sort();
                for key in keys {
                    println!("  {key} = {}", settings[key]);
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::sync::atomic::{AtomicU16, Ordering};

    fn tmpdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xboard-ws5b-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_config(root: &Path) -> UpdateCliConfig {
        UpdateCliConfig {
            engine: upd::UpdateConfig {
                repo: Some("emmaforge/rust-xboard".to_string()),
                api_base_url: upd::DEFAULT_API_BASE_URL.to_string(),
                update_dir: root.join("updates"),
                signing_public_key_hex: String::new(),
                allow_prerelease: false,
            },
            install_root: root.join("app"),
            bin_dir: root.join("app").join("bin"),
            pid_file: root.join("run").join("xboard-api.pid"),
            restart: RestartStrategy::Direct,
            systemd_unit: "xboard-api".to_string(),
            health_timeout_secs: 5,
            health_required_consecutive: 3,
            github_token: None,
            app_port: 7001,
        }
    }

    #[test]
    fn asset_names_follow_the_release_contract() {
        assert_eq!(
            upd::expected_asset_name("v0.3.0", "x86_64").unwrap(),
            "xboard-rust-v0.3.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            upd::expected_asset_name("v0.3.0", "aarch64").unwrap(),
            "xboard-rust-v0.3.0-linux-arm64.tar.gz"
        );
        assert!(matches!(
            upd::expected_asset_name("v0.3.0", "riscv64"),
            Err(upd::UpdateError::UnsupportedArch(_))
        ));
    }

    #[test]
    fn release_version_parsing_strips_leading_v() {
        assert_eq!(
            upd::parse_release_version("v0.3.0").unwrap().to_string(),
            "0.3.0"
        );
        assert!(upd::parse_release_version("v0.2").is_none());
        let newer = upd::parse_release_version("v0.3.0").unwrap();
        let current = upd::parse_release_version("0.2.0").unwrap();
        assert!(newer > current);
    }

    #[test]
    fn github_release_json_maps_to_engine_update_info() {
        let rel = GithubReleaseJson {
            tag_name: "v0.3.0".to_string(),
            prerelease: false,
            draft: false,
            body: Some("notes".to_string()),
            html_url: Some("https://example.invalid/r".to_string()),
            published_at: Some("2026-12-06T00:00:00Z".to_string()),
            assets: vec![GithubAssetJson {
                name: "xboard-rust-v0.3.0-linux-amd64.tar.gz".to_string(),
                download_url: "https://example.invalid/a.tgz".to_string(),
                size: 2,
            }],
        };
        let info = info_from_github_release(rel, "0.2.0").unwrap();
        assert!(info.has_update);
        assert!(!info.is_local_newer);
        assert_eq!(info.tag, "v0.3.0");
        assert_eq!(info.latest_version, "0.3.0");
        assert_eq!(info.release_notes.as_deref(), Some("notes"));
        let picked = upd::select_asset_for_arch(&info, std::env::consts::ARCH).unwrap();
        assert_eq!(picked.name, "xboard-rust-v0.3.0-linux-amd64.tar.gz");
    }

    #[test]
    fn staged_dir_reverification_accepts_good_and_rejects_tampered() {
        // Deterministic test-only keypair (never a production key).
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        let pubkey_hex = hex::encode(signing.verifying_key().to_bytes());

        let root = tmpdir("staged-verify");
        let mut cfg = test_config(&root);
        cfg.engine.signing_public_key_hex = pubkey_hex.clone();
        let staged_dir = root.join("v0.3.0");
        fs::create_dir_all(&staged_dir).unwrap();
        let asset_name = "xboard-rust-v0.3.0-linux-amd64.tar.gz";
        let tarball = b"fake release tarball bytes";
        fs::write(staged_dir.join(asset_name), tarball).unwrap();
        let sums = format!("{}  {asset_name}\n", upd::sha256_hex(tarball));
        fs::write(staged_dir.join(upd::SHA256SUMS_NAME), &sums).unwrap();
        let sig = signing.sign(sums.as_bytes());
        fs::write(staged_dir.join(upd::SHA256SUMS_SIG_NAME), sig.to_bytes()).unwrap();

        let staged = verify_staged_dir(&cfg, &staged_dir, asset_name).unwrap();
        assert_eq!(staged.tag, "v0.3.0");
        assert_eq!(staged.sha256, upd::sha256_hex(tarball));

        // Tamper with the tarball: hash mismatch.
        fs::write(staged_dir.join(asset_name), b"tampered").unwrap();
        assert!(matches!(
            verify_staged_dir(&cfg, &staged_dir, asset_name),
            Err(ApplyError::Engine(upd::UpdateError::HashMismatch { .. }))
        ));
        // Restore the tarball, tamper with the sums file: signature fails.
        fs::write(staged_dir.join(asset_name), tarball).unwrap();
        fs::write(
            staged_dir.join(upd::SHA256SUMS_NAME),
            sums.replacen('a', "0", 1),
        )
        .unwrap();
        assert!(matches!(
            verify_staged_dir(&cfg, &staged_dir, asset_name),
            Err(ApplyError::Engine(upd::UpdateError::SignatureInvalid))
        ));

        // Fail closed: no key anywhere.
        let mut no_key = test_config(&root);
        no_key.engine.signing_public_key_hex = String::new();
        fs::write(staged_dir.join(upd::SHA256SUMS_NAME), &sums).unwrap();
        assert!(matches!(
            verify_staged_dir(&no_key, &staged_dir, asset_name),
            Err(ApplyError::Engine(upd::UpdateError::MissingPublicKey))
        ));
    }

    #[test]
    fn db_url_password_is_stripped_and_never_in_argv() {
        let (clean, password) = split_db_url_password(
            "postgresql://xboard_migrator:p%40ss%3Aw0rd@postgres:5432/xboard",
        )
        .unwrap();
        assert_eq!(password, "p@ss:w0rd");
        assert!(!clean.contains("p%40ss"));
        assert!(!clean.contains("p@ss"));
        assert!(clean.contains("xboard_migrator@postgres:5432/xboard"));

        let out = tmpdir("pgdump").join("db.dump");
        let cmd = upd::build_pg_backup_command(&clean, &out);
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            !args
                .iter()
                .any(|a| a.contains("p@ss") || a.contains("p%40ss"))
        );
        assert_eq!(args[0], "--dbname");
        assert_eq!(args[1], clean);

        assert!(split_db_url_password("not a url").is_err());
        assert!(split_db_url_password("postgresql://host/db").is_err()); // no user
        assert!(split_db_url_password("mysql://u:p@host/db").is_err()); // wrong scheme
    }

    #[test]
    fn signal_pid_terminates_a_child_process() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        assert!(pid_alive(pid));
        signal_pid(pid, "TERM").unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success());
        assert!(!pid_alive(pid));
    }

    fn make_fake_install(root: &Path, cfg: &UpdateCliConfig) {
        fs::create_dir_all(&cfg.bin_dir).unwrap();
        fs::create_dir_all(cfg.web_user_dist()).unwrap();
        fs::create_dir_all(cfg.web_admin_dist()).unwrap();
        fs::create_dir_all(cfg.install_root.join("migrations")).unwrap();
        fs::write(cfg.bin_dir.join("xboard-api"), b"OLD-API").unwrap();
        fs::write(cfg.bin_dir.join("xboard-cli"), b"OLD-CLI").unwrap();
        fs::write(cfg.web_user_dist().join("index.html"), b"OLD-USER").unwrap();
        fs::write(cfg.web_admin_dist().join("index.html"), b"OLD-ADMIN").unwrap();
        fs::write(
            cfg.install_root.join("migrations").join("0001.sql"),
            b"OLD-MIG",
        )
        .unwrap();
        let _ = root;
    }

    fn make_fake_payload(root: &Path) -> PathBuf {
        let payload = root.join("payload");
        fs::create_dir_all(payload.join("web-user").join("dist")).unwrap();
        fs::create_dir_all(payload.join("web-admin").join("dist")).unwrap();
        fs::create_dir_all(payload.join("migrations")).unwrap();
        fs::write(payload.join("xboard-api"), b"NEW-API").unwrap();
        fs::write(payload.join("xboard-cli"), b"NEW-CLI").unwrap();
        fs::write(
            payload.join("web-user").join("dist").join("index.html"),
            b"NEW-USER",
        )
        .unwrap();
        fs::write(
            payload.join("web-admin").join("dist").join("index.html"),
            b"NEW-ADMIN",
        )
        .unwrap();
        fs::write(payload.join("migrations").join("0002.sql"), b"NEW-MIG").unwrap();
        payload
    }

    #[test]
    fn swap_is_atomic_and_invertible_with_fake_binaries() {
        let root = tmpdir("swap");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        let payload = make_fake_payload(&root);
        let backup_dir = root.join("backup");
        let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        assert_eq!(steps.len(), 5);
        for step in steps.iter_mut() {
            execute_swap_step(step).unwrap();
        }
        // New tree is live; old tree is in the backup dir.
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-cli")).unwrap(),
            b"NEW-CLI"
        );
        assert_eq!(
            fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
            b"NEW-USER"
        );
        assert_eq!(
            fs::read(backup_dir.join("bin").join("xboard-api")).unwrap(),
            b"OLD-API"
        );

        // Invert in reverse order: the old tree comes back exactly.
        for step in steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-cli")).unwrap(),
            b"OLD-CLI"
        );
        assert_eq!(
            fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
            b"OLD-USER"
        );
        assert_eq!(
            fs::read(cfg.web_admin_dist().join("index.html")).unwrap(),
            b"OLD-ADMIN"
        );
        assert_eq!(
            fs::read(cfg.install_root.join("migrations").join("0001.sql")).unwrap(),
            b"OLD-MIG"
        );
    }

    #[test]
    fn swap_plan_validation_fails_before_any_rename() {
        let root = tmpdir("swap-bad");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        // Payload missing the admin dist entirely.
        let payload = root.join("payload");
        fs::create_dir_all(payload.join("web-user").join("dist")).unwrap();
        fs::create_dir_all(payload.join("migrations")).unwrap();
        fs::write(payload.join("xboard-api"), b"NEW-API").unwrap();
        fs::write(payload.join("xboard-cli"), b"NEW-CLI").unwrap();
        fs::write(
            payload.join("web-user").join("dist").join("index.html"),
            b"NEW-USER",
        )
        .unwrap();
        fs::write(payload.join("migrations").join("0002.sql"), b"NEW-MIG").unwrap();
        let backup_dir = root.join("backup");
        assert!(build_swap_plan(&cfg, &payload, &backup_dir).is_err());
        // Nothing was touched.
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );
    }

    #[test]
    fn snapshot_captures_binaries_env_and_migrations() {
        let root = tmpdir("snapshot");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        fs::write(cfg.install_root.join(".env"), b"APP_PORT=7001\n").unwrap();
        let backup_dir = root.join("backup");
        let snapshotted = snapshot_current(&cfg, &backup_dir).unwrap();
        assert!(snapshotted.iter().any(|p| p.ends_with("bin/xboard-api")));
        assert!(snapshotted.iter().any(|p| p.ends_with(".env")));
        assert_eq!(
            fs::read(backup_dir.join("bin").join("xboard-api")).unwrap(),
            b"OLD-API"
        );
        assert_eq!(
            fs::read(backup_dir.join(".env")).unwrap(),
            b"APP_PORT=7001\n"
        );
        assert!(backup_dir.join("snapshot-manifest.txt").exists());
    }

    #[test]
    fn apply_state_file_round_trips_atomically() {
        let root = tmpdir("apply-state");
        let path = root.join("apply.json");
        let mut state = ApplyStateFile::new(upd::UpdateState::Applying, "0.2.0".to_string());
        state.target_tag = Some("v0.3.0".to_string());
        state.pg_backup = Some(PathBuf::from("/tmp/db.dump"));
        state.save(&path).unwrap();
        let loaded = ApplyStateFile::load(&path).unwrap();
        assert_eq!(loaded.state, upd::UpdateState::Applying);
        assert_eq!(loaded.target_tag.as_deref(), Some("v0.3.0"));
        assert_eq!(loaded.pg_backup.as_deref(), Some(Path::new("/tmp/db.dump")));
        // No tmp file is left behind.
        assert!(!path.with_extension("json.tmp").exists());
    }

    // ---- tarball extraction ----

    fn build_tarball(entries: &[(&str, &[u8])], with_symlink: bool) -> PathBuf {
        let dir = tmpdir("tarball");
        let tarball = dir.join("release.tar.gz");
        let file = File::create(&tarball).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut archive = tar::Builder::new(gz);
        for (path, content) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(path).unwrap();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            archive.append(&header, *content).unwrap();
        }
        if with_symlink {
            let mut header = tar::Header::new_gnu();
            header
                .set_path("xboard-rust-v0.3.0-linux-amd64/evil-link")
                .unwrap();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name("/etc/passwd").unwrap();
            header.set_size(0);
            header.set_cksum();
            archive.append(&header, &[][..]).unwrap();
        }
        archive.finish().unwrap();
        tarball
    }

    #[test]
    fn tarball_extraction_strips_the_top_level_dir() {
        let tarball = build_tarball(
            &[
                ("xboard-rust-v0.3.0-linux-amd64/xboard-api", b"API"),
                (
                    "xboard-rust-v0.3.0-linux-amd64/web-user/dist/index.html",
                    b"USER",
                ),
                ("xboard-rust-v0.3.0-linux-amd64/migrations/0002.sql", b"MIG"),
            ],
            false,
        );
        let dest = tmpdir("extracted");
        extract_tarball(&tarball, &dest).unwrap();
        assert_eq!(fs::read(dest.join("xboard-api")).unwrap(), b"API");
        assert_eq!(
            fs::read(dest.join("web-user").join("dist").join("index.html")).unwrap(),
            b"USER"
        );
        assert_eq!(
            fs::read(dest.join("migrations").join("0002.sql")).unwrap(),
            b"MIG"
        );
        // No top-level directory leaked into the destination.
        assert!(!dest.join("xboard-rust-v0.3.0-linux-amd64").exists());
    }

    #[test]
    fn tarball_extraction_rejects_symlinks_and_escapes() {
        let with_link = build_tarball(
            &[("xboard-rust-v0.3.0-linux-amd64/xboard-api", b"API")],
            true,
        );
        assert!(extract_tarball(&with_link, &tmpdir("ex-symlink")).is_err());

        // The `tar` crate refuses to *build* an entry whose name contains
        // `..`, so the escape tarball is hand-built (raw ustar header).
        let escape = build_raw_tarball(&[("xboard-rust-v0.3.0-linux-amd64/../../evil", b"EVIL")]);
        assert!(extract_tarball(&escape, &tmpdir("ex-escape")).is_err());

        let two_roots = build_tarball(
            &[
                ("xboard-rust-v0.3.0-linux-amd64/xboard-api", b"API"),
                ("other-dir/xboard-cli", b"CLI"),
            ],
            false,
        );
        assert!(extract_tarball(&two_roots, &tmpdir("ex-roots")).is_err());
    }

    /// Build a gzip'd tarball from raw ustar headers (no path validation),
    /// so tests can construct entries the `tar` builder refuses (e.g. `..`).
    fn build_raw_tarball(entries: &[(&str, &[u8])]) -> PathBuf {
        let dir = tmpdir("raw-tarball");
        let tarball = dir.join("release.tar.gz");
        let mut raw: Vec<u8> = Vec::new();
        for (name, content) in entries {
            let mut header = [0u8; 512];
            header[..name.len()].copy_from_slice(name.as_bytes());
            // mode 0644, uid/gid 0, size, mtime 0, chksum (spaces first).
            header[100..108].copy_from_slice(b"0000644\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            let size = format!("{:011o}\0", content.len());
            header[124..136].copy_from_slice(size.as_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[148..156].copy_from_slice(b"        ");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            let sum: u32 = header.iter().map(|b| *b as u32).sum();
            let chksum = format!("{:06o}\0 ", sum);
            header[148..156].copy_from_slice(chksum.as_bytes());
            raw.extend_from_slice(&header);
            raw.extend_from_slice(content);
            let pad = (512 - (content.len() % 512)) % 512;
            raw.extend(std::iter::repeat_n(0u8, pad));
        }
        raw.extend(std::iter::repeat_n(0u8, 1024)); // end-of-archive
        let file = File::create(&tarball).unwrap();
        let mut gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        gz.write_all(&raw).unwrap();
        gz.finish().unwrap();
        tarball
    }

    // ---- health gate against a stub HTTP server ----

    /// Spawn a stub that answers each connection with the next status in
    /// `script` (then repeats the last one). Returns the port.
    fn spawn_health_stub(script: Vec<u16>) -> (u16, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let idx = AtomicU16::new(0);
        let script = std::sync::Arc::new(script);
        let handle = std::thread::spawn(move || {
            loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let i = idx.fetch_add(1, Ordering::SeqCst) as usize;
                let code = *script.get(i).unwrap_or_else(|| script.last().unwrap());
                let body = if code == 200 {
                    r#"{"status":"ok"}"#
                } else {
                    "error"
                };
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, handle)
    }

    #[test]
    fn health_gate_passes_when_healthy_and_fails_when_never_healthy() {
        let (port, _h) = spawn_health_stub(vec![200]);
        let url = format!("http://127.0.0.1:{port}/api/v1/health");
        poll_health(&url, Duration::from_secs(10), 3).unwrap();

        let (port2, _h2) = spawn_health_stub(vec![500]);
        let url2 = format!("http://127.0.0.1:{port2}/api/v1/health");
        assert!(matches!(
            poll_health(&url2, Duration::from_secs(3), 3),
            Err(ApplyError::HealthGateFailed(_))
        ));
    }

    #[test]
    fn health_gate_requires_consecutive_successes() {
        // 500, 500, then 200s: the counter resets on the 500s, then three
        // consecutive 200s satisfy the gate.
        let (port, _h) = spawn_health_stub(vec![500, 500, 200, 200, 200]);
        let url = format!("http://127.0.0.1:{port}/api/v1/health");
        poll_health(&url, Duration::from_secs(15), 3).unwrap();

        // A server that flips 200, 500, 200, 500 forever never reaches 3 in
        // a row within a short timeout.
        let (port2, _h2) = spawn_health_stub(vec![200, 500]);
        let url2 = format!("http://127.0.0.1:{port2}/api/v1/health");
        assert!(matches!(
            poll_health(&url2, Duration::from_secs(4), 3),
            Err(ApplyError::HealthGateFailed(_))
        ));
    }

    // ---- R-H1: cross-device swap -----------------------------------------

    /// Two roots on DIFFERENT filesystems (`/tmp` and `/dev/shm` are
    /// separate tmpfs mounts in this sandbox and in the Docker image,
    /// where `/dev/shm` is its own mount). The test first PROVES the
    /// roots are on different filesystems — a direct rename between them
    /// must fail with `EXDEV` — so a passing swap genuinely exercises the
    /// copy-then-rename fallback instead of silently taking the fast path.
    fn cross_fs_roots(name: &str) -> (PathBuf, PathBuf) {
        let uniq = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        (
            PathBuf::from("/tmp").join(format!("xboard-xdev-{name}-staged-{uniq}")),
            PathBuf::from("/dev/shm").join(format!("xboard-xdev-{name}-target-{uniq}")),
        )
    }

    #[test]
    fn swap_works_across_filesystems() {
        let (staged_root, target_root) = cross_fs_roots("swap");
        fs::create_dir_all(&staged_root).unwrap();
        fs::create_dir_all(&target_root).unwrap();
        // Prove the cross-device shape: rename between the roots fails.
        let probe_src = staged_root.join("probe");
        let probe_dst = target_root.join("probe");
        fs::write(&probe_src, b"probe").unwrap();
        let err = fs::rename(&probe_src, &probe_dst).unwrap_err();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::CrossesDevices,
            "expected /tmp and /dev/shm to be different filesystems \
             (rename must fail with EXDEV); without that, this test proves \
             nothing about the cross-device path — got {err}"
        );
        fs::remove_file(&probe_src).unwrap();

        // Install tree on the target filesystem, payload + backups on the
        // staged filesystem (the Docker layout: bin_data vs updates_data).
        let cfg = test_config(&target_root);
        make_fake_install(&target_root, &cfg);
        let payload = make_fake_payload(&staged_root);
        let backup_dir = staged_root.join("backup");
        let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        assert_eq!(steps.len(), 5);
        for step in steps.iter_mut() {
            execute_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );
        assert_eq!(
            fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
            b"NEW-USER"
        );
        // The old tree crossed the other way, into the backup dir.
        assert_eq!(
            fs::read(backup_dir.join("bin").join("xboard-api")).unwrap(),
            b"OLD-API"
        );
        assert_eq!(
            fs::read(backup_dir.join("web-user").join("dist").join("index.html")).unwrap(),
            b"OLD-USER"
        );
        // No temp leftovers from the copy fallback.
        assert!(
            !fs::read_dir(&cfg.bin_dir).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".move-tmp-")),
            "copy fallback must not leave temp files behind"
        );

        // Invert across the same boundary: the old tree comes back exactly.
        for step in steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );
        assert_eq!(
            fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
            b"OLD-USER"
        );
        let _ = fs::remove_dir_all(&staged_root);
        let _ = fs::remove_dir_all(&target_root);
    }

    #[test]
    fn move_path_falls_back_to_copy_then_rename() {
        let root = tmpdir("move-path");
        // Same-filesystem fast path (plain rename).
        let src = root.join("a.txt");
        fs::write(&src, b"hello").unwrap();
        let dst = root.join("b.txt");
        move_path(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(&dst).unwrap(), b"hello");

        // The copy-then-rename fallback itself, exercised directly (the
        // EXDEV trigger is proven by `swap_works_across_filesystems`).
        let dst2 = root.join("sub").join("c.txt");
        let tmp = root.join("sub").join(".tmp-direct");
        move_path_copy_then_rename(&dst, &dst2, &tmp).unwrap();
        assert!(!dst.exists());
        assert!(!tmp.exists());
        assert_eq!(fs::read(&dst2).unwrap(), b"hello");

        // Directories copy recursively and the source is removed.
        let dir_src = root.join("dir-src");
        fs::create_dir_all(dir_src.join("nested")).unwrap();
        fs::write(dir_src.join("nested").join("f.txt"), b"deep").unwrap();
        let dir_dst = root.join("dir-dst");
        let dir_tmp = root.join(".tmp-dir");
        move_path_copy_then_rename(&dir_src, &dir_dst, &dir_tmp).unwrap();
        assert!(!dir_src.exists());
        assert!(!dir_tmp.exists());
        assert_eq!(
            fs::read(dir_dst.join("nested").join("f.txt")).unwrap(),
            b"deep"
        );
    }

    // ---- R-H2: rollback guards -------------------------------------------

    fn one_completed_step(root: &Path, cfg: &UpdateCliConfig) -> (Vec<SwapStepRecord>, PathBuf) {
        make_fake_install(root, cfg);
        let payload = make_fake_payload(root);
        let backup_dir = root.join("backup");
        let mut steps = build_swap_plan(cfg, &payload, &backup_dir).unwrap();
        execute_swap_step(&mut steps[0]).unwrap();
        (steps, backup_dir)
    }

    #[test]
    fn invert_swap_step_refuses_missing_or_empty_backup_and_leaves_target_untouched() {
        let root = tmpdir("invert-missing-backup");
        let cfg = test_config(&root);
        let (steps, backup_dir) = one_completed_step(&root, &cfg);
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );

        // Backup deleted (consumed by a previous rollback, or operator
        // error): invert must fail BEFORE the target is moved aside.
        let backup = backup_dir.join("bin").join("xboard-api");
        fs::remove_file(&backup).unwrap();
        assert!(matches!(
            invert_swap_step(&steps[0]),
            Err(ApplyError::RollbackFailed(_))
        ));
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API",
            "target must be untouched when the backup is missing"
        );
        assert!(
            !cfg.bin_dir.join("xboard-api.rollback-trash").exists(),
            "target must not be stranded in *.rollback-trash"
        );

        // Zero-byte backup is equally unusable (a 0-byte binary could
        // never execute).
        fs::write(&backup, b"").unwrap();
        assert!(matches!(
            invert_swap_step(&steps[0]),
            Err(ApplyError::RollbackFailed(_))
        ));
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );

        // A fresh-file step (no backup: the target did not exist before
        // the swap) inverts by removing the target.
        let fresh = SwapStepRecord {
            staged: PathBuf::from("/nonexistent"),
            target: root.join("brand-new-file"),
            backup: None,
            completed: true,
            is_dir: false,
        };
        fs::write(&fresh.target, b"NEW-ONLY").unwrap();
        invert_swap_step(&fresh).unwrap();
        assert!(!fresh.target.exists());
    }

    #[test]
    fn rollback_preconditions_refuse_double_rollback_and_missing_backup() {
        let root = tmpdir("rollback-guards");
        let cfg = test_config(&root);
        let (steps, backup_dir) = one_completed_step(&root, &cfg);

        // Healthy record: rollback is allowed.
        let mut state = ApplyStateFile::new(upd::UpdateState::Applied, "0.2.0".to_string());
        state.swap_steps = steps.clone();
        assert!(rollback_preconditions(&state).is_ok());

        // Already rolled back with no intervening apply: refused even
        // though the steps still say completed.
        state.state = upd::UpdateState::RolledBack;
        assert!(matches!(
            rollback_preconditions(&state),
            Err(ApplyError::RollbackFailed(_))
        ));
        state.state = upd::UpdateState::Applied;

        // Backup consumed/missing: refused, target untouched.
        fs::remove_file(backup_dir.join("bin").join("xboard-api")).unwrap();
        assert!(matches!(
            rollback_preconditions(&state),
            Err(ApplyError::RollbackFailed(_))
        ));
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );

        // No completed step: nothing to restore.
        let mut none_done = ApplyStateFile::new(upd::UpdateState::Applied, "0.2.0".to_string());
        none_done.swap_steps = vec![SwapStepRecord {
            completed: false,
            ..steps[0].clone()
        }];
        assert!(matches!(
            rollback_preconditions(&none_done),
            Err(ApplyError::RollbackFailed(_))
        ));

        // No steps at all: nothing to roll back to.
        let empty = ApplyStateFile::new(upd::UpdateState::Applied, "0.2.0".to_string());
        assert!(matches!(
            rollback_preconditions(&empty),
            Err(ApplyError::RollbackFailed(_))
        ));
    }

    // ---- R-M3: version marker --------------------------------------------

    #[test]
    fn version_marker_written_on_swap_and_restored_on_rollback() {
        let root = tmpdir("version-marker");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        fs::write(cfg.bin_dir.join(".version"), "0.2.0").unwrap();
        let backup_dir = root.join("backup");
        snapshot_current(&cfg, &backup_dir).unwrap();
        // Snapshot captured the marker (and the manifest hashes it).
        assert_eq!(
            fs::read(backup_dir.join("bin").join(".version")).unwrap(),
            b"0.2.0"
        );
        let manifest = fs::read_to_string(backup_dir.join("snapshot-manifest.txt")).unwrap();
        assert!(manifest.contains(&upd::sha256_hex(b"0.2.0")));

        // Swap writes the new version; no tmp file is left behind.
        write_version_marker(&cfg.bin_dir, "0.3.0").unwrap();
        assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"0.3.0");
        assert!(!cfg.bin_dir.join(".version.tmp").exists());

        // Rollback restores the old marker from the snapshot.
        let mut state = ApplyStateFile::new(upd::UpdateState::Failed, "0.2.0".to_string());
        state.backup_dir = Some(backup_dir.clone());
        restore_version_marker(&cfg, &state);
        assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"0.2.0");

        // Fallback when the snapshot has no marker: the pre-apply version
        // recorded in the state file wins (so the entrypoint still sees
        // the right version instead of no marker at all).
        fs::remove_file(backup_dir.join("bin").join(".version")).unwrap();
        write_version_marker(&cfg.bin_dir, "0.3.0").unwrap();
        restore_version_marker(&cfg, &state);
        assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"0.2.0");
    }

    // ---- R-L26: tarball cap / snapshot manifest / pruning / archiving ----

    #[test]
    fn tarball_cap_counts_decompressed_bytes_not_header_sizes() {
        // Three 100-byte files: header-declared sizes sum to 300 bytes,
        // but the decompressed stream is 3 × (512-byte header + 512-byte
        // data block) + 1024 end-of-archive ≈ 4096 bytes. A cap of 2048
        // must reject it — the old header-size sum (300) would have
        // passed, so this test fails on the old code and passes on the new.
        let tarball = build_tarball(
            &[
                ("xboard-rust-v0.3.0-linux-amd64/a.txt", &[b'x'; 100]),
                ("xboard-rust-v0.3.0-linux-amd64/b.txt", &[b'y'; 100]),
                ("xboard-rust-v0.3.0-linux-amd64/c.txt", &[b'z'; 100]),
            ],
            false,
        );
        let dest = tmpdir("extract-cap");
        assert!(extract_tarball_with_cap(&tarball, &dest, 2048).is_err());
        // A failed extraction leaves no partial payload dir behind.
        assert!(!dest.exists());

        // Under a generous cap the same tarball extracts fine.
        let dest2 = tmpdir("extract-cap-ok");
        extract_tarball_with_cap(&tarball, &dest2, 8192).unwrap();
        assert_eq!(fs::read(dest2.join("a.txt")).unwrap().len(), 100);
    }

    #[test]
    fn snapshot_manifest_hashes_migration_files() {
        let root = tmpdir("snapshot-mig-hash");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        let backup_dir = root.join("backup");
        snapshot_current(&cfg, &backup_dir).unwrap();
        let manifest = fs::read_to_string(backup_dir.join("snapshot-manifest.txt")).unwrap();
        let want = format!(
            "{}  {}",
            upd::sha256_hex(b"OLD-MIG"),
            backup_dir.join("migrations").join("0001.sql").display()
        );
        assert!(
            manifest.contains(&want),
            "snapshot manifest must hash migrations/0001.sql, got:\n{manifest}"
        );
    }

    #[test]
    fn prune_old_backups_keeps_newest_and_protected() {
        let root = tmpdir("prune");
        let update_dir = root.join("updates");
        let backup_root = update_dir.join("backup");
        let mut paths = Vec::new();
        for tag in ["v0.1.0", "v0.2.0", "v0.3.0", "v0.4.0", "v0.5.0"] {
            let p = backup_root.join(tag);
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("marker"), tag).unwrap();
            paths.push(p);
        }
        // Explicit mtimes so ordering never depends on filesystem
        // timestamp granularity (oldest first).
        for (i, p) in paths.iter().enumerate() {
            let t = std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs(1_700_000_000 + i as u64 * 60);
            fs::File::open(p).unwrap().set_modified(t).unwrap();
        }
        // Keep the 2 newest; protect the oldest (the backup the current
        // apply.json references) even though it is not among the newest.
        let removed = prune_old_backups(&update_dir, 2, Some(&paths[0])).unwrap();
        assert_eq!(removed, 2);
        assert!(paths[0].exists(), "protected backup must survive");
        assert!(!paths[1].exists());
        assert!(!paths[2].exists());
        assert!(paths[3].exists());
        assert!(paths[4].exists());
        // Missing backup root is not an error.
        assert_eq!(prune_old_backups(&root.join("nope"), 3, None).unwrap(), 0);
    }

    #[test]
    fn second_apply_archives_first_failed_apply_record() {
        let root = tmpdir("archive-apply");
        let cfg = test_config(&root);
        // Fabricate a previous apply.json with completed steps, as a
        // failed apply would leave behind.
        let path = cfg.apply_state_path();
        let mut state = ApplyStateFile::new(upd::UpdateState::Failed, "0.2.0".to_string());
        state.target_tag = Some("v0.3.0".to_string());
        state.swap_steps = vec![SwapStepRecord {
            staged: PathBuf::from("/tmp/staged"),
            target: PathBuf::from("/tmp/target"),
            backup: Some(PathBuf::from("/tmp/backup")),
            completed: true,
            is_dir: false,
        }];
        state.save(&path).unwrap();
        let archived = archive_previous_apply_record(&cfg).unwrap();
        assert_eq!(
            archived.as_deref(),
            Some(cfg.update_dir().join("apply-v0.3.0.json").as_path())
        );
        let back = ApplyStateFile::load(&archived.unwrap()).unwrap();
        assert_eq!(back.swap_steps.len(), 1);
        assert!(back.swap_steps[0].completed);

        // Nothing to preserve when no step completed.
        let idle = ApplyStateFile::new(upd::UpdateState::Idle, "0.2.0".to_string());
        idle.save(&path).unwrap();
        assert_eq!(archive_previous_apply_record(&cfg).unwrap(), None);
    }

    // ---- R-L21: stop before restore / supervisor pause --------------------

    #[test]
    fn stop_api_terminates_the_pidfile_process() {
        let root = tmpdir("stop-api");
        let cfg = test_config(&root);
        fs::create_dir_all(cfg.pid_file.parent().unwrap()).unwrap();
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        fs::write(&cfg.pid_file, format!("{}", child.id())).unwrap();
        stop_api(&cfg).unwrap();
        assert!(!pid_alive(child.id()));
        let _ = child.wait();
        // A missing pidfile counts as already stopped.
        fs::remove_file(&cfg.pid_file).unwrap();
        stop_api(&cfg).unwrap();
    }

    #[test]
    fn supervisor_pause_marker_round_trips_for_docker_only() {
        let root = tmpdir("pause-marker");
        let mut cfg = test_config(&root);
        cfg.restart = RestartStrategy::Docker;
        assert!(pause_supervisor_for_restore(&cfg));
        assert!(supervisor_pause_marker(&cfg).exists());
        resume_supervisor(&cfg);
        assert!(!supervisor_pause_marker(&cfg).exists());

        cfg.restart = RestartStrategy::Direct;
        assert!(!pause_supervisor_for_restore(&cfg));
        assert!(!supervisor_pause_marker(&cfg).exists());
    }

    // ---- Host (systemd) path -------------------------------------------
    //
    // The host unit (deploy/host/xboard-api.service) sets
    // UPDATE_RESTART_STRATEGY=systemd, UPDATE_SYSTEMD_UNIT=xboard-api,
    // XBOARD_PID_FILE=/run/xboard-rust/xboard-api.pid,
    // XBOARD_INSTALL_ROOT=/opt/xboard-rust and
    // XBOARD_BIN_DIR=/opt/xboard-rust/bin, and does NOT set UPDATE_DIR.
    // These tests prove the updater resolves that env to a host layout
    // with no Docker path left in it, and that stop/restart/rollback go
    // through `systemctl` — with a stub `systemctl` on PATH, so no live
    // systemd, root, or network is ever needed.
    //
    // Env note (repo precedent, crates/api/tests/admin_and_telegram_flow.rs):
    // the workspace forbids `unsafe_code` and `std::env::set_var` is
    // `unsafe fn` in edition 2024, so tests mutate env only via
    // `temp_env::with_vars` (dev-dependency; serializes with a global
    // reentrant lock and restores on drop/panic).

    #[test]
    fn host_unit_env_resolves_to_host_layout() {
        temp_env::with_vars(
            [
                ("UPDATE_RESTART_STRATEGY", Some("systemd")),
                ("UPDATE_SYSTEMD_UNIT", Some("xboard-api")),
                ("XBOARD_INSTALL_ROOT", Some("/opt/xboard-rust")),
                ("XBOARD_BIN_DIR", Some("/opt/xboard-rust/bin")),
                ("XBOARD_PID_FILE", Some("/run/xboard-rust/xboard-api.pid")),
                ("UPDATE_DIR", None::<&str>),
                ("APP_PORT", None::<&str>),
                ("UPDATE_HEALTH_TIMEOUT_SECS", None::<&str>),
                ("UPDATE_GITHUB_TOKEN", None::<&str>),
            ],
            || {
                let cfg = UpdateCliConfig::from_env();
                assert_eq!(cfg.install_root, PathBuf::from("/opt/xboard-rust"));
                assert_eq!(cfg.bin_dir, PathBuf::from("/opt/xboard-rust/bin"));
                assert_eq!(
                    cfg.pid_file,
                    PathBuf::from("/run/xboard-rust/xboard-api.pid")
                );
                assert_eq!(cfg.restart, RestartStrategy::Systemd);
                assert_eq!(cfg.systemd_unit, "xboard-api");
                // UPDATE_DIR unset on host: derived under the install
                // root, NOT the Docker default /app/data/updates (which
                // the xboard user could not even create on a host).
                assert_eq!(
                    cfg.engine.update_dir,
                    PathBuf::from("/opt/xboard-rust/data/updates")
                );
                // Health URL: loopback on the API's default port.
                assert_eq!(cfg.health_url(), "http://127.0.0.1:7001/api/v1/health");
            },
        );
    }

    #[test]
    fn pidfile_default_derives_from_install_root_not_docker_path() {
        temp_env::with_vars(
            [
                ("XBOARD_INSTALL_ROOT", Some("/opt/xboard-rust")),
                ("XBOARD_BIN_DIR", None::<&str>),
                ("XBOARD_PID_FILE", None::<&str>),
                ("UPDATE_RESTART_STRATEGY", Some("systemd")),
                ("UPDATE_SYSTEMD_UNIT", None::<&str>),
                ("UPDATE_DIR", None::<&str>),
            ],
            || {
                let cfg = UpdateCliConfig::from_env();
                assert_eq!(cfg.install_root, PathBuf::from("/opt/xboard-rust"));
                assert_eq!(cfg.bin_dir, PathBuf::from("/opt/xboard-rust/bin"));
                assert_eq!(
                    cfg.pid_file,
                    PathBuf::from("/opt/xboard-rust/run/xboard-api.pid")
                );

                // A Docker install root keeps the old default exactly.
                temp_env::with_vars([("XBOARD_INSTALL_ROOT", Some("/app"))], || {
                    let docker = UpdateCliConfig::from_env();
                    assert_eq!(docker.pid_file, PathBuf::from("/app/run/xboard-api.pid"));
                    assert_eq!(docker.bin_dir, PathBuf::from("/app/bin"));
                });
            },
        );
    }

    #[test]
    fn restart_strategy_from_env_prefers_explicit_value() {
        for (raw, want) in [
            ("systemd", RestartStrategy::Systemd),
            ("SYSTEMD", RestartStrategy::Systemd),
            ("direct", RestartStrategy::Direct),
            ("docker", RestartStrategy::Docker),
        ] {
            temp_env::with_vars([("UPDATE_RESTART_STRATEGY", Some(raw))], || {
                assert_eq!(RestartStrategy::from_env(), want, "for {raw}");
            });
        }
        // Unset + no /.dockerenv in this sandbox => Direct. A systemd
        // host gets Systemd only via the unit's explicit
        // UPDATE_RESTART_STRATEGY — auto-detection cannot tell a
        // systemd host from a no-systemd host, so it does not try.
        temp_env::with_vars([("UPDATE_RESTART_STRATEGY", None::<&str>)], || {
            assert!(!Path::new("/.dockerenv").exists());
            assert_eq!(RestartStrategy::from_env(), RestartStrategy::Direct);
        });
    }

    /// Write a stub `systemctl` into `dir` that appends its argv to `log`
    /// and exits `exit_code`. Returns the log path.
    fn stub_systemctl(dir: &Path, log: &Path, exit_code: i32) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let script = dir.join("systemctl");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$*\" >> {}\nexit {exit_code}\n",
                log.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
        script
    }

    /// PATH with `dir` prepended (so a stub `systemctl` there wins).
    fn path_with_stub_dir(dir: &Path) -> String {
        let old = std::env::var("PATH").unwrap_or_default();
        format!("{}:{old}", dir.display())
    }

    fn systemd_config(root: &Path) -> UpdateCliConfig {
        let mut cfg = test_config(root);
        cfg.restart = RestartStrategy::Systemd;
        cfg.systemd_unit = "xboard-api".to_string();
        cfg
    }

    #[test]
    fn systemd_stop_and_restart_invoke_systemctl_with_the_unit() {
        let root = tmpdir("systemd-stub");
        let bin = root.join("stubbin");
        let log = root.join("systemctl.log");
        stub_systemctl(&bin, &log, 0);
        let stub_path = path_with_stub_dir(&bin);
        temp_env::with_vars([("PATH", Some(stub_path.as_str()))], || {
            let cfg = systemd_config(&root);
            stop_api(&cfg).unwrap();
            restart_api(&cfg).unwrap();
            let logged = fs::read_to_string(&log).unwrap();
            assert!(
                logged.contains("stop xboard-api"),
                "expected `systemctl stop xboard-api`, log was:\n{logged}"
            );
            assert!(
                logged.contains("restart xboard-api"),
                "expected `systemctl restart xboard-api`, log was:\n{logged}"
            );
            // The supervisor pause is Docker-only: nothing is paused on a
            // systemd host (systemd does not relaunch a stopped unit).
            assert!(!pause_supervisor_for_restore(&cfg));
        });
    }

    #[test]
    fn systemd_failures_are_surfaced_not_swallowed() {
        let root = tmpdir("systemd-stub-fail");
        let bin = root.join("stubbin");
        let log = root.join("systemctl.log");
        stub_systemctl(&bin, &log, 1);
        let stub_path = path_with_stub_dir(&bin);
        temp_env::with_vars([("PATH", Some(stub_path.as_str()))], || {
            let cfg = systemd_config(&root);
            let err = stop_api(&cfg).unwrap_err();
            assert!(
                err.to_string().contains("systemctl stop xboard-api failed"),
                "unexpected error: {err}"
            );
            let err = restart_api(&cfg).unwrap_err();
            assert!(
                err.to_string()
                    .contains("systemctl restart xboard-api failed"),
                "unexpected error: {err}"
            );
        });
    }

    #[test]
    fn swap_targets_resolve_under_the_host_bin_dir() {
        // Pure path math: no disk is touched, so the real /opt paths can
        // be asserted exactly.
        let cfg = UpdateCliConfig {
            engine: upd::UpdateConfig {
                repo: Some("emmaforge/rust-xboard".to_string()),
                api_base_url: upd::DEFAULT_API_BASE_URL.to_string(),
                update_dir: PathBuf::from("/opt/xboard-rust/data/updates"),
                signing_public_key_hex: String::new(),
                allow_prerelease: false,
            },
            install_root: PathBuf::from("/opt/xboard-rust"),
            bin_dir: PathBuf::from("/opt/xboard-rust/bin"),
            pid_file: PathBuf::from("/run/xboard-rust/xboard-api.pid"),
            restart: RestartStrategy::Systemd,
            systemd_unit: "xboard-api".to_string(),
            health_timeout_secs: 5,
            health_required_consecutive: 3,
            github_token: None,
            app_port: 7001,
        };
        assert_eq!(
            resolve_swap_target(&cfg, "bin/xboard-api"),
            PathBuf::from("/opt/xboard-rust/bin/xboard-api")
        );
        assert_eq!(
            resolve_swap_target(&cfg, "bin/xboard-cli"),
            PathBuf::from("/opt/xboard-rust/bin/xboard-cli")
        );
        assert_eq!(
            resolve_swap_target(&cfg, "web-user/dist"),
            PathBuf::from("/opt/xboard-rust/web-user/dist")
        );
        assert_eq!(
            resolve_swap_target(&cfg, "web-admin/dist"),
            PathBuf::from("/opt/xboard-rust/web-admin/dist")
        );
        assert_eq!(
            resolve_swap_target(&cfg, "migrations"),
            PathBuf::from("/opt/xboard-rust/migrations")
        );
        for (_, rel) in SWAP_ENTRIES {
            assert!(
                resolve_swap_target(&cfg, rel).starts_with("/opt/xboard-rust"),
                "swap target for {rel} escapes the host install root"
            );
        }
    }

    #[test]
    fn swap_plan_under_systemd_config_uses_the_host_layout() {
        // Same fake-binary swap as the Direct test, but with a Systemd
        // config rooted in a temp dir shaped like the host layout: the
        // swap itself is strategy-independent.
        let root = tmpdir("swap-systemd");
        let cfg = UpdateCliConfig {
            install_root: root.join("xboard-rust"),
            bin_dir: root.join("xboard-rust").join("bin"),
            ..systemd_config(&root)
        };
        make_fake_install(&root, &cfg);
        let payload = make_fake_payload(&root);
        let backup_dir = root.join("backup");
        let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        assert_eq!(steps.len(), 5);
        assert!(
            steps
                .iter()
                .all(|s| s.target.starts_with(cfg.install_root.clone())),
            "every swap target must sit under the install root"
        );
        for step in steps.iter_mut() {
            execute_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"NEW-API"
        );
        for step in steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );
    }

    #[test]
    fn swap_after_snapshot_with_nonempty_migrations() {
        // Regression test for the snapshot/swap collision: apply
        // snapshots first (migrations/ copied into backup/migrations),
        // then swaps — the swap step must not fail with ENOTEMPTY on
        // the migrations directory.
        let root = tmpdir("swap-after-snapshot");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        let backup_dir = root.join("backup");
        snapshot_current(&cfg, &backup_dir).unwrap();
        assert!(backup_dir.join("migrations").join("0001.sql").exists());
        let payload = make_fake_payload(&root);
        let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        for step in steps.iter_mut() {
            execute_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.install_root.join("migrations").join("0002.sql")).unwrap(),
            b"NEW-MIG"
        );
        assert_eq!(
            fs::read(backup_dir.join("migrations").join("0001.sql")).unwrap(),
            b"OLD-MIG"
        );
        for step in steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.install_root.join("migrations").join("0001.sql")).unwrap(),
            b"OLD-MIG"
        );
    }

    #[test]
    fn pg_dump_missing_error_tells_host_operators_to_install_the_client() {
        let host = pg_dump_missing_error(RestartStrategy::Systemd);
        let msg = host.to_string();
        assert!(msg.contains("apt install postgresql-client"), "{msg}");
        assert!(!msg.contains("postgres container"), "{msg}");
        let direct = pg_dump_missing_error(RestartStrategy::Direct);
        assert!(direct.to_string().contains("postgresql-client"), "{direct}");
        let docker = pg_dump_missing_error(RestartStrategy::Docker);
        assert!(
            docker.to_string().contains("postgres container"),
            "{docker}"
        );
    }

    #[test]
    fn rollback_under_systemd_restarts_via_systemctl_and_restores_version_marker() {
        let root = tmpdir("rollback-systemd");
        let (port, _health_stub) = spawn_health_stub(vec![200]);
        let bin = root.join("stubbin");
        let log = root.join("systemctl.log");
        stub_systemctl(&bin, &log, 0);
        let stub_path = path_with_stub_dir(&bin);
        // temp_env is sync-only, so (repo precedent) build a throwaway
        // current-thread runtime inside it for the async rollback.
        temp_env::with_vars([("PATH", Some(stub_path.as_str()))], || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut cfg = systemd_config(&root);
                    cfg.app_port = port;
                    cfg.health_timeout_secs = 5;
                    cfg.health_required_consecutive = 3;
                    make_fake_install(&root, &cfg);
                    // The .version marker is maintained by the updater itself (no
                    // Docker entrypoint on a host): snapshot it, swap to the new
                    // version, and rollback must restore the old marker.
                    fs::write(cfg.bin_dir.join(".version"), "0.2.0").unwrap();
                    let backup_dir = root.join("backup");
                    snapshot_current(&cfg, &backup_dir).unwrap();
                    let payload = make_fake_payload(&root);
                    let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
                    for step in steps.iter_mut() {
                        execute_swap_step(step).unwrap();
                    }
                    write_version_marker(&cfg.bin_dir, "0.3.0").unwrap();
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"NEW-API"
                    );

                    let mut state =
                        ApplyStateFile::new(upd::UpdateState::Failed, "0.2.0".to_string());
                    state.backup_dir = Some(backup_dir.clone());
                    state.swap_steps = steps.clone();
                    rollback_swap_steps(&cfg, &steps, false, &mut state).await;
                    assert_eq!(state.state, upd::UpdateState::RolledBack);
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"OLD-API"
                    );
                    assert_eq!(
                        fs::read(cfg.bin_dir.join(".version")).unwrap(),
                        b"0.2.0",
                        "rollback must restore the old .version marker"
                    );
                    let logged = fs::read_to_string(&log).unwrap();
                    assert!(
                        logged.contains("restart xboard-api"),
                        "rollback must restart via systemctl, log was:\n{logged}"
                    );
                    assert!(
                        !logged.contains("stop xboard-api"),
                        "rollback without --restore-db must not stop the API, log was:\n{logged}"
                    );
                });
        });
    }

    /// Path of the shipped systemd unit, from this crate's manifest dir.
    fn shipped_unit_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../deploy/host/xboard-api.service")
    }

    #[test]
    fn shipped_systemd_unit_keeps_the_detached_updater_alive() {
        // Re-audit H-HOST-1: the updater is spawned via setsid (new
        // session, SAME cgroup — setsid does not escape it). With
        // systemd's default KillMode=control-group, `systemctl
        // stop`/`restart` SIGTERMs every process in the unit's cgroup,
        // including the updater, so every host apply would die at the
        // restart step (before the health gate / Applied recording) and
        // every --restore-db rollback would die at `systemctl stop`
        // (before pg_restore). KillMode=process signals only the main
        // process, so the updater survives. KillMode=mixed is NOT
        // enough (remaining processes get SIGKILL TimeoutStopSec after
        // the stop begins). This is a static guard: no sandbox test can
        // model cgroup signalling, so the unit file itself is asserted.
        let unit = shipped_unit_path();
        let text = fs::read_to_string(&unit)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", unit.display()));
        assert!(
            text.lines().any(|l| l.trim() == "KillMode=process"),
            "unit must set KillMode=process (H-HOST-1): {}",
            unit.display()
        );
    }

    #[test]
    fn shipped_systemd_unit_read_write_paths_cover_the_swap_set() {
        // The updater runs inside the unit's ProtectSystem=strict
        // sandbox, so every swap target's parent must be listed in
        // ReadWritePaths — otherwise a host apply fails at that step
        // (binaries already swapped, then automatic rollback).
        let unit = shipped_unit_path();
        let text = fs::read_to_string(&unit)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", unit.display()));
        let mut writable: Vec<String> = Vec::new();
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("ReadWritePaths=") {
                writable.extend(rest.split_whitespace().map(str::to_string));
            }
        }
        assert!(!writable.is_empty(), "unit has no ReadWritePaths line");
        let cfg = UpdateCliConfig {
            engine: upd::UpdateConfig {
                repo: Some("emmaforge/rust-xboard".to_string()),
                api_base_url: upd::DEFAULT_API_BASE_URL.to_string(),
                update_dir: PathBuf::from("/opt/xboard-rust/data/updates"),
                signing_public_key_hex: String::new(),
                allow_prerelease: false,
            },
            install_root: PathBuf::from("/opt/xboard-rust"),
            bin_dir: PathBuf::from("/opt/xboard-rust/bin"),
            pid_file: PathBuf::from("/run/xboard-rust/xboard-api.pid"),
            restart: RestartStrategy::Systemd,
            systemd_unit: "xboard-api".to_string(),
            health_timeout_secs: 5,
            health_required_consecutive: 3,
            github_token: None,
            app_port: 7001,
        };
        for (_, rel) in SWAP_ENTRIES {
            let target = resolve_swap_target(&cfg, rel);
            assert!(
                writable.iter().any(|w| target.starts_with(w)),
                "swap target {target} is not under any ReadWritePaths entry ({writable:?})",
                target = target.display(),
            );
        }
    }

    #[test]
    fn empty_install_root_env_counts_as_unset() {
        // Re-audit L-HOST-5: main.rs and UpdateConfig filter empty env
        // values; from_env must too, or XBOARD_INSTALL_ROOT="" yields
        // relative paths (bin_dir "bin", pidfile "run/...").
        temp_env::with_vars(
            [
                ("XBOARD_INSTALL_ROOT", Some("")),
                ("XBOARD_BIN_DIR", Some("")),
                ("XBOARD_PID_FILE", Some("")),
                ("UPDATE_RESTART_STRATEGY", Some("systemd")),
                ("UPDATE_DIR", None::<&str>),
            ],
            || {
                let cfg = UpdateCliConfig::from_env();
                assert!(cfg.install_root.is_absolute(), "{:?}", cfg.install_root);
                assert!(cfg.bin_dir.is_absolute(), "{:?}", cfg.bin_dir);
                assert!(cfg.pid_file.is_absolute(), "{:?}", cfg.pid_file);
                assert_ne!(cfg.bin_dir, PathBuf::from("bin"));
            },
        );
    }
}
