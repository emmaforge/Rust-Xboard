//! WS5 self-update — admin API (`V2\Admin\UpdateController` in the PHP panel:
//! `checkUpdate` / `executeUpdate`).
//!
//! The API shape mirrors the original (check / execute / status / rollback) but
//! NOT the mechanism: the PHP panel pulled git and ran migrations in-process.
//! Here the API process never swaps its own binary — `execute` / `rollback`
//! only validate and spawn the detached `xboard-cli update …` step (Worker B),
//! then return immediately. The CLI owns download / verify / staging / swap /
//! migration / health-check-gated rollback and writes progress to the on-disk
//! state file; `status` reads that file plus the `update.*` settings keys.
//!
//! ## WS5 shared contracts (do not change unilaterally)
//! - Channel: GitHub Releases of the repo in env `UPDATE_REPO` (`owner/repo`).
//!   Unset => check reports "not configured", execute refuses. NEVER defaults
//!   to upstream `huangming774/rust-xboard`.
//! - Current version = workspace Cargo version (`0.3.0`); semver compare vs
//!   the release tag minus a leading `v`. Prereleases skipped unless
//!   `UPDATE_ALLOW_PRERELEASE=1`.
//! - Release asset: `xboard-rust-<tag>-linux-amd64.tar.gz` / `-linux-arm64.tar.gz`
//!   per runtime arch; signature verification lives in the engine/CLI
//!   (Worker A/B); the API never sees the signing key and never logs secrets.
//! - Staging/state dir: env `UPDATE_DIR`, default `/app/data/updates`.
//!   On-disk state file: `{UPDATE_DIR}/state.json`. Lock file:
//!   `{UPDATE_DIR}/update.lock` (owned by the CLI — the API never creates
//!   it with its own pid, or the CLI would refuse to start as "already in
//!   progress" — but the API MAY remove a stale one: see
//!   `ensure_not_in_progress`, R-M7).
//! - Settings keys (Worker A engine + Worker B CLI): `update.check_cache`
//!   (engine-owned `CachedCheck` JSON — the API never writes this key),
//!   `update.last_check`, `update.last_status`, `update.state`,
//!   `update.target_tag`, `update.error`, `update.updated_at`,
//!   `update.current_version`. API-only extras: `update.previous_version`
//!   (version running before the claimed update, for rollback),
//!   `update.progress`, `update.backup_path` (read fallback only).
//!
//! ## Integration state
//! - Worker A engine (`crates/core/src/services/update.rs`) HAS landed:
//!   `check` delegates to `UpdateService::check_for_updates`, and
//!   `UpdateState` is re-exported from the engine (not redefined here).
//!   The wire `UpdateInfo` below is the API's projection of the engine's
//!   `UpdateInfo` (adds `configured` / `channel` / `release_url` /
//!   `asset_name` / `signing_configured` / `checked_at`, which the engine
//!   type does not carry).
//! - Worker B CLI (`crates/api/src/bin/update_apply.rs`) IS wired:
//!   `xboard-cli.rs` parses `update check/download/apply/rollback/status`
//!   and `update_apply.rs` is a module of the `xboard-cli` binary, so
//!   `xboard-cli update apply` exists as a runnable command. The spawn
//!   argv used here (`update apply --tag <tag>`, `update rollback`)
//!   matches B's `UpdateAction` design. (An earlier revision of this
//!   header said the CLI was "not yet wired" — stale since the CLI wiring
//!   landed; fixed with the R-L27 re-audit finding.)
//! - A/B state-file shapes differ (engine `UpdateStateRecord { state, tag,
//!   detail, updated_at }` vs CLI `ApplyStateFile { state, current_version,
//!   target_tag, staged_dir, backup_dir, pg_backup, error, … }`); the
//!   status reader below accepts both (plus `target_version` /
//!   `backup_path` / `step` aliases). The coordinator should converge them.
//!
//! ## Claim durability (R-L9 — residual race, recorded honestly)
//! The in-process `UPDATE_CLAIM_MUTEX` below serializes claims only
//! within THIS API process. The durable cross-process claim is twofold:
//! (1) this route writes `update.state = applying` (+ `previous_version`)
//! to the settings store BEFORE spawning, so any other API replica that
//! reads status sees an active state and refuses; (2) the detached CLI
//! holds the on-disk file lock (`<UPDATE_DIR>/update.lock`, pid-checked,
//! stale locks cleared by pid) for the WHOLE apply/rollback — verified in
//! `update_apply.rs`, where the lock guard lives for the entire
//! `apply_update` / `rollback_last` call. What remains is a small TOCTOU
//! window between one replica's idle check and its claim write: two
//! replicas that both pass the check in that window both spawn, and the
//! second CLI then fails CLOSED on the file lock (its apply records
//! `Failed`; the panel is never corrupted). Closing that window would
//! need an atomic compare-and-swap on shared storage (e.g. a Postgres
//! advisory lock); that is not built here.
//!
//! ## Audit
//! POST mutations (`execute`, `rollback`) are audit-logged automatically by
//! `admin_secure_path_and_audit_middleware` (same existing path as every other
//! admin POST: `resolve_audit_action` + `record_audit_log`). GETs are not
//! logged by that middleware by design, so `update_check` records its audit
//! row explicitly. No request payload here contains secrets; the signing key
//! is never read or logged by this module.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::LazyLock;

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use utoipa::ToSchema;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use xboard_core::error::AppError;
use xboard_core::services::admin::dto::NewAuditLog;
use xboard_core::services::admin::resolve_audit_action;
pub use xboard_core::services::update::UpdateState;
use xboard_core::services::update::{
    SHA256SUMS_NAME, SHA256SUMS_SIG_NAME, UpdateConfig, UpdateService, UpdateStateRecord,
    clear_stale_update_lock, current_version as engine_current_version, expected_asset_name,
    parse_release_version, read_private_file_limited, read_staged_manifest, resolve_system_binary,
    validate_tag, write_update_state,
};
use xboard_core::settings::SettingService;

use crate::extractors::AdminUser;
use crate::response::{ApiEnvelope, ApiResult};
use crate::routes::admin::OptionalFlexibleBody;
use crate::state::AppState;

/// Current panel version: the workspace Cargo version (shared contract).
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Name of the on-disk state file inside `UPDATE_DIR` (written by the CLI).
const STATE_FILE_NAME: &str = "state.json";
/// In-progress lock file inside `UPDATE_DIR` (CLI-owned; API only reads it).
const LOCK_FILE_NAME: &str = "update.lock";
/// CLI stdout/stderr log inside `UPDATE_DIR`.
const CLI_LOG_FILE_NAME: &str = "update-cli.log";

/// Serializes `execute`/`rollback` claim+spawn within this API process so
/// two concurrent requests cannot both pass the idle check before either
/// claims the update (single-binary deployment: one API process).
static UPDATE_CLAIM_MUTEX: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

// =============================================================================
// Wire types
// =============================================================================

/// API projection of the engine's `UpdateInfo`: the engine's fields plus
/// the channel/configured diagnostics the admin UI needs.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub is_local_newer: bool,
    /// False when `UPDATE_REPO` is unset — no network call was made.
    pub configured: bool,
    /// The configured `owner/repo` channel, if any.
    pub channel: Option<String>,
    pub release_notes: Option<String>,
    pub release_url: Option<String>,
    pub published_at: Option<String>,
    pub prerelease: bool,
    /// Expected asset name for this host's arch, if a release was found.
    pub asset_name: Option<String>,
    /// Whether the update-signing public key is configured (value never exposed).
    pub signing_configured: bool,
    pub checked_at: String,
    /// True when this payload came from the 24 h cache (incl. upstream failure).
    pub from_cache: bool,
    /// Upstream error that made the check fall back to cache/default, if any.
    pub check_error: Option<String>,
}

