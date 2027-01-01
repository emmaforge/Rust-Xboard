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
//! `migrations/`, `rules/`, `deploy/` (host/systemd only; Docker was
//! removed in round-3 P0-5), `README.md`, `LICENSE`.
//! Only the first five entries are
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
        // F-M14: clamp — 0 would fail every gate instantly, an absurd
        // value would hang the detached updater for days.
        let health_timeout_secs = std::env::var("UPDATE_HEALTH_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|v| *v > 0)
            .map(|v| v.clamp(10, 1800))
            .unwrap_or(HEALTH_TIMEOUT_SECS);
        UpdateCliConfig {
            engine,
            install_root,
            bin_dir,
            pid_file,
            restart: RestartStrategy::from_env(),
            systemd_unit: validate_systemd_unit(
                &std::env::var("UPDATE_SYSTEMD_UNIT").unwrap_or_else(|_| "xboard-api".to_string()),
            ),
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

    /// Round-6 V1 (F6-01/F6-05): the single unknown-applied
    /// acceptance marker. xboard-migrate.service loads it as its
    /// last EnvironmentFile (absent = fail-closed). A rollback that
    /// leaves newer applied migrations in the DB writes it BEFORE
    /// restarting the old binary; forward apply success, install.sh
    /// and a successful DB restore remove it. install.sh writes the
    /// same file (no more systemd drop-in as a second source).
    pub fn migrate_allow_unknown_path(&self) -> PathBuf {
        // Round-8 F8-P2-2: honour the same explicit override the
        // reader (db.rs) honours, so writer/status/reader can never
        // point at different files.
        if let Ok(v) = std::env::var("MIGRATION_ALLOW_UNKNOWN_FILE")
            && !v.trim().is_empty()
        {
            return PathBuf::from(v.trim());
        }
        self.install_root
            .join("data")
            .join("migrate-allow-unknown.env")
    }

    pub fn health_url(&self) -> String {
        format!("http://127.0.0.1:{}/api/v1/health", self.app_port)
    }

    /// Web dist roots, honouring the same env vars the API uses.
    pub fn web_user_dist(&self) -> PathBuf {
        self.resolve_dist_env("WEB_USER_DIST", "web-user")
    }

    pub fn web_admin_dist(&self) -> PathBuf {
        self.resolve_dist_env("WEB_ADMIN_DIST", "web-admin")
    }

    /// F-M14: a relative dist env resolves against the install root,
    /// not the CLI's CWD (which differs between systemd/manual runs).
    fn resolve_dist_env(&self, var: &str, name: &str) -> PathBuf {
        match std::env::var(var) {
            Ok(v) if !v.trim().is_empty() => {
                let path = PathBuf::from(v.trim());
                if path.is_absolute() {
                    path
                } else {
                    self.install_root.join(path)
                }
            }
            _ => self.install_root.join(name).join("dist"),
        }
    }

    pub fn engine_service(&self) -> Result<upd::UpdateService, ApplyError> {
        // No SettingService: the CLI has no CoreContext bootstrap, so the
        // 24 h check cache lives only in the API. CLI checks are live.
        Ok(upd::UpdateService::new(self.engine.clone(), None)?)
    }
}

/// M49: a systemd unit name from env must never become an option or
/// a different unit. Only `[A-Za-z0-9_.@-]+` (no leading `-`/`/`).
pub fn validate_systemd_unit(raw: &str) -> String {
    let unit = xboard_core::db::validate_systemd_unit(raw);
    if unit != raw.trim() {
        eprintln!("warning: UPDATE_SYSTEMD_UNIT {raw:?} is invalid; using xboard-api");
    }
    unit
}

/// CLI-owned apply detail (`<update_dir>/apply.json`). Written atomically
/// (tmp file + rename) after every swap step, so a crash mid-swap still
/// leaves an invertible record for `update rollback`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyStateFile {
    pub state: upd::UpdateState,
    pub current_version: String,
    /// Version running BEFORE the recorded apply (round-3 P0-3).
    /// `current_version` advances to the target on a successful
    /// apply, so a later MANUAL rollback must health-gate (and write
    /// the version marker) against this, not `current_version`.
    /// Absent in state files written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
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
    /// Round-6 V1: true once this apply may have applied migrations
    /// the previous binary does not embed (set before running them).
    #[serde(default)]
    pub migrations_may_have_applied: bool,
    /// Round-6 V1: the migrate-allow-unknown marker is in effect.
    #[serde(default)]
    pub migration_unknown_accepted: bool,
    /// Round-16 F16-P1-1 (`round16_record_lifecycle`): the NEXT
    /// apply attempt's identity lives here until its swap plan is
    /// persisted. The main fields above keep describing the tree
    /// that is actually installed (and its rollback record), so a
    /// pre-plan failure never destroys the old record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_target_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_staged_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_backup_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_pg_backup: Option<PathBuf>,
    /// True once the current swap_steps are the persisted plan of
    /// the in-flight apply (plan commit point). Before that, an
    /// apply failure restores the previous record wholesale.
    #[serde(default)]
    pub plan_committed_round16: bool,
    /// Round-16 rollback phase (`round16_rollback_phase`):
    /// "inverting" / "inverted" / "pg_restored" / "healthy".
    /// Persisted at each irreversible transition so a crash
    /// after pg_restore or after the health gate can be finished
    /// by re-running rollback instead of being refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_phase_round16: Option<String>,
    pub updated_at: String,
}

impl ApplyStateFile {
    pub fn new(state: upd::UpdateState, current_version: String) -> Self {
        ApplyStateFile {
            state,
            current_version,
            previous_version: None,
            target_tag: None,
            staged_dir: None,
            backup_dir: None,
            pg_backup: None,
            error: None,
            swap_steps: Vec::new(),
            pg_restored: None,
            migrations_may_have_applied: false,
            migration_unknown_accepted: false,
            pending_target_tag: None,
            pending_staged_dir: None,
            pending_backup_dir: None,
            pending_pg_backup: None,
            plan_committed_round16: false,
            rollback_phase_round16: None,
            updated_at: chrono::Utc::now().to_rfc3339(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, ApplyError> {
        // R3 P1-23: O_NOFOLLOW + regular-file + 1 MiB cap, same as
        // state.json — a planted symlink/FIFO at apply.json must
        // not be followed or hang rollback.
        let bytes = upd::read_private_file_limited(path, 1024 * 1024)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn load_or_default(path: &Path) -> Self {
        // Round-16 R12 (`round16_corrupt_record_loud`): a missing
        // file is a fresh install (Idle); a present-but-unreadable
        // record is NOT silently Idle -- that hid a destroyed
        // rollback record behind a healthy-looking status. The
        // corrupt file is preserved next to the original for
        // manual recovery and the failure is loud. Callers that
        // mutate (apply/rollback) additionally refuse via
        // `load_for_mutation_round16`.
        match Self::load(path) {
            Ok(state) => state,
            Err(err) => {
                if path.exists() {
                    eprintln!(
                        "CRITICAL: apply record {} is unreadable ({err}); NOT treating it as idle -- the rollback record may be damaged. Inspect it (and any apply-*.json archive) before applying or rolling back",
                        path.display()
                    );
                }
                Self::new(upd::UpdateState::Idle, upd::current_version().to_string())
            }
        }
    }

    /// Round-16 R12: mutating entry points refuse to overwrite a
    /// present-but-corrupt apply.json (overwriting would destroy
    /// the only rollback record). Missing file = fresh Idle.
    pub fn load_for_mutation_round16(path: &Path) -> Result<Self, ApplyError> {
        match Self::load(path) {
            Ok(state) => Ok(state),
            Err(err) => {
                if path.exists() {
                    Err(ApplyError::RollbackFailed(format!(
                        "apply record {} exists but is unreadable ({err}); refusing to overwrite the rollback record -- inspect it and any apply-*.json archive, repair or remove it manually, then retry",
                        path.display()
                    )))
                } else {
                    Ok(Self::new(
                        upd::UpdateState::Idle,
                        upd::current_version().to_string(),
                    ))
                }
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), ApplyError> {
        // Round-17 injection seam (`round17_save_fault`):
        // tests arm save failures at exact crash points
        // (skip N saves, then fail M) and run the real
        // apply/rollback entry points, proving the record /
        // tree / side-effect shape after each injected
        // failure. Compiled out of production builds.
        #[cfg(test)]
        if round17_take_save_fault() {
            return Err(ApplyError::Io(
                "injected save failure (round17 test)".to_string(),
            ));
        }
        let mut state = self.clone();
        state.updated_at = chrono::Utc::now().to_rfc3339();
        // M49/H13: atomic + 0600 (paths in here are rollback-critical).
        // write_private_file_atomic fsyncs file + parent and
        // propagates failures (round15_atomic_parent_fsync);
        // round16 removes the extra swallowed sync here.
        upd::write_private_file_atomic(path, serde_json::to_string_pretty(&state)?.as_bytes())?;
        Ok(())
    }
}

/// Pin `previous_version` (and re-align `current_version`) to the
/// version of the binary actually running this apply.
fn pin_previous_version(state: &mut ApplyStateFile, running_version: &str) {
    let running = running_version.trim();
    if running.is_empty() {
        return;
    }
    state.previous_version = Some(running.to_string());
    state.current_version = running.to_string();
}

/// Write/remove the acceptance marker (see
/// `migrate_allow_unknown_path`). Removal of an absent marker is Ok.
fn write_migrate_allow_unknown(config: &UpdateCliConfig) -> Result<(), ApplyError> {
    let path = config.migrate_allow_unknown_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    upd::write_private_file_atomic(
        &path,
        b"# Written by rollback: old binary + newer applied migrations.\n# Remove after restoring the pre-update DB dump or forward-upgrading;\n# forward apply success and install.sh remove it automatically.\nMIGRATION_ALLOW_UNKNOWN_APPLIED=1\n",
    )?;
    Ok(())
}

/// Round-7 F7-P0-1(a): the round-5 legacy drop-in under /etc is a
/// second acceptance source only install.sh (root) can remove. The
/// updater runs as xboard and cannot delete it; detect and warn
/// loudly instead of silently leaving unknown-applied accepted
/// forever while status shows the marker absent.
fn warn_legacy_migrate_dropin() {
    // Round-10 F10-P2-2/3: same full-set predicate as status.
    if xboard_core::db::legacy_migrate_dropin_present() {
        eprintln!(
            "warning: a systemd acceptance source (main unit, drop-ins under /etc, /run or /usr/lib, or an EnvironmentFile such as migration.env/.env) still sets MIGRATION_ALLOW_UNKNOWN_APPLIED or cannot be verified, keeping unknown-applied migrations accepted; remove it as root and systemctl daemon-reload, or re-run install.sh"
        );
    }
}

/// Round-8 F8-P1-3: applied versions the CURRENT install tree does
/// not embed (parsed from `<install_root>/migrations/*.sql`, which
/// the swap just replaced with the target version's set). `None`
/// when the check cannot run (no DB URL / unreachable / no
/// migrations dir) -- callers must then KEEP the marker.
async fn unknown_applied_versions(config: &UpdateCliConfig) -> Option<Vec<i64>> {
    // Round-12 F12-P2-4: one 10s budget for connect+query+close,
    // not three serial 10s waits on the status path.
    tokio::time::timeout(
        Duration::from_secs(10),
        unknown_applied_versions_inner(config),
    )
    .await
    .ok()
    .flatten()
}

async fn unknown_applied_versions_inner(config: &UpdateCliConfig) -> Option<Vec<i64>> {
    let mig_dir = config.install_root.join("migrations");
    // version -> tree checksum; duplicate versions are invalid.
    let mut embedded: std::collections::HashMap<i64, Vec<u8>> = std::collections::HashMap::new();
    let mut duplicates: std::collections::HashSet<i64> = std::collections::HashSet::new();
    for entry in fs::read_dir(&mig_dir).ok()?.flatten() {
        // Round-9 F9-P2-3 + round-10 F10-P2-1: only regular
        // non-symlink *.sql files with a 14-digit version prefix
        // count. NOTE: this deliberately reads the INSTALL
        // TREE's migrations (the swap target), not this binary's
        // embedded set -- during apply the running CLI is still
        // the old binary.
        // Round-11 F11-P2-3: content counts, not just the name --
        // the file must be non-empty and its sqlx checksum must
        // match the applied row (below), so an empty or planted
        // future-version file cannot clear the marker.
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".sql") {
            continue;
        }
        if let Some((ver, _)) = name.split_once('_')
            && ver.len() == 14
            && ver.bytes().all(|b| b.is_ascii_digit())
            && let Ok(v) = ver.parse::<i64>()
        {
            let Ok(sql) = fs::read(entry.path()) else {
                continue;
            };
            if sql.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let checksum = xboard_core::db::migration_sqlx_checksum(&sql);
            if embedded.insert(v, checksum).is_some() {
                duplicates.insert(v);
            }
        }
    }
    if embedded.is_empty() {
        return None;
    }
    let db_url = migration_database_url().or_else(|| std::env::var("DATABASE_URL").ok())?;
    // Round-11 F11-P2-3: connect and close join the query inside
    // the bounded wait -- a hung DB must not hang clear/status.
    let pool = tokio::time::timeout(
        Duration::from_secs(10),
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&db_url),
    )
    .await
    .ok()?
    .ok()?;
    let applied: Vec<(i64, Vec<u8>)> = tokio::time::timeout(
        Duration::from_secs(10),
        sqlx::query_as(
            "SELECT version, checksum FROM _sqlx_migrations WHERE success ORDER BY version",
        )
        .fetch_all(&pool),
    )
    .await
    .ok()?
    .ok()?;
    let _ = tokio::time::timeout(Duration::from_secs(10), pool.close()).await;
    Some(
        applied
            .into_iter()
            .filter(|(v, checksum)| {
                *v != xboard_core::db::KNOWN_MISSING_MIGRATION_VERSION
                    && (duplicates.contains(v)
                        || embedded.get(v).is_none_or(|tree| tree != checksum))
            })
            .map(|(v, _)| v)
            .collect(),
    )
}

/// Clear the acceptance marker ONLY when every applied migration is
/// embedded in the now-installed tree. A forward roll to an
/// intermediate version (health passes BECAUSE the marker accepts
/// the newer applied set) must keep the marker, or the next restart
/// fail-closes (F8-P1-3). Returns true when the marker is gone.
/// Whether the marker file itself accepts: `Some(false)` only
/// when provably not accepting (readable garbage/false content,
/// dangling symlink); `None` when it cannot be proven either
/// way (unreadable/oversize/non-regular -- systemd as root
/// might still load a true flag from it).
fn marker_file_accepts(path: &std::path::Path) -> Option<bool> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() && fs::metadata(path).is_err() {
        return Some(false); // dangling: optional EnvironmentFile skips it
    }
    let target = fs::metadata(path).ok()?;
    // Round-12 F12-P2-4: an EMPTY directory at the marker path
    // provably holds no flag (optional EnvironmentFile cannot
    // load it) and is removable; a non-empty one stays None
    // with explicit guidance at removal time.
    if target.is_dir() {
        return match fs::read_dir(path) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    Some(false)
                } else {
                    None
                }
            }
            Err(_) => None,
        };
    }
    if !target.is_file() || target.len() > 64 * 1024 {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    Some(xboard_core::db::parse_migrate_allow_unknown_marker(&text))
}

fn remove_marker_path(path: &std::path::Path) -> std::io::Result<()> {
    // Round-13 F13-P2-3: a symlink to an empty directory is
    // removed as a link; remove_dir on the link path failed
    // and clear reported manual intervention forever.
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(path)?;
    } else if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        // Empty dir only: remove_dir refuses non-empty, and the
        // error then names the manual step.
        fs::remove_dir(path)?;
    } else {
        fs::remove_file(path)?;
    }
    // Round-16 F16-P2-3 (`round16_marker_remove_fsync`): the
    // deletion itself must be durable or power loss resurrects
    // the acceptance marker.
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

async fn clear_migrate_allow_unknown(config: &UpdateCliConfig) -> bool {
    warn_legacy_migrate_dropin();
    let path = config.migrate_allow_unknown_path();
    if fs::symlink_metadata(&path).is_err() {
        // Round-10 F10-P2-2: "cleared" means acceptance is
        // actually gone -- a legacy drop-in or env flag still
        // accepting must not report cleared.
        return !xboard_core::db::migrate_allow_unknown_accepted();
    }
    // Round-11 F11-P2-2: a marker that provably does not accept
    // (garbage content, dangling symlink) is removable without
    // the DB check -- it never accepted anything, so keeping it
    // until the DB is reachable only strands garbage. Other
    // acceptance sources still gate the reported result.
    if marker_file_accepts(&path) == Some(false) {
        match remove_marker_path(&path) {
            Ok(()) => {
                eprintln!(
                    "removed non-accepting unknown-applied marker {} (unparseable/false content or dangling symlink)",
                    path.display()
                );
                return !xboard_core::db::migrate_allow_unknown_accepted();
            }
            Err(err) => {
                eprintln!(
                    "warning: could not remove non-accepting marker {}: {err}; remove it manually",
                    path.display()
                );
                return false;
            }
        }
    }
    match unknown_applied_versions(config).await {
        Some(unknown) if !unknown.is_empty() => {
            eprintln!(
                "keeping unknown-applied acceptance marker {}: database has applied migrations {unknown:?} this version does not embed (intermediate forward roll?); forward-upgrade past them or restore the pre-update dump, then remove the marker",
                path.display()
            );
            return false;
        }
        None => {
            eprintln!(
                "keeping unknown-applied acceptance marker {}: could not verify applied-vs-embedded migrations (database unreachable?); remove it manually once verified",
                path.display()
            );
            return false;
        }
        Some(_) => {}
    }
    match remove_marker_path(&path) {
        Ok(()) => {
            eprintln!(
                "removed unknown-applied acceptance marker {} (installed version embeds every applied migration)",
                path.display()
            );
            !xboard_core::db::migrate_allow_unknown_accepted()
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            !xboard_core::db::migrate_allow_unknown_accepted()
        }
        Err(err) => {
            eprintln!(
                "warning: could not remove unknown-applied acceptance marker {}: {err}; remove it manually",
                path.display()
            );
            false
        }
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
    // Round-17 F17-P2-1 (`round17_shared_mirror_retry`): one
    // retry -- a transient write failure here leaves state.json
    // claiming Applying after apply.json reached a terminal
    // state, which wedged the panel guard for up to 6 hours
    // (the guard now also cross-checks apply.json).
    if let Err(first) = upd::write_update_state(config.update_dir(), &record) {
        std::thread::sleep(Duration::from_millis(200));
        if let Err(second) = upd::write_update_state(config.update_dir(), &record) {
            eprintln!("warning: could not write shared update state ({first}; retry: {second})");
        }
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
            // Round-17 F17-P2-1 (`round17_settings_mirror_tag`):
            // a pre-plan attempt reports its ATTEMPT tag (the
            // retained record's target_tag is the previous
            // generation), matching the shared-state mirror.
            "update.target_tag".to_string(),
            serde_json::to_string(
                &state
                    .pending_target_tag
                    .clone()
                    .or_else(|| state.target_tag.clone()),
            )
            .unwrap_or_default(),
        ),
        (
            "update.error".to_string(),
            serde_json::to_string(&state.error).unwrap_or_default(),
        ),
        (
            // Mirror write time, not the record's possibly
            // stale updated_at (save() stamps only its clone).
            "update.updated_at".to_string(),
            serde_json::to_string(&chrono::Utc::now().to_rfc3339()).unwrap_or_default(),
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
        ON CONFLICT (LOWER(name))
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

fn github_client(config: &UpdateCliConfig) -> Result<reqwest::Client, ApplyError> {
    // Explicit redirect policy (R-L14), same as the engine's client:
    // `Policy::limited(5)` — GitHub release-asset downloads legitimately
    // 302 once to object storage, so `Policy::none()` would break
    // downloads; five bounds redirect loops. F-M11: loopback hops only
    // for a configured loopback stub; connect/read-stall timeouts
    // instead of a 30 s total that slow links can never meet.
    let allow_loopback = upd::loopback_update_allowed(&config.engine.api_base_url);
    reqwest::Client::builder()
        .user_agent(format!("xboard-update-checker/{}", upd::current_version()))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many update redirects");
            }
            match upd::validate_update_url_with_loopback(attempt.url().as_str(), allow_loopback) {
                Ok(_) => attempt.follow(),
                Err(_) => attempt.error("update redirect left the host allowlist"),
            }
        }))
        .build()
        .map_err(|e| ApplyError::Engine(upd::UpdateError::Http(e.to_string())))
}

fn release_list_url(config: &UpdateCliConfig, page: u32) -> Result<String, ApplyError> {
    let repo = config.repo_or_err()?;
    Ok(format!(
        "{}/repos/{}/releases?per_page=100&page={page}",
        config.engine.api_base_url.trim_end_matches('/'),
        repo
    ))
}

/// F-M11: the GitHub token is only ever sent to api.github.com — a
/// custom/loopback API base must never receive it.
fn token_allowed_for_api_base(config: &UpdateCliConfig) -> bool {
    url::Url::parse(&config.engine.api_base_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "api.github.com")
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
    use futures_util::StreamExt;
    upd::validate_tag(want)?;
    let client = github_client(config)?;
    let allow_loopback = upd::loopback_update_allowed(&config.engine.api_base_url);
    // F-M11: paginate (a tag older than the newest 50 releases was
    // previously unreachable) and cap the JSON body.
    for page in 1..=5u32 {
        let url = release_list_url(config, page)?;
        upd::validate_update_url_with_loopback(&url, allow_loopback)?;
        let mut req = client
            .get(&url)
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = &config.github_token
            && token_allowed_for_api_base(config)
        {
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
        const MAX_RELEASES_JSON: u64 = 8 * 1024 * 1024;
        if let Some(len) = resp.content_length()
            && len > MAX_RELEASES_JSON
        {
            return Err(upd::UpdateError::DownloadTooLarge(len).into());
        }
        let mut stream = resp.bytes_stream();
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| upd::UpdateError::Http(e.to_string()))?;
            if body.len() as u64 + chunk.len() as u64 > MAX_RELEASES_JSON {
                return Err(upd::UpdateError::DownloadTooLarge(
                    body.len() as u64 + chunk.len() as u64,
                )
                .into());
            }
            body.extend_from_slice(&chunk);
        }
        let releases: Vec<GithubReleaseJson> =
            serde_json::from_slice(&body).map_err(|e| upd::UpdateError::Http(e.to_string()))?;
        let page_len = releases.len();
        if let Some(rel) = releases.into_iter().find(|r| r.tag_name == want) {
            if rel.draft {
                return Err(upd::UpdateError::NoReleaseFound.into());
            }
            if rel.prerelease && !config.engine.allow_prerelease {
                return Err(upd::UpdateError::NoReleaseFound.into());
            }
            return info_from_github_release(rel, upd::current_version());
        }
        if page_len < 100 {
            break;
        }
    }
    Err(upd::UpdateError::NoReleaseFound.into())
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
    // F-M12: cap sums/sig reads and stream the tarball hash — a
    // planted multi-GB sums file or 512 MiB tarball must not be
    // loaded whole into memory.
    let read_capped = |path: &Path, cap: u64| -> Result<Vec<u8>, ApplyError> {
        let meta = fs::metadata(path).map_err(|_| upd::UpdateError::MissingChecksumFiles)?;
        if meta.len() > cap {
            return Err(upd::UpdateError::DownloadTooLarge(meta.len()).into());
        }
        Ok(upd::read_private_file_limited(path, cap)
            .map_err(|_| upd::UpdateError::MissingChecksumFiles)?)
    };
    let sums_bytes = read_capped(&sums_path, upd::MAX_CHECKSUM_FILE_BYTES)?;
    let sig_bytes = read_capped(&sig_path, 4096)?;
    let expected = upd::signed_asset_checksum(
        asset_name,
        &sums_bytes,
        &sig_bytes,
        &config.engine.signing_public_key_hex,
    )?;
    let sha256 = upd::verify_asset_file(&tarball_path, asset_name, expected)?;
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
/// Maximum tar entries (M48 inode-exhaustion guard). A real release
/// is a few thousand files (two SPA dists); 50k is generous headroom.
pub const MAX_TARBALL_ENTRIES: usize = 50_000;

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
    // F-M12: dest itself must not be a planted symlink.
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_symlink()
    {
        return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
            "extraction destination is a symlink; refusing".to_string(),
        )));
    }
    // Pre-existing files in dest must not survive into the payload
    // (stale staged files would be swapped in as if signed).
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    upd::ensure_private_dir(dest)?;
    let mut prefix: Option<PathBuf> = None;
    let mut entry_count: usize = 0;
    let mut seen_paths: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut declared_total: u64 = 0;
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
        entry_count += 1;
        if entry_count > MAX_TARBALL_ENTRIES {
            return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                format!("tarball has more than {MAX_TARBALL_ENTRIES} entries"),
            )));
        }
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
            // PAX/global/long-name headers carry metadata for the
            // next entry; the tar crate already applies them. Skip
            // them instead of rejecting legitimate archives (F-M12).
            tar::EntryType::XHeader
            | tar::EntryType::XGlobalHeader
            | tar::EntryType::GNULongName
            | tar::EntryType::GNULongLink => continue,
            other => {
                return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                    format!(
                        "tarball entry {entry_path:?} has unsupported type {other:?} (no symlinks/devices)"
                    ),
                )));
            }
        }
        // Normalise `./` prefixes so `x/file` and `./x/file` collide
        // in the duplicate check instead of overwriting each other.
        let normalized: PathBuf = entry_path
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect();
        if normalized.as_os_str().is_empty() {
            continue;
        }
        let entry_path = normalized;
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
        // F-M12: duplicate entries must not silently overwrite an
        // earlier (verified-shape) file.
        if !seen_paths.insert(rel.clone()) {
            return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                format!("tarball has duplicate entry {rel:?}"),
            )));
        }
        // F-M12: pre-check the header-declared size against the cap
        // BEFORE writing — one huge entry must not fill the disk and
        // only then trip the post-entry check.
        declared_total = declared_total.saturating_add(entry.header().size().unwrap_or(0));
        if declared_total > max_bytes {
            return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                format!("tarball declares more than {max_bytes} unpacked bytes"),
            )));
        }
        let target = dest.join(&rel);
        // F-M12: no parent component under dest may be a symlink
        // (planted before extraction), and the target itself must
        // not pre-exist as a symlink.
        {
            let mut cur = dest.to_path_buf();
            let comps: Vec<_> = rel.components().collect();
            for (i, comp) in comps.iter().enumerate() {
                cur.push(comp.as_os_str());
                if let Ok(meta) = fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    return Err(ApplyError::Engine(upd::UpdateError::InvalidResponse(
                        format!("tarball entry {rel:?} traverses a symlink at component {i}"),
                    )));
                }
            }
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        entry.unpack(&target).map_err(|e| {
            ApplyError::Engine(upd::UpdateError::InvalidResponse(format!(
                "could not extract {rel:?}: {e}"
            )))
        })?;
        // M48: strip setuid/setgid/sticky + group/world write from
        // extracted entries -- a signed-but-hostile payload must not
        // plant a setuid-root binary for a root-run CLI.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::metadata(&target) {
                let mode = meta.permissions().mode();
                let safe = mode & 0o755;
                if safe != mode & 0o7777 {
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(safe));
                }
            }
        }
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

/// Always recheck the files on disk, including after a fresh download.
/// Extraction replaces the entire payload and rejects invalid destinations.
fn verify_and_extract(
    config: &UpdateCliConfig,
    tag: &str,
    asset_name: &str,
) -> Result<upd::StagedUpdate, ApplyError> {
    record_progress(config, Some(tag), "verifying");
    let dir = config.staged_dir(tag);
    let mut staged = verify_staged_dir(config, &dir, asset_name)?;
    let payload = dir.join("payload");
    extract_tarball(&dir.join(asset_name), &payload)?;
    staged.binaries = vec![payload.join("xboard-api"), payload.join("xboard-cli")];
    upd::write_staged_manifest(&dir, &staged)?;
    Ok(staged)
}

enum StagePurpose {
    Download,
    Apply,
}

/// A standalone download must leave a usable offline bundle and a final state.
pub async fn download_and_stage(
    config: &UpdateCliConfig,
    tag: Option<&str>,
) -> Result<upd::StagedUpdate, ApplyError> {
    stage_online(config, tag, StagePurpose::Download).await
}

async fn stage_online(
    config: &UpdateCliConfig,
    tag: Option<&str>,
    purpose: StagePurpose,
) -> Result<upd::StagedUpdate, ApplyError> {
    // F-M13: hold the update lock for the WHOLE download+verify+
    // extract (re-entrant when apply already holds it), so a
    // concurrent apply/download cannot swap a half-extracted payload.
    upd::ensure_private_dir(config.update_dir())?;
    let _lock = upd::acquire_update_lock(config.update_dir())?;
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
    // H12: CLI download path enforces the same anti-downgrade gate.
    upd::ensure_update_target_newer(&info.tag, info.prerelease, config.engine.allow_prerelease)?;
    let staged_dir = config.staged_dir(&info.tag);
    let asset_name = upd::expected_asset_name(&info.tag, std::env::consts::ARCH)?;
    let standalone = matches!(purpose, StagePurpose::Download);
    let result: Result<_, ApplyError> = async {
        // Older downloads could publish the manifest before saving the
        // checksum files. Only an explicit download may replace that bundle.
        let cached = staged_dir.join(&asset_name).try_exists()?
            && staged_dir.join(upd::STAGED_MANIFEST_NAME).try_exists()?
            && (!standalone
                || (staged_dir.join(upd::SHA256SUMS_NAME).try_exists()?
                    && staged_dir.join(upd::SHA256SUMS_SIG_NAME).try_exists()?));
        if cached {
            eprintln!("re-verifying previously staged bundle for {}...", info.tag);
        } else {
            record_progress(config, Some(&info.tag), "downloading");
            service.download_release(&info, None).await?;
        }
        let staged = verify_and_extract(config, &info.tag, &asset_name)?;
        if standalone {
            let record =
                upd::UpdateStateRecord::new(upd::UpdateState::Staged, Some(info.tag.clone()), None);
            upd::write_update_state(config.update_dir(), &record)?;
        }
        Ok(staged)
    }
    .await;
    if standalone && let Err(err) = &result {
        record_shared_state(
            config,
            upd::UpdateState::Failed,
            Some(info.tag),
            Some(err.to_string()),
        );
    }
    result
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
    // F15-P2-1 (`round15_probe_timeout`): --version on a hung
    // filesystem must not hold the update lock forever.
    let mut cmd = Command::new(upd::resolve_system_binary("pg_dump"));
    cmd.arg("--version");
    upd::run_probe_timeout_round15(cmd, Duration::from_secs(30))
        .map(|(ok, _, _)| ok)
        .unwrap_or(false)
}

/// M60: the migrator credential lives outside the API process
/// environment -- in `MIGRATION_ENV_FILE` (default
/// `<install_root>/migration.env`, 0600) -- and is read only by this
/// detached CLI when it backs up / restores / migrates. Env var wins
/// for operator-run CLI invocations.
pub fn migration_database_url() -> Option<String> {
    if let Ok(v) = std::env::var("MIGRATION_DATABASE_URL")
        && !v.trim().is_empty()
    {
        return Some(v);
    }
    let file = std::env::var("MIGRATION_ENV_FILE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let root = std::env::var("XBOARD_INSTALL_ROOT")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "/app".to_string());
            PathBuf::from(root).join("migration.env")
        });
    let text = fs::read_to_string(&file).ok()?;
    // Round-7 F7-P2-8: same parse口径 as systemd/install.sh --
    // last assignment wins, `export ` prefix and spaces around
    // `=` accepted, one layer of quotes stripped. First-wins here
    // could point backup/restore at a different DB than migrate.
    let mut found: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "MIGRATION_DATABASE_URL"
        {
            let mut v = value.trim();
            if v.len() >= 2
                && ((v.starts_with('"') && v.ends_with('"'))
                    || (v.starts_with('\'') && v.ends_with('\'')))
            {
                v = &v[1..v.len() - 1];
            }
            if !v.is_empty() {
                found = Some(v.to_string());
            }
        }
    }
    found
}