/// Live update status: on-disk CLI state overlaid on the `update.*` settings.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateStatusResponse {
    pub state: UpdateState,
    pub current_version: String,
    pub target_version: Option<String>,
    /// Human-readable current step (CLI `detail`/`step`, or `update.progress`).
    pub progress: Option<String>,
    /// Last failure message, verbatim, when `state == failed`.
    pub error: Option<String>,
    pub backup_path: Option<String>,
    pub updated_at: Option<String>,
    /// Round-7 F7-P2-2: true while the rollback acceptance marker
    /// (data/migrate-allow-unknown.env) is in effect -- the panel
    /// is running an old binary against newer applied migrations
    /// and the operator still owes the restore-or-forward choice.
    pub migration_unknown_accepted: bool,
    /// Round-8 F8-P2-1: the legacy systemd drop-in (second
    /// acceptance source, root-only removal) is still present.
    /// `migration_unknown_accepted` already includes it; this field
    /// distinguishes the source so the operator knows a marker
    /// delete alone will not restore fail-closed.
    pub migration_unknown_legacy_dropin: bool,
    /// Round-8 B8-P1-2: another API instance holds the
    /// single-instance advisory lock against this database.
    pub multi_instance_detected: bool,
    /// Round-9 B9-P2-8: "single" | "detected" | "unknown"
    /// (guard could not verify -- distinct from proven single).
    pub multi_instance_status: String,
    /// Round-9 F9-P1-2: polkit rule missing/unreadable/stale
    /// reason; None when both units' grants verified.
    pub polkit_rule_stale: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateCheckQuery {
    /// Bypass the 24 h check cache and query GitHub live (manual check).
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ExecuteUpdateRequest {
    /// Release tag to install (e.g. `v0.3.0`); omitted => latest from check.
    pub tag: Option<String>,
    /// H12 step-up: admin password re-entry is REQUIRED to execute or
    /// roll back an update (a stolen session alone must not be able
    /// to trigger code replacement). Never logged/audited.
    pub password: Option<String>,
    /// H12 step-up: TOTP/recovery code, required when the admin has
    /// 2FA enabled. Never logged/audited.
    pub code: Option<String>,
}

/// Step-up body for rollback (same H12 rule as execute).
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct RollbackUpdateRequest {
    pub password: Option<String>,
    pub code: Option<String>,
}

/// Immediate response to `execute` / `rollback`: the detached step runs on.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct UpdateActionResponse {
    pub state: UpdateState,
    pub tag: Option<String>,
    pub message: String,
}

// =============================================================================
// Small helpers
// =============================================================================

/// H12: verify step-up credentials before execute/rollback. Fails
/// closed when the two-factor service is unavailable.
async fn require_step_up(
    state: &AppState,
    admin_id: i64,
    password: Option<&str>,
    code: Option<&str>,
) -> ApiResult<()> {
    let password = password.unwrap_or("");
    if password.is_empty() {
        return Err(AppError::business(403, 403003, "执行更新需要重新输入管理员密码").into());
    }
    let svc = state.two_factor_service()?;
    svc.verify_step_up(admin_id, password, code).await?;
    Ok(())
}

fn state_is_active(state: UpdateState) -> bool {
    matches!(
        state,
        UpdateState::Checking
            | UpdateState::Downloading
            | UpdateState::Verifying
            | UpdateState::Staged
            | UpdateState::Applying
    )
}

/// Parses a state string from either state-file shape (engine snake_case
/// or CLI `Display` snake_case; tolerant of PascalCase too).
fn parse_state_str(s: &str) -> Option<UpdateState> {
    match s.trim().to_ascii_lowercase().as_str() {
        "idle" => Some(UpdateState::Idle),
        "checking" => Some(UpdateState::Checking),
        "downloading" => Some(UpdateState::Downloading),
        "verifying" => Some(UpdateState::Verifying),
        "staged" => Some(UpdateState::Staged),
        "applying" => Some(UpdateState::Applying),
        "applied" => Some(UpdateState::Applied),
        "failed" => Some(UpdateState::Failed),
        "rolledback" | "rolled_back" => Some(UpdateState::RolledBack),
        _ => None,
    }
}

fn update_dir() -> PathBuf {
    UpdateConfig::from_env().update_dir
}

/// `xboard-cli` binary path; tests override with `XBOARD_UPDATE_CLI`
/// (e.g. `/bin/true`) so no real CLI step is ever spawned in tests.
fn cli_binary() -> String {
    // F-M15: env override is an operator trust boundary, but require
    // an absolute path so a PATH plant can never be picked up.
    if let Ok(v) = std::env::var("XBOARD_UPDATE_CLI")
        && !v.trim().is_empty()
        && std::path::Path::new(v.trim()).is_absolute()
    {
        return v.trim().to_string();
    }
    // Host installs keep xboard-cli next to xboard-api (e.g.
    // /opt/xboard-rust/bin/), which is not on systemd's default PATH, so a
    // bare "xboard-cli" lookup fails there. Prefer the sibling binary;
    // fall back to the PATH name for layouts that install it system-wide.
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("xboard-cli");
        if sibling.exists() {
            return sibling.to_string_lossy().into_owned();
        }
    }
    "xboard-cli".to_string()
}

fn now_iso() -> String {
    // Round-18 F18-P2-1 (`round18_claim_nanos`): nanosecond
    // precision. Second-precision claims could not be ordered
    // against the nanosecond apply.json terminal record: a
    // new claim in the same second as the previous terminal
    // was misread as the old claim and cleared by the guard
    // (double spawn, flock as only backstop).
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

/// Round-18 F18-P2-1: apply.json terminal state strictly
/// newer than every active claim timestamp, for the status
/// read side (the guard already cross-checks; status kept
/// reporting Applying for up to 6h after the guard cleared).
/// Strictly newer: an equal timestamp cannot prove the
/// terminal record belongs to the active claim's run.
fn terminal_apply_overrides_active_round18(
    dir: &std::path::Path,
    active_claim_ats: &[Option<chrono::DateTime<Utc>>],
) -> Option<UpdateState> {
    let apply = read_apply_state(dir)?;
    let state = apply.parsed_state()?;
    if !matches!(
        state,
        UpdateState::Applied | UpdateState::Failed | UpdateState::RolledBack
    ) {
        return None;
    }
    let apply_at = apply.recorded_at()?;
    if active_claim_ats
        .iter()
        .all(|at| at.is_some_and(|claim_at| apply_at > claim_at))
    {
        Some(state)
    } else {
        None
    }
}

// =============================================================================
// Status resolution (settings + on-disk state JSON)
// =============================================================================

/// On-disk state, tolerant of BOTH shapes in the tree: the engine's
/// `UpdateStateRecord { state, tag, detail, updated_at }` and the CLI's
/// `UpdateStateFile { state, current_version, target_tag, staged_dir,
/// backup_dir, pg_backup, error, updated_at }`. All fields optional: a
/// partially-written or older file must never break the status endpoint.
/// (Variant spellings are separate fields, NOT serde aliases: a file that
/// carries two spellings of one value — e.g. both `backup_dir` and
/// `pg_backup` — would otherwise fail to parse as a duplicate field.)
#[derive(Debug, Default, Deserialize)]
struct DiskUpdateState {
    state: Option<String>,
    target_version: Option<String>,
    target_tag: Option<String>,
    tag: Option<String>,
    progress: Option<String>,
    detail: Option<String>,
    step: Option<String>,
    error: Option<String>,
    backup_path: Option<String>,
    backup_dir: Option<String>,
    pg_backup: Option<String>,
    current_version: Option<String>,
    previous_version: Option<String>,
    updated_at: Option<String>,
}

fn update_time(value: &str) -> Option<chrono::DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

impl DiskUpdateState {
    fn parsed_state(&self) -> Option<UpdateState> {
        self.state.as_deref().and_then(parse_state_str)
    }

    fn recorded_at(&self) -> Option<chrono::DateTime<Utc>> {
        self.updated_at.as_deref().and_then(update_time)
    }

    // The engine also writes Staged mid-apply, with only an archive in
    // binaries. A standalone CLI download writes Staged AFTER extraction.
    // This checks progress only. The CLI still verifies both files and
    // the signature before every apply.
    fn completed_download(&self, dir: &std::path::Path) -> bool {
        if self.parsed_state() != Some(UpdateState::Staged) || self.progress_text().is_some() {
            return false;
        }
        let Some(tag) = self.tag.as_deref().filter(|t| validate_tag(t).is_ok()) else {
            return false;
        };
        let stage = dir.join(tag);
        let payload = stage.join("payload");
        if !stage.symlink_metadata().is_ok_and(|m| m.is_dir())
            || !payload.symlink_metadata().is_ok_and(|m| m.is_dir())
        {
            return false;
        }
        let Ok(manifest) = read_staged_manifest(&stage) else {
            return false;
        };
        let Ok(asset) = expected_asset_name(tag, std::env::consts::ARCH) else {
            return false;
        };
        let binaries = [payload.join("xboard-api"), payload.join("xboard-cli")];
        manifest.tag == tag
            && manifest.staged_dir == stage
            && manifest.asset_name == asset
            && manifest.binaries == binaries
            && self
                .recorded_at()
                .zip(update_time(&manifest.verified_at))
                .is_some_and(|(record, verified)| record >= verified)
            && binaries
                .into_iter()
                .chain([
                    stage.join(asset),
                    stage.join(SHA256SUMS_NAME),
                    stage.join(SHA256SUMS_SIG_NAME),
                ])
                .all(|p| {
                    p.symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.len() > 0)
                })
    }

    fn target(&self) -> Option<&str> {
        self.target_version
            .as_deref()
            .or(self.target_tag.as_deref())
            .or(self.tag.as_deref())
    }

    fn progress_text(&self) -> Option<&str> {
        self.progress
            .as_deref()
            .or(self.detail.as_deref())
            .or(self.step.as_deref())
    }

    fn backup(&self) -> Option<&str> {
        self.backup_dir
            .as_deref()
            .or(self.pg_backup.as_deref())
            .or(self.backup_path.as_deref())
    }
}

fn read_apply_state(dir: &std::path::Path) -> Option<DiskUpdateState> {
    // CLI-owned apply.json: same tolerant shape, same capped
    // no-follow read as state.json.
    let raw = read_private_file_limited(&dir.join("apply.json"), 1024 * 1024).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn read_disk_state(dir: &std::path::Path) -> Option<DiskUpdateState> {
    // R3 P1-23: O_NOFOLLOW + regular-file + 1 MiB capped read
    // (state file is API-writable; a symlink/FIFO plant must not
    // be followed or hang the status endpoint).
    let path = dir.join(STATE_FILE_NAME);
    let raw = read_private_file_limited(&path, 1024 * 1024).ok()?;
    serde_json::from_slice(&raw).ok()
}

async fn opt_setting(settings: &SettingService, key: &str) -> Option<String> {
    match settings.get_opt_string(key).await {
        Ok(Some(v)) if !v.trim().is_empty() => Some(v),
        _ => None,
    }
}

async fn settings_update_state(settings: &SettingService) -> Option<UpdateState> {
    for key in ["update.state", "update.last_status"] {
        if let Some(state) = opt_setting(settings, key)
            .await
            .and_then(|v| parse_state_str(&v))
        {
            return Some(state);
        }
    }
    None
}

async fn read_status(settings: &SettingService) -> UpdateStatusResponse {
    let dir = update_dir();
    let instance_status = xboard_core::db::multi_instance_status();
    let mut out = UpdateStatusResponse {
        state: UpdateState::Idle,
        current_version: CURRENT_VERSION.to_string(),
        target_version: None,
        progress: None,
        error: None,
        backup_path: None,
        updated_at: None,
        // Round-8 F8-P2-1/P2-2: parsed acceptance (env/marker/
        // drop-in), not mere marker existence.
        migration_unknown_accepted: xboard_core::db::migrate_allow_unknown_accepted(),
        migration_unknown_legacy_dropin: xboard_core::db::legacy_migrate_dropin_present(),
        multi_instance_detected: instance_status == "detected",
        multi_instance_status: instance_status.to_string(),
        // Round-10 F10-P1-2: validate the unit name the same way
        // the updater CLI does before checking grants for it.
        polkit_rule_stale: xboard_core::db::polkit_rule_stale_reason(
            &xboard_core::db::validate_systemd_unit(
                &std::env::var("UPDATE_SYSTEMD_UNIT").unwrap_or_else(|_| "xboard-api".to_string()),
            ),
        ),
    };

    // Claims come from the API. The CLI reports progress and outcomes on disk.
    out.state = settings_update_state(settings)
        .await
        .unwrap_or(UpdateState::Idle);
    out.target_version = opt_setting(settings, "update.target_tag").await;
    out.progress = opt_setting(settings, "update.progress").await;
    out.error = opt_setting(settings, "update.error").await;
    out.backup_path = opt_setting(settings, "update.backup_path").await;
    out.updated_at = opt_setting(settings, "update.updated_at").await;
    let settings_at = out.updated_at.as_deref().and_then(update_time);
    let mut active_ats = Vec::new();
    let settings_active = state_is_active(out.state);
    if settings_active {
        active_ats.push(settings_at);
    }

    if let Some(disk) = read_disk_state(&dir) {
        if let Some(backup) = disk.backup().filter(|v| !v.trim().is_empty()) {
            out.backup_path = Some(backup.to_owned());
        }
        let state = disk.parsed_state();
        let disk_at = disk.recorded_at();
        let disk_outcome = disk.completed_download(&dir)
            || matches!(
                state,
                Some(UpdateState::Failed | UpdateState::Applied | UpdateState::RolledBack)
            );
        // A new claim can fail before the CLI ever writes to disk. A tie
        // protects an active claim, but cannot establish a newer failure.
        let prefer_settings = disk_outcome
            && settings_at.zip(disk_at).is_some_and(|(claim, previous)| {
                (settings_active && claim >= previous)
                    || (out.state == UpdateState::Failed && out.error.is_some() && claim > previous)
            });
        if prefer_settings {
            if settings_active {
                out.error = None;
            } else {
                out.progress = None;
            }
        } else {
            if let Some(state) = state {
                out.state = state;
                if state_is_active(state) {
                    active_ats.push(disk_at);
                }
            }
            // A terminal record owns its own detail. A previous error must
            // not mask a new failure reported in the engine's detail field.
            if disk_outcome {
                out.error = None;
                out.progress = None;
            }
            for (field, value) in [
                (&mut out.target_version, disk.target()),
                (&mut out.progress, disk.progress_text()),
                (&mut out.error, disk.error.as_deref()),
                (&mut out.updated_at, disk.updated_at.as_deref()),
            ] {
                if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
                    *field = Some(value.to_owned());
                }
            }
        }
    }
    // A terminal apply must be strictly newer than all active claims.
    // Missing timestamps keep blocking. A live lock always wins.
    if state_is_active(out.state)
        && update_lock_state(&dir) != UpdateLockState::Live
        && let Some(terminal) = terminal_apply_overrides_active_round18(&dir, &active_ats)
    {
        out.state = terminal;
    }

    // A failed state's `detail`/`progress` doubles as the error text when
    // no dedicated error field is present (engine record shape).
    if out.state == UpdateState::Failed && out.error.is_none() {
        out.error = out.progress.clone();
    }

    // During execute, the engine records Staged (and the CLI may still be
    // downloading/verifying) while the detached updater keeps running
    // under the update lock. Report Applying in that window: the update
    // is in flight, not parked at "staged" awaiting an admin action —
    // otherwise the panel stops polling and never sees Applied.
    if matches!(
        out.state,
        UpdateState::Staged | UpdateState::Downloading | UpdateState::Verifying
    ) && update_lock_state(&dir) == UpdateLockState::Live
    {
        out.state = UpdateState::Applying;
    }

    out
}

/// Previous version available for rollback: the version recorded when the
/// update was claimed, else the on-disk backup location.
async fn previous_version(
    settings: &SettingService,
    apply: Option<DiskUpdateState>,
) -> Option<String> {
    // R3 P1-26: ONE authority order, no fake authority. The CLI's
    // apply.json `previous_version` (recorded by the apply that
    // took the backup, P0-3) wins; the settings claim record is
    // the fallback for a claim whose CLI has not written apply
    // state yet; a backup path alone only proves a rollback
    // target exists (labelled by apply.json current_version).
    // The old code read `current_version` from state.json — a
    // field the shared record never carries — so that branch was
    // dead while claiming apply.json authority.
    if let Some(v) = apply
        .as_ref()
        .and_then(|d| d.previous_version.as_deref())
        .filter(|v| !v.trim().is_empty())
    {
        return Some(v.to_string());
    }
    if let Some(v) = opt_setting(settings, "update.previous_version").await {
        return Some(v);
    }
    let apply = apply?;
    if apply.backup().is_some_and(|v| !v.trim().is_empty()) {
        return apply.current_version.filter(|v| !v.trim().is_empty());
    }
    None
}