fn db_url_for_backup() -> Result<String, ApplyError> {
    migration_database_url()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            ApplyError::BackupFailed(
                "neither MIGRATION_DATABASE_URL (env or migration.env) nor DATABASE_URL is set"
                    .to_string(),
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

/// F-M13: run a command with a hard timeout and capped stderr.
/// stderr goes to a temp file (no pipe deadlock, no unbounded memory);
/// on timeout the child is killed. Returns (success, stderr_tail).
fn run_command_timeout(cmd: Command, timeout: Duration) -> Result<(bool, String), std::io::Error> {
    // Round-9 F9-P2-5: unpredictable name + O_EXCL (a planted
    // symlink at a predictable /tmp name must not be followed).
    let stderr_path = std::env::temp_dir().join(format!(
        "xboard-cmd-stderr-{}-{}",
        std::process::id(),
        xboard_core::services::random_hex_32()
    ));
    run_command_with_stderr(cmd, timeout, &stderr_path)
}

fn run_command_with_stderr(
    mut cmd: Command,
    timeout: Duration,
    stderr_path: &Path,
) -> std::io::Result<(bool, String)> {
    let (_stderr, stderr_file) = upd::PrivateTempFile::create(stderr_path)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file));
    // Round-16 F16-P2-4 (`round16_command_group_kill`): own
    // process group so a timeout kills grandchildren too (a
    // migration/pg_restore child left running keeps writing
    // after rollback inverts the tree -- table A19).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let spawned = cmd.spawn();
    drop(cmd);
    let mut child = spawned?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(err) => {
                kill_process_group_round16(&mut child);
                return Err(err);
            }
            Ok(None) => {
                // Round-16 F16-P2-4 (`round16_command_output_cap`):
                // size-watch the stderr temp file while running.
                let over_cap = fs::metadata(stderr_path)
                    .map(|m| m.len() > 16 * 1024 * 1024)
                    .unwrap_or(false);
                if start.elapsed() > timeout || over_cap {
                    kill_process_group_round16(&mut child);
                    let tail = read_tail_capped(stderr_path, 8192);
                    return Ok((
                        false,
                        if over_cap {
                            format!("killed: stderr exceeded 16 MiB cap: {tail}")
                        } else {
                            format!("timed out after {}s: {tail}", timeout.as_secs())
                        },
                    ));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    };
    let tail = read_tail_capped(stderr_path, 8192);
    Ok((status.success(), tail))
}

/// Round-16 F16-P2-4: TERM the whole process group, brief
/// grace, then KILL the group; reap the leader. Signals go via
/// the `sh` builtin (workspace forbids unsafe libc::kill).
fn kill_process_group_round16(child: &mut std::process::Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        for sig in ["TERM", "KILL"] {
            let _ = Command::new(upd::resolve_system_binary("sh"))
                .arg("-c")
                .arg(format!("kill -{sig} -{pid} 2>/dev/null"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if sig == "TERM" {
                for _ in 0..25 {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn read_tail_capped(path: &Path, cap: usize) -> String {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > cap as u64 {
        let _ = f.seek(SeekFrom::Start(len - cap as u64));
    }
    let mut buf = Vec::new();
    let _ = f.take(cap as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_string()
}

/// sslmode from a DB URL query, for PGSSLMODE (F-M13).
fn db_url_sslmode(db_url: &str) -> Option<String> {
    let url = url::Url::parse(db_url).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "sslmode")
        .map(|(_, v)| v.into_owned())
        .filter(|v| {
            matches!(
                v.as_str(),
                "disable" | "allow" | "prefer" | "require" | "verify-ca" | "verify-full"
            )
        })
}

/// Run the pre-update `pg_dump` (custom format) into `output_path`.
/// Fails CLOSED when `pg_dump` is missing or the dump fails.
fn run_pg_backup(config: &UpdateCliConfig, output_path: &Path) -> Result<(), ApplyError> {
    if !pg_dump_available() {
        return Err(pg_dump_missing_error(config.restart));
    }
    let db_url = db_url_for_backup()?;
    let (clean_url, password) = split_db_url_password(&db_url)?;
    if let Some(parent) = output_path.parent() {
        upd::ensure_private_dir(parent).map_err(|e| ApplyError::BackupFailed(e.to_string()))?;
    }
    // F-M13: never let pg_dump write through a planted symlink at
    // the output path; dump to a temp sibling, verify, then rename.
    if let Ok(meta) = fs::symlink_metadata(output_path)
        && meta.file_type().is_symlink()
    {
        return Err(ApplyError::BackupFailed(format!(
            "backup output {} is a symlink; refusing",
            output_path.display()
        )));
    }
    let tmp_path = output_path.with_extension(format!(
        "dump.tmp-{}-{}",
        std::process::id(),
        xboard_core::services::random_hex_32()
    ));
    // Pre-create O_EXCL 0600 so pg_dump writes our regular file,
    // never a planted symlink at a guessed name.
    let (dump, handle) = upd::PrivateTempFile::create(&tmp_path)
        .map_err(|e| ApplyError::BackupFailed(format!("could not create dump temp: {e}")))?;
    drop(handle);
    let mut cmd = upd::build_pg_backup_command(&clean_url, &tmp_path);
    cmd.env("PGPASSWORD", password);
    if let Some(mode) = db_url_sslmode(&db_url) {
        cmd.env("PGSSLMODE", mode);
    }
    let (ok, stderr) = run_command_timeout(cmd, Duration::from_secs(1800))
        .map_err(|e| ApplyError::BackupFailed(format!("could not execute pg_dump: {e}")))?;
    if !ok {
        return Err(ApplyError::BackupFailed(format!(
            "pg_dump failed: {stderr}"
        )));
    }
    // H13: dump is a full DB copy (hashes/tokens/payment keys) --
    // 0600, and verified readable via pg_restore --list before the
    // apply proceeds on the strength of it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    verify_pg_backup_readable(&tmp_path)?;
    // Round-16 F16-P2-3 (`round16_pg_dump_sync`): sync dump
    // before publishing and parent after (table A4).
    File::open(&tmp_path)
        .and_then(|f| f.sync_all())
        .map_err(|e| ApplyError::BackupFailed(format!("could not sync pg backup: {e}")))?;
    dump.publish(output_path)
        .map_err(|e| ApplyError::BackupFailed(format!("could not publish pg backup: {e}")))?;
    if let Some(parent) = output_path.parent() {
        fsync_dir(parent)
            .map_err(|e| ApplyError::BackupFailed(format!("could not sync pg backup dir: {e}")))?;
    }
    Ok(())
}

/// H13: `pg_restore --list` must parse the dump; a truncated/corrupt
/// backup fails the apply closed instead of being discovered at
/// rollback time.
pub fn verify_pg_backup_readable(path: &Path) -> Result<(), ApplyError> {
    // F-M13: timeout + capped stderr; --list stdout (can be MBs for a
    // big schema) goes to /dev/null, success is exit status + the
    // dump being non-empty.
    let dump_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut cmd = Command::new(upd::resolve_system_binary("pg_restore"));
    cmd.arg("--list").arg("--").arg(path);
    let (ok, stderr) = run_command_timeout(cmd, Duration::from_secs(600)).map_err(|e| {
        ApplyError::BackupFailed(format!("could not execute pg_restore --list: {e}"))
    })?;
    if !ok || dump_len == 0 {
        return Err(ApplyError::BackupFailed(format!(
            "pg_dump output {} failed pg_restore --list verification: {}",
            path.display(),
            stderr.trim()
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
    /// F-H4: target was moved aside to backup but the staged file
    /// has not landed yet (second move failed or the process died
    /// between moves). Such a step MUST be inverted by rollback —
    /// previously only `completed` steps were, leaving the target
    /// missing while rollback reported success.
    #[serde(default)]
    pub target_moved_aside: bool,
    pub is_dir: bool,
    /// Round-16 (`round16_swap_started_evidence`): persisted
    /// BEFORE this step's first move. Promote may only invert
    /// an unrecorded step with evidence (started / target
    /// missing / target==staged!=backup); an unstarted step
    /// whose snapshot backup sits next to the untouched target
    /// is never promoted (table A7/P3).
    #[serde(default)]
    pub swap_started_round16: bool,
    /// Round-16 F16-P1-2 (`round16_invert_started`): persisted
    /// BEFORE invert consumes the backup. A retry that finds
    /// backup gone + target present + this flag knows the step
    /// was already inverted and skips it instead of refusing
    /// the whole rollback (table I2).
    #[serde(default)]
    pub invert_started_round16: bool,
}

impl SwapStepRecord {
    /// Whether rollback must invert this step.
    pub fn invertible(&self) -> bool {
        self.completed || self.target_moved_aside
    }
}

/// Entries the updater swaps, relative to the extracted payload (source) and
/// to the install root (target). `rules/` is compile-time embedded and
/// `deploy/` is first-boot-only, so neither is swapped; operator files
/// (`README.md`, `LICENSE`) are never touched by an
/// automated update.
pub const SWAP_ENTRIES: &[(&str, &str)] = &[
    // (payload-relative source, install-root-relative target)
    ("xboard-api", "bin/xboard-api"),
    ("xboard-cli", "bin/xboard-cli"),
    ("web-user/dist", "web-user/dist"),
    ("web-admin/dist", "web-admin/dist"),
    ("migrations", "migrations"),
];

/// Operator-file entries swapped when present in the payload (older
/// bundles may not carry them): deploy templates and the installed
/// backup script stay current across self-updates. systemd units and
/// polkit rules under /etc still need install.sh (root-owned paths
/// the updater must not write).
pub const OPTIONAL_SWAP_ENTRIES: &[(&str, &str)] = &[
    ("deploy/host", "deploy/host"),
    ("deploy/host/xboard-backup.sh", "bin/xboard-backup.sh"),
];

fn dir_size_capped(path: &Path, cap: u64) -> u64 {
    let mut total: u64 = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if total >= cap {
            return cap;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            if let Ok(meta) = fs::metadata(&dir) {
                total = total.saturating_add(meta.len());
            }
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ty) = entry.file_type() else { continue };
            if ty.is_dir() {
                stack.push(entry.path());
            } else if ty.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total.min(cap)
}

fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Round-8 F8-P2-4: copy refusing symlink source/destination
/// (fixed-name targets in xboard-writable dirs could be pre-planted
/// links; fs::copy would follow them).
fn copy_no_follow(src: &Path, dst: &Path) -> std::io::Result<u64> {
    if fs::symlink_metadata(src)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to copy through symlink source {}", src.display()),
        ));
    }
    // Round-10 F10-P2-8: write to a temp sibling and rename, so
    // a hardlinked destination (nlink>1) is replaced rather than
    // written through to the other link's file.
    let parent = dst.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "dst has no parent")
    })?;
    let tmp = parent.join(format!(
        ".copy-tmp-{}-{}",
        std::process::id(),
        xboard_core::services::random_hex_32()
    ));
    let copied = fs::copy(src, &tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(src) {
            let _ =
                fs::set_permissions(&tmp, fs::Permissions::from_mode(meta.permissions().mode()));
        }
    }
    // Round-16 F16-P2-3 (`round16_copy_sync`): content durable
    // before the rename publishes it, parent durable after.
    if let Err(e) = File::open(&tmp).and_then(|f| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fsync_dir(parent)?;
    Ok(copied)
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
            copy_no_follow(&entry.path(), &target)?;
        }
        // Symlinks and special files are never copied (a snapshot must be a
        // plain tree the updater itself can restore).
    }
    // Round-16 F16-P2-3: directory entries durable too.
    fsync_dir(dst)?;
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
    #[cfg(test)]
    if round19_move_fault() != 0 {
        // fall through to the cross-device copy path below
    } else {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
            Err(e) => return Err(e),
        }
    }
    #[cfg(not(test))]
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
        xboard_core::services::random_hex_32()
    ));
    if fs::symlink_metadata(&tmp).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "move temp path already exists; refusing",
        ));
    }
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
        copy_no_follow(src, tmp)?;
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("cannot move non-file non-directory {}", src.display()),
        ));
    }
    fs::rename(tmp, dst)?;
    if let Some(parent) = dst.parent() {
        fsync_dir(parent)?;
    }
    // Round-18 F18-P1-1/2 (`round18_move_trash`): `dst` now holds
    // the complete copy. Do NOT delete `src` in place: a crash
    // mid-`remove_dir_all(src)` leaves a TRUNCATED source next to
    // the complete destination, a shape neither the forward
    // promote evidence nor the invert already-inverted evidence
    // could distinguish from the A8 snapshot-truncation shape
    // (tables N7/N8). Instead rename `src` to a unique trash name
    // in its OWN parent directory (same filesystem as `src` by
    // construction, so the rename is atomic) and delete the
    // trash. Every crash point then reads as "src missing +
    // trash present-or-partial", which the existing
    // target-missing promote / backup-missing already-inverted /
    // fresh staged-missing evidence already handles. A trash
    // name collision (planted or leftover) refuses loudly with
    // `src` still complete; a trash-delete failure is reported,
    // never swallowed, and a retry sees the src-missing shape.
    let src_parent = src.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "source has no parent directory",
        )
    })?;
    let trash = src_parent.join(format!(
        ".move-trash-{}-{}",
        std::process::id(),
        xboard_core::services::random_hex_32()
    ));
    if fs::symlink_metadata(&trash).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "move trash path {} already exists; refusing (source {} left complete, destination {} already published)",
                trash.display(),
                src.display(),
                dst.display()
            ),
        ));
    }
    fs::rename(src, &trash)?;
    #[cfg(test)]
    if round19_move_fault() == 1 {
        return Err(std::io::Error::other(
            "round19 injected fsync failure after trash rename",
        ));
    }
    fsync_dir(src_parent)?;
    #[cfg(test)]
    if round19_move_fault() == 2 {
        return Err(std::io::Error::other(
            "round19 injected trash delete failure",
        ));
    }
    if meta.is_dir() {
        fs::remove_dir_all(&trash)?;
    } else {
        fs::remove_file(&trash)?;
    }
    #[cfg(test)]
    if round19_move_fault() == 3 {
        return Err(std::io::Error::other(
            "round19 injected fsync failure after trash delete",
        ));
    }
    fsync_dir(src_parent)
}

/// Round-14 F14-P2-3 (`validate_swap_entry_content_round14`):
/// content floor for required swap entries -- binaries non-empty
/// files, both dists carry a non-empty index.html, migrations
/// carries at least one non-empty *.sql.
fn validate_swap_entry_content_round14(
    src_rel: &str,
    staged: &Path,
    meta: &fs::Metadata,
) -> Result<(), ApplyError> {
    let bad = |what: &str| {
        ApplyError::SwapFailed(format!(
            "staged payload entry {src_rel} is incomplete: {what} (release bundle incomplete?)"
        ))
    };
    match src_rel {
        "xboard-api" | "xboard-cli" => {
            if !meta.is_file() || meta.len() == 0 {
                return Err(bad("binary is missing or zero bytes"));
            }
        }
        "web-user/dist" | "web-admin/dist" => {
            let index = staged.join("index.html");
            match fs::metadata(&index) {
                Ok(m) if m.is_file() && m.len() > 0 => {}
                _ => return Err(bad("dist index.html is missing or empty")),
            }
        }
        "migrations" => {
            let mut any_sql = false;
            if let Ok(entries) = fs::read_dir(staged) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().is_some_and(|e| e == "sql")
                        && entry.metadata().is_ok_and(|m| m.is_file() && m.len() > 0)
                    {
                        any_sql = true;
                        break;
                    }
                }
            }
            if !any_sql {
                return Err(bad("migrations has no non-empty *.sql file"));
            }
        }
        // F15-P2-2 (`round15_optional_swap_content`): optional
        // entries present in the payload get the same content
        // floor -- an empty backup script would silently stop
        // backups (exit 0 daily), an empty deploy/host would
        // blind unit-drift detection.
        "deploy/host/xboard-backup.sh" => {
            let text = fs::read_to_string(staged).unwrap_or_default();
            if !meta.is_file() || meta.len() == 0 || !text.contains("pg_dump") {
                return Err(bad("backup script is empty or lacks pg_dump"));
            }
        }
        "deploy/host" => {
            for unit in [
                "xboard-api.service",
                "xboard-migrate.service",
                "xboard-backup.service",
                "xboard-backup.timer",
                "xboard-backup-failure.service",
            ] {
                match fs::metadata(staged.join(unit)) {
                    Ok(m) if m.is_file() && m.len() > 0 => {}
                    _ => return Err(bad("deploy/host unit template missing or empty")),
                }
            }
        }
        _ => {}
    }
    Ok(())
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
    let all_entries: Vec<(&str, &str)> = SWAP_ENTRIES
        .iter()
        .chain(OPTIONAL_SWAP_ENTRIES.iter())
        .copied()
        .collect();
    for (src_rel, target_rel) in all_entries.iter() {
        // Staging round-6 F2: OPTIONAL entries overlap
        // (deploy/host dir + deploy/host/xboard-backup.sh file).
        // Moving the directory first made the file source vanish
        // and every bundle carrying deploy/host failed swap.
        // Materialize a private copy of any source nested inside
        // another entry's source tree before any move happens.
        let nested = all_entries.iter().any(|(other, _)| {
            other != src_rel
                && src_rel
                    .strip_prefix(other)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        let staged = if nested {
            let src = payload_dir.join(src_rel);
            if src.exists() {
                let copy = backup_dir.join(".staged").join(target_rel);
                if let Some(parent) = copy.parent() {
                    fs::create_dir_all(parent)?;
                }
                copy_no_follow(&src, &copy)?;
                copy
            } else {
                src
            }
        } else {
            payload_dir.join(src_rel)
        };
        let meta = match fs::metadata(&staged) {
            Ok(m) => m,
            Err(e) => {
                if OPTIONAL_SWAP_ENTRIES.contains(&(*src_rel, *target_rel)) {
                    continue;
                }
                return Err(ApplyError::SwapFailed(format!(
                    "staged payload is missing {src_rel}: {e} (release bundle incomplete?)"
                )));
            }
        };
        // Round-14 F14-P2-3 + F15-P2-2: existence is not
        // integrity -- empty dist/migrations/binary AND empty
        // optional backup.sh/deploy-host must fail the PLAN
        // (before any rename), same checklist as bundle gate.
        validate_swap_entry_content_round14(src_rel, &staged, &meta)?;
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
            target_moved_aside: false,
            is_dir: meta.is_dir(),
            swap_started_round16: false,
            invert_started_round16: false,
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
#[cfg(test)]
fn execute_swap_step(step: &mut SwapStepRecord) -> Result<(), ApplyError> {
    execute_swap_step_persisted(step, &mut |_| Ok(()))
}

/// F-H4: `persist` is called with the step record the moment the
/// target has been moved aside (and again on completion), so a crash
/// between the two moves leaves an invertible record on disk. If the
/// second move fails, the backup is moved straight back; only when
/// that restore also fails does the step stay `target_moved_aside`
/// for rollback to invert.
fn execute_swap_step_persisted(
    step: &mut SwapStepRecord,
    // Round-14 F14-P1-1: persist returns Result -- a failed
    // apply.json write (disk full is the foreseeable case: the
    // PG dump just ran) must abort the step in an invertible
    // state, never be swallowed while the swap marches on.
    persist: &mut dyn FnMut(&SwapStepRecord) -> Result<(), ApplyError>,
) -> Result<(), ApplyError> {
    // Round-16 (`round16_swap_started_evidence`): record intent
    // BEFORE the first move; a save failure here aborts with
    // the tree untouched (strictly safer than moved-aside).
    if !step.swap_started_round16 {
        step.swap_started_round16 = true;
        persist(step).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not persist swap-started intent for {} ({e}); aborting before any move",
                step.target.display()
            ))
        })?;
    }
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
        if let Err(e) = move_path(&step.target, backup) {
            // Round-19 F19-P1-1 (`round19_trash_failure_marks_step`):
            // a cross-device move can fail in the trash segment
            // AFTER the complete backup is published and the
            // target renamed away (rename-after fsync, trash
            // delete, post-delete fsync). The step must become
            // invertible then and there -- previously
            // `target_moved_aside` was only set after a fully
            // successful move, so automatic rollback skipped
            // the step and reported RolledBack over a missing
            // target. Evidence: target missing (or legacy
            // strict-subset residual). Target still complete
            // (copy/publish/trash-rename failure) stays
            // unmarked: the old tree is intact and skipping
            // it is correct.
            // Round-20 F20-P2-1 (`round20_below_floor_marks_step`):
            // the marking must NOT be gated on `backup_usable`.
            // When the OLD tree itself is below the content
            // floor (migrations without a .sql, dist index
            // empty, backup.sh without pg_dump), the published
            // backup is the complete old tree yet fails the
            // floor; gating the mark on the floor left the
            // step unmarked, automatic rollback skipped it,
            // and the run reported RolledBack over a missing
            // target with the record consumed. Mark on the
            // evidence alone: rollback precheck then refuses
            // the below-floor backup LOUDLY (Failed, backup
            // unconsumed, manual repair surface), exactly as
            // the move-succeeded shape already did.
            if !step.target.exists() || paths_strict_subset_round18(&step.target, backup) {
                step.target_moved_aside = true;
                if let Err(pe) = persist(step) {
                    eprintln!(
                        "CRITICAL: could not persist moved-aside step {} after trash-segment move failure: {pe}",
                        step.target.display()
                    );
                }
            }
            return Err(ApplyError::SwapFailed(format!(
                "could not move {} aside to {}: {e}",
                step.target.display(),
                backup.display()
            )));
        }
        step.target_moved_aside = true;
        // F15-P2-7 + Round-16 F16-P2-3 (`round16_fsync_propagate`):
        // fsync BOTH parents and PROPAGATE failure -- a swallowed
        // fsync error is indistinguishable from no fsync at
        // power loss (table A10). Step stays moved-aside and
        // invertible; caller rolls back.
        if let Some(parent) = backup.parent() {
            fsync_dir(parent).map_err(|e| {
                ApplyError::SwapFailed(format!(
                    "could not fsync {} after moving {} aside: {e}",
                    parent.display(),
                    step.target.display()
                ))
            })?;
        }
        if let Some(parent) = step.target.parent() {
            fsync_dir(parent).map_err(|e| {
                ApplyError::SwapFailed(format!(
                    "could not fsync {} after moving {} aside: {e}",
                    parent.display(),
                    step.target.display()
                ))
            })?;
        }
        // F14-P1-1: if this record cannot be persisted, stop
        // BEFORE installing the staged tree; the step stays
        // target_moved_aside in memory and the caller's
        // rollback inverts it from the backup.
        persist(step).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not persist apply state after moving {} aside ({e}); aborting swap for rollback",
                step.target.display()
            ))
        })?;
    }
    if let Err(e) = move_path(&step.staged, &step.target) {
        let install_err = ApplyError::SwapFailed(format!(
            "could not install {} to {}: {e}",
            step.staged.display(),
            step.target.display()
        ));
        // F-H4: put the old target straight back so the panel is
        // never left with a missing binary/dist.
        match &step.backup {
            Some(backup) => match move_path(backup, &step.target) {
                Ok(()) => {
                    step.target_moved_aside = false;
                    if let Err(e) = persist(step) {
                        eprintln!(
                            "warning: could not persist restored step {}: {e}",
                            step.target.display()
                        );
                    }
                    return Err(install_err);
                }
                Err(restore_err) => {
                    if let Err(e) = persist(step) {
                        eprintln!(
                            "CRITICAL: could not persist moved-aside step {}: {e}",
                            step.target.display()
                        );
                    }
                    return Err(ApplyError::SwapFailed(format!(
                        "{install_err}; restoring {} from backup also failed: {restore_err} (rollback must invert this step)",
                        step.target.display()
                    )));
                }
            },
            None => {
                // Fresh target: a partial/new file may have landed.
                // Mark invertible so rollback removes it.
                if step.target.exists() {
                    step.target_moved_aside = true;
                    if let Err(e) = persist(step) {
                        eprintln!(
                            "CRITICAL: could not persist fresh-step record {}: {e}",
                            step.target.display()
                        );
                    }
                }
                return Err(install_err);
            }
        }
    }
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
    step.target_moved_aside = false;
    // F14-P1-1: completed-but-unrecorded is exactly the mixed
    // tree that manual rollback then refused; surface it so
    // the caller rolls back from the in-memory record.
    persist(step).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not persist apply state after swapping {} ({e}); aborting for rollback",
            step.target.display()
        ))
    })?;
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
    // Round-16 F16-P2-1 (`round16_backup_content_floor`): file
    // backups get the plan-side floor -- an `exit 0` backup.sh
    // shell must not be restored over the live script (silent
    // backup death), matching validate_swap_entry_content.
    if meta.is_file()
        && step
            .target
            .file_name()
            .is_some_and(|n| n == "xboard-backup.sh")
    {
        let text = fs::read_to_string(backup).unwrap_or_default();
        if !text.contains("pg_dump") {
            return Err(ApplyError::RollbackFailed(format!(
                "backup {} for {} lacks pg_dump (empty shell?); refusing to restore it",
                backup.display(),
                step.target.display()
            )));
        }
    }
    // F15-P1-1 (`round15_backup_content_floor`): directory
    // backups get the swap-plan content floor -- an empty
    // dist/migrations/deploy-host backup must not be promoted
    // or inverted over the live tree (that deletes the new
    // tree and restores nothing).
    if meta.is_dir() {
        let name = step
            .target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let floor_ok = match name.as_str() {
            "dist" => fs::metadata(backup.join("index.html"))
                .map(|m| m.is_file() && m.len() > 0)
                .unwrap_or(false),
            "migrations" => fs::read_dir(backup)
                .map(|rd| {
                    rd.flatten().any(|e| {
                        e.path().extension().is_some_and(|x| x == "sql")
                            && e.metadata()
                                .map(|m| m.is_file() && m.len() > 0)
                                .unwrap_or(false)
                    })
                })
                .unwrap_or(false),
            // Round-16: templates must carry their load-bearing
            // markers, not just be non-empty (blind drift).
            "host" => [
                ("xboard-api.service", "ExecStart"),
                ("xboard-migrate.service", "ExecStart"),
                ("xboard-backup.service", "xboard-backup"),
                ("xboard-backup.timer", "OnCalendar"),
                ("xboard-backup-failure.service", "ExecStart"),
            ]
            .iter()
            .all(|(u, marker)| {
                fs::read_to_string(backup.join(u))
                    .map(|t| t.contains(marker))
                    .unwrap_or(false)
            }),
            _ => true,
        };
        if !floor_ok {
            return Err(ApplyError::RollbackFailed(format!(
                "backup {} for {} is an empty/incomplete directory; refusing to restore it",
                backup.display(),
                step.target.display()
            )));
        }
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
    // Round-19 F19-P2-1: stale-trash removal is LOUD. The old
    // `let _ =` swallow could leave a stale trash in place
    // and then rename the live target onto it (or fail
    // obscurely); a removal failure now stops the invert
    // with the tree untouched so the operator can clear it
    // and retry. The already-inverted evidence check runs
    // before this in the rollback loop, so a trash that is
    // load-bearing evidence is never deleted here.
    if trash.is_dir() {
        fs::remove_dir_all(&trash).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not remove stale rollback trash {}: {e}",
                trash.display()
            ))
        })?;
    } else if trash.exists() || fs::symlink_metadata(&trash).is_ok() {
        fs::remove_file(&trash).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not remove stale rollback trash {}: {e}",
                trash.display()
            ))
        })?;
    }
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
        // Round-16 I6 (`round16_trash_cleanup`): removal failure
        // is reported (retry cleans it via the already-inverted
        // path), never silently left as a stale new tree.
        if trash.is_dir() {
            fs::remove_dir_all(&trash).map_err(|e| {
                ApplyError::RollbackFailed(format!(
                    "could not remove rollback trash {}: {e}",
                    trash.display()
                ))
            })?;
        } else {
            fs::remove_file(&trash).map_err(|e| {
                ApplyError::RollbackFailed(format!(
                    "could not remove rollback trash {}: {e}",
                    trash.display()
                ))
            })?;
        }
    }
    // F15-P2-7 + Round-16 F16-P2-3: both parents fsynced after
    // invert, failures propagate (table I7).
    if let Some(parent) = step.target.parent() {
        fsync_dir(parent).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not fsync {} after inverting {}: {e}",
                parent.display(),
                step.target.display()
            ))
        })?;
    }
    if let Some(backup) = &step.backup
        && let Some(parent) = backup.parent()
    {
        fsync_dir(parent).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not fsync {} after inverting {}: {e}",
                parent.display(),
                step.target.display()
            ))
        })?;
    }
    Ok(())
}

/// Round-16 F16-P1-2 (`round16_already_inverted`): evidence a
/// step was already inverted by a previous rollback attempt
/// whose consumption save was lost (disk full / power loss):
/// invert intent was persisted, the backup is gone (consumed),
/// and the target is present (restored) -- or, for a fresh
/// step, the target is gone (deleted). Such a step is skipped
/// (and its trash cleaned), never a whole-rollback refusal.
/// Round-19 F19-P2-1 (`round19_subset_trash_binding`): the
/// strict-subset already-inverted evidence, bound to the
/// rollback-trash CONTENT. `backup (old) subset-of target
/// (new)` is the natural shape of an additive update (new
/// migrations = old + one file), so subset + a stale trash
/// from a previous generation used to read as already-
/// inverted and delete the complete old backup. The trash
/// of a true legacy invert crash holds the NEW tree: it is
/// neither a subset-or-equal of the restored old target nor
/// equal to the residual backup. A stale trash (previous
/// generation's tree, in the additive case a subset of the
/// new target and often equal to the backup) fails the
/// binding and the step inverts normally instead. Residual:
/// a planted trash carrying a file absent from the target
/// still binds (local write access to the install tree is
/// outside this evidence model), and a true legacy shape
/// whose new tree is an exact-content subset of the old
/// (removed-files-only update) no longer matches.
fn subset_already_inverted_round19(step: &SwapStepRecord, backup: &Path) -> bool {
    let trash = step.target.with_extension("rollback-trash");
    backup.exists()
        && step.target.exists()
        && trash.exists()
        && paths_strict_subset_round18(backup, &step.target)
        && !paths_same_content_round15(&trash, backup)
        && !paths_same_content_round15(&trash, &step.target)
        && !paths_strict_subset_round18(&trash, &step.target)
}

fn step_already_inverted_round16(step: &SwapStepRecord) -> bool {
    if !step.invert_started_round16 {
        return false;
    }
    match &step.backup {
        // Round-17 F17-P2-2 (`round17_already_inverted_evidence`):
        // backup gone + target present is NOT enough when the
        // staged tree is still in place and the target IS the
        // staged (new) tree: that shape means the backup was
        // deleted externally before invert ever ran, and
        // skipping the step would report RolledBack over a
        // mixed tree. Refusing (backup_usable then fails loud)
        // is the safe direction. Residual: staged already
        // consumed + backup externally deleted + target still
        // new is indistinguishable from a true lost-consumption
        // invert without a content manifest for every step.
        Some(backup) => {
            (!backup.exists()
                && step.target.exists()
                && !(step.staged.exists()
                    && paths_same_content_round15(&step.target, &step.staged)))
                // Round-18 F18-P1-2 (N8 legacy residual): invert
                // already restored the complete old tree to
                // target and died deleting the backup source,
                // leaving backup a strict subset of target with
                // the new tree still in rollback-trash. That is
                // already-inverted: skip (and clean trash),
                // never install the truncated backup over the
                // complete target. Requires invert intent
                // (checked above) + trash present, so the A8
                // snapshot-truncation shape (no invert intent,
                // no trash) cannot match.
                || subset_already_inverted_round19(step, backup)
        }
        None => !step.target.exists(),
    }
}

/// Clean a leftover rollback-trash for an already-inverted
/// step (table I6). Loud on failure.
fn clean_rollback_trash_round16(step: &SwapStepRecord) -> Result<(), ApplyError> {
    // Round-18 (N8): a strict-subset residual backup left by a
    // crashed legacy delete-source is debris once the complete
    // target is confirmed restored; remove it loudly on
    // failure so no truncated tree lingers as a fake backup.
    if let Some(backup) = &step.backup
        && subset_already_inverted_round19(step, backup)
    {
        fs::remove_dir_all(backup).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not remove residual truncated backup {}: {e}",
                backup.display()
            ))
        })?;
    }
    let trash = step.target.with_extension("rollback-trash");
    if trash.is_dir() {
        fs::remove_dir_all(&trash).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not remove rollback trash {}: {e}",
                trash.display()
            ))
        })?;
    } else if trash.exists() {
        fs::remove_file(&trash).map_err(|e| {
            ApplyError::RollbackFailed(format!(
                "could not remove rollback trash {}: {e}",
                trash.display()
            ))
        })?;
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
    upd::ensure_private_dir(backup_dir)?;
    let mut snapshotted = Vec::new();
    for name in ["xboard-api", "xboard-cli"] {
        let src = config.bin_dir.join(name);
        if src.exists() {
            let dst = backup_dir.join("bin").join(name);
            fs::create_dir_all(dst.parent().unwrap())?;
            copy_no_follow(&src, &dst)?;
            snapshotted.push(dst);
        }
    }
    let version_src = config.bin_dir.join(VERSION_MARKER_NAME);
    if version_src.exists() {
        let dst = backup_dir.join("bin").join(VERSION_MARKER_NAME);
        fs::create_dir_all(dst.parent().unwrap())?;
        copy_no_follow(&version_src, &dst)?;
        snapshotted.push(dst);
    }
    let env_src = config.install_root.join(".env");
    if env_src.exists() {
        let dst = backup_dir.join(".env");
        copy_no_follow(&env_src, &dst)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
        }
        snapshotted.push(dst);
    }
    let mig_src = config.install_root.join("migrations");
    if mig_src.is_dir() {
        copy_dir_recursive(&mig_src, &backup_dir.join("migrations"))?;
        snapshotted.push(backup_dir.join("migrations"));
    }
    // Round-18 F18-P2-8 (`round18_env_manifest`): record
    // .env presence explicitly. Rollback used to treat a
    // missing backup .env as "there never was one" and report
    // RolledBack with the NEW .env paired to the old binary.
    let env_present_round18 = backup_dir.join(".env").exists();
    let mut manifest = format!("# env-present: {env_present_round18}\n");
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
    upd::write_private_file_atomic(
        &backup_dir.join("snapshot-manifest.txt"),
        manifest.as_bytes(),
    )?;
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
    // Round-7 F7-P2-4: random O_EXCL temp name -- a fixed
    // .version.tmp planted as a symlink in the API-writable bin
    // dir must not be followed by a root-run updater.
    let tmp = bin_dir.join(format!(
        ".version.tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    {
        use std::io::Write as _;
        let mut opts = File::options();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o644).custom_flags(0o400000); // O_NOFOLLOW
        }
        let mut f = opts.open(&tmp).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not write version marker {}: {e}",
                tmp.display()
            ))
        })?;
        f.write_all(version.trim().as_bytes()).map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not write version marker {}: {e}",
                tmp.display()
            ))
        })?;
        // Round-16 F16-P2-3: marker content sync propagates.
        f.sync_all().map_err(|e| {
            ApplyError::SwapFailed(format!(
                "could not sync version marker {}: {e}",
                tmp.display()
            ))
        })?;
    }
    fs::rename(&tmp, &path).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not publish version marker {}: {e}",
            path.display()
        ))
    })?;
    fsync_dir(bin_dir).map_err(|e| {
        ApplyError::SwapFailed(format!(
            "could not fsync {} after writing version marker: {e}",
            bin_dir.display()
        ))
    })?;
    Ok(())
}

/// Version a rollback restores, for the health gate and the version
/// marker (round-3 P0-3). Automatic rollback during a failed apply:
/// `current_version` is still pre-apply. Manual rollback after a
/// SUCCESSFUL apply: `current_version` was already advanced to the
/// target, so the pre-apply version must come from
/// `previous_version`. Legacy state files have no `previous_version`;
/// when `current_version` equals the target there, the restored
/// version is unknown — return `None` (health-gate on HTTP 200 only)
/// rather than demanding the NEW version from the OLD binary, which
/// could never pass and reported every manual rollback as Failed.
fn rollback_expected_version(state: &ApplyStateFile) -> Option<String> {
    if let Some(prev) = &state.previous_version
        && !prev.trim().is_empty()
    {
        return Some(prev.trim().to_string());
    }
    let target = state
        .target_tag
        .as_deref()
        .and_then(upd::parse_release_version)
        .map(|v| v.to_string());
    if target.as_deref() == Some(state.current_version.trim()) {
        return None;
    }
    let current = state.current_version.trim();
    if current.is_empty() {
        None
    } else {
        Some(current.to_string())
    }
}

/// Restore the version marker after a rollback: the snapshot's copy when
/// one was taken, else the pre-apply version (see
/// `rollback_expected_version`). Best-effort: a stale marker is
/// corrected by the next successful apply, but a missing marker would
/// make the entrypoint re-copy the image binaries on boot. When the
/// restored version is unknown (legacy state, no snapshot) the marker
/// is left untouched rather than stamped with the new version.
fn restore_version_marker(
    config: &UpdateCliConfig,
    state: &ApplyStateFile,
) -> Result<(), ApplyError> {
    // Round-16 R4 (`round16_env_marker_restore_loud`): failures
    // propagate -- reporting RolledBack with a new-version
    // marker still in place silently mis-pairs the next boot.
    if let Some(backup_dir) = &state.backup_dir {
        let snap = backup_dir.join("bin").join(VERSION_MARKER_NAME);
        // F7-P2-4: never fs::copy onto the live marker (symlink
        // follow); read the snapshot and republish atomically.
        match fs::read_to_string(&snap) {
            Ok(content) => return write_version_marker(&config.bin_dir, &content),
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                return Err(ApplyError::RollbackFailed(format!(
                    "could not read snapshot version marker {}: {err}",
                    snap.display()
                )));
            }
            Err(_) => {}
        }
    }
    if let Some(version) = rollback_expected_version(state) {
        return write_version_marker(&config.bin_dir, &version);
    }
    Ok(())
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
#[allow(dead_code)] // round16: superseded by protect-many; kept for tests/compat
pub fn prune_old_backups(
    update_dir: &Path,
    keep: usize,
    protect: Option<&Path>,
) -> Result<usize, ApplyError> {
    prune_old_backups_protect_many_round16(
        update_dir,
        keep,
        &protect.into_iter().collect::<Vec<_>>(),
    )
}

/// Round-16 F16-P1-1 (`round16_prune_protect_set`): prune
/// protection is a SET -- the live record's backup plus every
/// archived record's backup. Protecting only the current
/// backup_dir let prune delete an archived record's backups.
pub fn prune_old_backups_protect_many_round16(
    update_dir: &Path,
    keep: usize,
    protect: &[&Path],
) -> Result<usize, ApplyError> {
    let backup_root = update_dir.join("backup");
    let Ok(rd) = fs::read_dir(&backup_root) else {
        return Ok(0);
    };
    // Round-18 F18-P2-9 (`round18_prune_canonical`): compare
    // protection canonically -- a recorded backup_dir reached
    // through a symlink alias or with a trailing slash must
    // still protect the live/archive backup from pruning.
    let canon = |p: &Path| -> PathBuf {
        fs::canonicalize(p).unwrap_or_else(|_| {
            let s = p.to_string_lossy();
            PathBuf::from(s.trim_end_matches('/'))
        })
    };
    let protected: Vec<PathBuf> = protect.iter().map(|p| canon(p)).collect();
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if protected.iter().any(|p| canon(&path) == *p) {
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
    let mut failures: Vec<String> = Vec::new();
    for (_, path) in dirs.iter().skip(keep) {
        match fs::remove_dir_all(path) {
            Ok(()) => removed += 1,
            Err(err) => {
                // Round-18 F18-P2-9: a partial prune deletion
                // leaves a truncated backup nobody knows
                // about; name it loudly (archive cap already
                // does) and fail the prune call.
                eprintln!(
                    "CRITICAL: could not prune old update backup {}: {err} (it may be partially deleted; inspect before relying on it)",
                    path.display()
                );
                failures.push(format!("{}: {err}", path.display()));
            }
        }
    }
    if failures.is_empty() {
        Ok(removed)
    } else {
        Err(ApplyError::Io(format!(
            "pruning old update backups failed for {} tree(s) after removing {removed}: {}",
            failures.len(),
            failures.join("; ")
        )))
    }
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
    // Round-16 F16-P1-1: archive every record that still
    // describes a mixed/invertible tree -- completed OR
    // moved-aside OR swap-started-unrecorded -- not only
    // completed (a dead Applying record is exactly the one
    // worth preserving).
    if !state
        .swap_steps
        .iter()
        .any(|s| s.invertible() || s.swap_started_round16)
    {
        return Ok(None);
    }
    let Some(tag) = state.target_tag.clone() else {
        return Ok(None);
    };
    upd::validate_tag(&tag)?;
    let mut dest = config.update_dir().join(format!("apply-{tag}.json"));
    // Round-16: never overwrite an existing archive (same tag
    // re-apply would destroy the older record).
    if dest.exists() {
        dest = config.update_dir().join(format!(
            "apply-{tag}-{}.json",
            chrono::Utc::now().format("%Y%m%d%H%M%S")
        ));
        if dest.exists() {
            return Err(ApplyError::Io(format!(
                "archive destination {} already exists; refusing to overwrite",
                dest.display()
            )));
        }
    }
    copy_no_follow(&path, &dest)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o600));
    }
    Ok(Some(dest))
}

/// Round-16 F16-P1-1 (`round16_archive_consumer`): archived
/// records are a real rollback source. When apply.json has no
/// invertible step (corrupt/emptied/consumed), rollback falls
/// back to the newest archive whose steps are invertible and
/// whose backups are still usable. Returns (path, state).
pub fn newest_usable_archive_round16(
    config: &UpdateCliConfig,
) -> Option<(PathBuf, ApplyStateFile)> {
    newest_usable_archive_filtered_round17(config, |_| true)
}

/// Round-17 F17-P1-4 (`round17_archive_same_generation`):
/// archive candidates newest-first, optionally filtered (the
/// live-record fallback only accepts the SAME generation:
/// same target_tag AND same backup_dir as the live record).
/// A usable archive of an older generation must never be
/// substituted silently -- inverting it rolls the tree (and
/// with --restore-db the database) back an extra generation
/// and can mix step sets across generations.
fn newest_usable_archive_filtered_round17(
    config: &UpdateCliConfig,
    accept: impl Fn(&ApplyStateFile) -> bool,
) -> Option<(PathBuf, ApplyStateFile)> {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let rd = fs::read_dir(config.update_dir()).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("apply-") && name.ends_with(".json") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((mtime, entry.path()));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    for (_, path) in candidates {
        let Ok(mut state) = ApplyStateFile::load(&path) else {
            continue;
        };
        if !accept(&state) {
            continue;
        }
        if validate_apply_state_paths(config, &state).is_err() {
            continue;
        }
        promote_unrecorded_swap_steps_round15(&mut state);
        if rollback_preconditions(&state).is_ok() {
            return Some((path, state));
        }
    }
    None
}

/// Same generation = same target tag and same backup dir
/// (both present). Anything else is a different apply.
fn archive_same_generation_round17(live: &ApplyStateFile, archived: &ApplyStateFile) -> bool {
    live.target_tag.is_some()
        && live.target_tag == archived.target_tag
        && live.backup_dir.is_some()
        && live.backup_dir == archived.backup_dir
}

/// How many archived apply records to retain (round17
/// F17-P2-4). Archives were never recycled and every
/// archive's backup dir was prune-protected, so backup trees
/// accumulated without bound until the disk filled -- the
/// exact intermediate-state generator this state machine
/// fears. Retain the newest few generations; older archive
/// files are removed at apply entry and their backup dirs
/// lose prune protection (the live record's backup and the
/// retained archives' backups stay protected).
pub const ARCHIVE_RETENTION_COUNT_ROUND17: usize = 3;

fn cap_archived_records_round17(config: &UpdateCliConfig) {
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let Ok(rd) = fs::read_dir(config.update_dir()) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("apply-") && name.ends_with(".json") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            candidates.push((mtime, entry.path()));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    for (_, path) in candidates.iter().skip(ARCHIVE_RETENTION_COUNT_ROUND17) {
        match fs::remove_file(path) {
            Ok(()) => eprintln!(
                "pruned old archived apply record {} (retaining newest {})",
                path.display(),
                ARCHIVE_RETENTION_COUNT_ROUND17
            ),
            Err(err) => eprintln!(
                "warning: could not prune archived apply record {}: {err}",
                path.display()
            ),
        }
    }
}

/// Backup dirs referenced by apply.json + all archives, for
/// prune protection.
fn protected_backup_dirs_round16(config: &UpdateCliConfig, live: &ApplyStateFile) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Some(b) = &live.backup_dir {
        out.push(b.clone());
    }
    if let Ok(rd) = fs::read_dir(config.update_dir()) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("apply-")
                && name.ends_with(".json")
                && let Ok(state) = ApplyStateFile::load(&entry.path())
                && let Some(b) = state.backup_dir
            {
                out.push(b);
            }
        }
    }
    out.sort();
    out.dedup();
    out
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
    // Round-16 F16-P2-4: bounded kill wrapper.
    let mut cmd = Command::new(upd::resolve_system_binary("sh"));
    cmd.arg("-c").arg(format!("kill -{sig} {pid}"));
    let (ok, _stderr) = run_command_timeout(cmd, Duration::from_secs(10))?;
    if !ok && pid_alive(pid) {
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
/// Other strategies have no supervisor loop. A Docker write failure must stop
/// the operation before the API is signalled or the database is changed.
fn pause_supervisor_for_restore(config: &UpdateCliConfig) -> Result<bool, ApplyError> {
    if !matches!(config.restart, RestartStrategy::Docker) {
        return Ok(false);
    }
    let marker = supervisor_pause_marker(config);
    let content = format!(
        "{}\n{}",
        std::process::id(),
        chrono::Utc::now().to_rfc3339()
    );
    upd::write_private_file_atomic(&marker, content.as_bytes()).map_err(|err| {
        ApplyError::Io(format!(
            "could not pause the API supervisor via {}: {err}",
            marker.display()
        ))
    })?;
    Ok(true)
}

/// Remove a pause marker written by [`pause_supervisor_for_restore`].
fn resume_supervisor(config: &UpdateCliConfig) {
    let marker = supervisor_pause_marker(config);
    match fs::remove_file(&marker) {
        Ok(()) => {
            if let Some(parent) = marker.parent()
                && let Err(err) = fsync_dir(parent)
            {
                eprintln!(
                    "warning: could not fsync {} after removing supervisor pause marker: {err}",
                    parent.display()
                );
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => eprintln!(
            "warning: could not remove supervisor pause marker {}: {err}",
            marker.display()
        ),
    }
}

/// Run systemctl with a bounded wait (round-7 F7-P2-8: an
/// unbounded restart blocks the updater under its lock while the
/// migrate oneshot runs; the timeout matches the migrate unit cap
/// plus slack). Returns Ok(true) on exit 0.
fn systemctl_bounded(args: &[&str], timeout: Duration) -> Result<bool, ApplyError> {
    let mut cmd = Command::new(upd::resolve_system_binary("systemctl"));
    cmd.args(args);
    let (ok, stderr) = run_command_timeout(cmd, timeout)
        .map_err(|e| ApplyError::Io(format!("could not run systemctl: {e}")))?;
    if !ok && !stderr.trim().is_empty() {
        eprintln!("systemctl {}: {}", args.join(" "), stderr.trim());
    }
    Ok(ok)
}

/// Staging round-6 F1: a crash-looping new version exhausts
/// systemd's start limit; the rollback `restart` is then refused
/// ("Start request repeated too quickly") and the restored old
/// version stays down until a human runs reset-failed. Clear the
/// failed state (API + migrate oneshot) before every systemd
/// restart; failures here are ignored -- restart itself reports.
/// Round-8 F8-P1-1: the installed polkit rule lives under /etc
/// (root-owned) and is NOT refreshed by self-update -- deploy/host
/// in the install tree updates, /etc does not. Detect a stale rule
/// (missing the reset-failed verb) and say exactly how to refresh
/// it, instead of letting the rollback restart fail mysteriously.
/// Round-14 F14-P2-5: /etc systemd units are installed by
/// install.sh and NOT refreshed by self-update (only the tree
/// templates update). Compare each installed unit with the
/// in-tree template (install-root path normalized both ways)
/// and warn on drift with the re-run instruction. Never writes
/// /etc. Missing template/installed file = drift for that unit
/// only when the other side exists.
pub fn systemd_units_drift_round14(config: &UpdateCliConfig) -> Vec<String> {
    // F15-P2-3 (`round15_unit_drift_roots`): systemd's effective
    // surface is four roots in precedence order, not just /etc.
    let roots: Vec<PathBuf> = [
        "/etc/systemd/system",
        "/run/systemd/system",
        "/usr/local/lib/systemd/system",
        "/usr/lib/systemd/system",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    systemd_units_drift_in_roots_round15(config, &roots)
}

fn systemd_units_drift_in_roots_round15(
    config: &UpdateCliConfig,
    roots: &[PathBuf],
) -> Vec<String> {
    const UNITS: &[&str] = &[
        "xboard-api.service",
        "xboard-migrate.service",
        "xboard-backup.service",
        "xboard-backup.timer",
        "xboard-backup-failure.service",
    ];
    let root = config.install_root.to_string_lossy().to_string();
    let escaped_root = root.replace('%', "%%");
    let normalize = |text: &str| -> String {
        text.replace(&escaped_root, "@INSTALL@")
            .replace(&root, "@INSTALL@")
            .replace("/opt/xboard-rust", "@INSTALL@")
    };
    let mut drift = Vec::new();
    for unit in UNITS {
        let template = config.install_root.join("deploy/host").join(unit);
        // Round-16 F16-P2-5 (`round16_unit_drift_blind`):
        // template missing/unreadable is itself drift -- the
        // old `_ => {}` reported "no drift" with no template
        // to compare against.
        let template_text = match fs::read_to_string(&template) {
            Ok(t) => Some(t),
            Err(err) => {
                drift.push(format!(
                    "{unit} template {} missing/unreadable ({err}); drift cannot be verified",
                    template.display()
                ));
                None
            }
        };
        let mut masked = false;
        // Masked units (symlink to /dev/null) in any root.
        for r in roots {
            let path = r.join(unit);
            if let Ok(target) = fs::read_link(&path)
                && target == Path::new("/dev/null")
            {
                masked = true;
                drift.push(format!(
                    "{unit} is masked ({} -> /dev/null)",
                    path.display()
                ));
            }
            // Drop-ins override the template; surface every one.
            let dropin_dir = r.join(format!("{unit}.d"));
            if let Ok(rd) = fs::read_dir(&dropin_dir) {
                let mut names: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| n.ends_with(".conf"))
                    .collect();
                names.sort();
                for name in names {
                    // Round-16: a drop-in symlink to /dev/null is
                    // systemd's drop-in MASKING form, not an
                    // override -- report it as masked.
                    let p = dropin_dir.join(&name);
                    if fs::read_link(&p).is_ok_and(|t| t == Path::new("/dev/null")) {
                        drift.push(format!(
                            "{unit} drop-in masked: {} -> /dev/null",
                            p.display()
                        ));
                    } else {
                        drift.push(format!(
                            "{unit} drop-in present: {} (overrides template; verify it is intentional)",
                            p.display()
                        ));
                    }
                }
            }
        }
        // First main-file hit in precedence order is effective.
        let effective = roots.iter().map(|r| r.join(unit)).find(|p| p.exists());
        match (template_text, effective) {
            (Some(t), Some(path)) => {
                // Round-16: masked main file already reported;
                // do not also report differs. Unreadable
                // installed unit is drift, not silence.
                if !masked {
                    match fs::read_to_string(&path) {
                        Ok(installed) => {
                            if normalize(&t) != normalize(&installed) {
                                drift.push(format!(
                                    "{unit} at {} differs from deploy/host template",
                                    path.display()
                                ));
                            }
                        }
                        Err(err) => drift.push(format!(
                            "{unit} at {} unreadable ({err}); drift cannot be verified",
                            path.display()
                        )),
                    }
                }
            }
            (Some(_), None)
                if roots.iter().any(|r| r.is_dir())
                    && matches!(config.restart, RestartStrategy::Systemd) =>
            {
                drift.push(format!("{unit} missing in all systemd roots"));
            }
            _ => {}
        }
    }
    drift
}

pub fn warn_systemd_units_drift_round14(config: &UpdateCliConfig) {
    let drift = systemd_units_drift_round14(config);
    if !drift.is_empty() {
        eprintln!(
            "warning: installed systemd units drift from the in-tree templates ({}); self-update does not refresh /etc -- re-run install.sh as root to refresh them",
            drift.join("; ")
        );
    }
}

pub fn warn_stale_polkit_rule(api_unit: &str) {
    if let Some(reason) = xboard_core::db::polkit_rule_stale_reason(api_unit) {
        eprintln!(
            "warning: {reason}. Refresh it as root: install -m 0644 deploy/host/polkit-49-xboard-api-restart.rules /etc/polkit-1/rules.d/49-xboard-api-restart.rules (from the install root), or re-run install.sh"
        );
    }
}

/// Round-14 F14-P2-4: `systemctl show` state snapshot.
#[derive(Debug, Default, PartialEq, Eq)]
struct UnitShowStateRound14 {
    active_state: String,
    sub_state: String,
    result: String,
    job: String,
}

fn parse_unit_show_round14(text: &str) -> UnitShowStateRound14 {
    let mut out = UnitShowStateRound14::default();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            match k.trim() {
                "ActiveState" => out.active_state = v.trim().to_string(),
                "SubState" => out.sub_state = v.trim().to_string(),
                "Result" => out.result = v.trim().to_string(),
                "Job" => out.job = v.trim().to_string(),
                _ => {}
            }
        }
    }
    out
}

fn systemctl_show_unit_round14(unit: &str, budget: Duration) -> Option<UnitShowStateRound14> {
    // F15-P2-1 (`round15_probe_timeout`): a hung dbus/systemd
    // must not defeat the health/job deadlines; timeout reads
    // as "state unreadable" (existing None branch).
    let mut cmd = Command::new(upd::resolve_system_binary("systemctl"));
    cmd.args([
        "show",
        "--",
        unit,
        "-p",
        "ActiveState",
        "-p",
        "SubState",
        "-p",
        "Result",
        "-p",
        "Job",
    ]);
    // Round-18 F18-P2-6 (`round18_probe_budget`): the probe
    // timeout follows the caller's remaining budget, capped
    // at 10s -- a hung probe must not overrun the health
    // gate / job-wait deadline by a fixed 10s.
    let budget = budget.min(Duration::from_secs(10));
    if budget.is_zero() {
        return None;
    }
    let (_ok, stdout, _stderr) = upd::run_probe_timeout_round15(cmd, budget).ok()?;
    if stdout.trim().is_empty() {
        return None;
    }
    Some(parse_unit_show_round14(&stdout))
}

/// After a restart-client timeout the systemd JOB may still be
/// running (killing the client does not cancel it): wait until
/// the job is gone before the caller decides health/rollback,
/// so the swap is never inverted underneath a live start.
fn wait_systemd_job_done_round14(
    unit: &str,
    timeout: Duration,
) -> Result<UnitShowStateRound14, ApplyError> {
    let start = Instant::now();
    loop {
        if let Some(state) =
            systemctl_show_unit_round14(unit, timeout.saturating_sub(start.elapsed()))
        {
            // Job is empty / 0 when no job is queued or running.
            if state.job.is_empty() || state.job == "0" {
                return Ok(state);
            }
            if start.elapsed() > timeout {
                return Err(ApplyError::Io(format!(
                    "systemctl restart {unit} timed out and systemd job {} is still running (ActiveState={}, SubState={}); not rolling back underneath a live start job",
                    state.job, state.active_state, state.sub_state
                )));
            }
        } else if start.elapsed() > timeout {
            return Err(ApplyError::Io(format!(
                "systemctl restart {unit} timed out and unit state could not be read; not rolling back blind"
            )));
        }
        // Round-19 F19-P2-5 (`round19_job_wait_deadline`):
        // never sleep past the deadline -- the old fixed 5s
        // tail sleep overshot a 600s job wait by up to 5s.
        std::thread::sleep(job_wait_sleep_round19(start.elapsed(), timeout));
    }
}

/// Round-19 F19-P2-5: sleep at most the remaining budget.
fn job_wait_sleep_round19(elapsed: Duration, timeout: Duration) -> Duration {
    Duration::from_secs(5).min(timeout.saturating_sub(elapsed))
}

fn systemctl_reset_failed(config: &UpdateCliConfig) {
    warn_stale_polkit_rule(&config.systemd_unit);
    for unit in [config.systemd_unit.as_str(), "xboard-migrate.service"] {
        // Round-8 F8-P1-1: never silently ignore -- staging round-7
        // R1 was exactly this failure swallowed (polkit denied the
        // xboard identity, restart then refused by start-limit).
        match systemctl_bounded(&["reset-failed", "--", unit], Duration::from_secs(30)) {
            Ok(true) => {}
            Ok(false) => eprintln!(
                "warning: systemctl reset-failed -- {unit} was refused; if the unit exhausted its start limit the restart below will also be refused. As root run: systemctl reset-failed -- {unit} && systemctl restart -- {} ; and refresh the polkit rule (see docs/self-update.md)",
                config.systemd_unit
            ),
            Err(err) => eprintln!("warning: systemctl reset-failed -- {unit} could not run: {err}"),
        }
    }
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
            if !pid_is_xboard_api(pid) {
                return Err(ApplyError::Io(format!(
                    "pidfile pid {pid} is not an xboard-api process (cmdline check); refusing to signal it"
                )));
            }
            eprintln!("stopping API pid {pid}...");
            signal_pid(pid, "TERM")?;
            wait_pid_gone(pid, Duration::from_secs(30))
        }
        RestartStrategy::Systemd => {
            if !systemctl_bounded(
                &["stop", "--", &config.systemd_unit],
                Duration::from_secs(120),
            )? {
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
            if pid_alive(pid) && !pid_is_xboard_api(pid) {
                return Err(ApplyError::Io(format!(
                    "pidfile pid {pid} is not an xboard-api process (cmdline check); refusing to signal it"
                )));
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
            // Staging F1: clear start-limit/failed state first, or
            // a crash-looped version makes rollback restart refuse.
            systemctl_reset_failed(config);
            // Restart waits for the migrate oneshot (1800s unit
            // cap) + stop of the old API + start. Round-8 F8-P2-7:
            // 1860s left almost no slack -- timing out kills only
            // the systemctl CLIENT while systemd keeps starting the
            // new version, and the updater would invert the swap
            // underneath it. Bound at cap + 300s.
            let mut cmd = Command::new(upd::resolve_system_binary("systemctl"));
            cmd.args(["restart", "--", &config.systemd_unit]);
            let (ok, stderr) = run_command_timeout(cmd, Duration::from_secs(2100))
                .map_err(|e| ApplyError::Io(format!("could not run systemctl: {e}")))?;
            if ok {
                return Ok(());
            }
            if stderr.starts_with("timed out after") {
                // Round-14 F14-P2-4: only the client was killed;
                // confirm the systemd job finished first.
                eprintln!(
                    "warning: systemctl restart {} client timed out; waiting for the systemd job to finish before deciding",
                    config.systemd_unit
                );
                let state =
                    wait_systemd_job_done_round14(&config.systemd_unit, Duration::from_secs(600))?;
                if state.active_state == "active" {
                    return Ok(());
                }
                return Err(ApplyError::Io(format!(
                    "systemctl restart {} job finished but unit is {} ({}, Result={})",
                    config.systemd_unit, state.active_state, state.sub_state, state.result
                )));
            }
            if !stderr.trim().is_empty() {
                eprintln!("systemctl restart: {}", stderr.trim());
            }
            Err(ApplyError::Io(format!(
                "systemctl restart {} failed",
                config.systemd_unit
            )))
        }
        RestartStrategy::Direct => {
            if let Ok(pid) = read_pid_file(&config.pid_file)
                && pid_alive(pid)
            {
                if !pid_is_xboard_api(pid) {
                    return Err(ApplyError::Io(format!(
                        "pidfile pid {pid} is not an xboard-api process (cmdline check); refusing to signal it"
                    )));
                }
                eprintln!("stopping API pid {pid}...");
                signal_pid(pid, "TERM")?;
                wait_pid_gone(pid, Duration::from_secs(30))?;
            }
            let api = config.bin_dir.join("xboard-api");
            // F-M14: log file — refuse symlinks, 0600, rotate at
            // 10 MiB so it cannot grow unbounded.
            let log_path = config.update_dir().join("xboard-api.log");
            if let Ok(meta) = fs::symlink_metadata(&log_path) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(&log_path);
                } else if meta.len() > 10 * 1024 * 1024 {
                    let _ = fs::rename(&log_path, log_path.with_extension("log.1"));
                }
            }
            let mut log_opts = File::options();
            log_opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                log_opts.mode(0o600).custom_flags(0o400000); // O_NOFOLLOW
            }
            let log = log_opts
                .open(&log_path)
                .unwrap_or_else(|_| File::create("/dev/null").expect("dev null"));
            let stdout = log
                .try_clone()
                .unwrap_or_else(|_| File::create("/dev/null").expect("dev null"));
            // F-M14: new session via setsid so the API survives the
            // updater's process group (same as the detached CLI).
            let setsid = upd::resolve_system_binary("setsid");
            let spawn_result = if setsid.is_absolute() && setsid.exists() {
                Command::new(&setsid)
                    .arg(&api)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(stdout))
                    .stderr(Stdio::from(log))
                    .spawn()
            } else {
                Command::new(&api)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(stdout))
                    .stderr(Stdio::from(log))
                    .spawn()
            };
            spawn_result
                .map_err(|e| ApplyError::Io(format!("could not start {}: {e}", api.display())))?;
            Ok(())
        }
    }
}

/// Like [`poll_health`] but additionally requires the health payload
/// to report `expected_version` (M50: a still-running OLD binary
/// answering 200 must not pass the gate for the NEW version).
#[allow(dead_code)] // kept for CLI/tests; apply uses the unit variant
pub fn poll_health_expected_version(
    health_url: &str,
    timeout: Duration,
    required_consecutive: u32,
    expected_version: Option<&str>,
) -> Result<(), ApplyError> {
    poll_health_inner(
        health_url,
        timeout,
        required_consecutive,
        expected_version,
        None,
    )
}

/// Round-14 F14-P2-4: health gate that also watches the systemd
/// unit -- failed + start-limit-hit fails fast instead of
/// waiting out the whole health timeout.
pub fn poll_health_expected_version_unit_round14(
    health_url: &str,
    timeout: Duration,
    required_consecutive: u32,
    expected_version: Option<&str>,
    systemd_unit: Option<&str>,
) -> Result<(), ApplyError> {
    poll_health_inner(
        health_url,
        timeout,
        required_consecutive,
        expected_version,
        systemd_unit,
    )
}

/// Poll `GET <health_url>` until `required_consecutive` HTTP 200s in a row
/// arrive, or `timeout` elapses. Plain-HTTP over a raw TCP socket (the
/// health endpoint is loopback HTTP; no TLS client needed).
#[allow(dead_code)] // kept for CLI/tests; apply uses the version-gated variant
pub fn poll_health(
    health_url: &str,
    timeout: Duration,
    required_consecutive: u32,
) -> Result<(), ApplyError> {
    poll_health_inner(health_url, timeout, required_consecutive, None, None)
}

/// F-M14: parse the health JSON body's `version` field exactly
/// (substring matching let `0.3.10` pass for expected `0.3.1` etc.).
fn health_version_matches(response: &str, expected: &str) -> bool {
    let Some(body_start) = response.find("\r\n\r\n") else {
        return false;
    };
    let body = &response[body_start + 4..];
    // The envelope may nest the payload; find the first "version"
    // string value and compare it exactly.
    let Some(key) = body.find("\"version\"") else {
        return false;
    };
    let rest = &body[key + "\"version\"".len()..];
    let Some(colon) = rest.find(':') else {
        return false;
    };
    let rest = rest[colon + 1..].trim_start();
    let Some(rest) = rest.strip_prefix('"') else {
        return false;
    };
    let Some(end) = rest.find('"') else {
        return false;
    };
    &rest[..end] == expected
}