/// What the lockfile says about a running updater.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateLockState {
    /// No lock file at all.
    Absent,
    /// A lock held by a live pid.
    Live,
    /// A stale lock was just cleared (dead holder pid).
    Stale,
}

/// Lock outcome for `dir` (clearing a stale lock as a side effect — the
/// same pid rule the CLI's `acquire_update_lock` uses, R-M7).
fn update_lock_state(dir: &std::path::Path) -> UpdateLockState {
    if !dir.join(LOCK_FILE_NAME).exists() {
        UpdateLockState::Absent
    } else if clear_stale_update_lock(dir) {
        UpdateLockState::Stale
    } else {
        UpdateLockState::Live
    }
}

/// The signals the in-progress guard decides on.
#[derive(Debug, Clone, Copy)]
struct ProgressSignals {
    /// `update.state` (or legacy `update.last_status`) from the settings store.
    settings_state: Option<UpdateState>,
    /// Age of the settings `update.updated_at` record, when parseable.
    settings_age_secs: Option<u64>,
    /// State from the on-disk `state.json` (written by the detached CLI).
    disk_state: Option<UpdateState>,
    /// Age of the on-disk state record, when parseable.
    disk_age_secs: Option<u64>,
    lock: UpdateLockState,
    /// Round-17 F17-P2-1 (`round17_guard_apply_terminal`):
    /// apply.json holds a TERMINAL state at least as new as
    /// every active claim (disk/settings). The terminal save
    /// order is apply.json -> shared state.json -> settings,
    /// so a shared/settings write failure (or a kill between
    /// them) left state.json claiming Applying for up to
    /// 6 hours while apply.json already said Applied/Failed/
    /// RolledBack. A terminal apply record newer than the
    /// active claims proves the run finished; an OLDER
    /// terminal record proves nothing (a new run may have
    /// claimed since) and must not clear the guard.
    apply_terminal_newer_than_active: bool,
}

/// Outcome of the in-progress guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgressDecision {
    /// Nothing is running; proceed.
    Clear,
    /// An update is genuinely in flight; refuse.
    Blocked,
    /// The recorded state says active but no live updater holds the lock:
    /// the previous run died. The caller must reset the state to Failed
    /// before proceeding.
    Stale,
}

/// A settings claim older than this with no lock file and no active disk
/// state means the detached CLI never started (it creates the lock first,
/// within milliseconds of spawn). Younger claims are the spawn window of
/// another replica's in-flight claim, so they still block.
const CLAIM_WITHOUT_LOCK_STALE_SECS: u64 = 60;

/// R3 P1-26: an ACTIVE disk state with NO lock file used to block
/// forever (no proof of death was ever accepted). After this age
/// with no lock and no state progress, the run is treated as
/// dead and reset. Long enough that a live CLI whose lock was
/// deleted by hand is not raced in practice; the flock identity
/// checks are the second line of defence.
const DISK_ACTIVE_WITHOUT_LOCK_STALE_SECS: u64 = 6 * 3600;

/// Decide whether a new execute/rollback may proceed (R-M7). Pure, so the
/// rule is unit-testable without a settings store.
///
/// * A live lock always blocks, whatever the state says — a live updater
///   is running.
/// * An active disk state (written by the CLI) blocks unless the lock was
///   just cleared as stale (holder provably dead), or the lock is
///   absent AND the disk record has not progressed for
///   `DISK_ACTIVE_WITHOUT_LOCK_STALE_SECS` (R3 P1-26 age recovery:
///   a missing lock must not wedge the panel forever).
/// * An active settings-only state (the route's claim, no disk state from
///   the CLI) with no lock blocks while fresh (spawn window) and is stale
///   once older than `CLAIM_WITHOUT_LOCK_STALE_SECS` — the CLI never
///   materialized the claim.
fn decide_progress(sig: &ProgressSignals) -> ProgressDecision {
    if sig.lock == UpdateLockState::Live {
        return ProgressDecision::Blocked;
    }
    if sig.apply_terminal_newer_than_active {
        return ProgressDecision::Clear;
    }
    if let Some(disk) = sig.disk_state
        && state_is_active(disk)
    {
        return match sig.lock {
            UpdateLockState::Stale => ProgressDecision::Stale,
            UpdateLockState::Absent
                if sig
                    .disk_age_secs
                    .is_some_and(|age| age >= DISK_ACTIVE_WITHOUT_LOCK_STALE_SECS) =>
            {
                ProgressDecision::Stale
            }
            _ => ProgressDecision::Blocked,
        };
    }
    if let Some(settings) = sig.settings_state
        && state_is_active(settings)
    {
        if sig.lock == UpdateLockState::Stale {
            return ProgressDecision::Stale;
        }
        return match sig.settings_age_secs {
            Some(age) if age >= CLAIM_WITHOUT_LOCK_STALE_SECS => ProgressDecision::Stale,
            _ => ProgressDecision::Blocked,
        };
    }
    ProgressDecision::Clear
}

/// Read the guard signals: lock outcome (clearing a stale lock as a side
/// effect — the same pid rule the CLI's `acquire_update_lock` uses, R-M7),
/// the settings state + age, and the on-disk CLI state.
async fn progress_signals(settings: &SettingService) -> ProgressSignals {
    let dir = update_dir();
    let lock = update_lock_state(&dir);
    let settings_state = settings_update_state(settings).await;
    let settings_updated_at = opt_setting(settings, "update.updated_at")
        .await
        .as_deref()
        .and_then(update_time);
    let settings_age_secs = settings_updated_at
        .map(|dt| Utc::now().signed_duration_since(dt).num_seconds().max(0) as u64);
    disk_progress_signals_round17(
        &dir,
        settings_state,
        settings_age_secs,
        settings_updated_at,
        lock,
    )
}

/// Disk half of the guard signals (state.json + apply.json),
/// split out so the round-17 A25 injection test can build the
/// exact intermediate file shape (apply.json terminal +
/// state.json Applying + no lock) and run the guard decision
/// on it without a settings store.
fn disk_progress_signals_round17(
    dir: &std::path::Path,
    settings_state: Option<UpdateState>,
    settings_age_secs: Option<u64>,
    settings_updated_at: Option<chrono::DateTime<Utc>>,
    lock: UpdateLockState,
) -> ProgressSignals {
    // Exclude only a completed standalone download from the disk guard.
    // The live lock and any settings claim still block independently.
    let disk = read_disk_state(dir)
        .filter(|record| lock != UpdateLockState::Absent || !record.completed_download(dir));
    let disk_state = disk.as_ref().and_then(DiskUpdateState::parsed_state);
    let disk_updated_at = disk.as_ref().and_then(DiskUpdateState::recorded_at);
    let disk_age_secs =
        disk_updated_at.map(|dt| Utc::now().signed_duration_since(dt).num_seconds().max(0) as u64);
    let apply = read_apply_state(dir);
    let apply_state = apply.as_ref().and_then(DiskUpdateState::parsed_state);
    let apply_updated_at = apply.as_ref().and_then(DiskUpdateState::recorded_at);
    let apply_terminal = matches!(
        apply_state,
        Some(UpdateState::Applied | UpdateState::Failed | UpdateState::RolledBack)
    );
    // Terminal apply record at least as new as every ACTIVE
    // claim. An active claim with an unparseable timestamp
    // cannot be proven older, so it keeps blocking.
    let newer_than = |active: Option<UpdateState>, at: Option<chrono::DateTime<Utc>>| -> bool {
        match active {
            Some(state) if state_is_active(state) => match (apply_updated_at, at) {
                // Round-18 F18-P2-1: strictly newer (claims
                // are nanosecond now; equality cannot prove
                // the terminal belongs to this claim's run).
                (Some(apply_at), Some(claim_at)) => apply_at > claim_at,
                _ => false,
            },
            _ => true,
        }
    };
    let apply_terminal_newer_than_active = apply_terminal
        && (disk_state.is_some_and(state_is_active) || settings_state.is_some_and(state_is_active))
        && newer_than(disk_state, disk_updated_at)
        && newer_than(settings_state, settings_updated_at);
    ProgressSignals {
        settings_state,
        settings_age_secs,
        disk_state,
        disk_age_secs,
        lock,
        apply_terminal_newer_than_active,
    }
}

/// In-progress guard shared by `execute` and `rollback` (R-M7). Refuses
/// while an update is genuinely in flight; clears a stale lock and resets
/// a stale active state (settings AND on-disk state file) to Failed so a
/// crashed apply stops wedging the admin UI at 422 forever. Returns the
/// merged status on success so callers can reuse it (e.g. the rollback
/// handler's already-rolled-back check).
async fn ensure_not_in_progress(
    settings: &SettingService,
) -> Result<UpdateStatusResponse, AppError> {
    let status = read_status(settings).await;
    let sig = progress_signals(settings).await;
    match decide_progress(&sig) {
        ProgressDecision::Clear => Ok(status),
        ProgressDecision::Blocked => Err(AppError::validation(format!(
            "已有更新正在进行（状态：{}），请等待完成后再试",
            status.state.as_str()
        ))),
        ProgressDecision::Stale => {
            // The previous run died: reset the record in both places so
            // the new request (and the UI) stops seeing a phantom
            // in-flight update. Best-effort on the disk write — the
            // settings reset alone unblocks the next guard read.
            let _ = write_settings_state(
                settings,
                UpdateState::Failed,
                status.target_version.as_deref(),
                None,
                Some("上一次更新进程已终止（锁已失效），状态已重置"),
            )
            .await;
            let _ = write_update_state(
                &update_dir(),
                &UpdateStateRecord::new(
                    UpdateState::Failed,
                    status.target_version.clone(),
                    Some("上一次更新进程已终止（锁已失效），状态已重置".to_string()),
                ),
            );
            Ok(status)
        }
    }
}

/// F-M15: write the claim keys in ONE save_batch (atomic in the
/// store) and surface failures — previously each key was set
/// separately with errors ignored, so a failed claim still spawned
/// the updater.
async fn write_settings_state(
    settings: &SettingService,
    state: UpdateState,
    target: Option<&str>,
    progress: Option<&str>,
    error: Option<&str>,
) -> Result<(), AppError> {
    write_settings_state_with_previous(settings, state, target, progress, error, None).await
}

/// R3 P1-26: the execute claim is ONE save_batch including
/// `update.previous_version` — previously the claim and the
/// previous-version record were two writes, so a crash/failure
/// between them left an Applying claim with a stale (or missing)
/// rollback version.
async fn write_settings_state_with_previous(
    settings: &SettingService,
    state: UpdateState,
    target: Option<&str>,
    progress: Option<&str>,
    error: Option<&str>,
    previous_version: Option<&str>,
) -> Result<(), AppError> {
    let mut entries: std::collections::HashMap<String, serde_json::Value> =
        std::collections::HashMap::new();
    entries.insert(
        "update.state".to_string(),
        serde_json::Value::String(state.as_str().to_string()),
    );
    if let Some(t) = target {
        entries.insert(
            "update.target_tag".to_string(),
            serde_json::Value::String(t.to_string()),
        );
    }
    // Clear the prior run's error or step in the same atomic write.
    for (key, value) in [("update.progress", progress), ("update.error", error)] {
        entries.insert(
            key.to_owned(),
            serde_json::Value::String(value.unwrap_or_default().to_owned()),
        );
    }
    if let Some(v) = previous_version {
        entries.insert(
            "update.previous_version".to_string(),
            serde_json::Value::String(v.to_string()),
        );
    }
    entries.insert(
        "update.updated_at".to_string(),
        serde_json::Value::String(now_iso()),
    );
    settings.save_batch(&entries).await
}

// =============================================================================
// Detached CLI spawn (never awaited; never runs the swap in-process)
// =============================================================================

/// Open the CLI log file for the detached child's stdio (created on
/// demand; null when the log cannot be opened).
fn cli_log_stdio(dir: &std::path::Path) -> (Stdio, Stdio) {
    use std::fs::OpenOptions;
    let _ = std::fs::create_dir_all(dir);
    // F-M15: refuse symlinks, 0600, rotate at 10 MiB.
    let log_path = dir.join(CLI_LOG_FILE_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&log_path) {
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&log_path);
        } else if meta.len() > 10 * 1024 * 1024 {
            let _ = std::fs::rename(&log_path, log_path.with_extension("log.1"));
        }
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(0o400000); // O_NOFOLLOW
    }
    match opts.open(&log_path) {
        Ok(file) => match file.try_clone() {
            Ok(clone) => (Stdio::from(file), Stdio::from(clone)),
            Err(_) => (Stdio::null(), Stdio::null()),
        },
        Err(_) => (Stdio::null(), Stdio::null()),
    }
}

/// Spawn `xboard-cli …` detached: stdin/stdout/stderr redirected to a log
/// file (or null when the log cannot be opened), no wait, no pipes held by
/// the API process. The child outlives the HTTP request by design.
///
/// Detachment (R-L20): the child is spawned under `setsid(1)` so it runs
/// in a NEW session, not merely as an orphan of the API's process group —
/// a signal to the API's group (or the API dying) cannot take the updater
/// down with it. `setsid` forks only when it is a process-group leader,
/// otherwise it execs the program directly; either way the updater ends
/// up in a new session. If `setsid` is missing (it ships in util-linux,
/// present in the Debian runtime image), fall back to a direct spawn and
/// log a warning: the updater then survives only via orphan reparenting
/// to PID 1, and becomes a zombie until the entrypoint next reaps.
fn spawn_detached_cli(
    dir: &std::path::Path,
    args: &[&str],
) -> std::io::Result<std::process::Child> {
    spawn_detached_cli_as(dir, &cli_binary(), args)
}

/// Whether the CLI binary resolves (so a missing `xboard-cli` still fails
/// at spawn time instead of silently never running: `setsid` reports a
/// successful spawn even when the program it execs does not exist).
fn cli_binary_exists(cli: &str) -> bool {
    let path = std::path::Path::new(cli);
    if path.components().count() > 1 {
        path.exists()
    } else {
        std::env::var_os("PATH")
            .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(cli).exists()))
    }
}

/// `spawn_detached_cli` with an explicit binary path (the production call
/// passes `cli_binary()`; tests pass a stub so no env mutation is needed).
fn spawn_detached_cli_as(
    dir: &std::path::Path,
    cli: &str,
    args: &[&str],
) -> std::io::Result<std::process::Child> {
    if !cli_binary_exists(cli) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("update CLI binary not found: {cli}"),
        ));
    }
    let (stdout, stderr) = cli_log_stdio(dir);
    // F-M15: resolve setsid from fixed system dirs, never PATH.
    match Command::new(resolve_system_binary("setsid"))
        .arg(cli)
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
    {
        Ok(child) => Ok(child),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                "setsid not found; spawning xboard-cli directly (updater survives only via orphan reparenting)"
            );
            let (stdout, stderr) = cli_log_stdio(dir);
            Command::new(cli)
                .args(args)
                .stdin(Stdio::null())
                .stdout(stdout)
                .stderr(stderr)
                .spawn()
        }
        Err(e) => Err(e),
    }
}

// =============================================================================
// Version check (delegates to the Worker A engine)
// =============================================================================