fn poll_health_inner(
    health_url: &str,
    timeout: Duration,
    required_consecutive: u32,
    expected_version: Option<&str>,
    systemd_unit: Option<&str>,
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
    let mut last_unit_check: Option<Instant> = None;
    while start.elapsed() < timeout {
        // Round-17 F17-P2-5 (`round17_health_zero_deadline`):
        // the unit probe below can itself consume the whole
        // remaining budget; re-check the total deadline after
        // it (and never hand connect_timeout a zero duration,
        // which panics in std and killed the updater inside
        // the gate -- no automatic rollback, record stuck
        // Applying over the new tree).
        if start.elapsed() >= timeout {
            break;
        }
        // Round-14 F14-P2-4: crash-loop exhausted start limit
        // will never become healthy; fail fast.
        if let Some(unit) = systemd_unit
            && last_unit_check.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        {
            last_unit_check = Some(Instant::now());
            if let Some(state) =
                systemctl_show_unit_round14(unit, timeout.saturating_sub(start.elapsed()))
                && state.active_state == "failed"
                && state.result == "start-limit-hit"
            {
                return Err(ApplyError::HealthGateFailed(format!(
                    "unit {unit} is failed with Result=start-limit-hit (crash loop); not waiting out the health timeout"
                )));
            }
        }
        // Round-16 F16-P2-2 (`round16_health_deadline`): every
        // attempt has a total deadline (connect + write + read)
        // bounded by the remaining gate budget. A slow-drip
        // peer (1 byte / 2s) previously reset the 3s read
        // timeout forever and held the update lock far past
        // the health timeout (table A22).
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        let attempt_deadline = Instant::now() + std::cmp::min(Duration::from_secs(5), remaining);
        let connect_result = {
            use std::net::ToSocketAddrs;
            match hostport.to_socket_addrs() {
                Ok(mut addrs) => match addrs.next() {
                    Some(addr) => {
                        let connect_budget =
                            attempt_deadline.saturating_duration_since(Instant::now());
                        if connect_budget.is_zero() {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "health attempt deadline exceeded before connect",
                            ))
                        } else {
                            std::net::TcpStream::connect_timeout(&addr, connect_budget)
                        }
                    }
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "health hostport resolves to no address",
                    )),
                },
                Err(e) => Err(e),
            }
        };
        match connect_result {
            Ok(mut stream) => {
                let req =
                    format!("GET {path} HTTP/1.1\r\nHost: {hostport}\r\nConnection: close\r\n\r\n");
                let write_budget = attempt_deadline.saturating_duration_since(Instant::now());
                if write_budget.is_zero() {
                    consecutive = 0;
                    last_err = "attempt deadline exceeded before write".to_string();
                    let remain = timeout.saturating_sub(start.elapsed());
                    if remain.is_zero() {
                        break;
                    }
                    std::thread::sleep(std::cmp::min(Duration::from_secs(1), remain));
                    continue;
                }
                let _ = stream.set_write_timeout(Some(write_budget));
                if stream.write_all(req.as_bytes()).is_ok() {
                    // Deadline-bounded capped read.
                    let mut buf = Vec::with_capacity(8192);
                    let read_result = loop {
                        if buf.len() >= 64 * 1024 {
                            break Ok(buf.len());
                        }
                        let remain = attempt_deadline.saturating_duration_since(Instant::now());
                        if remain.is_zero() {
                            break Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "health attempt deadline exceeded (slow drip?)",
                            ));
                        }
                        let _ = stream.set_read_timeout(Some(remain));
                        let mut chunk = [0u8; 8192];
                        match stream.read(&mut chunk) {
                            Ok(0) => break Ok(buf.len()),
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            Err(e) => break Err(e),
                        }
                    };
                    match read_result {
                        Ok(_) => {
                            let head = String::from_utf8_lossy(&buf);
                            let version_ok = match expected_version {
                                None => true,
                                Some(v) => health_version_matches(&head, v),
                            };
                            if (head.starts_with("HTTP/1.1 200")
                                || head.starts_with("HTTP/1.0 200"))
                                && version_ok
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
        let remain = timeout.saturating_sub(start.elapsed());
        if remain.is_zero() {
            break;
        }
        std::thread::sleep(std::cmp::min(Duration::from_secs(1), remain));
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
    let mut cmd = Command::new(&new_cli);
    cmd.arg("__run-migrations");
    // F-M13: bounded wait (30 min) + capped stderr; a wedged
    // migration must not hang the detached updater forever.
    let (ok, stderr) = run_command_timeout(cmd, Duration::from_secs(1800)).map_err(|e| {
        ApplyError::MigrationFailed(format!("could not execute {}: {e}", new_cli.display()))
    })?;
    if !ok {
        return Err(ApplyError::MigrationFailed(format!(
            "new xboard-cli __run-migrations failed: {}",
            stderr.trim()
        )));
    }
    eprintln!("migrations ok");
    Ok(())
}

/// Run migrations with the current process's embedded set (used by the hidden
/// `__run-migrations` subcommand itself).
/// Round-30 F30-P2-1 (`round30_migration_connect_retry`):
/// connection-class errors only. Unknown-applied and
/// other fail-closed refusals are `Internal` and never
/// retry; SQL/schema errors carry non-connection codes
/// and never retry; auth failures do not heal by waiting.
fn migration_error_is_connection_round30(err: &xboard_core::error::AppError) -> bool {
    use xboard_core::error::AppError;
    match err {
        AppError::Database(sqlx::Error::Io(_))
        | AppError::Database(sqlx::Error::PoolTimedOut)
        | AppError::Database(sqlx::Error::PoolClosed) => true,
        AppError::Database(sqlx::Error::Database(db_err)) => matches!(
            db_err.code().as_deref(),
            // 57P03 cannot_connect_now (crash recovery),
            // 08000/08001/08003/08004/08006 connection class,
            // 53300 too_many_connections (transient at boot).
            Some("57P03" | "08000" | "08001" | "08003" | "08004" | "08006" | "53300")
        ),
        _ => false,
    }
}

pub async fn run_migrations_now() -> anyhow::Result<()> {
    let db_url = migration_database_url()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .context("neither MIGRATION_DATABASE_URL (env or migration.env) nor DATABASE_URL is set")?;
    // Round-30 F30-P2-1 (`round30_migration_connect_retry`):
    // the systemd migrate oneshot gates the API
    // (Requires=); a transiently unavailable PG (Docker /
    // remote PG still starting, crash recovery, restart
    // overlap) used to fail the gate once and leave the
    // panel down until manual restart, despite the unit's
    // self-heal claim. Bounded retry (default 5 min,
    // MIGRATION_CONNECT_RETRY_SECS 0..=1800) of CONNECTION
    // errors only; fail-closed refusals (unknown-applied)
    // and real migration failures abort immediately.
    let budget_secs: u64 = std::env::var("MIGRATION_CONNECT_RETRY_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|n| n.min(1800))
        .unwrap_or(300);
    let deadline = Instant::now() + Duration::from_secs(budget_secs);
    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        let res: Result<(), xboard_core::error::AppError> = async {
            let pool = xboard_core::db::create_migration_pg_pool(&db_url).await?;
            let res = xboard_core::db::run_migrations(&pool).await;
            pool.close().await;
            res
        }
        .await;
        match res {
            Ok(()) => break,
            Err(err) => {
                if !migration_error_is_connection_round30(&err) || Instant::now() >= deadline {
                    // Staging round-6 F7: journal shows the
                    // real refusal reason, never generic.
                    return Err(anyhow::anyhow!("migrations failed: {}", err.log_detail()));
                }
                let backoff = Duration::from_secs(match attempt {
                    1 => 2,
                    2 => 5,
                    3 => 10,
                    4 => 20,
                    _ => 30,
                })
                .min(deadline.saturating_duration_since(Instant::now()));
                eprintln!(
                    "migrations: database not reachable yet (attempt {attempt}, retrying in {}s): {}",
                    backoff.as_secs(),
                    err.log_detail()
                );
                tokio::time::sleep(backoff).await;
            }
        }
    }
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
        // F-H3: an already-staged bundle gets the SAME anti-downgrade
        // + prerelease gate as a fresh download. Previously a staged
        // old release could be applied over a newer running version.
        // (A release flagged prerelease on GitHub with a stable tag
        // cannot be detected offline; semver prerelease tags are
        // gated here, and the download path checks the flag.)
        upd::ensure_update_target_newer(want, false, config.engine.allow_prerelease)?;
        let staged_dir = config.staged_dir(want);
        let asset = upd::expected_asset_name(want, std::env::consts::ARCH)?;
        if staged_dir.join(&asset).exists() && staged_dir.join(upd::STAGED_MANIFEST_NAME).exists() {
            eprintln!("re-verifying previously staged bundle for {want}...");
            return verify_and_extract(config, want, &asset);
        }
    }
    stage_online(config, tag, StagePurpose::Apply).await
}

#[cfg(test)]
thread_local! {
    /// (saves to skip, saves to fail) for fault injection.
    static ROUND17_SAVE_FAULT: std::cell::Cell<(i64, i64)> =
        const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
thread_local! {
    /// Round-19 move fault seam (`round19_move_fault`):
    /// 0=off, 1=fail after src->trash rename (fsync shape,
    /// trash remains), 2=fail trash delete (trash remains),
    /// 3=fail after trash delete (post-delete fsync shape).
    /// Any nonzero value also forces the cross-device copy
    /// path in `move_path` so same-filesystem tests reach
    /// the trash segment.
    static ROUND19_MOVE_FAULT: std::cell::Cell<u8> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn round19_move_fault() -> u8 {
    ROUND19_MOVE_FAULT.with(|f| f.get())
}

#[cfg(test)]
fn round17_take_save_fault() -> bool {
    ROUND17_SAVE_FAULT.with(|f| {
        let (skip, fails) = f.get();
        if fails <= 0 {
            return false;
        }
        if skip > 0 {
            f.set((skip - 1, fails));
            return false;
        }
        f.set((0, fails - 1));
        true
    })
}

/// `update apply`: the full detached sequence. On any failure at or after
/// the swap, roll back (restore backups, restart, health-gate again) and
/// record `RolledBack` (or `Failed` if rollback itself cannot get healthy).
/// F15-P2-8 (`round15_terminal_save_downgrade`): the terminal
/// state save after a health-gated conclusion must not flip
/// success to failure (operator might roll back a healthy new
/// version, or re-run a consumed rollback). Retry once, then
/// warn loudly and keep the achieved conclusion. The on-disk
/// record may lag (Applying/Applied); promote (F15-P1-1) and
/// backup_usable guards make a later manual rollback safe.
fn save_state_terminal_round15(state: &ApplyStateFile, path: &Path, label: &str) {
    if let Err(first) = state.save(path) {
        std::thread::sleep(Duration::from_millis(200));
        if let Err(second) = state.save(path) {
            eprintln!(
                "warning: {label} reached state {:?} but saving {} failed ({first}; retry: {second}); the health-gated conclusion stands -- free disk space and check `update status` before any manual rollback",
                state.state,
                path.display()
            );
        }
    }
}

pub async fn apply_update(
    config: &UpdateCliConfig,
    tag: Option<&str>,
    restore_db: bool,
) -> Result<(), ApplyError> {
    config.repo_or_err()?;
    fs::create_dir_all(config.update_dir())?;
    let _lock = upd::acquire_update_lock(config.update_dir())?;
    // Round-16 F16-P1-1 (`round16_record_lifecycle`): invariant
    // 1 -- the old rollback record is never destroyed before the
    // new swap plan is persisted. `previous` is the record of
    // the tree actually installed; the in-flight attempt only
    // writes pending_* fields until plan commit. A corrupt
    // record refuses mutation (R12) instead of being silently
    // overwritten.
    let previous = ApplyStateFile::load_for_mutation_round16(&config.apply_state_path())?;
    // Archive as a second copy (now with a real consumer:
    // rollback falls back to it). Archive failure is LOUD; when
    // the old record is invertible we still proceed because the
    // live record itself is retained until plan commit -- but
    // say so, never swallow.
    match archive_previous_apply_record(config) {
        Ok(Some(archived)) => {
            eprintln!("preserved previous apply record at {}", archived.display());
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!(
                "warning: could not archive previous apply record ({err}); the live record is retained until the new swap plan commits"
            );
        }
    }
    // Round-17 F17-P2-4: cap archived records first so the
    // protection set below is bounded (live + retained
    // archives), never every generation ever archived.
    cap_archived_records_round17(config);
    // Prune with the full protection set (live + archives).
    let protected = protected_backup_dirs_round16(config, &previous);
    let protected_refs: Vec<&Path> = protected.iter().map(|p| p.as_path()).collect();
    match prune_old_backups_protect_many_round16(
        config.update_dir(),
        BACKUP_RETENTION_COUNT,
        &protected_refs,
    ) {
        Ok(pruned) if pruned > 0 => {
            eprintln!("pruned {pruned} old update backup(s)");
        }
        Ok(_) => {}
        Err(err) => eprintln!("warning: could not prune old update backups: {err}"),
    }
    let mut state = previous.clone();
    // Round-18 F18-P2-5 (`round18_entry_keeps_terminal`): do
    // NOT overwrite the previous record's state with Applying
    // at entry. If the previous record was RolledBack
    // (phase=healthy, steps consumed) and this attempt dies
    // pre-plan with the terminal restore save also failing,
    // an Applying+healthy+consumed record was finishable and
    // a manual `rollback --restore-db` re-ran pg_restore,
    // rolling the DB back a generation (table N9). The
    // apply.json state keeps describing the installed tree
    // until plan commit (where it becomes Applying); the
    // shared/settings mirror below still reports Applying
    // for the attempt.
    state.error = None;
    state.pending_target_tag = tag.map(str::to_string);
    state.pending_staged_dir = None;
    state.pending_backup_dir = None;
    state.pending_pg_backup = None;
    state.plan_committed_round16 = false;
    // Round-17 F17-P2-3 (`round17_entry_keeps_phase`): do NOT
    // clear rollback_phase here. If the previous rollback
    // stopped in a finishable phase and this apply dies
    // pre-plan, the phase is the evidence that lets a retry
    // rollback finish instead of being refused. The phase is
    // cleared atomically at plan commit (below), when the new
    // plan replaces the old record wholesale.
    // NOTE: swap_steps / backup_dir / pg_backup /
    // migrations_may_have_applied / previous_version all keep
    // describing the installed tree until plan commit.
    state.save(&config.apply_state_path())?;
    record_shared_state(
        config,
        upd::UpdateState::Applying,
        tag.map(str::to_string),
        None,
    );

    let result = apply_update_inner(config, tag, restore_db, &mut state).await;
    // Shared/settings mirror always reports the attempt outcome,
    // even when apply.json is restored to the previous record.
    let mut mirror_state = state.clone();
    match &result {
        Ok(()) => {
            state.state = upd::UpdateState::Applied;
            state.error = None;
            state.pending_target_tag = None;
            state.pending_staged_dir = None;
            state.pending_backup_dir = None;
            state.pending_pg_backup = None;
            if let Some(target) = &state.target_tag
                && let Some(v) = upd::parse_release_version(target)
            {
                state.current_version = v.to_string();
            }
            // Round-16 A23 (`round16_terminal_before_marker`):
            // persist the health-gated Applied conclusion BEFORE
            // clearing the acceptance marker, so a crash in
            // between leaves Applied + marker (safe direction),
            // not Applying + cleared marker.
            state.migration_unknown_accepted = true;
            save_state_terminal_round15(&state, &config.apply_state_path(), "apply");
            state.migration_unknown_accepted = !clear_migrate_allow_unknown(config).await;
            mirror_state = state.clone();
        }
        Err(err) => {
            if state.plan_committed_round16 {
                // Swap started: inner already attempted rollback
                // and recorded the verdict in `state`.
                if state.state != upd::UpdateState::RolledBack {
                    state.state = upd::UpdateState::Failed;
                }
                if state.error.is_none() {
                    state.error = Some(err.to_string());
                }
            } else {
                // Round-16 F16-P1-1: pre-plan failure -- the tree
                // never moved. Restore the previous record
                // wholesale (state, steps, backups, versions) so
                // manual rollback keeps working exactly as
                // before this attempt; only the error text and
                // the shared mirror report the failed attempt.
                let attempt_tag = state
                    .pending_target_tag
                    .clone()
                    .or_else(|| tag.map(str::to_string));
                let mut restored = previous.clone();
                restored.error = Some(format!(
                    "apply attempt failed before swap plan commit; previous rollback record retained: {err}"
                ));
                restored.pending_target_tag = None;
                restored.pending_staged_dir = None;
                restored.pending_backup_dir = None;
                restored.pending_pg_backup = None;
                restored.plan_committed_round16 = false;
                mirror_state = restored.clone();
                mirror_state.state = upd::UpdateState::Failed;
                // Mirror reports the ATTEMPT tag, not the retained
                // record's tag (round16 mirror identity).
                mirror_state.pending_target_tag = attempt_tag;
                state = restored;
            }
        }
    }
    save_state_terminal_round15(&state, &config.apply_state_path(), "apply");
    record_shared_state(
        config,
        mirror_state.state,
        mirror_state
            .pending_target_tag
            .clone()
            .or_else(|| mirror_state.target_tag.clone()),
        mirror_state.error.clone(),
    );
    persist_update_settings(&mirror_state).await;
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
    // Defense in depth: whatever path resolved it, the target must
    // be newer than the running version.
    upd::ensure_update_target_newer(&staged.tag, false, config.engine.allow_prerelease)?;
    // Round-16: pending_* only until plan commit.
    state.pending_target_tag = Some(staged.tag.clone());
    state.pending_staged_dir = Some(staged.staged_dir.clone());
    state.save(&config.apply_state_path())?;

    // 2. Preflight: disk space for the staged asset (3x + 64 MiB slack, the
    // engine's rule) and a runnable pg_dump.
    let tarball_bytes = fs::metadata(staged.staged_dir.join(&staged.asset_name))
        .map(|m| m.len())
        .unwrap_or(0);
    // Include the snapshot of the current tree (binaries + dists +
    // migrations) in the preflight; the PG dump size is unknown
    // upfront, so this is a floor, not an exact figure.
    let snapshot_bytes = dir_size_capped(&config.bin_dir, 2 * 1024 * 1024 * 1024)
        .saturating_add(dir_size_capped(
            &config.web_user_dist(),
            2 * 1024 * 1024 * 1024,
        ))
        .saturating_add(dir_size_capped(
            &config.web_admin_dist(),
            2 * 1024 * 1024 * 1024,
        ))
        .saturating_add(dir_size_capped(
            &config.install_root.join("migrations"),
            2 * 1024 * 1024 * 1024,
        ));
    upd::check_free_disk_space(
        config.update_dir(),
        upd::required_bytes_for_asset(tarball_bytes).saturating_add(snapshot_bytes),
    )?;
    if !pg_dump_available() {
        return Err(pg_dump_missing_error(config.restart));
    }

    // 3. PG backup FIRST. A failed backup fails the apply CLOSED.
    // Unique per apply: re-applying the same tag must not overwrite
    // the previous rollback backup.
    let backup_dir = config.backup_dir(&format!(
        "{}-{}-{}",
        staged.tag,
        chrono::Utc::now().format("%Y%m%d%H%M%S"),
        std::process::id()
    ));
    upd::ensure_private_dir(&backup_dir)?;
    let pg_backup_path = backup_dir.join("db-backup.dump");
    eprintln!("backing up PostgreSQL to {}...", pg_backup_path.display());
    record_progress(config, Some(&staged.tag), "backing_up_db");
    run_pg_backup(config, &pg_backup_path)?;
    state.pending_pg_backup = Some(pg_backup_path.clone());
    state.pending_backup_dir = Some(backup_dir.clone());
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
    // Round-16 plan commit point (`round16_plan_commit`): only
    // NOW does the new record replace the old -- pin the
    // pre-apply version from the running binary, promote
    // pending_* to the main fields, install the new steps.
    // A save failure here still leaves the old record on disk
    // (atomic write) and the tree untouched.
    pin_previous_version(state, upd::current_version());
    state.target_tag = Some(staged.tag.clone());
    state.staged_dir = Some(staged.staged_dir.clone());
    state.backup_dir = Some(backup_dir.clone());
    state.pg_backup = Some(pg_backup_path.clone());
    state.pg_restored = None;
    state.migrations_may_have_applied = false;
    state.swap_steps = steps.clone();
    // Round-17 F17-P1-1 (`round17_plan_commit_flag`): the
    // in-memory committed flag is set ONLY after the save
    // succeeds. Setting it before the save meant a transient
    // save failure (disk full since relieved) still took the
    // committed road in the outer handler, whose terminal
    // save then overwrote the previous rollback record with
    // the never-started new plan. The saved clone carries
    // plan_committed=true and the cleared rollback phase, so
    // a crash between save success and the in-memory flag
    // still leaves a committed, phase-free record on disk;
    // a save failure leaves the previous record (pending_*
    // only) on disk and the outer handler restores it.
    {
        let mut committed = state.clone();
        committed.plan_committed_round16 = true;
        committed.rollback_phase_round16 = None;
        // Round-18 F18-P2-5: Applying starts at plan commit,
        // atomically with the new plan replacing the old
        // record (entry keeps the previous terminal state).
        committed.state = upd::UpdateState::Applying;
        committed.save(&config.apply_state_path())?;
    }
    state.state = upd::UpdateState::Applying;
    state.plan_committed_round16 = true;
    state.rollback_phase_round16 = None;
    eprintln!("swapping in {} ...", staged.tag);
    record_progress(config, Some(&staged.tag), "swapping");
    // Index loop (not `for step in steps.iter_mut()`): the loop body
    // calls `steps.clone()` below, which cannot borrow `steps` mutably
    // for the whole loop (E0502).
    for i in 0..steps.len() {
        // F-H4: persist the in-flight step state (target_moved_aside)
        // the moment it changes, so a crash between moves is
        // invertible by `update rollback`.
        let persist_result = {
            let base_steps = steps.clone();
            let mut persist_state = state.clone();
            let state_path = config.apply_state_path();
            let mut persist = |rec: &SwapStepRecord| {
                persist_state.swap_steps = base_steps.clone();
                if let Some(slot) = persist_state.swap_steps.get_mut(i) {
                    *slot = rec.clone();
                }
                // Round-14 F14-P1-1: no more `let _ =` swallow.
                persist_state.save(&state_path)
            };
            execute_swap_step_persisted(&mut steps[i], &mut persist)
        };
        if let Err(err) = persist_result {
            state.swap_steps = steps.clone();
            if let Err(save_err) = state.save(&config.apply_state_path()) {
                eprintln!(
                    "CRITICAL: could not persist apply state before automatic rollback: {save_err}"
                );
            }
            // Invert what already swapped, then restart the OLD tree.
            rollback_swap_steps(config, &steps, restore_db, state).await;
            return Err(err);
        }
        state.swap_steps = steps.clone();
        // Round-14 F14-P1-1 (`round14_swap_save_rollback`): a
        // post-step apply.json save failure takes the SAME road
        // as a swap failure -- roll back from the in-memory
        // record first, then surface the error. The old `?`
        // left a mixed tree with a pre-swap state file whose
        // manual rollback was then refused.
        if let Err(err) = state.save(&config.apply_state_path()) {
            rollback_swap_steps(config, &steps, restore_db, state).await;
            return Err(err);
        }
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

    // 6. Migrations AFTER the swap, with the NEW binary's embedded
    // set -- and with the API STOPPED (M50: the old process must not
    // serve against a half-migrated schema, and the new one must not
    // start before migrations finish). Docker: pause the supervisor
    // first so it does not relaunch mid-migration. A migration
    // failure rolls back; the DB is NOT auto-restored unless
    // restore_db was explicitly requested (expand-then-contract
    // policy, stated in the error/record).
    record_progress(config, Some(&staged.tag), "migrating");
    let paused = pause_supervisor_for_restore(config).map_err(|err| {
        // Swaps and their backups are already recorded. Keep that recovery evidence,
        // but do not enter an automatic rollback that could also signal the unpaused API.
        ApplyError::MigrationFailed(format!(
            "{err}; API not stopped and migrations not run; repair the pause marker path and retry rollback"
        ))
    })?;
    if let Err(err) = stop_api(config) {
        if paused {
            resume_supervisor(config);
        }
        // Round-7 F7-P2-1: migrations have not run yet, so
        // migrations_may_have_applied stays false and rollback
        // writes no acceptance marker for a DB that never changed.
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(ApplyError::MigrationFailed(format!(
            "could not stop the API before migration: {err}"
        )));
    }
    // Persist BEFORE running migrations: from here a crash may
    // leave applied migrations the old binary does not embed.
    state.migrations_may_have_applied = true;
    // Round-14 F14-P1-1 adjacent: if this record cannot be
    // persisted, do not run migrations unrecorded -- roll back.
    if let Err(err) = state.save(&config.apply_state_path()) {
        if paused {
            resume_supervisor(config);
        }
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }
    if let Err(err) = run_migrations_with_new_binary(config) {
        if paused {
            resume_supervisor(config);
        }
        eprintln!(
            "migration failed; rolling back binaries. Database restore: {}",
            if restore_db {
                "requested (--restore-db)"
            } else {
                "NOT performed (default expand-then-contract policy; pass --restore-db to restore the pre-update dump)"
            }
        );
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }
    if paused {
        resume_supervisor(config);
    }

    // 7. Restart the API, then health-gate as the supervisor. The
    // gate also requires the NEW version in the health payload (M50).
    record_progress(config, Some(&staged.tag), "restarting");
    if let Err(err) = restart_api(config) {
        rollback_swap_steps(config, &steps, restore_db, state).await;
        return Err(err);
    }
    record_progress(config, Some(&staged.tag), "health_check");
    let expected_version = upd::parse_release_version(&staged.tag).map(|v| v.to_string());
    match poll_health_expected_version_unit_round14(
        &config.health_url(),
        Duration::from_secs(config.health_timeout_secs),
        config.health_required_consecutive,
        expected_version.as_deref(),
        matches!(config.restart, RestartStrategy::Systemd).then_some(config.systemd_unit.as_str()),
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
/// Round-16 invariant 3 gate (`round16_side_effect_gate`):
/// irreversible side effects (.env/version-marker restore,
/// pg_restore, acceptance-marker clear) run ONLY when every
/// invert succeeded -- gated on the actual invert result, not
/// the pre-invert precheck (F16-P1-3, table R3).
/// Round-18 F18-P2-8: `Some(true)` when the snapshot manifest
/// proves a .env was snapshotted (explicit line, or a hash
/// line for the backup .env in a pre-round18 manifest),
/// `Some(false)` when it proves none existed, `None` for a
/// legacy backup with no manifest evidence either way.
fn snapshot_env_expected_round18(backup_dir: &Path) -> Option<bool> {
    let manifest = fs::read_to_string(backup_dir.join("snapshot-manifest.txt")).ok()?;
    for line in manifest.lines() {
        if let Some(v) = line.strip_prefix("# env-present:") {
            return Some(v.trim() == "true");
        }
    }
    let env_path = backup_dir.join(".env");
    if manifest
        .lines()
        .any(|l| l.ends_with(&env_path.display().to_string()))
    {
        return Some(true);
    }
    None
}

fn rollback_side_effects_allowed_round16(precheck_ok: bool, invert_err: Option<&str>) -> bool {
    precheck_ok && invert_err.is_none()
}

/// Save with one retry; failure is returned, never swallowed
/// (round16 invariant 5).
fn save_state_loud_round16(
    state: &ApplyStateFile,
    path: &Path,
    label: &str,
) -> Result<(), ApplyError> {
    match state.save(path) {
        Ok(()) => Ok(()),
        Err(first) => {
            std::thread::sleep(Duration::from_millis(200));
            state.save(path).map_err(|second| {
                ApplyError::Io(format!(
                    "could not persist {label} to {} ({first}; retry: {second})",
                    path.display()
                ))
            })
        }
    }
}

async fn rollback_swap_steps(
    config: &UpdateCliConfig,
    steps: &[SwapStepRecord],
    restore_db: bool,
    state: &mut ApplyStateFile,
) {
    record_progress(config, state.target_tag.as_deref(), "rolling_back");
    // A Docker rollback must not reach its restore or restart tail without a paused
    // supervisor, including a binary-only rollback after an apply pause failure.
    let paused = match pause_supervisor_for_restore(config) {
        Ok(paused) => paused,
        Err(err) => {
            state.state = upd::UpdateState::Failed;
            state.error = Some(format!(
                "rollback refused: {err}; API not stopped and PG restore not attempted; repair the pause marker path and retry rollback"
            ));
            eprintln!("CRITICAL: {}", state.error.as_deref().unwrap_or_default());
            save_state_terminal_round15(state, &config.apply_state_path(), "rollback");
            return;
        }
    };
    // Merge caller steps into the persisted record, preserving
    // invert-started evidence from a previous attempt.
    if state.swap_steps.len() == steps.len() {
        for (rec, step) in state.swap_steps.iter_mut().zip(steps.iter()) {
            rec.invert_started_round16 |= step.invert_started_round16;
            rec.swap_started_round16 |= step.swap_started_round16;
        }
    } else {
        state.swap_steps = steps.to_vec();
    }
    // Round-19 F19-P1-1 (`round19_auto_rollback_promote`):
    // promote unrecorded steps at THIS entry too, not only
    // in manual `rollback_last`. The automatic rollback
    // after a trash-segment move failure (target missing,
    // backup complete, step never marked invertible) used
    // to skip the step, pass the health gate and report
    // RolledBack over a missing target with the record
    // consumed. Promote evidence rules already refuse
    // unstarted steps, and the state gate (Applying/Failed)
    // keeps Applied/RolledBack records untouched; a manual
    // rollback that already promoted makes this a no-op.
    // Caller holds the update lock on both roads.
    promote_unrecorded_swap_steps_round15(state);
    let mut invert_err: Option<String> = None;
    let mut inverted_any = false;
    // Pre-verify ALL backups before moving ANY target. A step
    // already inverted by a previous attempt (backup consumed,
    // intent persisted) is evidence, not a refusal (I2).
    let mut precheck_ok = true;
    for step in state.swap_steps.iter().filter(|s| s.invertible()) {
        if step_already_inverted_round16(step) {
            continue;
        }
        if let Err(err) = backup_usable(step) {
            invert_err = Some(err.to_string());
            precheck_ok = false;
            break;
        }
    }
    // Round-18 F18-P2-8: a snapshot .env that should exist
    // but is missing fails the precheck BEFORE any invert or
    // restart, instead of silently keeping the new .env.
    if precheck_ok
        && let Some(backup_dir) = &state.backup_dir
        && snapshot_env_expected_round18(backup_dir) == Some(true)
        && !backup_dir.join(".env").exists()
    {
        invert_err = Some(format!(
            "snapshot .env {} is missing but the snapshot manifest records it existed; refusing rollback rather than pairing the old binary with the new .env -- restore the snapshot .env or repair the backup first",
            backup_dir.join(".env").display()
        ));
        precheck_ok = false;
    }
    if precheck_ok {
        state.rollback_phase_round16 = Some("inverting".to_string());
        if let Err(err) =
            save_state_loud_round16(state, &config.apply_state_path(), "rollback phase")
        {
            invert_err = Some(err.to_string());
            precheck_ok = false;
        }
    }
    if precheck_ok {
        for idx in (0..state.swap_steps.len()).rev() {
            if !state.swap_steps[idx].invertible() {
                continue;
            }
            if step_already_inverted_round16(&state.swap_steps[idx]) {
                // Finish the lost consumption record + trash.
                if let Err(err) = clean_rollback_trash_round16(&state.swap_steps[idx]) {
                    invert_err = Some(err.to_string());
                    break;
                }
                inverted_any = true;
                state.swap_steps[idx].completed = false;
                state.swap_steps[idx].target_moved_aside = false;
                if let Err(err) = save_state_loud_round16(
                    state,
                    &config.apply_state_path(),
                    "already-inverted step consumption",
                ) {
                    invert_err = Some(err.to_string());
                    break;
                }
                continue;
            }
            // Round-19 F19-P2-1 (`round19_trash_before_intent`):
            // clear any stale rollback-trash BEFORE persisting
            // invert intent. The already-inverted check above
            // has already consumed the shape where the trash
            // is load-bearing evidence; a trash still present
            // here is stale debris, and persisting intent
            // first would let a crash in between manufacture
            // subset evidence (invert_started + stale trash)
            // on retry. Removal failure stops loudly with
            // the step untouched.
            {
                let trash = state.swap_steps[idx]
                    .target
                    .with_extension("rollback-trash");
                let clean = if trash.is_dir() {
                    fs::remove_dir_all(&trash)
                } else if trash.exists() || fs::symlink_metadata(&trash).is_ok() {
                    fs::remove_file(&trash)
                } else {
                    Ok(())
                };
                if let Err(err) = clean {
                    invert_err = Some(format!(
                        "could not remove stale rollback trash {}: {err}; step not touched, clear it and retry rollback",
                        trash.display()
                    ));
                    break;
                }
            }
            // Persist invert intent BEFORE consuming the backup
            // (F16-P1-2). Save failure = do not touch this step.
            state.swap_steps[idx].invert_started_round16 = true;
            if let Err(err) =
                save_state_loud_round16(state, &config.apply_state_path(), "invert intent")
            {
                invert_err = Some(format!(
                    "could not persist invert intent for {}: {err}; step not touched, free disk and retry rollback",
                    state.swap_steps[idx].target.display()
                ));
                break;
            }
            let step = state.swap_steps[idx].clone();
            match invert_swap_step(&step) {
                Ok(()) => {
                    inverted_any = true;
                    state.swap_steps[idx].completed = false;
                    state.swap_steps[idx].target_moved_aside = false;
                    if let Err(err) = save_state_loud_round16(
                        state,
                        &config.apply_state_path(),
                        "invert consumption",
                    ) {
                        // Disk record still says completed, but
                        // invert_started + consumed backup +
                        // restored target let a retry skip this
                        // step and finish the rest (I2). Stop
                        // here: no pg_restore/marker clear on a
                        // partial record.
                        invert_err = Some(format!(
                            "inverted {} but could not persist consumption: {err}; free disk and retry rollback to finish",
                            step.target.display()
                        ));
                        break;
                    }
                }
                Err(err) => {
                    invert_err = Some(err.to_string());
                    break;
                }
            }
        }
    }
    // Phase transition before any irreversible side effect.
    if rollback_side_effects_allowed_round16(precheck_ok, invert_err.as_deref()) {
        state.rollback_phase_round16 = Some(
            if state.pg_restored == Some(true) {
                "pg_restored"
            } else {
                "inverted"
            }
            .to_string(),
        );
        if let Err(err) =
            save_state_loud_round16(state, &config.apply_state_path(), "rollback phase")
        {
            invert_err = Some(err.to_string());
        }
    }
    // .env + version marker restore: only on full invert
    // success, failures loud (R3/R4).
    if rollback_side_effects_allowed_round16(precheck_ok, invert_err.as_deref()) {
        if let Some(backup_dir) = &state.backup_dir {
            let env_backup = backup_dir.join(".env");
            match fs::read(&env_backup) {
                Ok(bytes) => {
                    if let Err(err) =
                        upd::write_private_file_atomic(&config.install_root.join(".env"), &bytes)
                    {
                        invert_err = Some(format!(
                            "could not restore .env from {}: {err}",
                            env_backup.display()
                        ));
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    // Round-18 F18-P2-8 belt: precheck already
                    // refuses this shape; never silently keep
                    // the new .env when one was snapshotted.
                    if snapshot_env_expected_round18(backup_dir) == Some(true) {
                        invert_err = Some(format!(
                            "snapshot .env {} disappeared during rollback; the new .env was NOT replaced",
                            env_backup.display()
                        ));
                    }
                }
                Err(err) => {
                    invert_err = Some(format!(
                        "could not read snapshot .env {}: {err}",
                        env_backup.display()
                    ));
                }
            }
        }
        if invert_err.is_none()
            && let Err(err) = restore_version_marker(config, state)
        {
            invert_err = Some(format!("could not restore version marker: {err}"));
        }
    }
    // pg_restore: ONLY after every invert (and .env/marker)
    // succeeded (F16-P1-3). Partial invert stops in a loud
    // manual state; the DB is never rolled back under a mixed
    // tree and the acceptance marker is never cleared.
    if restore_db
        && rollback_side_effects_allowed_round16(precheck_ok, invert_err.as_deref())
        && state.pg_restored != Some(true)
    {
        let stopped = stop_api(config);
        let res = match stopped {
            Ok(()) => restore_pg_backup(config, state).await,
            Err(err) => Err(ApplyError::RollbackFailed(format!(
                "could not stop the API before PG restore: {err}"
            ))),
        };
        match res {
            Ok(()) => {
                state.pg_restored = Some(true);
                state.rollback_phase_round16 = Some("pg_restored".to_string());
                // R5: persist pg_restored BEFORE marker clear /
                // restart; a crash after this is finishable by
                // re-running rollback without re-restoring.
                if let Err(err) =
                    save_state_loud_round16(state, &config.apply_state_path(), "pg_restored phase")
                {
                    invert_err = Some(format!(
                        "PG restore succeeded but could not persist pg_restored: {err}; do NOT re-run --restore-db blindly, check the record first"
                    ));
                }
            }
            Err(err) => {
                let msg = format!("PG restore requested but failed: {err}");
                eprintln!("{msg}");
                invert_err = Some(match invert_err {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
    } else if restore_db && invert_err.is_some() {
        eprintln!(
            "CRITICAL: rollback invert incomplete; pg_restore NOT run and acceptance marker NOT cleared. Fix the invert failure and retry rollback."
        );
    }
    if paused {
        resume_supervisor(config);
    }
    if state.pg_restored == Some(true)
        && rollback_side_effects_allowed_round16(precheck_ok, invert_err.as_deref())
    {
        state.migration_unknown_accepted = !clear_migrate_allow_unknown(config).await;
    } else if state.migrations_may_have_applied
        && inverted_any
        // Round-18 F18-P2-10: pg_restore already succeeded
        // (only its phase save failed) -- writing the
        // unknown-applied acceptance marker now points the
        // wrong way; the DB is the OLD generation.
        && state.pg_restored != Some(true)
    {
        match write_migrate_allow_unknown(config) {
            Ok(()) => {
                state.migration_unknown_accepted = true;
                eprintln!(
                    "rollback note: database was NOT restored; newer applied migrations stay in the DB. Wrote {} so the old version can start now and after reboot. Choose one and record it: (1) restore the pre-update dump, then delete that file; (2) keep it and forward-upgrade later (apply success / install.sh removes it).",
                    config.migrate_allow_unknown_path().display()
                );
            }
            Err(err) => {
                let msg = format!(
                    "could not write unknown-applied acceptance marker {}: {err}; the old version may refuse to start",
                    config.migrate_allow_unknown_path().display()
                );
                eprintln!("CRITICAL: {msg}");
                invert_err = Some(match invert_err {
                    Some(prev) => format!("{prev}; {msg}"),
                    None => msg,
                });
            }
        }
    }
    if let Err(err) =
        save_state_loud_round16(state, &config.apply_state_path(), "rollback pre-restart")
    {
        eprintln!("CRITICAL: {err}");
        invert_err = Some(match invert_err {
            Some(prev) => format!("{prev}; {err}"),
            None => err.to_string(),
        });
    }
    // Round-18 F18-P2-10: while any step is still invertible
    // the tree is new/mixed (precheck refusal inverted
    // nothing; partial invert stopped midway) -- restarting
    // it can re-run the new migrate oneshot. Only a fully
    // inverted (confirmed old) tree is restarted; pg/env/
    // marker failures after full invert still restart+health
    // the old tree and report Failed.
    if state.swap_steps.iter().any(|step| step.invertible()) {
        state.state = upd::UpdateState::Failed;
        state.error = Some(format!(
            "rollback incomplete, API NOT restarted (tree not confirmed old): {}",
            invert_err
                .clone()
                .unwrap_or_else(|| "precheck failed".to_string())
        ));
        eprintln!("CRITICAL: {}", state.error.clone().unwrap_or_default());
        save_state_terminal_round15(state, &config.apply_state_path(), "rollback");
        return;
    }
    match restart_api(config) {
        Ok(()) => match poll_health_expected_version_unit_round14(
            &config.health_url(),
            Duration::from_secs(config.health_timeout_secs),
            config.health_required_consecutive,
            rollback_expected_version(state).as_deref(),
            matches!(config.restart, RestartStrategy::Systemd)
                .then_some(config.systemd_unit.as_str()),
        ) {
            Ok(()) => {
                if let Some(err) = &invert_err {
                    state.state = upd::UpdateState::Failed;
                    state.error = Some(format!(
                        "rollback incomplete (old version healthy, but not everything was restored): {err}"
                    ));
                    eprintln!("CRITICAL: rollback incomplete despite healthy old version: {err}");
                } else {
                    state.state = upd::UpdateState::RolledBack;
                    state.rollback_phase_round16 = Some("healthy".to_string());
                    state.error = None;
                    if let Some(version) = rollback_expected_version(state) {
                        state.current_version = version;
                    }
                    eprintln!("rollback complete: old version is healthy again");
                }
            }
            Err(err) => {
                state.state = upd::UpdateState::Failed;
                state.error = Some(match &invert_err {
                    Some(inv) => {
                        format!("rollback incomplete ({inv}) and the health gate failed: {err}")
                    }
                    None => format!(
                        "rollback restarted the old binary but the health gate failed: {err}"
                    ),
                });
                eprintln!("CRITICAL: rollback completed but the old version is NOT healthy: {err}");
            }
        },
        Err(err) => {
            state.state = upd::UpdateState::Failed;
            state.error = Some(format!("rollback could not restart the API: {err}"));
            eprintln!("CRITICAL: rollback could not restart the API: {err}");
        }
    }
    save_state_terminal_round15(state, &config.apply_state_path(), "rollback");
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
    // H13: verify the dump parses before touching the live DB, then
    // restore in ONE transaction with exit-on-error -- a half-restore
    // must roll back, never report success.
    verify_pg_backup_readable(backup).map_err(|e| ApplyError::RollbackFailed(e.to_string()))?;
    let mut cmd = Command::new(upd::resolve_system_binary("pg_restore"));
    cmd.arg("--clean")
        .arg("--if-exists")
        .arg("--single-transaction")
        .arg("--exit-on-error")
        .arg("--no-password")
        .arg("--dbname")
        // F-M13: percent-decode dbname/username (a password with @
        // forces encoding; username/dbname may be encoded too).
        .arg(percent_decode(url.path().trim_start_matches('/')))
        .arg("--host")
        .arg(url.host_str().unwrap_or("localhost"))
        .arg("--port")
        .arg(url.port().unwrap_or(5432).to_string())
        .arg("--username")
        .arg(percent_decode(url.username()))
        .arg("--")
        .arg(backup)
        .env("PGPASSWORD", password);
    if let Some(mode) = db_url_sslmode(&db_url) {
        cmd.env("PGSSLMODE", mode);
    }
    let (ok, stderr) = run_command_timeout(cmd, Duration::from_secs(1800)).map_err(|e| {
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
    if !ok {
        return Err(ApplyError::RollbackFailed(format!(
            "pg_restore failed: {}",
            stderr.trim()
        )));
    }
    let _ = config;
    Ok(())
}

/// M61: every path recorded in apply.json must stay inside the
/// install root or the update dir. A crafted apply.json (the update
/// dir is API-writable) must not make a root-run rollback move/delete
/// arbitrary files or restore a dump from an arbitrary path.
pub fn validate_apply_state_paths(
    config: &UpdateCliConfig,
    state: &ApplyStateFile,
) -> Result<(), ApplyError> {
    // F-M14: canonical containment — a symlink inside the install
    // root pointing outside must not pass (lexical checks did), and
    // operator-configured dist dirs outside the root are legitimate
    // rollback targets.
    let mut roots = vec![
        config.install_root.clone(),
        config.update_dir().to_path_buf(),
        config.bin_dir.clone(),
        config.web_user_dist(),
        config.web_admin_dist(),
    ];
    for root in &mut roots {
        if let Ok(canon) = fs::canonicalize(&*root) {
            *root = canon;
        }
    }
    let canonical_existing_prefix = |path: &Path| -> Option<PathBuf> {
        // Canonicalize the deepest existing ancestor, then re-append
        // the (non-existent) remainder lexically.
        let mut cur = path.to_path_buf();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if let Ok(canon) = fs::canonicalize(&cur) {
                let mut out = canon;
                for part in suffix.iter().rev() {
                    out.push(part);
                }
                return Some(out);
            }
            suffix.push(cur.file_name()?.to_os_string());
            if !cur.pop() {
                return None;
            }
        }
    };
    let inside = |path: &Path| -> bool {
        if !path.is_absolute() {
            return false;
        }
        // Reject any .. component outright in recorded paths.
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return false;
        }
        let Some(resolved) = canonical_existing_prefix(path) else {
            return false;
        };
        roots.iter().any(|root| resolved.starts_with(root))
    };
    let check = |label: &str, path: &Path| -> Result<(), ApplyError> {
        if inside(path) {
            Ok(())
        } else {
            Err(ApplyError::RollbackFailed(format!(
                "apply.json {label} path {} is outside the install/update roots; refusing",
                path.display()
            )))
        }
    };
    if let Some(p) = &state.staged_dir {
        check("staged_dir", p)?;
    }
    if let Some(p) = &state.backup_dir {
        check("backup_dir", p)?;
    }
    if let Some(p) = &state.pg_backup {
        check("pg_backup", p)?;
    }
    if let Some(p) = &state.pending_staged_dir {
        check("pending_staged_dir", p)?;
    }
    if let Some(p) = &state.pending_backup_dir {
        check("pending_backup_dir", p)?;
    }
    if let Some(p) = &state.pending_pg_backup {
        check("pending_pg_backup", p)?;
    }
    for step in &state.swap_steps {
        check("swap staged", &step.staged)?;
        check("swap target", &step.target)?;
        if let Some(p) = &step.backup {
            check("swap backup", p)?;
        }
    }
    Ok(())
}

/// M61: before signalling a pid from the pidfile, verify the process
/// really is xboard-api (cmdline contains the binary name). A stale
/// pidfile pointing at a reused pid must never kill an unrelated
/// process. Missing /proc entry = already gone (not an error here).
pub fn pid_is_xboard_api(pid: u32) -> bool {
    // F-M14: argv[0] basename (or the exe link) must BE xboard-api —
    // a substring anywhere in cmdline let e.g. `vim xboard-api.log`
    // pass and get signalled.
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe"))
        && exe.file_name().is_some_and(|n| n == "xboard-api")
    {
        return true;
    }
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let argv0 = raw.split(|b| *b == 0).next().unwrap_or_default();
    let argv0 = String::from_utf8_lossy(argv0);
    Path::new(argv0.as_ref())
        .file_name()
        .is_some_and(|n| n == "xboard-api")
}

/// Guards for a manual `update rollback` (R-H2). A rollback is refused
/// when the record already says `RolledBack` with no intervening apply
/// (a second rollback would find consumed backups), when no swap was ever
/// recorded, when no step completed, or when any completed step's backup
/// is missing/empty — all checked BEFORE anything is moved, so a refused
/// rollback leaves the install tree untouched.
/// Round-14 F14-P1-1 + Round-15 F15-P1-1
/// (`round15_promote_applying`): an apply that died mid-swap
/// (disk-full save loss, power loss, kill -9, OOM) records
/// steps completed=false -- and when the process was killed
/// the outer handler never wrote Failed, so the record stays
/// Applying. Manual rollback used to refuse ("no step
/// completed") or half-restore (already-invertible steps made
/// promote skip the unrecorded remainder).
///
/// Caller MUST hold the update lock: Applying + lock acquired
/// means the previous updater is dead, the lock is the proof.
/// Each unrecorded step is judged independently: backup usable
/// (incl. directory content floor) and (target missing or
/// staged gone/different), or a fresh step whose target
/// exists. Applied/Idle/RolledBack records never promote.
/// Promoting sets migrations_may_have_applied (the same lost
/// save may have carried the migration flag; conservative =
/// write the unknown-applied marker on rollback).
pub fn promote_unrecorded_swap_steps_round15(state: &mut ApplyStateFile) -> usize {
    if !matches!(
        state.state,
        upd::UpdateState::Failed | upd::UpdateState::Applying
    ) {
        return 0;
    }
    let mut promoted = 0;
    for step in state.swap_steps.iter_mut() {
        if step.invertible() {
            continue;
        }
        // Round-16 F16-P2-1 (`round16_promote_evidence`):
        // invariant 4 -- promote only on evidence, never on
        // guesswork. An unstarted step (snapshot backup next
        // to the untouched target, target == backup) is NOT
        // promoted, so a rollback after install.sh/manual tree
        // changes cannot overwrite untouched steps with the
        // stale snapshot (table A7/P3). Evidence forms:
        //   * target missing (moved aside, record lost), or
        //   * target == staged != backup (landed, record lost), or
        //   * swap_started persisted, staged consumed, and
        //     target != backup (landed, record lost).
        // Round-17 F17-P1-2 (`round17_promote_swap_started`):
        // the swap_started branch must NOT fire while the
        // staged tree is still in place and the target is not
        // the staged tree. That is the A8 partial-delete shape
        // (crash inside remove_dir_all of the snapshot copy:
        // backup is a truncated old tree that still passes the
        // content floor, target is the intact old tree, staged
        // is the new tree): the step never landed, and
        // promoting it would invert the intact target away and
        // install the truncated backup irreversibly. A landed
        // step always satisfies target == staged (cross-device
        // copy publishes by rename, staged removal is last) or
        // staged consumed. Fresh steps get the same evidence
        // rule (a target someone else created later, different
        // from staged while staged remains, is not deleted).
        let promotable = match &step.backup {
            Some(backup) => {
                // Round-20 F20-P2-1 (`round20_below_floor_marks_step`):
                // no `backup_usable` CONTENT-FLOOR gate here -- a
                // below-floor backup with target-missing /
                // landed / subset evidence must promote so
                // rollback precheck fails loudly instead of
                // the step being skipped into a fake
                // RolledBack. But the backup must EXIST: a
                // missing backup is the consumed/finishable
                // shape (already inverted or pruned), and
                // promoting it would strand the live target
                // (round16/17 finishable regressions). Evidence
                // rules below still refuse unstarted steps
                // (target == backup matches no branch).
                backup.exists()
                    && (!step.target.exists()
                    || (paths_same_content_round15(&step.target, &step.staged)
                        && !paths_same_content_round15(&step.target, backup))
                    || (step.swap_started_round16
                        && !step.staged.exists()
                        && !paths_same_content_round15(&step.target, backup))
                    // Round-18 F18-P1-1 (N7 legacy residual):
                    // forward move died deleting the target
                    // source after publishing the complete
                    // backup: target is a strict subset of
                    // backup, staged (new) still present.
                    // Promote so invert restores the complete
                    // backup. A8 is the mirror (backup subset
                    // of intact target) and does not match.
                    || (step.swap_started_round16
                        && step.staged.exists()
                        && paths_strict_subset_round18(&step.target, backup)))
            }
            None => {
                step.swap_started_round16
                    && step.target.exists()
                    && (!step.staged.exists()
                        || paths_same_content_round15(&step.target, &step.staged)
                        // Round-18 fresh residual: staged->target
                        // published, delete of staged died midway
                        // leaving staged a strict subset of the
                        // complete new target.
                        || paths_strict_subset_round18(&step.staged, &step.target))
            }
        };
        if promotable {
            step.target_moved_aside = true;
            promoted += 1;
        }
    }
    if promoted > 0 {
        state.migrations_may_have_applied = true;
    }
    promoted
}

/// Round-18 (`round18_subset_evidence`): strict content subset
/// for directories -- every file/symlink in `a` exists in `b`
/// with identical content, and `b` holds at least one more.
/// This is the legacy cross-device delete-source residual
/// shape (pre-round18 `move_path` deleted the source in
/// place): forward crash leaves target a strict subset of the
/// complete backup (N7), invert crash leaves backup a strict
/// subset of the restored target (N8). The A8 shape is the
/// mirror image (backup strict subset of the intact target,
/// staged still present, invert never started) and must NOT
/// match the forward branch. Files never match: removing a
/// file is atomic, there is no truncated-file residual.
fn paths_strict_subset_round18(a: &Path, b: &Path) -> bool {
    fn listing(root: &Path) -> Option<Vec<(String, u64, String)>> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            // Round-19 F19-P2-1 (`round19_listing_strict`): a
            // read_dir entry error aborts the listing (None)
            // instead of `flatten()` silently omitting the
            // entry -- an omitted file could manufacture a
            // subset/same-content verdict. Empty directories
            // are listed too, so empty-dir differences count.
            for e in fs::read_dir(&dir).ok()? {
                let e = e.ok()?;
                let path = e.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                let ty = e.file_type().ok()?;
                if ty.is_symlink() {
                    out.push((
                        rel,
                        0,
                        format!("link:{}", fs::read_link(&path).ok()?.display()),
                    ));
                } else if ty.is_dir() {
                    out.push((rel, 0, "dir:".to_string()));
                    stack.push(path);
                } else if ty.is_file() {
                    let m = e.metadata().ok()?;
                    out.push((rel, m.len(), upd::sha256_file(&path).ok()?));
                }
            }
        }
        out.sort();
        Some(out)
    }
    if !a.is_dir() || !b.is_dir() {
        return false;
    }
    let (Some(x), Some(y)) = (listing(a), listing(b)) else {
        return false;
    };
    x.len() < y.len() && x.iter().all(|item| y.binary_search(item).is_ok())
}

/// Content identity for promote evidence: files by bytes,
/// directories by relative path + size + SHA-256 of every
/// file (round16 F16-P2-1 `round16_dir_content_hash` -- the
/// old path+size listing missed same-size different-content
/// landed steps, table P4). Symlinks compare by target and
/// are never followed.
fn paths_same_content_round15(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if ma.file_type().is_symlink() || mb.file_type().is_symlink() {
        return fs::read_link(a).ok() == fs::read_link(b).ok()
            && ma.file_type().is_symlink() == mb.file_type().is_symlink();
    }
    if ma.is_file() && mb.is_file() {
        return ma.len() == mb.len()
            && upd::sha256_file(a).ok() == upd::sha256_file(b).ok()
            && upd::sha256_file(a).is_ok();
    }
    if ma.is_dir() && mb.is_dir() {
        fn listing(root: &Path) -> Option<Vec<(String, u64, String)>> {
            let mut out = Vec::new();
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                // Round-19 F19-P2-1 (`round19_listing_strict`): a
                // read_dir entry error aborts the listing (None)
                // instead of `flatten()` silently omitting the
                // entry -- an omitted file could manufacture a
                // subset/same-content verdict. Empty directories
                // are listed too, so empty-dir differences count.
                for e in fs::read_dir(&dir).ok()? {
                    let e = e.ok()?;
                    let path = e.path();
                    let rel = path
                        .strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned();
                    let ty = e.file_type().ok()?;
                    if ty.is_symlink() {
                        out.push((
                            rel,
                            0,
                            format!("link:{}", fs::read_link(&path).ok()?.display()),
                        ));
                    } else if ty.is_dir() {
                        out.push((rel, 0, "dir:".to_string()));
                        stack.push(path);
                    } else if ty.is_file() {
                        let m = e.metadata().ok()?;
                        out.push((rel, m.len(), upd::sha256_file(&path).ok()?));
                    }
                }
            }
            out.sort();
            Some(out)
        }
        return match (listing(a), listing(b)) {
            (Some(x), Some(y)) => x == y,
            _ => false,
        };
    }
    false
}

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
    // Round-16 R5/R11 (`round16_rollback_finishable`): a
    // rollback that already inverted everything (phase
    // inverted/pg_restored/healthy) and then crashed before
    // restart/health/terminal-save is finishable by re-running
    // rollback, even though no step is invertible any more.
    // Round-17 F17-P1-3 (`round17_finishable_inverting`):
    // phase "inverting" with every step already consumed
    // (crash between the last consumption save and the
    // "inverted" phase save) is equally finishable: the phase
    // is only ever set inside rollback, and at least one
    // invert_started step that is no longer invertible proves
    // invert actually ran to consumption. Without this the
    // retry was refused and .env/marker/pg/restart never ran.
    let inverting_consumed = state.rollback_phase_round16.as_deref() == Some("inverting")
        && !state.swap_steps.iter().any(|s| s.invertible())
        && state
            .swap_steps
            .iter()
            .any(|s| s.invert_started_round16 && !s.invertible());
    let finishable = matches!(
        state.rollback_phase_round16.as_deref(),
        Some("inverted") | Some("pg_restored") | Some("healthy")
    ) || inverting_consumed;
    if !state.swap_steps.iter().any(|s| s.invertible()) && !finishable {
        return Err(ApplyError::RollbackFailed(
            "apply state records a swap but no step completed — nothing to restore".to_string(),
        ));
    }
    for step in state.swap_steps.iter().filter(|s| s.invertible()) {
        // Already-inverted evidence (I2) is not a refusal.
        if step_already_inverted_round16(step) {
            continue;
        }
        backup_usable(step)?;
    }
    Ok(())
}

/// `update rollback`: manual rollback to the last backup recorded in
/// `apply.json`. Same restore path as the automatic rollback.
pub async fn rollback_last(config: &UpdateCliConfig, restore_db: bool) -> Result<(), ApplyError> {
    fs::create_dir_all(config.update_dir())?;
    let _lock = upd::acquire_update_lock(config.update_dir())?;
    let mut state = match ApplyStateFile::load_for_mutation_round16(&config.apply_state_path()) {
        Ok(state) => state,
        Err(err) => {
            // Corrupt live record: an archived record may still
            // be usable (archive consumer, F16-P1-1). Round-17
            // F17-P1-4: this is the ONLY road where an archive
            // of unknown generation may be used (the live
            // record cannot be read to compare), and the
            // generation being rolled back is named loudly.
            match newest_usable_archive_round16(config) {
                Some((path, archived)) => {
                    eprintln!(
                        "warning: live apply record unreadable ({err}); rolling back from archive {} (target_tag={:?}, previous_version={:?}, backup_dir={:?}); the live generation cannot be verified -- this may roll back a different generation than the installed tree",
                        path.display(),
                        archived.target_tag,
                        archived.previous_version,
                        archived.backup_dir
                    );
                    archived
                }
                None => return Err(err),
            }
        }
    };
    validate_apply_state_paths(config, &state)?;
    // Round-14 F14-P1-1: Failed mid-swap records with lost
    // saves promote their backed-up steps before the guard.
    promote_unrecorded_swap_steps_round15(&mut state);
    if let Err(err) = rollback_preconditions(&state) {
        // Round-17 F17-P1-4 (`round17_archive_same_generation`):
        // a READABLE live record only falls back to a
        // same-generation archive. The old any-archive
        // fallback silently skipped a generation whenever any
        // precondition failed (missing backup, already rolled
        // back, ...): tree/.env/marker/pg_dump all came from
        // the older apply. Already-rolled-back never falls
        // back at all (no chained generation rollback).
        // Round-17 F17-P2-3: a finishable-only archive (phase
        // inverted/pg_restored/healthy/inverting-consumed, no
        // invertible step) is usable here exactly as in the
        // corrupt-record branch -- rollback_preconditions is
        // the single usability test.
        if state.state == upd::UpdateState::RolledBack {
            return Err(err);
        }
        let live = state.clone();
        match newest_usable_archive_filtered_round17(config, |archived| {
            archive_same_generation_round17(&live, archived)
        }) {
            Some((path, archived)) => {
                eprintln!(
                    "warning: live apply record not rollbackable ({err}); rolling back from same-generation archive {} (target_tag={:?}, backup_dir={:?})",
                    path.display(),
                    archived.target_tag,
                    archived.backup_dir
                );
                state = archived;
            }
            _ => return Err(err),
        }
    }
    // Legacy state files predate migrations_may_have_applied; a
    // recorded apply that reached Applied ran its migrations.
    if state.state == upd::UpdateState::Applied {
        state.migrations_may_have_applied = true;
    }
    rollback_swap_steps(config, &state.swap_steps.clone(), restore_db, &mut state).await;
    save_state_terminal_round15(&state, &config.apply_state_path(), "rollback");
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
    /// Round-9 F9-P1-1: install.sh calls this after a healthy
    /// forward install; clears the acceptance marker only when
    /// every applied migration is embedded (keeps + warns else).
    ClearUnknownMarker,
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
            warn_systemd_units_drift_round14(&config);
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
        UpdateAction::ClearUnknownMarker => {
            let cleared = clear_migrate_allow_unknown(&config).await;
            println!(
                "unknown-applied acceptance marker: {}",
                if cleared {
                    "cleared/absent (acceptance gone)"
                } else {
                    "kept/still accepted (see warning above)"
                }
            );
            if cleared {
                Ok(())
            } else {
                // Round-10 F10-P2-2: non-zero exit when acceptance
                // remains, so install.sh/scripts cannot read a
                // kept marker as success.
                Err(anyhow::anyhow!(
                    "unknown-applied acceptance still in effect"
                ))
            }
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
            let marker = config.migrate_allow_unknown_path();
            // Round-8 F8-P2-2: report parsed acceptance, not mere
            // existence (garbage/symlink marker = fail-closed).
            println!(
                "unknown-applied acceptance marker {}: {}",
                marker.display(),
                if xboard_core::db::migrate_allow_unknown_accepted() {
                    "ACCEPTED (old binary accepting newer applied migrations; restore dump + delete it, or forward-upgrade)"
                } else if fs::symlink_metadata(&marker).is_ok() {
                    "present but NOT accepted (unparseable/symlink; fail-closed)"
                } else {
                    "absent (fail-closed)"
                }
            );
            match xboard_core::db::polkit_rule_stale_reason(&config.systemd_unit) {
                Some(reason) => println!("polkit rule: STALE/UNVERIFIED ({reason})"),
                None => println!("polkit rule: grants verified for both units"),
            }
            // Round-14 F14-P2-5: /etc units drift vs templates.
            let drift = systemd_units_drift_round14(&config);
            if drift.is_empty() {
                println!("systemd units: no drift from deploy/host templates");
            } else {
                println!(
                    "systemd units: DRIFT ({}) -- re-run install.sh as root to refresh /etc units",
                    drift.join("; ")
                );
            }
            // Round-9 F9-P1-1: unknown-applied diff line.
            match unknown_applied_versions(&config).await {
                Some(unknown) if unknown.is_empty() => {
                    println!("unknown applied migrations: none (marker safe to clear)")
                }
                Some(unknown) => println!(
                    "unknown applied migrations: {unknown:?} (applied in DB, not embedded in this install; keep the acceptance marker)"
                ),
                None => println!(
                    "unknown applied migrations: could not verify (database unreachable or migrations dir missing; keep the acceptance marker)"
                ),
            }
            println!(
                "systemd acceptance source (main unit/drop-ins/EnvironmentFile chain): {}",
                if xboard_core::db::legacy_migrate_dropin_present() {
                    "PRESENT/UNVERIFIED (second acceptance source; remove as root or re-run install.sh)"
                } else {
                    "absent"
                }
            );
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

    #[test]
    fn swap_second_move_failure_restores_target() {
        // F-H4: staged missing => second move fails after target was
        // moved aside; the old target must be put straight back.
        let root = tmpdir("swap-second-fail");
        let target = root.join("xboard-api");
        fs::write(&target, b"OLD").unwrap();
        let mut step = SwapStepRecord {
            staged: root.join("missing-staged"),
            target: target.clone(),
            backup: Some(root.join("backup/xboard-api")),
            completed: false,
            target_moved_aside: false,
            is_dir: false,
            swap_started_round16: false,
            invert_started_round16: false,
        };
        assert!(execute_swap_step(&mut step).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"OLD");
        assert!(!step.completed);
        assert!(!step.target_moved_aside);
        assert!(!step.invertible());
    }

    #[test]
    fn moved_aside_step_is_invertible_and_restores() {
        // F-H4: crash between moves leaves target_moved_aside; the
        // step must invert (target missing, backup holds old file).
        let root = tmpdir("swap-moved-aside");
        let backup = root.join("backup/xboard-api");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"OLD").unwrap();
        let step = SwapStepRecord {
            staged: root.join("staged"),
            target: root.join("xboard-api"),
            backup: Some(backup),
            completed: false,
            target_moved_aside: true,
            is_dir: false,
            swap_started_round16: false,
            invert_started_round16: false,
        };
        assert!(step.invertible());
        invert_swap_step(&step).unwrap();
        assert_eq!(fs::read(&step.target).unwrap(), b"OLD");
    }

    #[test]
    fn health_version_match_is_exact() {
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"data\":{\"version\":\"0.3.10\"}}";
        assert!(health_version_matches(resp, "0.3.10"));
        assert!(!health_version_matches(resp, "0.3.1"));
        assert!(!health_version_matches(resp, "0.3.100"));
    }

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
            assets: vec![
                GithubAssetJson {
                    name: "xboard-rust-v0.3.0-linux-amd64.tar.gz".to_string(),
                    download_url: "https://example.invalid/amd64.tgz".to_string(),
                    size: 2,
                },
                GithubAssetJson {
                    name: "xboard-rust-v0.3.0-linux-arm64.tar.gz".to_string(),
                    download_url: "https://example.invalid/arm64.tgz".to_string(),
                    size: 3,
                },
            ],
        };
        let info = info_from_github_release(rel, "0.2.0").unwrap();
        assert!(info.has_update);
        assert!(!info.is_local_newer);
        assert_eq!(info.tag, "v0.3.0");
        assert_eq!(info.latest_version, "0.3.0");
        assert_eq!(info.release_notes.as_deref(), Some("notes"));
        for (arch, suffix, size) in [("x86_64", "amd64", 2), ("aarch64", "arm64", 3)] {
            let picked = upd::select_asset_for_arch(&info, arch).unwrap();
            assert_eq!(
                picked.name,
                format!("xboard-rust-v0.3.0-linux-{suffix}.tar.gz")
            );
            assert_eq!(
                picked.download_url,
                format!("https://example.invalid/{suffix}.tgz")
            );
            assert_eq!(picked.size, size);
        }
    }

    #[tokio::test]
    async fn download_stage_fetches_each_file_once_then_verifies_offline() {
        check_download_stage(ExistingStage::None).await;
    }

    #[tokio::test]
    async fn download_stage_repairs_missing_signature_only_on_explicit_download() {
        check_download_stage(ExistingStage::MissingSignature).await;
    }

    #[tokio::test]
    async fn download_stage_cached_recheck_publishes_terminal_state() {
        check_download_stage(ExistingStage::Complete).await;
    }

    enum ExistingStage {
        None,
        MissingSignature,
        Complete,
    }

    async fn check_download_stage(existing: ExistingStage) {
        use axum::{Router, http::StatusCode, routing::get};
        use std::sync::{Arc, Mutex};

        let tag = "v9.9.9";
        let asset = upd::expected_asset_name(tag, std::env::consts::ARCH).unwrap();
        let tarball = build_tarball(
            &[
                ("release/xboard-api", b"API"),
                ("release/xboard-cli", b"CLI"),
            ],
            false,
        );
        let root = tarball.parent().unwrap();
        let mut cfg = test_config(root);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        cfg.engine.api_base_url = format!("http://{}", listener.local_addr().unwrap());
        let signing = SigningKey::from_bytes(&[7; 32]);
        cfg.engine.signing_public_key_hex = hex::encode(signing.verifying_key().to_bytes());
        let bytes = fs::read(&tarball).unwrap();
        let sums = format!("{}  {asset}\n", upd::sha256_hex(&bytes)).into_bytes();
        let sig = signing.sign(&sums).to_bytes().to_vec();
        let stage = cfg.staged_dir(tag);
        let complete = matches!(existing, ExistingStage::Complete);
        if !matches!(existing, ExistingStage::None) {
            fs::create_dir_all(&stage).unwrap();
            fs::write(stage.join(&asset), &bytes).unwrap();
            fs::write(stage.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
            fs::write(stage.join(upd::SHA256SUMS_NAME), &sums).unwrap();
            if complete {
                fs::write(stage.join(upd::SHA256SUMS_SIG_NAME), &sig).unwrap();
            } else {
                assert!(matches!(
                    resolve_staged(&cfg, Some(tag)).await,
                    Err(ApplyError::Engine(upd::UpdateError::MissingChecksumFiles))
                ));
            }
        }

        let files = HashMap::from([
            (asset.clone(), bytes),
            (upd::SHA256SUMS_NAME.to_owned(), sums),
            (upd::SHA256SUMS_SIG_NAME.to_owned(), sig),
        ]);
        let assets = files
            .iter()
            .map(|(name, body)| {
                serde_json::json!({
                    "name": name, "size": body.len(),
                    "browser_download_url": format!("{}/{name}", cfg.engine.api_base_url),
                })
            })
            .collect::<Vec<_>>();
        let list = axum::Json(serde_json::json!([{"tag_name":tag,"assets":assets}]));
        let remaining = Arc::new(Mutex::new(files));
        let responses = remaining.clone();
        let router = Router::new()
            .route(
                "/repos/emmaforge/rust-xboard/releases",
                get(move || async move { list }),
            )
            .route(
                "/{name}",
                get(
                    move |axum::extract::Path(name): axum::extract::Path<String>| {
                        let file = responses.lock().unwrap().remove(&name);
                        async move { file.ok_or(StatusCode::SERVICE_UNAVAILABLE) }
                    },
                ),
            );
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
        if matches!(existing, ExistingStage::MissingSignature) {
            assert!(matches!(
                resolve_staged(&cfg, None).await,
                Err(ApplyError::Engine(upd::UpdateError::MissingChecksumFiles))
            ));
            assert_eq!(remaining.lock().unwrap().len(), 3);
        }
        let staged = download_and_stage(&cfg, Some(tag)).await.unwrap();
        assert_eq!(
            remaining.lock().unwrap().len(),
            if complete { 3 } else { 0 }
        );
        assert_eq!(upd::read_staged_manifest(&stage).unwrap(), staged);
        let record = upd::read_update_state(cfg.update_dir()).unwrap().unwrap();
        assert_eq!(record.state, upd::UpdateState::Staged, "{record:?}");
        assert_eq!(record.tag.as_deref(), Some(tag));
        let lock_path = cfg.update_dir().join(upd::LOCK_FILE_NAME);
        assert!(!lock_path.exists());
        if complete {
            // Existing but invalid metadata must fail without replacing the bundle.
            let path = stage.join(upd::SHA256SUMS_SIG_NAME);
            let saved = fs::read(&path).unwrap();
            fs::write(&path, [0; 64]).unwrap();
            assert!(matches!(
                download_and_stage(&cfg, Some(tag)).await,
                Err(ApplyError::Engine(upd::UpdateError::SignatureInvalid))
            ));
            assert_eq!(remaining.lock().unwrap().len(), 3);
            assert_eq!(
                upd::read_update_state(cfg.update_dir())
                    .unwrap()
                    .unwrap()
                    .state,
                upd::UpdateState::Failed
            );
            fs::write(path, saved).unwrap();
        }
        // Resolving the latest release during apply keeps its outer lock and progress.
        let outer = upd::acquire_update_lock(cfg.update_dir()).unwrap();
        assert_eq!(
            resolve_staged(&cfg, None).await.unwrap().sha256,
            staged.sha256
        );
        assert!(lock_path.exists());
        assert_eq!(
            upd::read_update_state(cfg.update_dir())
                .unwrap()
                .unwrap()
                .state,
            upd::UpdateState::Applying
        );
        fs::write(&staged.binaries[0], b"stale").unwrap();
        tasks.shutdown().await;
        let offline = resolve_staged(&cfg, Some(tag)).await.unwrap();
        assert_eq!(fs::read(&offline.binaries[0]).unwrap(), b"API");
        assert_eq!(fs::read(&offline.binaries[1]).unwrap(), b"CLI");
        fs::write(stage.join(&asset), b"changed").unwrap();
        assert!(matches!(
            resolve_staged(&cfg, Some(tag)).await,
            Err(ApplyError::Engine(upd::UpdateError::HashMismatch { .. }))
        ));
        drop(outer);
        assert!(!lock_path.exists());
        fs::remove_dir_all(root).unwrap();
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
        // M61: pidfile pid must look like xboard-api in cmdline.
        let mut child = Command::new("bash")
            .args(["-c", "exec -a xboard-api sleep 30"])
            .spawn()
            .unwrap();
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
                    r#"{"status":"ok","data":{"version":"0.2.0"}}"#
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
            target_moved_aside: false,
            is_dir: false,
            swap_started_round16: false,
            invert_started_round16: false,
        };
        fs::write(&fresh.target, b"NEW-ONLY").unwrap();
        invert_swap_step(&fresh).unwrap();
        assert!(!fresh.target.exists());
    }

    #[test]
    fn swap_persist_failure_aborts_invertible_round14() {
        // Round-16 shape (F16-P1-2 evidence order): persist calls
        // are swap-started(1) -> moved-aside(2) -> completed(3).
        // Fail 1st: tree untouched. Fail 2nd: moved-aside +
        // invertible, staged not landed. Fail 3rd: completed +
        // invertible, error surfaced for caller rollback.
        for fail_at in [1usize, 2, 3] {
            let root = tmpdir(&format!("swap-persist-fail-{fail_at}"));
            let cfg = test_config(&root);
            make_fake_install(&root, &cfg);
            let payload = make_fake_payload(&root);
            let backup_dir = root.join("backup");
            let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
            let mut calls = 0usize;
            let mut persist = |_: &SwapStepRecord| {
                calls += 1;
                if calls >= fail_at {
                    Err(ApplyError::SwapFailed("No space left on device".into()))
                } else {
                    Ok(())
                }
            };
            let err = execute_swap_step_persisted(&mut steps[0], &mut persist).unwrap_err();
            assert!(steps[0].swap_started_round16, "fail_at={fail_at}");
            match fail_at {
                1 => {
                    assert!(err.to_string().contains("swap-started"), "{err}");
                    assert!(!steps[0].target_moved_aside && !steps[0].invertible());
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"OLD-API",
                        "tree untouched when intent persist fails"
                    );
                }
                2 => {
                    assert!(err.to_string().contains("moving"), "{err}");
                    assert!(steps[0].target_moved_aside && steps[0].invertible());
                    assert!(!steps[0].completed);
                    assert!(!cfg.bin_dir.join("xboard-api").exists());
                    invert_swap_step(&steps[0]).unwrap();
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"OLD-API"
                    );
                }
                _ => {
                    assert!(err.to_string().contains("persist apply state"), "{err}");
                    assert!(steps[0].completed && steps[0].invertible());
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"NEW-API"
                    );
                    invert_swap_step(&steps[0]).unwrap();
                    assert_eq!(
                        fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                        b"OLD-API"
                    );
                }
            }
        }
    }

    #[test]
    fn unit_show_parse_round14() {
        let state = parse_unit_show_round14(
            "ActiveState=failed\nSubState=failed\nResult=start-limit-hit\nJob=12345\n",
        );
        assert_eq!(state.active_state, "failed");
        assert_eq!(state.result, "start-limit-hit");
        assert_eq!(state.job, "12345");
        let idle = parse_unit_show_round14("ActiveState=active\nSubState=running\nJob=\n");
        assert_eq!(idle.job, "");
    }

    #[test]
    fn manual_rollback_promotes_failed_unrecorded_steps_round14() {
        // F14-P1-1 third leg: Failed record, all steps
        // completed=false (save lost), backup usable -> manual
        // rollback is allowed after promotion; Applied none-done
        // still refuses.
        let root = tmpdir("rollback-promote");
        let cfg = test_config(&root);
        let (steps, _backup_dir) = one_completed_step(&root, &cfg);
        let mut state = ApplyStateFile::new(upd::UpdateState::Failed, "0.2.0".to_string());
        state.swap_steps = vec![SwapStepRecord {
            completed: false,
            target_moved_aside: false,
            ..steps[0].clone()
        }];
        assert!(rollback_preconditions(&state).is_err());
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 1);
        assert!(rollback_preconditions(&state).is_ok());
        // Applied records never promote.
        let mut applied = ApplyStateFile::new(upd::UpdateState::Applied, "0.2.0".to_string());
        applied.swap_steps = vec![SwapStepRecord {
            completed: false,
            target_moved_aside: false,
            ..steps[0].clone()
        }];
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut applied), 0);
        assert!(rollback_preconditions(&applied).is_err());
    }

    #[test]
    fn manual_rollback_promotes_applying_unrecorded_round15() {
        // F15-P1-1 shape 1: power loss, state stuck Applying,
        // all steps unrecorded, target missing, backup holds old.
        let root = tmpdir("rollback-promote-applying");
        let cfg = test_config(&root);
        let (steps, _b) = one_completed_step(&root, &cfg);
        // steps[0] executed: target=NEW, backup=OLD. Simulate
        // moved-aside-unrecorded: remove target.
        fs::remove_file(cfg.bin_dir.join("xboard-api")).unwrap();
        let mut state = ApplyStateFile::new(upd::UpdateState::Applying, "0.2.0".to_string());
        state.swap_steps = vec![SwapStepRecord {
            completed: false,
            target_moved_aside: false,
            ..steps[0].clone()
        }];
        assert!(rollback_preconditions(&state).is_err());
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 1);
        assert!(
            state.migrations_may_have_applied,
            "promote sets migrations flag"
        );
        assert!(rollback_preconditions(&state).is_ok());
        invert_swap_step(&state.swap_steps[0]).unwrap();
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );

        // Shape 2: partial recorded + unrecorded remainder.
        let root2 = tmpdir("rollback-promote-partial");
        let cfg2 = test_config(&root2);
        make_fake_install(&root2, &cfg2);
        let payload2 = make_fake_payload(&root2);
        let backup2 = root2.join("backup");
        let mut steps2 = build_swap_plan(&cfg2, &payload2, &backup2).unwrap();
        execute_swap_step(&mut steps2[0]).unwrap(); // recorded completed
        execute_swap_step(&mut steps2[1]).unwrap();
        steps2[1].completed = false; // record lost
        steps2[1].target_moved_aside = false;
        let mut state2 = ApplyStateFile::new(upd::UpdateState::Applying, "0.2.0".to_string());
        state2.swap_steps = steps2[..2].to_vec();
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state2), 1);
        assert!(state2.migrations_may_have_applied);
        for step in state2.swap_steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg2.bin_dir.join("xboard-api")).unwrap(),
            b"OLD-API"
        );
        assert_eq!(
            fs::read(cfg2.bin_dir.join("xboard-cli")).unwrap(),
            b"OLD-CLI"
        );
    }

    #[test]
    fn promote_rejects_empty_dist_backup_round15() {
        let root = tmpdir("promote-empty-dist");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        let payload = make_fake_payload(&root);
        let backup_dir = root.join("backup");
        let steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        let dist_step = steps
            .iter()
            .find(|s| s.target.ends_with("web-user/dist"))
            .unwrap()
            .clone();
        let backup = dist_step.backup.clone().unwrap();
        fs::create_dir_all(&backup).unwrap(); // empty dist backup
        let mut state = ApplyStateFile::new(upd::UpdateState::Applying, "0.2.0".to_string());
        state.swap_steps = vec![dist_step];
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 0);
        assert!(!state.migrations_may_have_applied);
    }

    #[test]
    fn swap_plan_rejects_empty_optional_entries_round15() {
        // F15-P2-2: empty backup.sh / empty deploy/host fail plan.
        for break_what in ["backup-sh", "deploy-host"] {
            let root = tmpdir(&format!("swap-empty-optional-{break_what}"));
            let cfg = test_config(&root);
            make_fake_install(&root, &cfg);
            let payload = make_fake_payload(&root);
            let host = payload.join("deploy/host");
            fs::create_dir_all(&host).unwrap();
            for unit in [
                "xboard-api.service",
                "xboard-migrate.service",
                "xboard-backup.service",
                "xboard-backup.timer",
                "xboard-backup-failure.service",
            ] {
                fs::write(
                    host.join(unit),
                    b"[Unit]\nExecStart=/bin/true\nOnCalendar=daily\nxboard-backup\n",
                )
                .unwrap();
            }
            fs::write(host.join("xboard-backup.sh"), b"#!/bin/sh\npg_dump x\n").unwrap();
            match break_what {
                "backup-sh" => fs::write(host.join("xboard-backup.sh"), b"").unwrap(),
                _ => fs::remove_file(host.join("xboard-backup.timer")).unwrap(),
            }
            let backup_dir = root.join("backup");
            assert!(
                build_swap_plan(&cfg, &payload, &backup_dir).is_err(),
                "{break_what}"
            );
        }
    }

    #[test]
    fn unit_drift_roots_dropin_masked_round15() {
        let root = tmpdir("unit-drift-roots");
        let mut cfg = test_config(&root);
        cfg.restart = RestartStrategy::Systemd;
        let host = cfg.install_root.join("deploy/host");
        fs::create_dir_all(&host).unwrap();
        for unit in [
            "xboard-api.service",
            "xboard-migrate.service",
            "xboard-backup.service",
            "xboard-backup.timer",
            "xboard-backup-failure.service",
        ] {
            fs::write(
                host.join(unit),
                b"[Unit]\nExecStart=/bin/true\nOnCalendar=daily\nxboard-backup\n",
            )
            .unwrap();
        }
        let etc = root.join("etc");
        let run = root.join("run");
        fs::create_dir_all(etc.join("xboard-api.service.d")).unwrap();
        fs::create_dir_all(&run).unwrap();
        for unit in [
            "xboard-api.service",
            "xboard-migrate.service",
            "xboard-backup.service",
            "xboard-backup.timer",
            "xboard-backup-failure.service",
        ] {
            fs::write(
                etc.join(unit),
                b"[Unit]\nExecStart=/bin/true\nOnCalendar=daily\nxboard-backup\n",
            )
            .unwrap();
        }
        fs::write(
            etc.join("xboard-api.service.d/override.conf"),
            b"[Service]\nExecStart=/bin/true\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", run.join("xboard-backup.timer")).unwrap();
        let drift = systemd_units_drift_in_roots_round15(&cfg, &[etc, run]);
        assert!(
            drift.iter().any(|d| d.contains("drop-in present")),
            "{drift:?}"
        );
        assert!(drift.iter().any(|d| d.contains("masked")), "{drift:?}");
    }

    #[test]
    fn probe_timeout_round15() {
        let mut cmd = Command::new("sleep");
        cmd.arg("5");
        let start = Instant::now();
        let (ok, _out, err) =
            upd::run_probe_timeout_round15(cmd, Duration::from_millis(300)).unwrap();
        assert!(!ok && err.contains("timed out"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn terminal_save_failure_downgraded_round15() {
        // Save to a path whose parent is a file: must warn, not panic/Err.
        let root = tmpdir("terminal-save");
        let blocker = root.join("blocker");
        fs::write(&blocker, b"x").unwrap();
        let state = ApplyStateFile::new(upd::UpdateState::Applied, "0.2.0".to_string());
        save_state_terminal_round15(&state, &blocker.join("apply.json"), "apply");
    }

    #[test]
    fn swap_plan_rejects_empty_dist_and_migrations_round14() {
        // F14-P2-3: empty dist / empty migrations / zero binary
        // fail the plan before any rename.
        for break_what in ["dist", "migrations", "binary"] {
            let root = tmpdir(&format!("swap-empty-{break_what}"));
            let cfg = test_config(&root);
            make_fake_install(&root, &cfg);
            let payload = make_fake_payload(&root);
            match break_what {
                "dist" => {
                    fs::remove_file(payload.join("web-user/dist/index.html")).unwrap();
                }
                "migrations" => {
                    fs::remove_file(payload.join("migrations/0002.sql")).unwrap();
                }
                _ => {
                    fs::write(payload.join("xboard-api"), b"").unwrap();
                }
            }
            let backup_dir = root.join("backup");
            assert!(
                build_swap_plan(&cfg, &payload, &backup_dir).is_err(),
                "{break_what}"
            );
            assert_eq!(
                fs::read(cfg.bin_dir.join("xboard-api")).unwrap(),
                b"OLD-API"
            );
        }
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
        restore_version_marker(&cfg, &state).unwrap();
        assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"0.2.0");

        // Fallback when the snapshot has no marker: the pre-apply version
        // recorded in the state file wins (so the entrypoint still sees
        // the right version instead of no marker at all).
        fs::remove_file(backup_dir.join("bin").join(".version")).unwrap();
        write_version_marker(&cfg.bin_dir, "0.3.0").unwrap();
        restore_version_marker(&cfg, &state).unwrap();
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
            target_moved_aside: false,
            is_dir: false,
            swap_started_round16: false,
            invert_started_round16: false,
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
        let mut child = Command::new("bash")
            .args(["-c", "exec -a xboard-api sleep 30"])
            .spawn()
            .unwrap();
        fs::write(&cfg.pid_file, format!("{}", child.id())).unwrap();
        // Let bash exec sleep so cmdline carries xboard-api (M61).
        for _ in 0..50 {
            if pid_is_xboard_api(child.id()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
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
        assert!(pause_supervisor_for_restore(&cfg).unwrap());
        assert!(supervisor_pause_marker(&cfg).exists());
        resume_supervisor(&cfg);
        assert!(!supervisor_pause_marker(&cfg).exists());

        cfg.restart = RestartStrategy::Direct;
        assert!(!pause_supervisor_for_restore(&cfg).unwrap());
        assert!(!supervisor_pause_marker(&cfg).exists());
    }

    #[cfg(unix)]
    #[test]
    fn docker_pause_failure_does_not_stop_api_or_restore_database() {
        use std::os::unix::fs::PermissionsExt;

        struct FakeApi(std::process::Child);
        impl Drop for FakeApi {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let root = tmpdir("docker-pause-write-failure");
        let mut cfg = test_config(&root);
        cfg.restart = RestartStrategy::Docker;
        fs::create_dir_all(&cfg.bin_dir).unwrap();
        fs::create_dir_all(cfg.update_dir()).unwrap();
        fs::create_dir_all(cfg.pid_file.parent().unwrap()).unwrap();
        // A directory at the marker path deterministically rejects the write, even as root.
        fs::create_dir(supervisor_pause_marker(&cfg)).unwrap();
        let api = FakeApi(
            Command::new("/bin/bash")
                .args(["-c", "exec -a xboard-api sleep 30"])
                .spawn()
                .unwrap(),
        );
        fs::write(&cfg.pid_file, api.0.id().to_string()).unwrap();
        for _ in 0..50 {
            if pid_is_xboard_api(api.0.id()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            pid_is_xboard_api(api.0.id()),
            "fake API did not become ready"
        );

        let tools = root.join("tools");
        fs::create_dir(&tools).unwrap();
        let called = root.join("pg-restore.called");
        let restore = tools.join("pg_restore");
        // Never contacts PostgreSQL. The pidfile sentinel also prevents a broken implementation
        // from waiting for a Docker supervisor that this local fixture deliberately does not run.
        fs::write(
            &restore,
            "#!/bin/sh\nprintf invoked > \"$XBOARD_TEST_RESTORE_CALLED\"\nprintf 1 > \"$XBOARD_TEST_API_PIDFILE\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&restore, fs::Permissions::from_mode(0o755)).unwrap();
        let mut state = round16_state(Vec::new());
        let dump = root.join("backup.dump");
        fs::write(&dump, b"local substitute only").unwrap();
        state.pg_backup = Some(dump);
        temp_env::with_vars(
            [
                ("XBOARD_SYSTEM_BIN_DIR", Some(tools.to_str().unwrap())),
                ("XBOARD_TEST_RESTORE_CALLED", Some(called.to_str().unwrap())),
                (
                    "XBOARD_TEST_API_PIDFILE",
                    Some(cfg.pid_file.to_str().unwrap()),
                ),
                (
                    "MIGRATION_DATABASE_URL",
                    Some("postgresql://local@127.0.0.1:1/unused"),
                ),
            ],
            || round16_block_on(rollback_swap_steps(&cfg, &[], true, &mut state)),
        );
        let api_still_running = pid_alive(api.0.id());
        drop(api);
        assert!(
            api_still_running,
            "pause write failure must not stop the running API"
        );
        assert!(
            !called.exists(),
            "pause write failure must not invoke pg_restore"
        );
        assert_eq!(state.state, upd::UpdateState::Failed);
        assert!(
            state.error.as_deref().unwrap_or_default().contains("pause"),
            "pause failure must remain visible: {:?}",
            state.error
        );
        let _ = fs::remove_dir_all(root);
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
        // With no explicit strategy, only the Docker marker affects the default.
        let expected = if Path::new("/.dockerenv").exists() {
            RestartStrategy::Docker
        } else {
            RestartStrategy::Direct
        };
        temp_env::with_vars([("UPDATE_RESTART_STRATEGY", None::<&str>)], || {
            assert_eq!(RestartStrategy::from_env(), expected);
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
        temp_env::with_vars(
            [("XBOARD_SYSTEM_BIN_DIR", Some(bin.to_str().unwrap()))],
            || {
                let cfg = systemd_config(&root);
                stop_api(&cfg).unwrap();
                restart_api(&cfg).unwrap();
                let logged = fs::read_to_string(&log).unwrap();
                assert!(
                    logged.contains("stop -- xboard-api"),
                    "expected `systemctl stop -- xboard-api`, log was:\n{logged}"
                );
                assert!(
                    logged.contains("restart -- xboard-api"),
                    "expected `systemctl restart -- xboard-api`, log was:\n{logged}"
                );
                // Staging F1: reset-failed (api + migrate) precedes restart.
                let reset_at = logged.find("reset-failed -- xboard-api").unwrap();
                let restart_at = logged.find("restart -- xboard-api").unwrap();
                assert!(reset_at < restart_at, "log was:\n{logged}");
                assert!(logged.contains("reset-failed -- xboard-migrate.service"));
                // The supervisor pause is Docker-only: nothing is paused on a
                // systemd host (systemd does not relaunch a stopped unit).
                assert!(!pause_supervisor_for_restore(&cfg).unwrap());
            },
        );
    }

    #[test]
    fn systemd_failures_are_surfaced_not_swallowed() {
        let root = tmpdir("systemd-stub-fail");
        let bin = root.join("stubbin");
        let log = root.join("systemctl.log");
        stub_systemctl(&bin, &log, 1);
        temp_env::with_vars(
            [("XBOARD_SYSTEM_BIN_DIR", Some(bin.to_str().unwrap()))],
            || {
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
            },
        );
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
    fn swap_with_overlapping_optional_deploy_entries() {
        // Staging round-6 F2: bundle carries deploy/host AND
        // deploy/host/xboard-backup.sh (nested source). Swap must
        // install both, keep the template copy, and invert cleanly.
        let root = tmpdir("swap-overlap");
        let cfg = test_config(&root);
        make_fake_install(&root, &cfg);
        fs::create_dir_all(cfg.install_root.join("deploy").join("host")).unwrap();
        fs::write(
            cfg.install_root.join("deploy/host/xboard-backup.sh"),
            b"#!/bin/sh\npg_dump OLD-BACKUP\n",
        )
        .unwrap();
        fs::write(
            cfg.bin_dir.join("xboard-backup.sh"),
            b"#!/bin/sh\npg_dump OLD-BIN-BACKUP\n",
        )
        .unwrap();
        for unit in [
            "xboard-api.service",
            "xboard-migrate.service",
            "xboard-backup.service",
            "xboard-backup.timer",
            "xboard-backup-failure.service",
        ] {
            fs::write(
                cfg.install_root.join("deploy/host").join(unit),
                b"[Unit]\nExecStart=/bin/true\nOnCalendar=daily\nxboard-backup\n",
            )
            .unwrap();
        }
        let payload = make_fake_payload(&root);
        fs::create_dir_all(payload.join("deploy").join("host")).unwrap();
        fs::write(
            payload.join("deploy/host/xboard-backup.sh"),
            b"#!/bin/sh\npg_dump NEW-BACKUP\n",
        )
        .unwrap();
        fs::write(payload.join("deploy/host/install.sh"), b"NEW-INSTALL").unwrap();
        // F15-P2-2 content floor: five unit templates present.
        for unit in [
            "xboard-api.service",
            "xboard-migrate.service",
            "xboard-backup.service",
            "xboard-backup.timer",
            "xboard-backup-failure.service",
        ] {
            fs::write(
                payload.join("deploy/host").join(unit),
                b"[Unit]\nExecStart=/bin/true\nOnCalendar=daily\nxboard-backup\n",
            )
            .unwrap();
        }
        let backup_dir = root.join("backup");
        let mut steps = build_swap_plan(&cfg, &payload, &backup_dir).unwrap();
        assert_eq!(steps.len(), 7);
        for step in steps.iter_mut() {
            execute_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-backup.sh")).unwrap(),
            b"#!/bin/sh\npg_dump NEW-BACKUP\n"
        );
        assert_eq!(
            fs::read(cfg.install_root.join("deploy/host/xboard-backup.sh")).unwrap(),
            b"#!/bin/sh\npg_dump NEW-BACKUP\n",
            "template tree keeps its copy"
        );
        for step in steps.iter().rev() {
            invert_swap_step(step).unwrap();
        }
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-backup.sh")).unwrap(),
            b"#!/bin/sh\npg_dump OLD-BIN-BACKUP\n"
        );
        assert_eq!(
            fs::read(cfg.install_root.join("deploy/host/xboard-backup.sh")).unwrap(),
            b"#!/bin/sh\npg_dump OLD-BACKUP\n"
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
        // temp_env is sync-only, so (repo precedent) build a throwaway
        // current-thread runtime inside it for the async rollback.
        temp_env::with_vars(
            [("XBOARD_SYSTEM_BIN_DIR", Some(bin.to_str().unwrap()))],
            || {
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

                    // Round-3 P0-3 regression shape: MANUAL rollback
                    // after a successful apply — current_version was
                    // already advanced to the target (0.3.0), the
                    // health stub answers as the OLD binary (0.2.0).
                    // Gating on current_version could never pass.
                    let mut state =
                        ApplyStateFile::new(upd::UpdateState::Applied, "0.3.0".to_string());
                    state.previous_version = Some("0.2.0".to_string());
                    state.target_tag = Some("v0.3.0".to_string());
                    state.backup_dir = Some(backup_dir.clone());
                    state.swap_steps = steps.clone();
                    rollback_swap_steps(&cfg, &steps, false, &mut state).await;
                    assert_eq!(state.state, upd::UpdateState::RolledBack);
                    assert_eq!(state.current_version, "0.2.0");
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
                        logged.contains("restart -- xboard-api"),
                        "rollback must restart via systemctl, log was:\n{logged}"
                    );
                    assert!(
                        !logged.contains("stop -- xboard-api"),
                        "rollback without --restore-db must not stop the API, log was:\n{logged}"
                    );
                });
            },
        );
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

    #[test]
    fn pin_previous_version_uses_running_binary_not_stale_state() {
        // install.sh upgraded binaries 0.3.9 -> 0.3.10 without touching
        // apply.json; the next self-update must pin 0.3.10.
        let mut state = ApplyStateFile::new(upd::UpdateState::Applied, "0.3.9".to_string());
        pin_previous_version(&mut state, "0.3.10");
        assert_eq!(state.previous_version.as_deref(), Some("0.3.10"));
        assert_eq!(state.current_version, "0.3.10");
    }

    // ---- Round-16 regression tests -------------------------------------

    fn round16_step(
        staged: PathBuf,
        target: PathBuf,
        backup: Option<PathBuf>,
        completed: bool,
        is_dir: bool,
    ) -> SwapStepRecord {
        SwapStepRecord {
            staged,
            target,
            backup,
            completed,
            target_moved_aside: false,
            is_dir,
            swap_started_round16: false,
            invert_started_round16: false,
        }
    }

    fn round16_state(steps: Vec<SwapStepRecord>) -> ApplyStateFile {
        let mut state = ApplyStateFile::new(upd::UpdateState::Applied, "0.3.0".to_string());
        state.previous_version = Some("0.2.0".to_string());
        state.target_tag = Some("v0.3.0".to_string());
        state.swap_steps = steps;
        state
    }

    fn round16_cfg(root: &Path) -> UpdateCliConfig {
        let (port, _h) = spawn_health_stub(vec![200]);
        // Leak the stub thread handle intentionally: it serves for
        // the whole test process on its own port.
        std::mem::forget(_h);
        let mut cfg = test_config(root);
        cfg.app_port = port;
        cfg.health_timeout_secs = 5;
        cfg.health_required_consecutive = 1;
        fs::create_dir_all(&cfg.bin_dir).unwrap();
        fs::create_dir_all(cfg.update_dir()).unwrap();
        fs::create_dir_all(&cfg.install_root).unwrap();
        // Direct restart spawns bin/xboard-api; a sleep script
        // stands in for the old binary (health comes from stub).
        let api = cfg.bin_dir.join("xboard-api");
        fs::write(&api, "#!/bin/sh\nexec sleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&api, fs::Permissions::from_mode(0o755)).unwrap();
        }
        cfg
    }

    fn round16_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn round16_preplan_failure_retains_previous_record() {
        // F16-P1-1 (table A1/A2/A3): a new apply that fails
        // before plan commit must not destroy the previous
        // rollback record; the shared mirror reports the failed
        // attempt with the ATTEMPT tag.
        let root = tmpdir("round16-preplan");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup").join("v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        let target = cfg.bin_dir.join("xboard-cli");
        fs::write(&target, b"NEW-CLI").unwrap();
        let backup = backup_dir.join("xboard-cli");
        fs::write(&backup, b"OLD-CLI").unwrap();
        let mut previous = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            target,
            Some(backup),
            true,
            false,
        )]);
        previous.backup_dir = Some(backup_dir);
        previous.save(&cfg.apply_state_path()).unwrap();
        // Tampered staged bundle: verification fails pre-plan,
        // no network involved.
        let staged = cfg.update_dir().join("v9.9.9");
        fs::create_dir_all(&staged).unwrap();
        let asset = upd::expected_asset_name("v9.9.9", std::env::consts::ARCH).unwrap();
        fs::write(staged.join(&asset), b"tampered").unwrap();
        fs::write(staged.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            let res = round16_block_on(apply_update(&cfg, Some("v9.9.9"), false));
            assert!(res.is_err(), "tampered staged bundle must fail");
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "Applied");
        assert_eq!(loaded.target_tag.as_deref(), Some("v0.3.0"));
        assert_eq!(loaded.swap_steps.len(), 1);
        assert!(loaded.swap_steps[0].completed, "old steps retained");
        assert!(loaded.pending_target_tag.is_none());
        assert!(
            loaded
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("previous rollback record retained"),
            "{:?}",
            loaded.error
        );
        assert!(
            cfg.update_dir().join("apply-v0.3.0.json").exists(),
            "previous record archived"
        );
        let shared = upd::read_update_state(cfg.update_dir())
            .unwrap()
            .expect("shared state written");
        assert_eq!(format!("{:?}", shared.state), "Failed");
        assert_eq!(
            shared.tag.as_deref(),
            Some("v9.9.9"),
            "attempt tag mirrored"
        );
    }

    #[test]
    fn round16_corrupt_record_refused_and_archive_consumer() {
        // R12 + F16-P1-1 archive consumer: corrupt live record is
        // refused for mutation; newest usable archive is found.
        let root = tmpdir("round16-corrupt");
        let cfg = round16_cfg(&root);
        assert!(ApplyStateFile::load_for_mutation_round16(&cfg.apply_state_path()).is_ok());
        fs::write(cfg.apply_state_path(), b"{not json").unwrap();
        assert!(ApplyStateFile::load_for_mutation_round16(&cfg.apply_state_path()).is_err());
        // Archive with a usable completed step.
        let backup = cfg.update_dir().join("backup/v0.3.0/bin/xboard-cli");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"OLD-CLI").unwrap();
        let target = cfg.bin_dir.join("xboard-cli");
        fs::write(&target, b"NEW-CLI").unwrap();
        let archived = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            target,
            Some(backup),
            true,
            false,
        )]);
        archived
            .save(&cfg.update_dir().join("apply-v0.3.0.json"))
            .unwrap();
        let (path, found) = newest_usable_archive_round16(&cfg).expect("archive usable");
        assert!(path.ends_with("apply-v0.3.0.json"));
        assert_eq!(found.target_tag.as_deref(), Some("v0.3.0"));
        // Archive never overwrites an existing archive.
        let root2 = tmpdir("round16-archive-no-overwrite");
        let cfg2 = round16_cfg(&root2);
        let mut live = round16_state(vec![round16_step(
            cfg2.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg2.bin_dir.join("xboard-cli"),
            Some(cfg2.update_dir().join("backup/v0.3.0/xboard-cli")),
            true,
            false,
        )]);
        live.backup_dir = Some(cfg2.update_dir().join("backup/v0.3.0"));
        live.save(&cfg2.apply_state_path()).unwrap();
        let first = archive_previous_apply_record(&cfg2).unwrap().unwrap();
        let first_bytes = fs::read(&first).unwrap();
        match archive_previous_apply_record(&cfg2) {
            Ok(Some(second)) => assert_ne!(second, first),
            Ok(None) => panic!("second archive must not vanish"),
            Err(_) => {} // refusing to overwrite is also correct
        }
        assert_eq!(fs::read(&first).unwrap(), first_bytes, "archive untouched");
    }

    #[test]
    fn round16_prune_protect_set_keeps_archived_backups() {
        let root = tmpdir("round16-prune-protect");
        let update = root.join("updates");
        let mut dirs = Vec::new();
        for name in ["a", "b", "c", "d"] {
            let d = update.join("backup").join(name);
            fs::create_dir_all(&d).unwrap();
            dirs.push(d);
        }
        let removed =
            prune_old_backups_protect_many_round16(&update, 0, &[&dirs[1], &dirs[2]]).unwrap();
        assert_eq!(removed, 2);
        assert!(!dirs[0].exists() && dirs[1].exists() && dirs[2].exists() && !dirs[3].exists());
    }

    #[test]
    fn round16_partial_invert_blocks_pg_and_marker_side_effects() {
        // F16-P1-3 (table R3/R4): one step inverts, the next
        // fails -> pg_restore must NOT run, acceptance marker
        // must NOT clear, .env must NOT be restored.
        let root = tmpdir("round16-partial-invert");
        let cfg = round16_cfg(&root);
        // Marker present (accepting).
        let marker = cfg.migrate_allow_unknown_path();
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "MIGRATION_ALLOW_UNKNOWN_APPLIED=1\n").unwrap();
        // .env: live NEW, snapshot OLD.
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        // idx1 (inverted first): xboard-cli NEW -> OLD.
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        // idx0 (fails): target parent is a regular file.
        let blocker = cfg.install_root.join("blocker");
        fs::write(&blocker, b"file").unwrap();
        let fail_backup = backup_dir.join("fail.txt");
        fs::write(&fail_backup, b"OLD0").unwrap();
        let steps = vec![
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/fail.txt"),
                blocker.join("fail.txt"),
                Some(fail_backup),
                true,
                false,
            ),
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
                cli_target.clone(),
                Some(cli_backup),
                true,
                false,
            ),
        ];
        let mut state = round16_state(steps);
        state.backup_dir = Some(backup_dir);
        state.pg_backup = Some(cfg.update_dir().join("backup/v0.3.0/db-backup.dump"));
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        let steps_clone = state.swap_steps.clone();
        round16_block_on(rollback_swap_steps(&cfg, &steps_clone, true, &mut state));
        assert_eq!(format!("{:?}", state.state), "Failed");
        let err = state.error.clone().unwrap_or_default();
        assert!(
            !err.contains("PG restore requested"),
            "pg must not run: {err}"
        );
        assert_ne!(state.pg_restored, Some(true));
        assert!(marker.exists(), "marker must not clear on partial invert");
        assert_eq!(
            fs::read(cfg.install_root.join(".env")).unwrap(),
            b"NEW-ENV",
            ".env restore gated on full invert"
        );
        assert_eq!(
            fs::read(&cli_target).unwrap(),
            b"OLD-CLI",
            "first step inverted"
        );
    }

    #[test]
    fn round16_already_inverted_retry_finishes_and_cleans_trash() {
        // F16-P1-2 (table I2/I6): consumption save lost after a
        // step inverted; retry skips it, cleans trash, finishes.
        let root = tmpdir("round16-already-inverted");
        let cfg = round16_cfg(&root);
        let a_target = cfg.install_root.join("a.txt");
        fs::write(&a_target, b"NEW-A").unwrap();
        let a_backup = cfg.update_dir().join("backup/v0.3.0/a.txt");
        fs::create_dir_all(a_backup.parent().unwrap()).unwrap();
        fs::write(&a_backup, b"OLD-A").unwrap();
        let b_target = cfg.install_root.join("b.txt");
        fs::write(&b_target, b"OLD-B").unwrap();
        let b_trash = b_target.with_extension("rollback-trash");
        fs::write(&b_trash, b"NEW-B").unwrap();
        let mut b_step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/b.txt"),
            b_target.clone(),
            Some(cfg.update_dir().join("backup/v0.3.0/b.txt")), // consumed
            true,
            false,
        );
        b_step.invert_started_round16 = true;
        let steps = vec![
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/a.txt"),
                a_target.clone(),
                Some(a_backup),
                true,
                false,
            ),
            b_step,
        ];
        let mut state = round16_state(steps);
        state.save(&cfg.apply_state_path()).unwrap();
        assert!(
            rollback_preconditions(&state).is_ok(),
            "already-inverted not refused"
        );
        let steps_clone = state.swap_steps.clone();
        round16_block_on(rollback_swap_steps(&cfg, &steps_clone, false, &mut state));
        assert_eq!(
            format!("{:?}", state.state),
            "RolledBack",
            "{:?}",
            state.error
        );
        assert_eq!(state.rollback_phase_round16.as_deref(), Some("healthy"));
        assert_eq!(fs::read(&a_target).unwrap(), b"OLD-A");
        assert_eq!(fs::read(&b_target).unwrap(), b"OLD-B");
        assert!(!b_trash.exists(), "trash cleaned on retry");
    }

    #[test]
    fn round16_finishable_phase_and_pg_restored_not_rerun() {
        // R5/R11: phase inverted/pg_restored/healthy with no
        // invertible step is finishable; pg_restored retry does
        // not re-run pg_restore (dump path does not even exist).
        for phase in ["inverted", "pg_restored", "healthy"] {
            let mut state = round16_state(vec![round16_step(
                PathBuf::from("/x/staged"),
                PathBuf::from("/x/target"),
                Some(PathBuf::from("/x/backup")),
                false,
                false,
            )]);
            state.state = upd::UpdateState::Failed;
            state.rollback_phase_round16 = Some(phase.to_string());
            assert!(rollback_preconditions(&state).is_ok(), "phase {phase}");
        }
        let root = tmpdir("round16-pg-restored-retry");
        let cfg = round16_cfg(&root);
        let mut state = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(cfg.update_dir().join("backup/v0.3.0/xboard-cli")),
            false,
            false,
        )]);
        state.state = upd::UpdateState::Failed;
        state.rollback_phase_round16 = Some("pg_restored".to_string());
        state.pg_restored = Some(true);
        state.pg_backup = Some(cfg.update_dir().join("backup/v0.3.0/missing.dump"));
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        let steps_clone = state.swap_steps.clone();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_swap_steps(&cfg, &steps_clone, true, &mut state));
        });
        assert_eq!(
            format!("{:?}", state.state),
            "RolledBack",
            "{:?}",
            state.error
        );
    }

    #[test]
    fn round16_promote_only_on_evidence() {
        // F16-P2-1 (table A7/P3/P4/P5): unstarted and
        // externally-changed steps never promote; landed
        // same-size-different-content dirs do; fresh steps need
        // swap-started evidence; empty-shell backup.sh refused.
        let root = tmpdir("round16-promote-evidence");
        let mk = |name: &str, target_c: &[u8], backup_c: &[u8], staged_c: &[u8]| {
            let dir = root.join(name);
            fs::create_dir_all(&dir).unwrap();
            let (t, b, st) = (dir.join("target"), dir.join("backup"), dir.join("staged"));
            fs::write(&t, target_c).unwrap();
            fs::write(&b, backup_c).unwrap();
            fs::write(&st, staged_c).unwrap();
            round16_step(st, t, Some(b), false, false)
        };
        let mut state = round16_state(vec![
            mk("unstarted", b"OLD", b"OLD", b"NEW"),
            mk("external", b"OTHER", b"OLD", b"NEW"),
        ]);
        state.state = upd::UpdateState::Failed;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 0);
        // Landed dir, same size different content.
        let dir = root.join("landed");
        for (sub, content) in [("target", "NEW!"), ("staged", "NEW!"), ("backup", "OLD!")] {
            let d = dir.join(sub).join("dist");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("index.html"), content).unwrap();
        }
        let mut state = round16_state(vec![round16_step(
            dir.join("staged/dist"),
            dir.join("target/dist"),
            Some(dir.join("backup/dist")),
            false,
            true,
        )]);
        state.state = upd::UpdateState::Applying;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 1);
        // Fresh step: no evidence -> no promote; evidence -> promote.
        let fresh_target = root.join("fresh-target");
        fs::write(&fresh_target, b"NEW").unwrap();
        let mut state = round16_state(vec![round16_step(
            root.join("staged-fresh"),
            fresh_target.clone(),
            None,
            false,
            false,
        )]);
        state.state = upd::UpdateState::Failed;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 0);
        state.swap_steps[0].swap_started_round16 = true;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 1);
        // Empty-shell backup.sh backup refused.
        let shell_dir = root.join("shell");
        fs::create_dir_all(&shell_dir).unwrap();
        let shell_backup = shell_dir.join("backup.sh");
        fs::write(&shell_backup, "#!/bin/sh\nexit 0\n").unwrap();
        let shell_step = round16_step(
            shell_dir.join("staged.sh"),
            shell_dir.join("xboard-backup.sh"),
            Some(shell_backup),
            true,
            false,
        );
        let err = backup_usable(&shell_step).unwrap_err();
        assert!(err.to_string().contains("pg_dump"), "{err}");
    }

    #[test]
    fn round16_completed_missing_backup_refuses_whole_rollback_tree_untouched() {
        // Completed-step missing-backup shape (NOT table A8:
        // round17 F17-P1-2 corrected this -- A8 is the
        // uncompleted swap_started snapshot-delete window,
        // covered by round17_a8_*_delete_* below). Here both
        // steps are completed=true and one backup is missing:
        // whole rollback refused before any move.
        let root = tmpdir("round16-a8");
        let cfg = round16_cfg(&root);
        let file_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&file_target, b"NEW-CLI").unwrap();
        let file_backup = cfg.update_dir().join("backup/v0.3.0/xboard-cli");
        fs::create_dir_all(file_backup.parent().unwrap()).unwrap();
        fs::write(&file_backup, b"OLD-CLI").unwrap();
        let dist_target = cfg.web_user_dist();
        fs::create_dir_all(&dist_target).unwrap();
        fs::write(dist_target.join("index.html"), b"OLD-USER").unwrap();
        let state = round16_state(vec![
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
                file_target.clone(),
                Some(file_backup),
                true,
                false,
            ),
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/web-user/dist"),
                dist_target.clone(),
                Some(cfg.update_dir().join("backup/v0.3.0/web-user/dist")),
                true,
                true,
            ),
        ]);
        assert!(rollback_preconditions(&state).is_err());
        assert_eq!(
            fs::read(&file_target).unwrap(),
            b"NEW-CLI",
            "not half-inverted"
        );
        assert_eq!(
            fs::read(dist_target.join("index.html")).unwrap(),
            b"OLD-USER",
            "old tree intact"
        );
    }

    #[test]
    fn round16_side_effect_gate_truth_table() {
        assert!(rollback_side_effects_allowed_round16(true, None));
        assert!(!rollback_side_effects_allowed_round16(true, Some("boom")));
        assert!(!rollback_side_effects_allowed_round16(false, None));
        assert!(!rollback_side_effects_allowed_round16(false, Some("boom")));
    }

    #[test]
    fn round16_health_slow_drip_bounded_by_deadline() {
        // F16-P2-2 (table A22): 1 byte / 250ms drip must not
        // hold the gate past its timeout.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                for _ in 0..40 {
                    if stream.write_all(b"H").is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        });
        let start = Instant::now();
        let res = poll_health(
            &format!("http://127.0.0.1:{port}/api/v1/health"),
            Duration::from_secs(2),
            1,
        );
        assert!(res.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "{:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn round12_command_spawn_error_removes_stderr() {
        let root = tmpdir("command-spawn-cleanup");
        let path = root.join("stderr");
        let missing = Command::new(root.join("missing-executable"));
        let err = run_command_with_stderr(missing, Duration::from_secs(1), &path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        // Normal nonzero exit still reports its bounded stderr and cleans up.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'local failure' >&2; exit 7"]);
        let (ok, stderr) = run_command_with_stderr(command, Duration::from_secs(2), &path).unwrap();
        assert!(!ok);
        assert_eq!(stderr, "local failure");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn round12_backup_publish_error_removes_private_temp() {
        use std::os::unix::fs::PermissionsExt;

        let root = tmpdir("backup-publish-cleanup");
        let cfg = test_config(&root);
        let fakebin = round17_fake_pg_bin(&root, 1);
        let backup_dir = root.join("backup");
        let output = backup_dir.join("db-backup.dump");
        fs::create_dir_all(&output).unwrap();
        fs::write(output.join("keep"), b"original target").unwrap();
        temp_env::with_vars(
            [
                ("XBOARD_SYSTEM_BIN_DIR", Some(fakebin.to_str().unwrap())),
                (
                    "MIGRATION_DATABASE_URL",
                    Some("postgresql://local@127.0.0.1:1/unused"),
                ),
            ],
            || {
                let err = run_pg_backup(&cfg, &output).unwrap_err();
                assert!(
                    matches!(&err, ApplyError::BackupFailed(message) if message.contains("could not publish pg backup")),
                    "{err}"
                );
                assert_eq!(fs::read(output.join("keep")).unwrap(), b"original target");
                assert_eq!(fs::read_dir(&backup_dir).unwrap().count(), 1);
                assert!(
                    !fakebin.join("pg-restore.log").exists(),
                    "only --list is permitted"
                );

                // A successful retry replaces the target and retains the published 0600 dump.
                fs::remove_file(output.join("keep")).unwrap();
                fs::remove_dir(&output).unwrap();
                fs::write(&output, b"previous backup").unwrap();
                run_pg_backup(&cfg, &output).unwrap();
                assert_eq!(fs::read(&output).unwrap(), b"FAKE-DUMP");
                assert_eq!(
                    fs::metadata(&output).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(fs::read_dir(&backup_dir).unwrap().count(), 1);
                assert!(!fakebin.join("pg-restore.log").exists());
            },
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn round16_command_timeout_kills_grandchildren() {
        // F16-P2-4 (table A19): timeout kills the whole group.
        let root = tmpdir("round16-cmd-group");
        let pidfile = root.join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let start = Instant::now();
        let (ok, msg) = run_command_timeout(cmd, Duration::from_secs(1)).unwrap();
        assert!(!ok && msg.contains("timed out"), "{msg}");
        assert!(
            start.elapsed() < Duration::from_secs(12),
            "{:?}",
            start.elapsed()
        );
        let pid: u32 = fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        for _ in 0..30 {
            if !pid_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("grandchild {pid} still alive after group kill");
    }

    #[test]
    fn round16_command_stderr_cap_kills() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "head -c 20000000 /dev/zero | tr '\\0' x >&2; sleep 30",
        ]);
        let start = Instant::now();
        let (ok, msg) = run_command_timeout(cmd, Duration::from_secs(30)).unwrap();
        assert!(!ok && msg.contains("16 MiB cap"), "{msg}");
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn round16_unit_drift_blind_spots_named() {
        // F16-P2-5: missing template, unreadable installed unit,
        // drop-in mask, masked main file (no double differs).
        let root = tmpdir("round16-unit-drift");
        let mut cfg = test_config(&root);
        cfg.restart = RestartStrategy::Systemd;
        let host = cfg.install_root.join("deploy/host");
        fs::create_dir_all(&host).unwrap();
        let etc = root.join("etc");
        fs::create_dir_all(&etc).unwrap();
        let units = [
            "xboard-api.service",
            "xboard-migrate.service",
            "xboard-backup.service",
            "xboard-backup.timer",
            "xboard-backup-failure.service",
        ];
        for unit in units {
            if unit != "xboard-api.service" {
                fs::write(host.join(unit), "[Unit]\nExecStart=/bin/true\n").unwrap();
            }
        }
        // api: template missing, installed present.
        fs::write(etc.join("xboard-api.service"), "[Unit]\n").unwrap();
        // migrate: installed is a directory (unreadable as file).
        fs::create_dir_all(etc.join("xboard-migrate.service")).unwrap();
        // backup.service: identical + drop-in mask.
        fs::write(
            etc.join("xboard-backup.service"),
            "[Unit]\nExecStart=/bin/true\n",
        )
        .unwrap();
        let dropin = etc.join("xboard-backup.service.d");
        fs::create_dir_all(&dropin).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", dropin.join("mask.conf")).unwrap();
        // timer: masked main file.
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/null", etc.join("xboard-backup.timer")).unwrap();
        // failure.service: identical, no drift.
        fs::write(
            etc.join("xboard-backup-failure.service"),
            "[Unit]\nExecStart=/bin/true\n",
        )
        .unwrap();
        let drift = systemd_units_drift_in_roots_round15(&cfg, &[etc]);
        let joined = drift.join("\n");
        assert!(joined.contains("xboard-api.service template"), "{joined}");
        assert!(joined.contains("xboard-migrate.service"), "{joined}");
        assert!(joined.contains("unreadable"), "{joined}");
        assert!(joined.contains("drop-in masked"), "{joined}");
        assert!(joined.contains("xboard-backup.timer is masked"), "{joined}");
        assert!(
            !joined.contains("xboard-backup.timer at"),
            "masked must not double-report differs: {joined}"
        );
        assert!(
            !joined.contains("xboard-backup-failure.service"),
            "identical unit no drift: {joined}"
        );
    }

    // ---- Round-17 crash-point injection tests ---------------------------
    // Acceptance rule (round17-merged): construct the crash-point
    // intermediate record + file shape, run the real entry point
    // (apply_update / rollback_last / install.sh function), assert
    // whole tree + record terminal state + side effects. Shape-only
    // assertions do not count as a cell regression.

    fn round17_arm_save_fault(skip: i64, fails: i64) {
        ROUND17_SAVE_FAULT.with(|f| f.set((skip, fails)));
    }

    fn round17_health_stub(version: &str, code: u16) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let version = version.to_string();
        std::thread::spawn(move || {
            loop {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = if code == 200 {
                    format!("{{\"status\":\"ok\",\"data\":{{\"version\":\"{version}\"}}}}")
                } else {
                    "error".to_string()
                };
                let resp = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        port
    }

    fn round17_write_exec(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// Fake pg_dump/pg_restore in a system-bin dir (the documented
    /// XBOARD_SYSTEM_BIN_DIR override). pg_restore logs every
    /// non---list invocation to `pg-restore.log` next to itself
    /// and exits `restore_exit`.
    fn round17_fake_pg_bin(root: &Path, restore_exit: i32) -> PathBuf {
        let bin = root.join("fakebin");
        fs::create_dir_all(&bin).unwrap();
        round17_write_exec(
            &bin.join("pg_dump"),
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'pg_dump (PostgreSQL) 16.0'; exit 0; fi\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do if [ \"$prev\" = \"--file\" ]; then out=\"$a\"; fi; prev=\"$a\"; done\nprintf 'FAKE-DUMP' > \"$out\"\nexit 0\n",
        );
        round17_write_exec(
            &bin.join("pg_restore"),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do if [ \"$a\" = \"--list\" ]; then exit 0; fi; done\necho \"restore $*\" >> {}/pg-restore.log\nexit {restore_exit}\n",
                bin.display()
            ),
        );
        bin
    }

    /// Full apply environment: old tree installed, signed staged
    /// v9.9.9 bundle, health stub reporting `health_version`.
    /// `new_cli` is the payload xboard-cli script body.
    fn round17_apply_env(
        root: &Path,
        health_version: &str,
        health_code: u16,
        new_cli: &str,
    ) -> UpdateCliConfig {
        let mut cfg = test_config(root);
        cfg.app_port = round17_health_stub(health_version, health_code);
        cfg.health_timeout_secs = 3;
        cfg.health_required_consecutive = 1;
        let signing = SigningKey::from_bytes(&[7u8; 32]);
        cfg.engine.signing_public_key_hex = hex::encode(signing.verifying_key().to_bytes());
        // Old tree.
        round17_write_exec(
            &cfg.bin_dir.join("xboard-api"),
            "#!/bin/sh\nexec sleep 30\n",
        );
        round17_write_exec(&cfg.bin_dir.join("xboard-cli"), "#!/bin/sh\necho OLD-CLI\n");
        fs::create_dir_all(cfg.web_user_dist()).unwrap();
        fs::create_dir_all(cfg.web_admin_dist()).unwrap();
        fs::write(cfg.web_user_dist().join("index.html"), b"OLD-USER").unwrap();
        fs::write(cfg.web_admin_dist().join("index.html"), b"OLD-ADMIN").unwrap();
        fs::create_dir_all(cfg.install_root.join("migrations")).unwrap();
        fs::write(cfg.install_root.join("migrations/0001.sql"), b"OLD-MIG").unwrap();
        fs::write(cfg.install_root.join(".env"), b"OLD-ENV").unwrap();
        fs::write(cfg.bin_dir.join(".version"), b"0.2.0").unwrap();
        // Signed staged bundle.
        let top = "xboard-rust-v9.9.9-linux-amd64";
        let api_script = "#!/bin/sh\nexec sleep 30\n";
        let tarball = build_tarball(
            &[
                (&format!("{top}/xboard-api"), api_script.as_bytes()),
                (&format!("{top}/xboard-cli"), new_cli.as_bytes()),
                (
                    &format!("{top}/web-user/dist/index.html"),
                    b"NEW-USER".as_slice(),
                ),
                (
                    &format!("{top}/web-admin/dist/index.html"),
                    b"NEW-ADMIN".as_slice(),
                ),
                (&format!("{top}/migrations/0002.sql"), b"NEW-MIG".as_slice()),
            ],
            false,
        );
        let staged = cfg.update_dir().join("v9.9.9");
        fs::create_dir_all(&staged).unwrap();
        let asset = upd::expected_asset_name("v9.9.9", std::env::consts::ARCH).unwrap();
        let bytes = fs::read(&tarball).unwrap();
        fs::write(staged.join(&asset), &bytes).unwrap();
        let sums = format!("{}  {asset}\n", upd::sha256_hex(&bytes));
        fs::write(staged.join(upd::SHA256SUMS_NAME), &sums).unwrap();
        let sig = signing.sign(sums.as_bytes());
        fs::write(staged.join(upd::SHA256SUMS_SIG_NAME), sig.to_bytes()).unwrap();
        fs::write(staged.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
        cfg
    }

    fn round17_apply_env_vars<'a>(
        fakebin: &'a Path,
        marker: &'a Path,
    ) -> Vec<(&'static str, Option<&'a str>)> {
        vec![
            ("XBOARD_SYSTEM_BIN_DIR", Some(fakebin.to_str().unwrap())),
            (
                "MIGRATION_DATABASE_URL",
                Some("postgres://u:p@127.0.0.1:1/db"),
            ),
            ("DATABASE_URL", None),
            (
                "MIGRATION_ALLOW_UNKNOWN_FILE",
                Some(marker.to_str().unwrap()),
            ),
            ("WEB_USER_DIST", None),
            ("WEB_ADMIN_DIST", None),
        ]
    }

    #[test]
    fn round17_plan_commit_save_failure_retains_previous_and_rollback_works() {
        // F17-P1-1 / N1 (A2/A3): plan-commit save fails once,
        // terminal save succeeds. The previous Applied record
        // must survive (not be overwritten by the never-started
        // new plan) and manual rollback must still work.
        let root = tmpdir("round17-plan-commit-fail");
        let cfg = round17_apply_env(&root, "0.2.0", 200, "#!/bin/sh\nexit 0\n");
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        // Previous generation record: cli step completed.
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        round17_write_exec(&cli_backup, "#!/bin/sh\necho OLDER-CLI\n");
        fs::write(backup_dir.join(".env"), b"OLDER-ENV").unwrap();
        let mut previous = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(cli_backup),
            true,
            false,
        )]);
        previous.backup_dir = Some(backup_dir);
        previous.save(&cfg.apply_state_path()).unwrap();
        // Saves: entry(1) pending-staged(2) pending-pg(3)
        // plan-commit(4) -> fail the 4th once.
        round17_arm_save_fault(3, 1);
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            let res = round16_block_on(apply_update(&cfg, Some("v9.9.9"), false));
            assert!(res.is_err(), "plan-commit save failure must fail apply");
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", loaded.state), "Applied");
            assert_eq!(loaded.target_tag.as_deref(), Some("v0.3.0"));
            assert_eq!(loaded.swap_steps.len(), 1);
            assert!(loaded.swap_steps[0].completed);
            assert!(!loaded.plan_committed_round16);
            // Tree untouched: still the old tree.
            assert_eq!(
                fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
                b"OLD-USER"
            );
            assert_eq!(
                fs::read(cfg.install_root.join("migrations/0001.sql")).unwrap(),
                b"OLD-MIG"
            );
            // Rollback of the retained record works.
            round16_block_on(rollback_last(&cfg, false)).unwrap();
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", loaded.state), "RolledBack");
            assert!(
                fs::read_to_string(cfg.bin_dir.join("xboard-cli"))
                    .unwrap()
                    .contains("OLDER-CLI")
            );
        });
    }

    #[test]
    fn round17_full_apply_success_terminal_and_tree() {
        // A4/A5/A14/A16/A23 shape: signed bundle, fake pg_dump,
        // migrations ok, health ok -> Applied, new tree live,
        // dump published, snapshot taken, marker stamped.
        let root = tmpdir("round17-apply-ok");
        let cfg = round17_apply_env(&root, "9.9.9", 200, "#!/bin/sh\nexit 0\n");
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            round16_block_on(apply_update(&cfg, Some("v9.9.9"), false)).unwrap();
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", loaded.state), "Applied");
            assert_eq!(loaded.target_tag.as_deref(), Some("v9.9.9"));
            assert!(loaded.plan_committed_round16);
            assert!(loaded.rollback_phase_round16.is_none());
            assert_eq!(
                fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
                b"NEW-USER"
            );
            assert_eq!(
                fs::read(cfg.install_root.join("migrations/0002.sql")).unwrap(),
                b"NEW-MIG"
            );
            assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"9.9.9");
            let backup_dir = loaded.backup_dir.clone().unwrap();
            assert_eq!(
                fs::read(backup_dir.join("db-backup.dump")).unwrap(),
                b"FAKE-DUMP"
            );
            assert!(backup_dir.join("snapshot-manifest.txt").exists());
            assert_eq!(fs::read(backup_dir.join(".env")).unwrap(), b"OLD-ENV");
            let shared = upd::read_update_state(cfg.update_dir()).unwrap().unwrap();
            assert_eq!(format!("{:?}", shared.state), "Applied");
        });
    }

    #[test]
    fn round17_full_apply_health_failure_auto_rollbacks() {
        // A20/A21 + R1: health gate fails -> automatic rollback
        // restores whole old tree, .env, version marker.
        let root = tmpdir("round17-apply-health-fail");
        let cfg = round17_apply_env(&root, "9.9.9", 500, "#!/bin/sh\nexit 0\n");
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            let res = round16_block_on(apply_update(&cfg, Some("v9.9.9"), false));
            assert!(res.is_err());
            // Rollback health also 500 -> Failed, but tree old.
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", loaded.state), "Failed");
            assert_eq!(
                fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
                b"OLD-USER"
            );
            assert_eq!(
                fs::read(cfg.install_root.join("migrations/0001.sql")).unwrap(),
                b"OLD-MIG"
            );
            assert!(!cfg.install_root.join("migrations/0002.sql").exists());
            assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
            // Version marker restored to pre-apply running version
            // (crate version pinned at plan commit) -- not 9.9.9.
            assert_ne!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"9.9.9");
        });
    }

    #[test]
    fn round17_full_apply_migration_failure_rollbacks_and_marks() {
        // A18/A20: new cli __run-migrations fails -> rollback,
        // acceptance marker written (DB may have newer
        // migrations), tree old.
        let root = tmpdir("round17-apply-mig-fail");
        let cfg = round17_apply_env(&root, "0.2.0", 200, "#!/bin/sh\nexit 1\n");
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            let res = round16_block_on(apply_update(&cfg, Some("v9.9.9"), false));
            assert!(res.is_err());
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(
                fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
                b"OLD-USER"
            );
            assert!(loaded.migrations_may_have_applied);
            assert!(marker.exists(), "unknown-applied marker written");
        });
    }

    #[test]
    fn round17_terminal_save_failure_downgraded_then_rollback_works() {
        // A24/R10: terminal Applied save fails twice; the
        // health-gated conclusion stands (apply Ok, shared
        // Applied), disk lags, and manual rollback still works
        // from the completed-step record.
        let root = tmpdir("round17-terminal-fail");
        let mut cfg = round17_apply_env(&root, "9.9.9", 200, "#!/bin/sh\nexit 0\n");
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        // Count saves to terminal: entry, pending x2, plan,
        // per-step persist x3 x5 steps=15, post-step x5,
        // migrations flag = 25; terminal save is 26th.
        // Arm skip=25 fail=2 (terminal + its retry). The outer
        // second terminal save then succeeds -- to also fail
        // it, fail=4. Disk then lags at migrations-flag save.
        round17_arm_save_fault(25, 4);
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            round16_block_on(apply_update(&cfg, Some("v9.9.9"), false)).unwrap();
            let shared = upd::read_update_state(cfg.update_dir()).unwrap().unwrap();
            assert_eq!(format!("{:?}", shared.state), "Applied");
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(
                format!("{:?}", loaded.state),
                "Applying",
                "disk lags terminal conclusion"
            );
            assert!(loaded.swap_steps.iter().all(|s| s.completed));
            // Manual rollback from the lagging record works and
            // restores the old tree (health stub now answers
            // the old version, as the restarted old binary
            // would).
            cfg.app_port = round17_health_stub(env!("CARGO_PKG_VERSION"), 200);
            round16_block_on(rollback_last(&cfg, false)).unwrap();
            let after = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", after.state), "RolledBack");
            assert_eq!(
                fs::read_to_string(cfg.bin_dir.join(".version"))
                    .unwrap()
                    .trim(),
                "0.2.0"
            );
        });
    }

    fn round17_a8_shape(root: &Path, partial: bool) -> UpdateCliConfig {
        let cfg = round16_cfg(root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        // Completed cli step: NEW -> OLD.
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        // Migrations step: swap_started, never landed. Target is
        // the intact old tree; staged is the new tree; backup is
        // the snapshot copy deleted (full) or truncated (partial).
        let mig_target = cfg.install_root.join("migrations");
        fs::create_dir_all(&mig_target).unwrap();
        fs::write(mig_target.join("0001.sql"), b"OLD-MIG-1").unwrap();
        fs::write(mig_target.join("0002.sql"), b"OLD-MIG-2").unwrap();
        let mig_staged = cfg.update_dir().join("v0.3.0/payload/migrations");
        fs::create_dir_all(&mig_staged).unwrap();
        fs::write(mig_staged.join("0003.sql"), b"NEW-MIG-3").unwrap();
        let mig_backup = backup_dir.join("migrations");
        if partial {
            fs::create_dir_all(&mig_backup).unwrap();
            fs::write(mig_backup.join("0001.sql"), b"OLD-MIG-1").unwrap();
            // 0002.sql already deleted by the interrupted
            // remove_dir_all: backup passes the content floor
            // but is truncated.
        }
        // Unstarted dist step (A7): target == backup, staged new.
        let dist_target = cfg.web_user_dist();
        fs::create_dir_all(&dist_target).unwrap();
        fs::write(dist_target.join("index.html"), b"OLD-USER").unwrap();
        let dist_backup = backup_dir.join("web-user/dist");
        fs::create_dir_all(&dist_backup).unwrap();
        fs::write(dist_backup.join("index.html"), b"OLD-USER").unwrap();
        let dist_staged = cfg.update_dir().join("v0.3.0/payload/web-user/dist");
        fs::create_dir_all(&dist_staged).unwrap();
        fs::write(dist_staged.join("index.html"), b"NEW-USER").unwrap();
        let mut mig_step = round16_step(mig_staged, mig_target, Some(mig_backup), false, true);
        mig_step.swap_started_round16 = true;
        let mut state = round16_state(vec![
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
                cli_target,
                Some(cli_backup),
                true,
                false,
            ),
            mig_step,
            round16_step(dist_staged, dist_target, Some(dist_backup), false, true),
        ]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        cfg
    }

    #[test]
    fn round17_a8_partial_delete_not_promoted_whole_tree_old() {
        // F17-P1-2 / A8 partial-delete + A7 unstarted: the
        // truncated-backup migrations step must NOT be
        // promoted/inverted; completed steps invert and the
        // whole tree ends old, migrations intact.
        let root = tmpdir("round17-a8-partial");
        let cfg = round17_a8_shape(&root, true);
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-cli")).unwrap(),
            b"OLD-CLI"
        );
        assert_eq!(
            fs::read(cfg.install_root.join("migrations/0001.sql")).unwrap(),
            b"OLD-MIG-1"
        );
        assert_eq!(
            fs::read(cfg.install_root.join("migrations/0002.sql")).unwrap(),
            b"OLD-MIG-2",
            "intact old migrations must not be replaced by truncated backup"
        );
        assert_eq!(
            fs::read(cfg.web_user_dist().join("index.html")).unwrap(),
            b"OLD-USER"
        );
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
    }

    #[test]
    fn round17_a8_full_delete_not_promoted_whole_tree_old() {
        // A8 full-delete shape: snapshot copy gone, target old
        // tree intact -> step not promoted, rest inverts,
        // migrations stay in place.
        let root = tmpdir("round17-a8-full");
        let cfg = round17_a8_shape(&root, false);
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
        assert_eq!(
            fs::read(cfg.install_root.join("migrations/0002.sql")).unwrap(),
            b"OLD-MIG-2"
        );
        assert_eq!(
            fs::read(cfg.bin_dir.join("xboard-cli")).unwrap(),
            b"OLD-CLI"
        );
    }

    #[test]
    fn round17_inverting_all_consumed_finishable_no_pg_rerun() {
        // F17-P1-3 / N2: phase=inverting, all steps consumed,
        // pg already restored. Retry rollback must finish
        // env/marker/restart and NOT re-run pg_restore (dump
        // path does not exist).
        let root = tmpdir("round17-inverting-consumed");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        fs::write(cfg.bin_dir.join(".version"), b"0.3.0").unwrap();
        let mut step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(backup_dir.join("xboard-cli")), // consumed
            false,
            false,
        );
        step.invert_started_round16 = true;
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir.clone());
        state.rollback_phase_round16 = Some("inverting".to_string());
        state.pg_restored = Some(true);
        state.pg_backup = Some(backup_dir.join("missing.dump"));
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, true)).unwrap();
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
        assert_eq!(fs::read(cfg.bin_dir.join(".version")).unwrap(), b"0.2.0");
    }

    #[test]
    fn round17_archive_cross_generation_refused_tree_untouched() {
        // F17-P1-4 / N3: live v0.3.0 backup missing + usable
        // v0.2.0 archive -> default refuse, tree untouched.
        // Already-rolled-back live + archive -> refuse too.
        let root = tmpdir("round17-archive-crossgen");
        let cfg = round16_cfg(&root);
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        // Archive generation v0.2.0 with usable backup.
        let arch_backup_dir = cfg.update_dir().join("backup/v0.2.0");
        fs::create_dir_all(&arch_backup_dir).unwrap();
        let arch_backup = arch_backup_dir.join("xboard-cli");
        fs::write(&arch_backup, b"V1-CLI").unwrap();
        let mut archived = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.2.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(arch_backup),
            true,
            false,
        )]);
        archived.target_tag = Some("v0.2.0".to_string());
        archived.backup_dir = Some(arch_backup_dir);
        archived
            .save(&cfg.update_dir().join("apply-v0.2.0.json"))
            .unwrap();
        // Live v0.3.0, backup missing.
        let live_backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&live_backup_dir).unwrap();
        let mut live = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(live_backup_dir.join("xboard-cli")),
            true,
            false,
        )]);
        live.backup_dir = Some(live_backup_dir);
        live.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
            assert_eq!(fs::read(&cli_target).unwrap(), b"NEW-CLI", "tree untouched");
            // Already rolled back: no chained generation rollback.
            live.state = upd::UpdateState::RolledBack;
            live.save(&cfg.apply_state_path()).unwrap();
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
            assert_eq!(fs::read(&cli_target).unwrap(), b"NEW-CLI");
        });
    }

    #[test]
    fn round17_archive_same_generation_finishable_fallback() {
        // F17-P1-4 anti-overfix + F17-P2-3: same-generation
        // finishable-only archive still usable when live record
        // has nothing invertible.
        let root = tmpdir("round17-archive-samegen");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let mut step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(backup_dir.join("xboard-cli")),
            false,
            false,
        );
        step.invert_started_round16 = true;
        let mut archived = round16_state(vec![step]);
        archived.state = upd::UpdateState::Failed;
        archived.backup_dir = Some(backup_dir.clone());
        archived.rollback_phase_round16 = Some("inverted".to_string());
        archived
            .save(&cfg.update_dir().join("apply-v0.3.0.json"))
            .unwrap();
        // Live: same tag + backup_dir, steps emptied.
        let mut live = round16_state(vec![]);
        live.state = upd::UpdateState::Failed;
        live.backup_dir = Some(backup_dir);
        live.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round17_already_inverted_staged_present_refused() {
        // F17-P2-2 / N4: invert intent persisted, backup
        // externally deleted, target still the NEW (staged)
        // tree -> loud refusal, nothing half-inverts.
        let root = tmpdir("round17-already-inverted-false");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        // Step A: completed, backup present.
        let a_target = cfg.install_root.join("a.txt");
        fs::write(&a_target, b"NEW-A").unwrap();
        let a_backup = backup_dir.join("a.txt");
        fs::write(&a_backup, b"OLD-A").unwrap();
        // Step B: intent + backup gone + target == staged (new).
        let b_target = cfg.install_root.join("b.txt");
        fs::write(&b_target, b"NEW-B").unwrap();
        let b_staged = cfg.update_dir().join("v0.3.0/payload/b.txt");
        fs::create_dir_all(b_staged.parent().unwrap()).unwrap();
        fs::write(&b_staged, b"NEW-B").unwrap();
        let mut b_step = round16_step(
            b_staged,
            b_target.clone(),
            Some(backup_dir.join("b.txt")),
            true,
            false,
        );
        b_step.invert_started_round16 = true;
        let mut state = round16_state(vec![
            round16_step(
                cfg.update_dir().join("v0.3.0/payload/a.txt"),
                a_target.clone(),
                Some(a_backup),
                true,
                false,
            ),
            b_step,
        ]);
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
        });
        assert_eq!(fs::read(&a_target).unwrap(), b"NEW-A", "not half-inverted");
        assert_eq!(fs::read(&b_target).unwrap(), b"NEW-B");
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"NEW-ENV");
    }

    #[test]
    fn round17_entry_keeps_finishable_phase_preplan_failure() {
        // F17-P2-3 / N5: finishable phase survives an apply
        // entry + pre-plan failure; rollback can still finish.
        let root = tmpdir("round17-entry-phase");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let mut step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(backup_dir.join("xboard-cli")),
            false,
            false,
        );
        step.invert_started_round16 = true;
        let mut previous = round16_state(vec![step]);
        previous.state = upd::UpdateState::Failed;
        previous.backup_dir = Some(backup_dir.clone());
        previous.rollback_phase_round16 = Some("pg_restored".to_string());
        previous.pg_restored = Some(true);
        previous.pg_backup = Some(backup_dir.join("missing.dump"));
        previous.migrations_may_have_applied = true;
        previous.save(&cfg.apply_state_path()).unwrap();
        // Tampered staged bundle: apply fails pre-plan.
        let staged = cfg.update_dir().join("v9.9.9");
        fs::create_dir_all(&staged).unwrap();
        let asset = upd::expected_asset_name("v9.9.9", std::env::consts::ARCH).unwrap();
        fs::write(staged.join(&asset), b"tampered").unwrap();
        fs::write(staged.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(apply_update(&cfg, Some("v9.9.9"), false)).is_err());
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(
                loaded.rollback_phase_round16.as_deref(),
                Some("pg_restored"),
                "finishable phase evidence preserved"
            );
            round16_block_on(rollback_last(&cfg, true)).unwrap();
            assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
        });
    }

    #[test]
    fn round17_archive_cap_and_prune_protection_bounded() {
        // F17-P2-4 / N6 / A1: archives capped at retention,
        // oldest backup trees pruned, live + retained protected.
        let root = tmpdir("round17-archive-cap");
        let cfg = round16_cfg(&root);
        // Seven old generations with archives + backup trees.
        for generation in 1..=7 {
            let backup_dir = cfg.update_dir().join(format!("backup/gen{generation}"));
            fs::create_dir_all(&backup_dir).unwrap();
            fs::write(backup_dir.join("xboard-cli"), b"OLD").unwrap();
            let mut archived = round16_state(vec![round16_step(
                cfg.update_dir()
                    .join(format!("v0.1.{generation}/payload/xboard-cli")),
                cfg.bin_dir.join("xboard-cli"),
                Some(backup_dir.join("xboard-cli")),
                true,
                false,
            )]);
            archived.target_tag = Some(format!("v0.1.{generation}"));
            archived.backup_dir = Some(backup_dir);
            archived
                .save(
                    &cfg.update_dir()
                        .join(format!("apply-v0.1.{generation}.json")),
                )
                .unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
        // Live record.
        let live_backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&live_backup_dir).unwrap();
        fs::write(live_backup_dir.join("xboard-cli"), b"OLD-CLI").unwrap();
        fs::write(cfg.bin_dir.join("xboard-cli"), b"NEW-CLI").unwrap();
        let mut live = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(live_backup_dir.join("xboard-cli")),
            true,
            false,
        )]);
        live.backup_dir = Some(live_backup_dir.clone());
        live.save(&cfg.apply_state_path()).unwrap();
        // Tampered staged: entry archives + caps + prunes, then fails.
        let staged = cfg.update_dir().join("v9.9.9");
        fs::create_dir_all(&staged).unwrap();
        let asset = upd::expected_asset_name("v9.9.9", std::env::consts::ARCH).unwrap();
        fs::write(staged.join(&asset), b"tampered").unwrap();
        fs::write(staged.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(apply_update(&cfg, Some("v9.9.9"), false)).is_err());
        });
        let archives: Vec<_> = fs::read_dir(cfg.update_dir())
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("apply-") && n.ends_with(".json")
            })
            .collect();
        assert_eq!(
            archives.len(),
            ARCHIVE_RETENTION_COUNT_ROUND17,
            "archive count bounded"
        );
        assert!(live_backup_dir.exists(), "live backup protected");
        assert!(
            cfg.update_dir().join("backup/gen7").exists(),
            "retained archive backup protected"
        );
        assert!(
            !cfg.update_dir().join("backup/gen1").exists(),
            "oldest unprotected backup pruned"
        );
        assert!(!cfg.update_dir().join("backup/gen2").exists());
    }

    #[test]
    fn round17_health_unit_probe_overrun_no_panic() {
        // F17-P2-5: unit probe slower than the whole health
        // budget -> timeout error, never connect_timeout(0)
        // panic.
        let root = tmpdir("round17-health-zero");
        let bin = root.join("fakebin");
        fs::create_dir_all(&bin).unwrap();
        round17_write_exec(
            &bin.join("systemctl"),
            "#!/bin/sh\nsleep 2\necho ActiveState=active\n",
        );
        temp_env::with_vars(
            [("XBOARD_SYSTEM_BIN_DIR", Some(bin.to_str().unwrap()))],
            || {
                let start = Instant::now();
                let res = poll_health_expected_version_unit_round14(
                    "http://127.0.0.1:1/api/v1/health",
                    Duration::from_secs(1),
                    1,
                    None,
                    Some("xboard-api"),
                );
                assert!(res.is_err(), "overrun probe must time out, not panic");
                assert!(start.elapsed() < Duration::from_secs(5));
            },
        );
    }

    #[test]
    fn round17_moved_aside_and_landed_dir_promote_entry() {
        // A9/A14/P4/P6: Applying record, one step moved-aside
        // unrecorded (target missing), one landed dir same-size
        // different content unrecorded -> rollback_last
        // promotes both on evidence and restores old tree.
        let root = tmpdir("round17-promote-entry");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        // Moved-aside cli: target missing, backup old, staged new.
        let cli_target = cfg.bin_dir.join("xboard-cli");
        let _ = fs::remove_file(&cli_target);
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        let cli_staged = cfg.update_dir().join("v0.3.0/payload/xboard-cli");
        fs::create_dir_all(cli_staged.parent().unwrap()).unwrap();
        fs::write(&cli_staged, b"NEW-CLI").unwrap();
        let mut cli_step = round16_step(
            cli_staged,
            cli_target.clone(),
            Some(cli_backup),
            false,
            false,
        );
        cli_step.swap_started_round16 = true;
        // Landed dist: target == staged (NEW!), backup OLD!.
        let dist_target = cfg.web_user_dist();
        fs::create_dir_all(&dist_target).unwrap();
        fs::write(dist_target.join("index.html"), b"NEW!").unwrap();
        let dist_backup = backup_dir.join("web-user/dist");
        fs::create_dir_all(&dist_backup).unwrap();
        fs::write(dist_backup.join("index.html"), b"OLD!").unwrap();
        let dist_staged = cfg.update_dir().join("v0.3.0/payload/web-user/dist");
        fs::create_dir_all(&dist_staged).unwrap();
        fs::write(dist_staged.join("index.html"), b"NEW!").unwrap();
        let mut state = round16_state(vec![
            cli_step,
            round16_step(
                dist_staged,
                dist_target.clone(),
                Some(dist_backup),
                false,
                true,
            ),
        ]);
        state.state = upd::UpdateState::Applying;
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(&cli_target).unwrap(), b"OLD-CLI");
        assert_eq!(fs::read(dist_target.join("index.html")).unwrap(), b"OLD!");
    }

    #[test]
    fn round17_applied_unrecorded_not_promoted_and_backup_floor() {
        // P7 + P5: Applied record never promotes unrecorded
        // steps; empty-shell backup.sh backup refuses whole
        // rollback with tree untouched.
        let root = tmpdir("round17-p7-p5");
        let cfg = round16_cfg(&root);
        let target = cfg.bin_dir.join("xboard-cli");
        fs::write(&target, b"NEW-CLI").unwrap();
        let backup = cfg.update_dir().join("backup/v0.3.0/xboard-cli");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"OLD-CLI").unwrap();
        let staged = cfg.update_dir().join("v0.3.0/payload/xboard-cli");
        fs::create_dir_all(staged.parent().unwrap()).unwrap();
        fs::write(&staged, b"NEW-CLI").unwrap();
        let state = round16_state(vec![round16_step(
            staged,
            target.clone(),
            Some(backup),
            false,
            false,
        )]);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
        });
        assert_eq!(fs::read(&target).unwrap(), b"NEW-CLI");
        // Backup floor: completed backup.sh step, shell backup.
        let root2 = tmpdir("round17-p5-floor");
        let cfg2 = round16_cfg(&root2);
        let script_target = cfg2.bin_dir.join("xboard-backup.sh");
        fs::write(&script_target, b"#!/bin/sh\npg_dump real\n").unwrap();
        let script_backup = cfg2.update_dir().join("backup/v0.3.0/xboard-backup.sh");
        fs::create_dir_all(script_backup.parent().unwrap()).unwrap();
        fs::write(&script_backup, b"#!/bin/sh\nexit 0\n").unwrap();
        let state2 = round16_state(vec![round16_step(
            cfg2.update_dir().join("v0.3.0/payload/xboard-backup.sh"),
            script_target.clone(),
            Some(script_backup),
            true,
            false,
        )]);
        state2.save(&cfg2.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg2, false)).is_err());
        });
        assert!(
            fs::read_to_string(&script_target)
                .unwrap()
                .contains("pg_dump real")
        );
    }

    #[test]
    fn round17_trash_and_fresh_step_retry_entry() {
        // I3/I6/I8: crash after target moved to trash, backup
        // not yet restored; fresh step target present. Retry
        // restores old, deletes fresh target, cleans trash.
        let root = tmpdir("round17-trash-fresh");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let a_target = cfg.install_root.join("a.txt");
        let a_trash = a_target.with_extension("rollback-trash");
        fs::write(&a_trash, b"NEW-A").unwrap();
        let a_backup = backup_dir.join("a.txt");
        fs::write(&a_backup, b"OLD-A").unwrap();
        let mut a_step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/a.txt"),
            a_target.clone(),
            Some(a_backup),
            true,
            false,
        );
        a_step.invert_started_round16 = true;
        let fresh_target = cfg.install_root.join("fresh.txt");
        fs::write(&fresh_target, b"NEW-ONLY").unwrap();
        let fresh_step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/fresh.txt"),
            fresh_target.clone(),
            None,
            true,
            false,
        );
        let mut state = round16_state(vec![a_step, fresh_step]);
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(&a_target).unwrap(), b"OLD-A");
        assert!(!a_trash.exists(), "trash cleaned");
        assert!(!fresh_target.exists(), "fresh target removed");
    }

    #[test]
    fn round17_pg_restore_failure_loud_tree_old() {
        // R6: pg_restore fails -> Failed, tree old, env
        // restored, marker written, pg_restored not claimed.
        let root = tmpdir("round17-pg-restore-fail");
        let cfg = round16_cfg(&root);
        let fakebin = round17_fake_pg_bin(&root, 1);
        let marker = root.join("marker.env");
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(backup_dir.join("db-backup.dump"), b"FAKE-DUMP").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        let mut state = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(cli_backup),
            true,
            false,
        )]);
        state.backup_dir = Some(backup_dir.clone());
        state.pg_backup = Some(backup_dir.join("db-backup.dump"));
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            assert!(round16_block_on(rollback_last(&cfg, true)).is_err());
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "Failed");
        assert_ne!(loaded.pg_restored, Some(true));
        assert_eq!(fs::read(&cli_target).unwrap(), b"OLD-CLI");
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
        assert!(fakebin.join("pg-restore.log").exists(), "pg_restore ran");
        assert!(marker.exists(), "acceptance marker written on pg failure");
    }

    #[test]
    fn round17_rollback_health_failure_failed_tree_old() {
        // R9: rollback restart health fails -> Failed loud,
        // tree already old.
        let root = tmpdir("round17-rollback-health-fail");
        let mut cfg = round16_cfg(&root);
        cfg.app_port = round17_health_stub("0.2.0", 500);
        cfg.health_timeout_secs = 2;
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        let mut state = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(cli_backup),
            true,
            false,
        )]);
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "Failed");
        assert_eq!(fs::read(&cli_target).unwrap(), b"OLD-CLI");
    }

    #[test]
    fn round17_install_etc_restore_dest_dir_loud() {
        // F17-P2-9 / R13: /etc dest is a directory -> restore
        // fails loudly, ETC_RESTORED stays 0, file is not moved
        // inside the directory; normal shapes still restore.
        let root = tmpdir("round17-etc-restore");
        let install_sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/host/install.sh");
        let text = fs::read_to_string(&install_sh).unwrap();
        let extract = |start: &str, end: &str| -> String {
            let a = text.find(start).unwrap();
            let b = text[a..].find(end).unwrap() + a;
            text[a..b].to_string()
        };
        let stage_fn = extract("stage_install_file() {", "\nstage_write_file() {");
        let restore_fn_raw = extract(
            "restore_etc_units_round16() {",
            "\ninstall_unit_and_polkit() {",
        );
        // Round-19 F19-P2-4: restore validates dests against
        // the six real /etc paths. This test exercises the
        // dest-is-directory execution shape in a tmp tree, so
        // remap the known-dest prefixes onto the tmp etc dir
        // (validation logic itself unchanged; the real-path
        // whitelist shapes are covered by
        // round18_install_etc_manifest_loud).
        let remap = |etc: &Path| -> String {
            restore_fn_raw
                .replace("/etc/systemd/system", &etc.display().to_string())
                .replace("/etc/polkit-1/rules.d", &etc.display().to_string())
        };
        let etc = root.join("etc");
        let backup = root.join("previous-etc");
        fs::create_dir_all(etc.join("xboard-api.service")).unwrap(); // dest is dir
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("xboard-api.service"), b"OLD-UNIT").unwrap();
        fs::write(
            backup.join("manifest"),
            format!(
                "{}\tfile\txboard-api.service\n{}\tabsent\t\n{}\tabsent\t\n{}\tabsent\t\n{}\tabsent\t\n{}\tabsent\t\n",
                etc.join("xboard-api.service").display(),
                etc.join("xboard-backup.timer").display(),
                etc.join("xboard-migrate.service").display(),
                etc.join("xboard-backup.service").display(),
                etc.join("xboard-backup-failure.service").display(),
                etc.join("49-xboard-api-restart.rules").display()
            ),
        )
        .unwrap();
        fs::create_dir_all(etc.join("xboard-backup.timer")).unwrap();
        let restore_fn = remap(&etc);
        let script = format!(
            "warn() {{ echo \"WARN: $*\" >&2; }}\nETC_BACKUP_DIR={}\nETC_RESTORED=0\nsystemctl() {{ return 0; }}\n{stage_fn}\n{restore_fn}\nrestore_etc_units_round16; echo \"rc=$? restored=$ETC_RESTORED\"\n",
            backup.display()
        );
        let out = Command::new("/bin/bash")
            .arg("-c")
            .arg(&script)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("部分失败"), "{stderr}");
        assert!(
            etc.join("xboard-api.service").is_dir(),
            "dest directory untouched"
        );
        assert!(
            !etc.join("xboard-api.service/xboard-api.service").exists(),
            "file must not be moved inside the directory"
        );
        // Normal shape: file + absent + link all restore.
        let etc2 = root.join("etc2");
        let backup2 = root.join("previous-etc2");
        fs::create_dir_all(&etc2).unwrap();
        fs::create_dir_all(&backup2).unwrap();
        fs::write(etc2.join("xboard-api.service"), b"NEW-UNIT").unwrap();
        fs::write(backup2.join("xboard-api.service"), b"OLD-UNIT").unwrap();
        fs::write(etc2.join("xboard-backup.timer"), b"NEW-TIMER").unwrap();
        fs::write(
            backup2.join("manifest"),
            format!(
                "{}\tfile\txboard-api.service\n{}\tabsent\t\n{}\tlink\t/dev/null\n{}\tabsent\t\n{}\tabsent\t\n{}\tabsent\t\n",
                etc2.join("xboard-api.service").display(),
                etc2.join("xboard-backup.timer").display(),
                etc2.join("xboard-migrate.service").display(),
                etc2.join("xboard-backup.service").display(),
                etc2.join("xboard-backup-failure.service").display(),
                etc2.join("49-xboard-api-restart.rules").display()
            ),
        )
        .unwrap();
        let restore_fn = remap(&etc2);
        let script2 = format!(
            "warn() {{ echo \"WARN: $*\" >&2; }}\nETC_BACKUP_DIR={}\nETC_RESTORED=0\nsystemctl() {{ return 0; }}\n{stage_fn}\n{restore_fn}\nrestore_etc_units_round16; echo \"rc=$? restored=$ETC_RESTORED\"\n",
            backup2.display()
        );
        let out2 = Command::new("/bin/bash")
            .arg("-c")
            .arg(&script2)
            .output()
            .unwrap();
        let stdout2 = String::from_utf8_lossy(&out2.stdout).into_owned();
        assert!(stdout2.contains("rc=0 restored=1"), "{stdout2}");
        assert_eq!(
            fs::read(etc2.join("xboard-api.service")).unwrap(),
            b"OLD-UNIT"
        );
        assert!(!etc2.join("xboard-backup.timer").exists());
        assert_eq!(
            fs::read_link(etc2.join("xboard-migrate.service")).unwrap(),
            PathBuf::from("/dev/null")
        );
    }
    fn round18_mig_shape(
        root: &Path,
        target_files: &[(&str, &[u8])],
        backup_files: &[(&str, &[u8])],
        staged_files: &[(&str, &[u8])],
    ) -> (UpdateCliConfig, PathBuf, PathBuf, PathBuf, PathBuf) {
        let cfg = round16_cfg(root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let mig_target = cfg.install_root.join("migrations");
        let mig_backup = backup_dir.join("migrations");
        let mig_staged = cfg.update_dir().join("v0.3.0/payload/migrations");
        for (dir, files) in [
            (&mig_target, target_files),
            (&mig_backup, backup_files),
            (&mig_staged, staged_files),
        ] {
            if !files.is_empty() {
                fs::create_dir_all(dir).unwrap();
                for (name, content) in files {
                    fs::write(dir.join(name), content).unwrap();
                }
            }
        }
        (cfg, backup_dir, mig_target, mig_backup, mig_staged)
    }

    #[test]
    fn round18_forward_delete_source_residual_promoted_whole_tree_old() {
        // F18-P1-1 / N7 legacy shape: backup complete old,
        // target truncated old (0002.sql deleted mid
        // remove_dir_all), staged new, swap_started. Rollback
        // must promote on subset evidence and restore the
        // complete old tree, not report RolledBack over the
        // truncated target.
        let root = tmpdir("round18-forward-residual");
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[("0001.sql", b"OLD-MIG-1")],
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[("0003.sql", b"NEW-MIG-3")],
        );
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup),
            false,
            true,
        );
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
        assert_eq!(fs::read(mig_target.join("0001.sql")).unwrap(), b"OLD-MIG-1");
        assert_eq!(
            fs::read(mig_target.join("0002.sql")).unwrap(),
            b"OLD-MIG-2",
            "complete old migrations restored"
        );
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
    }

    #[test]
    fn round18_fresh_delete_source_residual_removed() {
        // F18-P1-1 fresh sub-shape: target complete new,
        // staged truncated subset, backup None, swap_started.
        let root = tmpdir("round18-fresh-residual");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        let fresh_target = cfg.install_root.join("freshdir");
        fs::create_dir_all(&fresh_target).unwrap();
        fs::write(fresh_target.join("index.html"), b"NEW").unwrap();
        fs::write(fresh_target.join("app.js"), b"NEW-JS").unwrap();
        let fresh_staged = cfg.update_dir().join("v0.3.0/payload/freshdir");
        fs::create_dir_all(&fresh_staged).unwrap();
        fs::write(fresh_staged.join("index.html"), b"NEW").unwrap();
        let mut step = round16_step(fresh_staged, fresh_target.clone(), None, false, true);
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert!(!fresh_target.exists(), "fresh new tree removed");
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round18_invert_delete_source_residual_not_installed() {
        // F18-P1-2 / N8 legacy shape: target complete old,
        // backup truncated subset, rollback-trash holds new,
        // invert_started. Retry must skip as already-inverted
        // and keep the complete target.
        let root = tmpdir("round18-invert-residual");
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[("0001.sql", b"OLD-MIG-1")],
            &[],
        );
        let trash = mig_target.with_extension("rollback-trash");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("0003.sql"), b"NEW-MIG-3").unwrap();
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup.clone()),
            true,
            true,
        );
        step.invert_started_round16 = true;
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.rollback_phase_round16 = Some("inverting".to_string());
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(mig_target.join("0002.sql")).unwrap(), b"OLD-MIG-2");
        assert!(!trash.exists(), "rollback trash cleaned");
        assert!(!mig_backup.exists(), "residual backup debris removed");
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round18_move_trash_new_intermediate_shapes_rollback() {
        // New rename-to-trash intermediate: src missing, a
        // partial .move-trash-* sibling remains. Forward shape
        // (target missing) and invert shape (backup missing)
        // both roll back to the complete old tree.
        // Forward:
        let root = tmpdir("round18-trash-forward");
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[],
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[("0003.sql", b"NEW-MIG-3")],
        );
        let debris = cfg.install_root.join(".move-trash-1-deadbeef");
        fs::create_dir_all(&debris).unwrap();
        fs::write(debris.join("0001.sql"), b"OLD-MIG-1").unwrap();
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup),
            false,
            true,
        );
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Applying;
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(mig_target.join("0002.sql")).unwrap(), b"OLD-MIG-2");
        // Invert:
        let root2 = tmpdir("round18-trash-invert");
        let (cfg2, backup_dir2, mig_target2, mig_backup2, mig_staged2) = round18_mig_shape(
            &root2,
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[],
            &[],
        );
        let trash2 = mig_target2.with_extension("rollback-trash");
        fs::create_dir_all(&trash2).unwrap();
        fs::write(trash2.join("0003.sql"), b"NEW-MIG-3").unwrap();
        let debris2 = backup_dir2.join(".move-trash-1-deadbeef");
        fs::create_dir_all(&debris2).unwrap();
        fs::write(debris2.join("0001.sql"), b"OLD-MIG-1").unwrap();
        let mut step2 = round16_step(
            mig_staged2,
            mig_target2.clone(),
            Some(mig_backup2),
            true,
            true,
        );
        step2.invert_started_round16 = true;
        step2.swap_started_round16 = true;
        let mut state2 = round16_state(vec![step2]);
        state2.state = upd::UpdateState::Failed;
        state2.backup_dir = Some(backup_dir2);
        state2.rollback_phase_round16 = Some("inverting".to_string());
        state2.save(&cfg2.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg2, false)).unwrap();
        });
        assert_eq!(
            fs::read(mig_target2.join("0002.sql")).unwrap(),
            b"OLD-MIG-2"
        );
        assert!(!trash2.exists());
    }

    #[test]
    fn round18_move_copy_then_rename_leaves_no_trash() {
        let root = tmpdir("round18-move-trash-clean");
        let src = root.join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/a.txt"), b"A").unwrap();
        let dst = root.join("dst");
        let tmp = root.join(".move-tmp-test");
        move_path_copy_then_rename(&src, &dst, &tmp).unwrap();
        assert!(!src.exists());
        assert_eq!(fs::read(dst.join("sub/a.txt")).unwrap(), b"A");
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".move-trash"))
            .collect();
        assert!(leftovers.is_empty(), "trash cleaned on success");
    }

    #[test]
    fn round18_entry_keeps_rolledback_terminal_on_save_failure() {
        // F18-P2-5 / N9: previous RolledBack+healthy, apply
        // fails pre-plan AND the terminal restore save fails:
        // disk record must stay RolledBack (not Applying+
        // healthy finishable), and rollback --restore-db is
        // refused without running pg_restore.
        let root = tmpdir("round18-entry-rolledback");
        let cfg = round16_cfg(&root);
        let fakebin = round17_fake_pg_bin(&root, 0);
        let marker = root.join("marker.env");
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join("db-backup.dump"), b"FAKE-DUMP").unwrap();
        let mut step = round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cfg.bin_dir.join("xboard-cli"),
            Some(backup_dir.join("xboard-cli")),
            false,
            false,
        );
        step.invert_started_round16 = true;
        let mut previous = round16_state(vec![step]);
        previous.state = upd::UpdateState::RolledBack;
        previous.backup_dir = Some(backup_dir.clone());
        previous.pg_backup = Some(backup_dir.join("db-backup.dump"));
        previous.rollback_phase_round16 = Some("healthy".to_string());
        previous.save(&cfg.apply_state_path()).unwrap();
        let staged = cfg.update_dir().join("v9.9.9");
        fs::create_dir_all(&staged).unwrap();
        let asset = upd::expected_asset_name("v9.9.9", std::env::consts::ARCH).unwrap();
        fs::write(staged.join(&asset), b"tampered").unwrap();
        fs::write(staged.join(upd::STAGED_MANIFEST_NAME), b"{}").unwrap();
        // Saves: entry(1) succeeds; terminal restore save +
        // its retry fail.
        round17_arm_save_fault(1, 2);
        let vars = round17_apply_env_vars(&fakebin, &marker);
        temp_env::with_vars(vars, || {
            assert!(round16_block_on(apply_update(&cfg, Some("v9.9.9"), false)).is_err());
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(
                format!("{:?}", loaded.state),
                "RolledBack",
                "entry must not overwrite the terminal state"
            );
            assert!(round16_block_on(rollback_last(&cfg, true)).is_err());
            assert!(
                !fakebin.join("pg-restore.log").exists(),
                "pg_restore must not re-run"
            );
        });
    }

    #[test]
    fn round18_env_manifest_missing_refuses_before_invert() {
        // F18-P2-8: manifest proves .env existed, backup .env
        // gone -> refuse before inverting anything.
        let root = tmpdir("round18-env-manifest");
        let cfg = round16_cfg(&root);
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(
            backup_dir.join("snapshot-manifest.txt"),
            "# env-present: true\n",
        )
        .unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        fs::write(cfg.install_root.join(".env"), b"NEW-ENV").unwrap();
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        let mut state = round16_state(vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(cli_backup),
            true,
            false,
        )]);
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            assert!(round16_block_on(rollback_last(&cfg, false)).is_err());
        });
        assert_eq!(fs::read(&cli_target).unwrap(), b"NEW-CLI", "tree untouched");
        assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"NEW-ENV");
        // Snapshot writes the presence line both ways.
        let snap1 = root.join("snap1");
        fs::write(cfg.install_root.join(".env"), b"ENV").unwrap();
        snapshot_current(&cfg, &snap1).unwrap();
        assert!(
            fs::read_to_string(snap1.join("snapshot-manifest.txt"))
                .unwrap()
                .contains("# env-present: true")
        );
        fs::remove_file(cfg.install_root.join(".env")).unwrap();
        let snap2 = root.join("snap2");
        snapshot_current(&cfg, &snap2).unwrap();
        assert!(
            fs::read_to_string(snap2.join("snapshot-manifest.txt"))
                .unwrap()
                .contains("# env-present: false")
        );
        assert_eq!(snapshot_env_expected_round18(&snap2), Some(false));
    }

    #[test]
    fn round18_prune_protects_symlink_alias() {
        // F18-P2-9: protection via symlink alias + trailing
        // slash still protects the oldest backup.
        let root = tmpdir("round18-prune-alias");
        let update_dir = root.join("updates");
        let backup_root = update_dir.join("backup");
        for name in ["gen1", "gen2", "gen3"] {
            fs::create_dir_all(backup_root.join(name)).unwrap();
            fs::write(backup_root.join(name).join("x"), b"X").unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let alias = root.join("alias-gen1");
        #[cfg(unix)]
        std::os::unix::fs::symlink(backup_root.join("gen1"), &alias).unwrap();
        let alias_slash = PathBuf::from(format!("{}/", alias.display()));
        let removed =
            prune_old_backups_protect_many_round16(&update_dir, 1, &[&alias_slash]).unwrap();
        assert_eq!(removed, 1, "only the unprotected middle generation");
        assert!(backup_root.join("gen1").exists(), "protected via alias");
        assert!(!backup_root.join("gen2").exists());
        assert!(backup_root.join("gen3").exists(), "newest kept");
    }

    #[test]
    fn round18_precheck_failure_does_not_restart() {
        // F18-P2-10: backup unusable at precheck -> no restart
        // spawn, state Failed, tree untouched.
        let root = tmpdir("round18-precheck-no-restart");
        let cfg = round16_cfg(&root);
        let restarted = root.join("restarted.marker");
        round17_write_exec(
            &cfg.bin_dir.join("xboard-api"),
            &format!("#!/bin/sh\ntouch {}\nexec sleep 30\n", restarted.display()),
        );
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let steps = vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(cfg.update_dir().join("backup/v0.3.0/xboard-cli")), // missing
            true,
            false,
        )];
        let mut state = round16_state(steps.clone());
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_swap_steps(&cfg, &steps, false, &mut state));
        });
        assert_eq!(format!("{:?}", state.state), "Failed");
        assert!(
            !restarted.exists(),
            "API must not restart on precheck failure"
        );
        assert_eq!(fs::read(&cli_target).unwrap(), b"NEW-CLI");
    }

    #[test]
    fn round18_pg_restored_save_failure_writes_no_marker() {
        // F18-P2-10: pg already restored + a later side-effect
        // error must not write the unknown-applied marker.
        let root = tmpdir("round18-pg-marker");
        let cfg = round16_cfg(&root);
        let marker = root.join("marker.env");
        let backup_dir = cfg.update_dir().join("backup/v0.3.0");
        fs::create_dir_all(backup_dir.join("bin")).unwrap();
        fs::write(backup_dir.join(".env"), b"OLD-ENV").unwrap();
        fs::write(backup_dir.join("bin/.version"), b"0.2.0").unwrap();
        // Live .env is a directory: restore write fails after
        // the invert, producing invert_err with pg_restored.
        fs::create_dir_all(cfg.install_root.join(".env")).unwrap();
        let cli_target = cfg.bin_dir.join("xboard-cli");
        fs::write(&cli_target, b"NEW-CLI").unwrap();
        let cli_backup = backup_dir.join("xboard-cli");
        fs::write(&cli_backup, b"OLD-CLI").unwrap();
        let steps = vec![round16_step(
            cfg.update_dir().join("v0.3.0/payload/xboard-cli"),
            cli_target.clone(),
            Some(cli_backup),
            true,
            false,
        )];
        let mut state = round16_state(steps.clone());
        state.backup_dir = Some(backup_dir);
        state.pg_restored = Some(true);
        state.migrations_may_have_applied = true;
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars(
            [
                ("DATABASE_URL", None::<&str>),
                (
                    "MIGRATION_ALLOW_UNKNOWN_FILE",
                    Some(marker.to_str().unwrap()),
                ),
            ],
            || {
                round16_block_on(rollback_swap_steps(&cfg, &steps, true, &mut state));
            },
        );
        assert_eq!(fs::read(&cli_target).unwrap(), b"OLD-CLI", "inverted");
        assert!(!marker.exists(), "no acceptance marker after pg restore");
    }

    #[test]
    fn round18_install_etc_manifest_loud() {
        // F18-P2-4 / R13 + Round-19 F19-P2-4: manifest is
        // validated as a whole BEFORE any mutation -- dest
        // must be exactly the six known paths, file arg the
        // basename. Duplicate/arbitrary dests and traversal
        // args fail loudly with NOTHING executed (rm/ln/
        // stage are stubbed recorders; real /etc untouched).
        let root = tmpdir("round19-etc-manifest");
        let install_sh = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/host/install.sh");
        let text = fs::read_to_string(&install_sh).unwrap();
        let a = text.find("restore_etc_units_round16() {").unwrap();
        let b = text[a..].find("\ninstall_unit_and_polkit() {").unwrap() + a;
        let restore_fn = &text[a..b];
        let run = |backup: &Path, systemctl_rc: i32| -> (String, String) {
            let script = format!(
                "warn() {{ echo \"WARN: $*\" >&2; }}\nETC_BACKUP_DIR={}\nETC_RESTORED=0\nsystemctl() {{ return {systemctl_rc}; }}\nrm() {{ echo \"EXEC rm $*\"; }}\nln() {{ echo \"EXEC ln $*\"; }}\nmkdir() {{ echo \"EXEC mkdir $*\"; }}\nsync() {{ :; }}\nstage_install_file() {{ echo \"EXEC stage $*\"; }}\n{restore_fn}\nrestore_etc_units_round16; echo \"rc=$? restored=$ETC_RESTORED\"\n",
                backup.display()
            );
            let out = Command::new("/bin/bash")
                .arg("-c")
                .arg(&script)
                .output()
                .unwrap();
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        // Missing manifest.
        let backup = root.join("no-manifest");
        fs::create_dir_all(&backup).unwrap();
        let (stdout, stderr) = run(&backup, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("manifest 缺失"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "nothing executed: {stdout}");
        // Six known absent entries, last line without newline: ok.
        let backup2 = root.join("six");
        fs::create_dir_all(&backup2).unwrap();
        let dests = [
            "/etc/systemd/system/xboard-api.service",
            "/etc/systemd/system/xboard-migrate.service",
            "/etc/systemd/system/xboard-backup.service",
            "/etc/systemd/system/xboard-backup.timer",
            "/etc/systemd/system/xboard-backup-failure.service",
            "/etc/polkit-1/rules.d/49-xboard-api-restart.rules",
        ];
        let manifest: Vec<String> = dests.iter().map(|d| format!("{d}\tabsent\t")).collect();
        fs::write(backup2.join("manifest"), manifest.join("\n")).unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=0 restored=1"), "{stdout} {stderr}");
        // Truncated to five entries: loud, nothing executed.
        fs::write(backup2.join("manifest"), manifest[..5].join("\n") + "\n").unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("manifest-entries=5"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "nothing executed: {stdout}");
        // Duplicate dest (six lines, one known dest missing): loud.
        let mut dup = manifest.clone();
        dup[5] = manifest[0].clone();
        fs::write(backup2.join("manifest"), dup.join("\n") + "\n").unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("duplicate-dest"), "{stderr}");
        assert!(stderr.contains("missing-dest"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "nothing executed: {stdout}");
        // Arbitrary dest: loud, victim untouched, nothing executed.
        let victim = root.join("victim.txt");
        fs::write(&victim, b"KEEP").unwrap();
        let mut arb = manifest.clone();
        arb[5] = format!("{}\tabsent\t", victim.display());
        fs::write(backup2.join("manifest"), arb.join("\n") + "\n").unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("unknown-dest"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "nothing executed: {stdout}");
        assert_eq!(fs::read(&victim).unwrap(), b"KEEP");
        // File arg traversal: loud, nothing executed.
        let mut trav = manifest.clone();
        trav[0] = format!("{}\tfile\t../victim.txt", dests[0]);
        fs::write(backup2.join("manifest"), trav.join("\n") + "\n").unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("bad-file-arg"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "nothing executed: {stdout}");
        // daemon-reload failure: loud, not restored.
        fs::write(backup2.join("manifest"), manifest.join("\n") + "\n").unwrap();
        let (stdout, stderr) = run(&backup2, 1);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("daemon-reload"), "{stderr}");
        // Round-20 F20-P2-2: file source is a symlink to a
        // victim file -- loud, zero EXEC, victim untouched.
        let mut file_manifest = manifest.clone();
        file_manifest[0] = format!("{}\tfile\txboard-api.service", dests[0]);
        fs::write(backup2.join("manifest"), file_manifest.join("\n") + "\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, backup2.join("xboard-api.service")).unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("source-not-regular"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "zero EXEC: {stdout}");
        assert_eq!(fs::read(&victim).unwrap(), b"KEEP");
        // Missing source: same loud refusal, zero EXEC.
        fs::remove_file(backup2.join("xboard-api.service")).unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=1 restored=0"), "{stdout} {stderr}");
        assert!(stderr.contains("source-not-regular"), "{stderr}");
        assert!(!stdout.contains("EXEC"), "zero EXEC: {stdout}");
        // Legit regular-file source passes validation.
        fs::write(backup2.join("xboard-api.service"), b"OLD-UNIT").unwrap();
        let (stdout, stderr) = run(&backup2, 0);
        assert!(stdout.contains("rc=0 restored=1"), "{stdout} {stderr}");
        assert!(stdout.contains("EXEC stage"), "{stdout}");
    }

    // ---- Round-19 batch 1 (F19-P1-1 + F19-P2-1) ----

    fn round19_arm_move_fault(v: u8) {
        ROUND19_MOVE_FAULT.with(|f| f.set(v));
    }

    /// Build the trash-segment failure intermediate through
    /// the REAL forward step: cross-device copy path forced,
    /// failure injected at `fault` (1=fsync after trash
    /// rename, 2=trash delete, 3=fsync after trash delete).
    /// Returns (cfg, backup_dir, mig_target, mig_backup,
    /// step-after-failure, persisted-records).
    fn round19_trash_failure_shape(
        root: &Path,
        fault: u8,
    ) -> (
        UpdateCliConfig,
        PathBuf,
        PathBuf,
        PathBuf,
        SwapStepRecord,
        Vec<SwapStepRecord>,
    ) {
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            root,
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[],
            &[("0001.sql", b"OLD-MIG-1"), ("0003.sql", b"NEW-MIG-3")],
        );
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup.clone()),
            false,
            true,
        );
        let mut persisted: Vec<SwapStepRecord> = Vec::new();
        round19_arm_move_fault(fault);
        let res = execute_swap_step_persisted(&mut step, &mut |rec| {
            persisted.push(rec.clone());
            Ok(())
        });
        round19_arm_move_fault(0);
        assert!(res.is_err(), "trash-segment failure must surface");
        assert!(
            !mig_target.exists(),
            "target was renamed to trash before the failure"
        );
        assert_eq!(
            fs::read(mig_backup.join("0002.sql")).unwrap(),
            b"OLD-MIG-2",
            "backup holds the complete old tree"
        );
        assert!(
            step.target_moved_aside,
            "round19: step marked invertible at the failure point"
        );
        assert!(
            persisted.last().is_some_and(|r| r.target_moved_aside),
            "round19: moved-aside marking was persisted"
        );
        (cfg, backup_dir, mig_target, mig_backup, step, persisted)
    }

    #[test]
    fn round19_trash_failure_auto_rollback_restores_old_tree() {
        // F19-P1-1 / N11: for each trash-segment failure
        // point, the AUTOMATIC rollback entry
        // (rollback_swap_steps, as apply calls it) must
        // restore the complete old tree and only then report
        // RolledBack. The record handed to it is the
        // swap_started-only shape (marking lost), so this
        // also proves entry promote on the automatic road.
        for fault in [1u8, 2, 3] {
            let root = tmpdir(&format!("round19-trash-auto-{fault}"));
            let (cfg, backup_dir, mig_target, mig_backup, step, _persisted) =
                round19_trash_failure_shape(&root, fault);
            // Record as persisted before the failure marking:
            // swap_started only, not invertible.
            let mut recorded = step.clone();
            recorded.target_moved_aside = false;
            recorded.completed = false;
            let mut state = round16_state(vec![recorded.clone()]);
            state.state = upd::UpdateState::Applying;
            state.backup_dir = Some(backup_dir);
            state.migrations_may_have_applied = true;
            state.save(&cfg.apply_state_path()).unwrap();
            temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
                round16_block_on(rollback_swap_steps(&cfg, &[recorded], false, &mut state));
            });
            assert_eq!(format!("{:?}", state.state), "RolledBack", "fault {fault}");
            assert_eq!(
                fs::read(mig_target.join("0001.sql")).unwrap(),
                b"OLD-MIG-1",
                "fault {fault}: old tree restored"
            );
            assert_eq!(
                fs::read(mig_target.join("0002.sql")).unwrap(),
                b"OLD-MIG-2",
                "fault {fault}: complete old tree, not the new one"
            );
            assert!(
                !mig_target.join("0003.sql").exists(),
                "fault {fault}: new migrations not left behind"
            );
            assert!(!mig_backup.exists(), "fault {fault}: backup consumed");
            assert_eq!(fs::read(cfg.install_root.join(".env")).unwrap(), b"OLD-ENV");
            let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
            assert_eq!(format!("{:?}", loaded.state), "RolledBack");
        }
    }

    #[test]
    fn round19_trash_failure_manual_rollback_restores_old_tree() {
        // F19-P1-1 manual road: same fault-generated
        // intermediate, record swap_started-only, recovered
        // through rollback_last.
        let root = tmpdir("round19-trash-manual");
        let (cfg, backup_dir, mig_target, _mig_backup, step, _persisted) =
            round19_trash_failure_shape(&root, 2);
        let mut recorded = step;
        recorded.target_moved_aside = false;
        recorded.completed = false;
        let mut state = round16_state(vec![recorded]);
        state.state = upd::UpdateState::Applying;
        state.backup_dir = Some(backup_dir);
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(mig_target.join("0002.sql")).unwrap(), b"OLD-MIG-2");
        assert!(!mig_target.join("0003.sql").exists());
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round19_stale_trash_subset_not_already_inverted() {
        // F19-P2-1 / N12: backup = complete old {0001,0002},
        // target = complete new {0001,0002,0003} (additive
        // superset), stale rollback-trash = previous
        // generation {0001,0002}, invert_started persisted.
        // Retry must INVERT (install the old backup), never
        // delete the backup as already-inverted debris.
        let root = tmpdir("round19-stale-trash");
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[
                ("0001.sql", b"OLD-MIG-1"),
                ("0002.sql", b"OLD-MIG-2"),
                ("0003.sql", b"NEW-MIG-3"),
            ],
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[],
        );
        let trash = mig_target.with_extension("rollback-trash");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("0001.sql"), b"OLD-MIG-1").unwrap();
        fs::write(trash.join("0002.sql"), b"OLD-MIG-2").unwrap();
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup.clone()),
            true,
            true,
        );
        step.invert_started_round16 = true;
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.rollback_phase_round16 = Some("inverting".to_string());
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(mig_target.join("0002.sql")).unwrap(), b"OLD-MIG-2");
        assert!(
            !mig_target.join("0003.sql").exists(),
            "old tree installed, new migrations gone"
        );
        assert!(!mig_backup.exists(), "backup consumed by invert");
        assert!(!trash.exists(), "stale trash cleaned");
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round19_true_subset_residual_still_already_inverted() {
        // F19-P2-1 guard rail: the TRUE legacy shape (target
        // complete old, backup truncated residual, trash =
        // new tree with a file the target lacks) must still
        // read as already-inverted: complete target kept,
        // residual backup + trash cleaned.
        let root = tmpdir("round19-true-subset");
        let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[("0001.sql", b"OLD-MIG-1"), ("0002.sql", b"OLD-MIG-2")],
            &[("0001.sql", b"OLD-MIG-1")],
            &[],
        );
        let trash = mig_target.with_extension("rollback-trash");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("0001.sql"), b"OLD-MIG-1").unwrap();
        fs::write(trash.join("0002.sql"), b"OLD-MIG-2").unwrap();
        fs::write(trash.join("0003.sql"), b"NEW-MIG-3").unwrap();
        let mut step = round16_step(
            mig_staged,
            mig_target.clone(),
            Some(mig_backup.clone()),
            true,
            true,
        );
        step.invert_started_round16 = true;
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        state.backup_dir = Some(backup_dir);
        state.rollback_phase_round16 = Some("inverting".to_string());
        state.save(&cfg.apply_state_path()).unwrap();
        temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
            round16_block_on(rollback_last(&cfg, false)).unwrap();
        });
        assert_eq!(fs::read(mig_target.join("0002.sql")).unwrap(), b"OLD-MIG-2");
        assert!(!mig_target.join("0003.sql").exists());
        assert!(!mig_backup.exists(), "residual backup debris removed");
        assert!(!trash.exists());
        let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
        assert_eq!(format!("{:?}", loaded.state), "RolledBack");
    }

    #[test]
    fn round19_job_wait_sleep_never_overshoots() {
        // F19-P2-5: tail sleep is min(5s, remaining).
        assert_eq!(
            job_wait_sleep_round19(Duration::from_secs(590), Duration::from_secs(600)),
            Duration::from_secs(5)
        );
        assert_eq!(
            job_wait_sleep_round19(Duration::from_millis(597_500), Duration::from_secs(600)),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            job_wait_sleep_round19(Duration::from_secs(601), Duration::from_secs(600)),
            Duration::ZERO
        );
    }

    #[test]
    fn round19_subset_listing_counts_empty_dirs() {
        // F19-P2-1 listing口径: empty directories count in
        // subset/same-content evidence.
        let root = tmpdir("round19-listing-empty");
        let a = root.join("a");
        let b = root.join("b");
        fs::create_dir_all(a.join("empty-a")).unwrap();
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("f.txt"), b"F").unwrap();
        fs::write(b.join("f.txt"), b"F").unwrap();
        fs::write(b.join("g.txt"), b"G").unwrap();
        assert!(
            !paths_strict_subset_round18(&a, &b),
            "a's empty dir is not in b: not a subset"
        );
        assert!(!paths_same_content_round15(&a, &b));
        fs::create_dir_all(b.join("empty-a")).unwrap();
        assert!(
            paths_strict_subset_round18(&a, &b),
            "with the empty dir present a is a strict subset"
        );
    }

    // ---- Round-20 batch 3 (F20-P2-1 / N17) ----

    #[test]
    fn round20_below_floor_trash_failure_fails_loud_not_rolled_back() {
        // F20-P2-1 / N17 entry injection: the OLD migrations
        // tree is below the content floor (no .sql), the
        // forward move dies in the trash segment (fault 2),
        // backup = complete old tree, target missing. The
        // step must be marked invertible, and BOTH rollback
        // entries must end loud Failed with the backup
        // unconsumed -- never RolledBack over a missing
        // target.
        for manual in [false, true] {
            let root = tmpdir(&format!("round20-below-floor-{manual}"));
            let (cfg, backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
                &root,
                &[("README.txt", b"OLD-README")],
                &[],
                &[("0001.sql", b"NEW-MIG-1")],
            );
            let mut step = round16_step(
                mig_staged,
                mig_target.clone(),
                Some(mig_backup.clone()),
                false,
                true,
            );
            round19_arm_move_fault(2);
            let res = execute_swap_step_persisted(&mut step, &mut |_| Ok(()));
            round19_arm_move_fault(0);
            assert!(res.is_err(), "trash-segment failure surfaces");
            assert!(!mig_target.exists(), "target renamed to trash");
            assert_eq!(
                fs::read(mig_backup.join("README.txt")).unwrap(),
                b"OLD-README",
                "backup holds the complete (below-floor) old tree"
            );
            assert!(
                step.target_moved_aside,
                "round20: below-floor backup still marks the step invertible"
            );
            // Record with the marking lost: entry promote
            // must also refuse to skip it.
            let mut recorded = step.clone();
            recorded.target_moved_aside = false;
            recorded.completed = false;
            let mut state = round16_state(vec![recorded.clone()]);
            state.state = upd::UpdateState::Applying;
            state.backup_dir = Some(backup_dir);
            state.migrations_may_have_applied = true;
            state.save(&cfg.apply_state_path()).unwrap();
            if manual {
                let err = temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
                    round16_block_on(rollback_last(&cfg, false))
                })
                .unwrap_err();
                assert!(
                    err.to_string().contains("backup"),
                    "manual rollback refuses loudly: {err}"
                );
            } else {
                temp_env::with_vars([("DATABASE_URL", None::<&str>)], || {
                    round16_block_on(rollback_swap_steps(&cfg, &[recorded], false, &mut state));
                });
                assert_eq!(
                    format!("{:?}", state.state),
                    "Failed",
                    "automatic rollback must NOT report RolledBack"
                );
                assert!(
                    state.error.as_deref().is_some_and(|e| e.contains("backup")),
                    "loud error names the backup: {:?}",
                    state.error
                );
                let loaded = ApplyStateFile::load(&cfg.apply_state_path()).unwrap();
                assert_eq!(format!("{:?}", loaded.state), "Failed");
            }
            assert!(
                mig_backup.join("README.txt").exists(),
                "backup NOT consumed (manual repair surface kept)"
            );
            assert!(!mig_target.exists(), "target not silently recreated");
        }
    }

    #[test]
    fn round20_below_floor_unstarted_step_not_promoted() {
        // Guard rail for the promote gate removal: an
        // UNSTARTED below-floor step (target == backup,
        // staged new) still matches no evidence branch and
        // is not promoted (A7 unchanged).
        let root = tmpdir("round20-below-floor-unstarted");
        let (_cfg, _backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[("README.txt", b"OLD-README")],
            &[("README.txt", b"OLD-README")],
            &[("0001.sql", b"NEW-MIG-1")],
        );
        let step = round16_step(mig_staged, mig_target, Some(mig_backup), false, true);
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 0);
        assert!(!state.swap_steps[0].target_moved_aside);

        // MISSING backup (consumed/finishable shape: live new
        // target, staged gone, swap_started) must NOT promote
        // either -- only a present-but-below-floor backup does.
        let root = tmpdir("round20-missing-backup");
        let (_cfg, _backup_dir, mig_target, mig_backup, mig_staged) = round18_mig_shape(
            &root,
            &[("0001.sql", b"NEW-MIG-1")],
            &[("README.txt", b"OLD-README")],
            &[("0001.sql", b"NEW-MIG-1")],
        );
        fs::remove_dir_all(&mig_backup).unwrap();
        fs::remove_dir_all(&mig_staged).unwrap();
        let mut step = round16_step(mig_staged, mig_target, Some(mig_backup), false, true);
        step.swap_started_round16 = true;
        let mut state = round16_state(vec![step]);
        state.state = upd::UpdateState::Failed;
        assert_eq!(promote_unrecorded_swap_steps_round15(&mut state), 0);
        assert!(!state.swap_steps[0].target_moved_aside);
    }

    #[test]
    fn round30_migration_retry_classifier() {
        // F30-P2-1 (`round30_migration_connect_retry`):
        // connection errors retry; fail-closed refusals
        // (Internal, e.g. unknown-applied) never do.
        use xboard_core::error::AppError;
        assert!(migration_error_is_connection_round30(&AppError::Database(
            sqlx::Error::PoolTimedOut
        )));
        assert!(migration_error_is_connection_round30(&AppError::Database(
            sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "refused",
            ))
        )));
        assert!(!migration_error_is_connection_round30(&AppError::Internal(
            anyhow::anyhow!("database has applied migrations this binary does not embed")
        )));
        assert!(!migration_error_is_connection_round30(&AppError::Database(
            sqlx::Error::RowNotFound
        )));
    }
}