/// Project the engine's `UpdateInfo` onto the API wire shape. Pure, so
/// the failure mapping is unit-testable.
///
/// R-M14: a live-check failure with NO cache must be an error, not a "no
/// update" answer — the admin UI would otherwise show "up to date" when
/// the check actually failed (the CLI errors in this case too). A failure
/// WITH cached info still returns the cached payload (with `check_error`
/// set), like the engine and the CLI.
fn project_check_info(
    info: xboard_core::services::update::UpdateInfo,
    channel: String,
    signing_configured: bool,
) -> Result<UpdateInfo, AppError> {
    if info.check_error.is_some() && info.tag.is_empty() {
        return Err(AppError::Internal(anyhow::anyhow!(
            "live update check failed and no cached info exists: {}",
            info.check_error.as_deref().unwrap_or_default()
        )));
    }
    let latest_version = if info.tag.is_empty() {
        None
    } else {
        Some(info.tag.clone())
    };
    let release_url = info.html_url.clone().or_else(|| {
        latest_version
            .as_ref()
            .map(|tag| format!("https://github.com/{channel}/releases/tag/{tag}"))
    });
    let asset_name = latest_version
        .as_ref()
        .and_then(|tag| expected_asset_name(tag, std::env::consts::ARCH).ok());
    Ok(UpdateInfo {
        current_version: info.current_version,
        latest_version,
        update_available: info.has_update,
        is_local_newer: info.is_local_newer,
        configured: true,
        channel: Some(channel),
        release_notes: info.release_notes,
        release_url,
        published_at: info.published_at,
        prerelease: info.prerelease,
        asset_name,
        signing_configured,
        checked_at: now_iso(),
        from_cache: info.from_cache,
        check_error: info.check_error,
    })
}

/// Check the configured channel via the engine. Repo unset => the
/// "not configured" info (no network call, no error). Upstream failure is
/// handled inside the engine (cached info, else a "no update" default
/// with `check_error` set) — `project_check_info` turns the no-cache
/// failure into an error instead of a false "up to date".
async fn check_update(settings: &SettingService, force: bool) -> Result<UpdateInfo, AppError> {
    let config = UpdateConfig::from_env();
    let channel = config.repo.clone();
    let signing_configured = !config.signing_public_key_hex.trim().is_empty();
    let Some(repo) = channel.clone() else {
        return Ok(UpdateInfo {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            update_available: false,
            is_local_newer: false,
            configured: false,
            channel: None,
            release_notes: None,
            release_url: None,
            published_at: None,
            prerelease: false,
            asset_name: None,
            signing_configured,
            checked_at: now_iso(),
            from_cache: false,
            check_error: None,
        });
    };

    let svc = UpdateService::from_env(Some(settings.clone()))
        .map_err(|e| AppError::Internal(anyhow::Error::new(e)))?;
    debug_assert_eq!(engine_current_version(), CURRENT_VERSION);
    let info = svc.check_for_updates(force).await?;
    project_check_info(info, repo, signing_configured)
}

// =============================================================================
// Handlers
// =============================================================================

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/update/check",
    tag = "AdminUpdate",
    security(("bearer_auth" = [])),
    params(
        ("secure_path" = String, Path, description = "Dynamic admin secure path"),
        ("force" = Option<bool>, Query, description = "Bypass the 24 h check cache and query GitHub live (manual check)")
    ),
    responses(
        (status = 200, description = "Latest release info (24 h cached unless force=true; cached info returned on upstream failure)", body = ApiEnvelope<UpdateInfo>)
    )
)]
pub async fn update_check(
    State(state): State<AppState>,
    Path(secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    Query(query): Query<UpdateCheckQuery>,
) -> ApiResult<Json<ApiEnvelope<UpdateInfo>>> {
    let svc = state.admin_service()?;
    let info = check_update(svc.settings(), query.force).await?;
    // GETs are not audit-logged by the admin middleware, so record this
    // read explicitly through the same audit path (action `update.check`).
    // F-M15: never persist the real secure_path in the audit log.
    let _ = &secure_path;
    let log = NewAuditLog {
        admin_id: admin.user().id,
        action: resolve_audit_action("/api/v2/{secure_path}/update/check"),
        method: "GET".to_string(),
        uri: "/api/v2/{secure_path}/update/check".to_string(),
        request_data: None,
        ip: None,
    };
    if let Err(err) = svc.record_audit_log(log).await {
        tracing::warn!(error = %err, "failed to record update.check audit log");
    }
    Ok(ApiEnvelope::success(info))
}

#[utoipa::path(
    get,
    path = "/api/v2/{secure_path}/update/status",
    tag = "AdminUpdate",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    responses(
        (status = 200, description = "Current update state (on-disk CLI state + update.* settings)", body = ApiEnvelope<UpdateStatusResponse>)
    )
)]
pub async fn update_status(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(_admin): AdminUser,
) -> ApiResult<Json<ApiEnvelope<UpdateStatusResponse>>> {
    let svc = state.admin_service()?;
    Ok(ApiEnvelope::success(read_status(svc.settings()).await))
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/update/execute",
    tag = "AdminUpdate",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = ExecuteUpdateRequest,
    responses(
        (status = 200, description = "Detached update step started; poll /update/status for progress", body = ApiEnvelope<UpdateActionResponse>),
        (status = 403, description = "Step-up re-authentication failed (password, plus 2FA code when enabled)"),
        (status = 422, description = "Channel not configured, update already in progress, or target not newer")
    )
)]
pub async fn update_execute(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<ExecuteUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<UpdateActionResponse>>> {
    // H12 step-up BEFORE any claim/spawn.
    require_step_up(
        &state,
        admin.user().id,
        req.password.as_deref(),
        req.code.as_deref(),
    )
    .await?;
    let _claim = UPDATE_CLAIM_MUTEX.lock().await;
    let svc = state.admin_service()?;
    let settings = svc.settings();

    // 1. No update already in progress (stale locks / stale states are
    // cleared by the guard, R-M7).
    let _status = ensure_not_in_progress(settings).await?;

    // 2. Channel must be configured (never defaults to upstream).
    if UpdateConfig::from_env().repo.is_none() {
        return Err(
            AppError::validation("更新渠道未配置（请设置 UPDATE_REPO 为 owner/repo）").into(),
        );
    }

    // 2b. Up-front signing check (R-M14): without a signing public key
    // the CLI fails closed later at download, after the API already
    // reported "update started". Refuse here instead, for explicit-tag
    // and latest-tag executes alike — neither can succeed without a key.
    if UpdateConfig::from_env()
        .signing_public_key_hex
        .trim()
        .is_empty()
    {
        return Err(AppError::validation(
            "更新签名公钥未配置（请设置 UPDATE_SIGNING_PUBLIC_KEY），无法验证发布包，拒绝执行",
        )
        .into());
    }

    // 3. Resolve + validate the target tag (explicit tag, else latest check).
    let tag = match req.tag.filter(|t| !t.trim().is_empty()) {
        // F-M15: normalize a bare version to the v-prefixed tag the
        // CLI looks up exactly on GitHub.
        Some(t) => {
            let t = t.trim().to_string();
            if t.starts_with('v') || t.starts_with('V') {
                format!("v{}", &t[1..])
            } else {
                format!("v{t}")
            }
        }
        None => {
            let info = check_update(settings, false).await?;
            match info.latest_version {
                Some(v) if info.update_available => v,
                _ => {
                    return Err(AppError::validation("当前已是最新版本，没有可用的更新").into());
                }
            }
        }
    };
    let target = parse_release_version(&tag).ok_or_else(|| {
        AppError::validation(format!("目标版本 `{tag}` 不是有效的 semver 版本号"))
    })?;
    let current =
        parse_release_version(CURRENT_VERSION).expect("workspace version is valid semver");
    if target <= current {
        return Err(AppError::validation(format!(
            "目标版本 {tag} 不高于当前版本 {CURRENT_VERSION}"
        ))
        .into());
    }
    // H12: prerelease targets need the explicit opt-in even when the
    // tag is typed by hand.
    if !target.pre.is_empty() && !UpdateConfig::from_env().allow_prerelease {
        return Err(AppError::validation(format!(
            "目标版本 {tag} 是预发布版本，未开启 UPDATE_ALLOW_PRERELEASE 时拒绝执行"
        ))
        .into());
    }

    // 4. Claim the update in the settings store, then spawn detached. The
    // HTTP request returns immediately; the CLI owns every later transition
    // (it creates `update.lock` and rewrites the state file + settings).
    // F-M15: claim write failure must NOT spawn the updater.
    write_settings_state_with_previous(
        settings,
        UpdateState::Applying,
        Some(&tag),
        Some("update step started"),
        None,
        Some(CURRENT_VERSION),
    )
    .await?;
    let tag_arg = tag.clone();
    match spawn_detached_cli(&update_dir(), &["update", "apply", "--tag", &tag_arg]) {
        Ok(_child) => Ok(ApiEnvelope::success(UpdateActionResponse {
            state: UpdateState::Applying,
            tag: Some(tag),
            message: "更新已开始执行（已先备份），请通过状态接口跟踪进度".to_string(),
        })),
        Err(err) => {
            let _ = write_settings_state(
                settings,
                UpdateState::Failed,
                Some(&tag),
                None,
                Some(&format!("无法启动更新进程：{err}")),
            )
            .await;
            Err(AppError::Internal(anyhow::anyhow!(
                "failed to spawn xboard-cli update apply: {err}"
            ))
            .into())
        }
    }
}

#[utoipa::path(
    post,
    path = "/api/v2/{secure_path}/update/rollback",
    tag = "AdminUpdate",
    security(("bearer_auth" = [])),
    params(("secure_path" = String, Path, description = "Dynamic admin secure path")),
    request_body = RollbackUpdateRequest,
    responses(
        (status = 200, description = "Detached rollback step started; poll /update/status for progress", body = ApiEnvelope<UpdateActionResponse>),
        (status = 403, description = "Step-up re-authentication failed (password, plus 2FA code when enabled)"),
        (status = 422, description = "Rollback already in progress, or no previous version/backup exists")
    )
)]
pub async fn update_rollback(
    State(state): State<AppState>,
    Path(_secure_path): Path<String>,
    AdminUser(admin): AdminUser,
    OptionalFlexibleBody(req): OptionalFlexibleBody<RollbackUpdateRequest>,
) -> ApiResult<Json<ApiEnvelope<UpdateActionResponse>>> {
    // H12 step-up BEFORE any claim/spawn.
    require_step_up(
        &state,
        admin.user().id,
        req.password.as_deref(),
        req.code.as_deref(),
    )
    .await?;
    let _claim = UPDATE_CLAIM_MUTEX.lock().await;
    let svc = state.admin_service()?;
    let settings = svc.settings();

    // Same in-progress guard as `execute` (stale locks / stale states
    // are cleared by the guard, R-M7).
    let status = ensure_not_in_progress(settings).await?;

    // A rollback that already happened consumes the backups: refuse a
    // second rollback with no intervening apply (R-H2 — the CLI refuses
    // too, but the API must not spawn a doomed step that only reports
    // failure after the fact). `canRollback` in the admin UI goes false
    // on the same state.
    // A later download can replace state.json but cannot replenish the
    // backups described by apply.json. Use one snapshot for both checks.
    let apply = read_apply_state(&update_dir());
    if status.state == UpdateState::RolledBack
        || apply.as_ref().and_then(DiskUpdateState::parsed_state) == Some(UpdateState::RolledBack)
    {
        return Err(AppError::validation(
            "已经回滚过一次（状态为 rolled_back），没有新的更新可回滚；备份已在上次回滚中消耗",
        )
        .into());
    }

    // Rollback needs a previous binary to restore; it does NOT need the
    // update channel configured.
    let prev = previous_version(settings, apply).await.ok_or_else(|| {
        AppError::validation("没有可回滚的上一个版本（未找到备份或上一个版本记录）")
    })?;

    // NOTE: the shared UpdateState enum has no RollingBack value; the
    // rollback flight is recorded as Applying with progress "rollback"
    // (open question for Worker A: add a RollingBack state). The CLI
    // overwrites the state with RolledBack/Failed when it finishes.
    write_settings_state(
        settings,
        UpdateState::Applying,
        Some(&prev),
        Some("rollback"),
        None,
    )
    .await?;
    match spawn_detached_cli(&update_dir(), &["update", "rollback"]) {
        Ok(_child) => Ok(ApiEnvelope::success(UpdateActionResponse {
            state: UpdateState::Applying,
            tag: Some(prev),
            message: "回滚已开始执行，请通过状态接口跟踪进度".to_string(),
        })),
        Err(err) => {
            let _ = write_settings_state(
                settings,
                UpdateState::Failed,
                Some(&prev),
                None,
                Some(&format!("无法启动回滚进程：{err}")),
            )
            .await;
            Err(AppError::Internal(anyhow::anyhow!(
                "failed to spawn xboard-cli update rollback: {err}"
            ))
            .into())
        }
    }
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .routes(routes!(update_check))
        .routes(routes!(update_status))
        .routes(routes!(update_execute))
        .routes(routes!(update_rollback))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xboard_core::services::update::UpdateInfo as EngineUpdateInfo;

    fn engine_info(tag: &str, check_error: Option<&str>) -> EngineUpdateInfo {
        EngineUpdateInfo {
            has_update: !tag.is_empty(),
            is_local_newer: false,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: tag.trim_start_matches('v').to_string(),
            tag: tag.to_string(),
            release_notes: None,
            html_url: None,
            prerelease: false,
            published_at: None,
            assets: vec![],
            from_cache: false,
            check_error: check_error.map(str::to_string),
        }
    }

    // ---- R-M14: check projection -----------------------------------------

    #[test]
    fn project_check_info_errors_when_live_check_fails_with_no_cache() {
        let info = engine_info("", Some("connection refused"));
        let err = project_check_info(info, "example/xboard-rust".to_string(), true).unwrap_err();
        // `AppError::Internal` displays a generic sanitized message, so
        // assert on the carried anyhow payload, not on `Display`.
        assert!(
            matches!(&err, AppError::Internal(e) if e.to_string().contains("no cached info exists")),
            "expected Internal error carrying 'no cached info exists', got {err:?}"
        );
    }

    #[test]
    fn project_check_info_keeps_cached_info_on_live_failure() {
        let mut info = engine_info("v0.3.0", Some("connection refused"));
        info.from_cache = true;
        let out = project_check_info(info, "example/xboard-rust".to_string(), true).unwrap();
        assert!(out.update_available);
        assert!(out.from_cache);
        assert_eq!(out.check_error.as_deref(), Some("connection refused"));
        assert_eq!(out.latest_version.as_deref(), Some("v0.3.0"));
    }

    #[test]
    fn project_check_info_maps_a_good_check() {
        let info = engine_info("v0.3.0", None);
        let out = project_check_info(info, "example/xboard-rust".to_string(), false).unwrap();
        assert!(out.update_available);
        assert!(!out.signing_configured);
        assert_eq!(out.channel.as_deref(), Some("example/xboard-rust"));
        assert_eq!(
            out.asset_name.as_deref(),
            expected_asset_name("v0.3.0", std::env::consts::ARCH)
                .ok()
                .as_deref()
        );
    }

    // ---- R-M7: in-progress decision table --------------------------------

    fn signals(
        settings_state: Option<UpdateState>,
        settings_age_secs: Option<u64>,
        disk_state: Option<UpdateState>,
        lock: UpdateLockState,
    ) -> ProgressSignals {
        ProgressSignals {
            settings_state,
            settings_age_secs,
            disk_state,
            disk_age_secs: None,
            lock,
            apply_terminal_newer_than_active: false,
        }
    }

    #[test]
    fn decide_progress_blocks_live_lock_and_clears_stale() {
        // A live lock always blocks, whatever the state says.
        assert_eq!(
            decide_progress(&signals(None, None, None, UpdateLockState::Live)),
            ProgressDecision::Blocked
        );
        assert_eq!(
            decide_progress(&signals(
                Some(UpdateState::Idle),
                None,
                Some(UpdateState::Applied),
                UpdateLockState::Live
            )),
            ProgressDecision::Blocked
        );

        // Stale lock + active disk state: the run died, reset and proceed.
        assert_eq!(
            decide_progress(&signals(
                None,
                None,
                Some(UpdateState::Applying),
                UpdateLockState::Stale
            )),
            ProgressDecision::Stale
        );

        // Active disk state with no lock file at all still blocks: there
        // is no proof the run died (the lock may have been deleted by
        // hand while the CLI runs). This is the existing
        // "downloading state file, no lock" behaviour.
        assert_eq!(
            decide_progress(&signals(
                None,
                None,
                Some(UpdateState::Downloading),
                UpdateLockState::Absent
            )),
            ProgressDecision::Blocked
        );

        // R3 P1-26: active disk state, no lock, aged past the
        // recovery threshold -> stale (was: blocked forever).
        let mut aged = signals(
            None,
            None,
            Some(UpdateState::Downloading),
            UpdateLockState::Absent,
        );
        aged.disk_age_secs = Some(DISK_ACTIVE_WITHOUT_LOCK_STALE_SECS);
        assert_eq!(decide_progress(&aged), ProgressDecision::Stale);
        aged.disk_age_secs = Some(DISK_ACTIVE_WITHOUT_LOCK_STALE_SECS - 1);
        assert_eq!(decide_progress(&aged), ProgressDecision::Blocked);

        // Settings-only claim (route claimed, CLI never wrote disk state)
        // with no lock: fresh claims are the spawn window (block), old
        // claims mean the CLI never started (stale).
        assert_eq!(
            decide_progress(&signals(
                Some(UpdateState::Applying),
                Some(0),
                None,
                UpdateLockState::Absent
            )),
            ProgressDecision::Blocked
        );
        assert_eq!(
            decide_progress(&signals(
                Some(UpdateState::Applying),
                Some(CLAIM_WITHOUT_LOCK_STALE_SECS),
                None,
                UpdateLockState::Absent
            )),
            ProgressDecision::Stale
        );

        // Idle everywhere: clear. A rolled-back state is not active, so
        // it clears here too — the rollback handler refuses it separately
        // (R-H2), this guard only answers "is something running?".
        assert_eq!(
            decide_progress(&signals(None, None, None, UpdateLockState::Absent)),
            ProgressDecision::Clear
        );
        assert_eq!(
            decide_progress(&signals(
                None,
                None,
                Some(UpdateState::RolledBack),
                UpdateLockState::Absent
            )),
            ProgressDecision::Clear
        );
    }

    #[test]
    fn round17_guard_apply_terminal_clears_stale_applying() {
        // F17-P2-1 / A25 injection shape: apply.json terminal
        // (newer) + state.json Applying + no lock -> guard
        // clears by the terminal record instead of blocking
        // for 6 hours. Older terminal record -> still blocked
        // (a new run may have claimed since). Live lock ->
        // blocked regardless.
        let dir = std::env::temp_dir().join(format!(
            "xboard-round17-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // Relative timestamps: fixed dates age past the 6h
        // stale threshold and flip Blocked to Stale.
        let claim_at = Utc::now() - chrono::Duration::minutes(10);
        let terminal_at = claim_at + chrono::Duration::minutes(5);
        let older_at = claim_at - chrono::Duration::hours(1);
        let fmt_ts = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
        std::fs::write(
            dir.join(STATE_FILE_NAME),
            format!(
                r#"{{"state":"applying","tag":"v9.9.9","updated_at":"{}"}}"#,
                fmt_ts(claim_at)
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("apply.json"),
            format!(
                r#"{{"state":"applied","target_tag":"v9.9.9","updated_at":"{}"}}"#,
                fmt_ts(terminal_at)
            ),
        )
        .unwrap();
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Absent);
        assert_eq!(decide_progress(&sig), ProgressDecision::Clear);
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Live);
        assert_eq!(decide_progress(&sig), ProgressDecision::Blocked);
        // Older terminal apply record: no proof this run finished.
        std::fs::write(
            dir.join("apply.json"),
            format!(
                r#"{{"state":"applied","target_tag":"v0.3.0","updated_at":"{}"}}"#,
                fmt_ts(older_at)
            ),
        )
        .unwrap();
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Absent);
        assert_eq!(decide_progress(&sig), ProgressDecision::Blocked);
        // Settings claim newer than terminal apply: blocked.
        std::fs::write(
            dir.join("apply.json"),
            format!(
                r#"{{"state":"failed","target_tag":"v9.9.9","updated_at":"{}"}}"#,
                fmt_ts(terminal_at)
            ),
        )
        .unwrap();
        let settings_at = terminal_at + chrono::Duration::minutes(5);
        let sig = disk_progress_signals_round17(
            &dir,
            Some(UpdateState::Applying),
            Some(0),
            Some(settings_at),
            UpdateLockState::Absent,
        );
        assert_eq!(decide_progress(&sig), ProgressDecision::Blocked);
    }

    // ---- R-L20: detached spawn runs in a new session ----------------------

    /// Session id (field 6) of `/proc/<pid>/stat`. The comm field is
    /// parenthesised and may contain spaces, so fields are read after
    /// the last `)`.
    fn session_of(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(") ")?.1;
        let mut fields = after.split_whitespace();
        let _state = fields.next()?;
        let _ppid = fields.next()?;
        let _pgrp = fields.next()?;
        fields.next()?.parse().ok()
    }

    #[test]
    fn detached_cli_runs_in_a_new_session() {
        let dir = std::env::temp_dir().join(format!(
            "xboard-spawn-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The sleeper records its own pid: `setsid` forks when the caller
        // is a process-group leader, so the pid `spawn` returns is then
        // the (immediately exiting) setsid parent — a zombie whose
        // `/proc/<pid>/stat` still shows the API's session (0 in this
        // sandbox). The pid in the marker file is always the process that
        // actually runs in the new session (`sh` execs `sleep`, same pid).
        let marker = dir.join("child.pid");
        let script = format!("echo $$ > {}; exec sleep 30", marker.display());
        let mut child = spawn_detached_cli_as(&dir, "/bin/sh", &["-c", &script]).unwrap();
        let pid = (0..50)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                std::fs::read_to_string(&marker)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
            })
            .expect("detached sleeper must record its pid");
        let child_session = session_of(pid).expect("detached child must still be alive to check");
        let own_session = session_of(std::process::id()).unwrap();
        // A session leader's session id is its own pid — the strongest
        // form of the assertion, and immune to the sandbox's session 0.
        assert_eq!(
            child_session, pid,
            "setsid child must be a session leader in its own new session"
        );
        assert_ne!(
            child_session, own_session,
            "setsid child must run in a new session, not the API's"
        );
        let _ = std::process::Command::new("/bin/kill")
            .arg(pid.to_string())
            .output();
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn round18_guard_same_second_claim_and_status_override() {
        // F18-P2-1 / N10: terminal at T+0.1s, NEW claim at
        // T+0.5s (same wall second) -> guard must NOT clear
        // (the claim is newer), status must NOT override.
        // Terminal strictly after the claim -> both clear /
        // override. Equal timestamps prove nothing.
        let dir = std::env::temp_dir().join(format!(
            "xboard-round18-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base = Utc::now() - chrono::Duration::minutes(10);
        let claim_at = base + chrono::Duration::milliseconds(500);
        let fmt_ts =
            |t: chrono::DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        std::fs::write(
            dir.join(STATE_FILE_NAME),
            format!(
                r#"{{"state":"applying","tag":"v9.9.9","updated_at":"{}"}}"#,
                fmt_ts(claim_at)
            ),
        )
        .unwrap();
        let write_apply = |at: chrono::DateTime<Utc>| {
            std::fs::write(
                dir.join("apply.json"),
                format!(
                    r#"{{"state":"applied","target_tag":"v9.9.9","updated_at":"{}"}}"#,
                    fmt_ts(at)
                ),
            )
            .unwrap();
        };
        // Terminal BEFORE the same-second claim.
        write_apply(base + chrono::Duration::milliseconds(100));
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Absent);
        assert_eq!(decide_progress(&sig), ProgressDecision::Blocked);
        assert_eq!(
            terminal_apply_overrides_active_round18(&dir, &[Some(claim_at)]),
            None
        );
        // Equal timestamps: no proof.
        write_apply(claim_at);
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Absent);
        assert_eq!(decide_progress(&sig), ProgressDecision::Blocked);
        assert_eq!(
            terminal_apply_overrides_active_round18(&dir, &[Some(claim_at)]),
            None
        );
        // Terminal strictly after: clear + status override.
        write_apply(claim_at + chrono::Duration::milliseconds(100));
        let sig = disk_progress_signals_round17(&dir, None, None, None, UpdateLockState::Absent);
        assert_eq!(decide_progress(&sig), ProgressDecision::Clear);
        assert_eq!(
            terminal_apply_overrides_active_round18(&dir, &[Some(claim_at)]),
            Some(UpdateState::Applied)
        );
        // Unparseable active claim time keeps blocking status.
        assert_eq!(terminal_apply_overrides_active_round18(&dir, &[None]), None);
        // now_iso carries sub-second precision.
        assert!(now_iso().contains('.'), "claim timestamps are nanosecond");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
