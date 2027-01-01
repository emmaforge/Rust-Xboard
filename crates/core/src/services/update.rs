//! Self-update engine (WS5).
//!
//! The original PHP panel updated itself with `git pull` + `php artisan
//! migrate` from inside the running process
//! (`~/workspace/xboard-src-full/repo/app/Services/UpdateService.php`).
//! That mechanism is deliberately NOT copied here: this fork is a single
//! Rust binary + React SPAs, so updates come from **GitHub Releases
//! tarballs** of a *configured* repo, verified before anything is swapped.
//!
//! # Shared contracts (the engine, the detached CLI, and the admin API all
//! # build to these — do not change unilaterally)
//!
//! * **Channel:** GitHub Releases of the repo in env `UPDATE_REPO`
//!   (`"owner/repo"`). Unset => [`UpdateService::check_for_updates`]
//!   reports [`UpdateError::NotConfigured`] and apply refuses. The repo is
//!   NEVER defaulted to upstream `huangming774/rust-xboard` — updating
//!   from upstream would overwrite fork changes.
//! * **Current version:** workspace Cargo version (`0.3.0`, via
//!   `env!("CARGO_PKG_VERSION")`), compared as semver against the release
//!   tag minus a leading `v`. Prereleases are skipped unless
//!   `UPDATE_ALLOW_PRERELEASE=1`.
//! * **Asset:** `xboard-rust-<tag>-linux-amd64.tar.gz` /
//!   `linux-arm64.tar.gz`, selected by runtime arch
//!   (`std::env::consts::ARCH`: `x86_64` => `linux-amd64`,
//!   `aarch64` => `linux-arm64`). Each release also carries
//!   `SHA256SUMS.txt` and `SHA256SUMS.txt.sig`.
//! * **Signature scheme:** `SHA256SUMS.txt.sig` is the RAW 64-byte Ed25519
//!   signature over the exact bytes of `SHA256SUMS.txt` (NOT base64, NOT
//!   minisign format). CI signs with
//!   `openssl pkeyutl -sign -inkey <key> -rawin`. Verified here with
//!   `ed25519-dalek` (strict verification: weak keys / non-canonical `S`
//!   rejected). Public key: 32 raw bytes, hex-encoded, via env
//!   `UPDATE_SIGNING_PUBLIC_KEY` with compiled-in
//!   [`DEFAULT_UPDATE_SIGNING_PUBLIC_KEY`] (operator-committed
//!   2026-12-11 after the key ceremony). Unset/empty/whitespace env
//!   uses that compiled-in key; an explicit invalid override =>
//!   verification FAILS CLOSED. The private key must live only in
//!   the GitHub `UPDATE_SIGNING_KEY` secret and the operator's
//!   offline backup; throwaway keypairs exist only inside tests.
//! * **Staging/state dir:** env `UPDATE_DIR`, default `/app/data/updates`
//!   (Docker) or `<XBOARD_INSTALL_ROOT>/data/updates` when `UPDATE_DIR`
//!   is unset and `XBOARD_INSTALL_ROOT` is set (host install, where the
//!   systemd unit sets the install root). State is persisted in the
//!   settings store under the `update.*` keys shared with the detached CLI
//!   and the admin API —
//!   `update.check_cache` (the [`UpdateInfo`] JSON, stored as a string),
//!   `update.check_cached_at` (unix seconds, 24 h freshness window), and
//!   `update.state` (the pipeline state string; the detached CLI mirrors
//!   its state there too) — plus an on-disk state JSON
//!   ([`write_update_state`] / [`read_update_state`]) that the detached
//!   CLI and the API both read.
//! * **Migrations run AFTER the binary swap** (`sqlx migrate run`, reusing
//!   `crate::db::run_migrations`). Expand-then-contract is policy,
//!   documented in the runbook, not code.
//! * **Rollback policy:** health-check-gated; on failure restore the
//!   previous binary; PG restore ONLY if the new migration is not
//!   backwards-compatible (default: do NOT restore PG — migrations must be
//!   backwards-compatible by policy).
//!
//! # What this file does NOT do (other components own it — all wired)
//!
//! * Binary swap / restart / `sqlx migrate run` / health-check gating —
//!   the detached `xboard-cli update` step
//!   (`crates/api/src/bin/update_apply.rs`, a module of the `xboard-cli`
//!   binary; `xboard-cli.rs` wires `update check/download/apply/rollback/
//!   status`). A process cannot reliably replace its own running image.
//! * Admin API routes / admin UI / audit-log wiring —
//!   `crates/api/src/routes/admin/update.rs` and
//!   `web-admin/src/pages/UpdatesPage.tsx`.
//! * CI release signing — operator/CI work; this file only verifies.
//!
//! # PHP behaviour preserved
//!
//! Like the original `checkForUpdates`, a failed GitHub check returns the
//! cached info (even if stale) instead of erroring, and with no cache at
//! all returns a "no update" default. The 24 h cache interval
//! (`UPDATE_CHECK_INTERVAL = 86400`) is kept verbatim.
//!
//! # Deliberate deviations / fallbacks
//!
//! * **Disk-space check uses `df`, not `libc::statvfs`.** The workspace
//!   forbids `unsafe_code`, and `libc::statvfs` is an `unsafe fn`, so the
//!   call cannot compile here. `df -k --output=avail` (coreutils, present
//!   in the Debian-based runtime image) is the documented fallback; see
//!   [`free_disk_bytes`].
//! * **Downloads are streamed with a hard cap (M48).** The body is
//!   read chunk-by-chunk (`reqwest` `stream` feature) and aborted the
//!   moment it exceeds [`MAX_ASSET_BYTES`] /
//!   [`MAX_CHECKSUM_FILE_BYTES`] — a chunked response with no
//!   `Content-Length` can no longer buffer unboundedly in memory.
//! * **Download URLs are never caller-supplied.** [`UpdateService::download_release`]
//!   only fetches URLs that appear in the release's own asset list
//!   (asset, `SHA256SUMS.txt`, `SHA256SUMS.txt.sig`), so a crafted
//!   [`UpdateInfo`] cannot turn the updater into an arbitrary-URL fetcher.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chrono::Utc;
use ed25519_dalek::{Signature, VerifyingKey};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tracing::warn;
use utoipa::ToSchema;

use crate::error::AppError;
use crate::settings::SettingService;

/// GitHub API base URL used when `UPDATE_API_BASE_URL` is unset.
/// Injectable (via [`UpdateConfig::api_base_url`]) so tests can point at a
/// local stub server; production must never point this anywhere else.
pub const DEFAULT_API_BASE_URL: &str = "https://api.github.com";

/// Default staging/state directory (Docker layout).
pub const DEFAULT_UPDATE_DIR: &str = "/app/data/updates";

/// Compiled-in default Ed25519 release-signing public key (hex, 32 raw
/// bytes). Committed by the operator after the key ceremony
/// (2026-12-11); the matching private key must live only in the
/// GitHub `UPDATE_SIGNING_KEY` secret and the operator's offline
/// backup. An empty key would fail closed — see
/// [`UpdateError::MissingPublicKey`].
pub const DEFAULT_UPDATE_SIGNING_PUBLIC_KEY: &str =
    "77f801d35b505f631a61ee50e69a8a5e6a4942419bb55cfc1fe9f599f7adecd1";

/// User-Agent sent to the GitHub API (mirrors the PHP `XBoard-Update-Checker`).
const UPDATE_USER_AGENT: &str = concat!("xboard-rust-update/", env!("CARGO_PKG_VERSION"));

/// 24 h check cache, matching the PHP `UPDATE_CHECK_INTERVAL = 86400`.
pub const CHECK_CACHE_TTL_SECS: i64 = 86_400;

/// Settings-store keys (`update.*` namespace), shared with the detached
/// CLI and the admin API:
/// `update.check_cache` holds the [`UpdateInfo`] JSON as a plain string,
/// `update.check_cached_at` its unix timestamp, `update.state` the
/// pipeline state string.
pub const SETTING_CHECK_CACHE: &str = "update.check_cache";
pub const SETTING_CHECK_CACHED_AT: &str = "update.check_cached_at";
pub const SETTING_STATE: &str = "update.state";

/// Release asset names for the checksum files.
pub const SHA256SUMS_NAME: &str = "SHA256SUMS.txt";
pub const SHA256SUMS_SIG_NAME: &str = "SHA256SUMS.txt.sig";

/// Maximum release-asset download (512 MiB — a single binary + two SPAs is
/// far smaller; the cap exists so a corrupt/malicious `Content-Length`
/// cannot OOM the panel while `bytes()` buffers the body).
pub const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum checksum/signature file download (both are tiny by construction).
pub const MAX_CHECKSUM_FILE_BYTES: u64 = 1024 * 1024;

/// On-disk state file inside [`UpdateConfig::update_dir`].
pub const STATE_FILE_NAME: &str = "state.json";
/// Staged-release manifest file inside `<update_dir>/<tag>/`.
pub const STAGED_MANIFEST_NAME: &str = "staged.json";
/// Update lockfile inside [`UpdateConfig::update_dir`].
pub const LOCK_FILE_NAME: &str = "update.lock";

// ---------------------------------------------------------------------------
// Shared types (names are stable — the detached CLI codes against them)
// ---------------------------------------------------------------------------

/// One downloadable file attached to a GitHub release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReleaseAsset {
    pub name: String,
    /// GitHub `browser_download_url` (serde rename keeps the wire name).
    #[serde(rename = "browser_download_url")]
    pub download_url: String,
    #[serde(default)]
    pub size: u64,
}

/// Result of [`UpdateService::check_for_updates`].
///
/// Field names follow the task contract (`has_update`, `is_local_newer`,
/// `current_version`, `latest_version`, release notes/body,
/// `published_at`, `assets`); `from_cache` / `check_error` are additive
/// diagnostics so callers can tell a stale-cached answer from a live one
/// (the PHP original returned cached info silently on API failure).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UpdateInfo {
    pub has_update: bool,
    pub is_local_newer: bool,
    pub current_version: String,
    pub latest_version: String,
    /// Release tag as published (e.g. `"v0.3.0"`). Named `tag` to match
    /// the detached CLI's type; `tag_name` accepted on parse for GitHub-shaped
    /// JSON.
    #[serde(default, alias = "tag_name")]
    pub tag: String,
    /// Release body (GitHub `body` field; serde alias so cached JSON using
    /// either name still parses).
    #[serde(default, alias = "body")]
    pub release_notes: Option<String>,
    /// Release page URL (GitHub `html_url`).
    #[serde(default)]
    pub html_url: Option<String>,
    /// Whether the candidate release is a prerelease.
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
    /// True when this info came from the 24 h settings cache (fresh or
    /// stale-after-failure), not from a live GitHub call.
    #[serde(default)]
    pub from_cache: bool,
    /// The error that made the live check fall back to cache/default, if any.
    #[serde(default)]
    pub check_error: Option<String>,
}

/// A release staged under `<update_dir>/<tag>/` and verified (hash +
/// signature). The `binaries` list holds the staged archive path at this
/// stage; the CLI's extraction step replaces it with the extracted binary
/// paths when it rewrites the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpdate {
    pub tag: String,
    pub asset_name: String,
    pub sha256: String,
    pub staged_dir: PathBuf,
    pub binaries: Vec<PathBuf>,
    /// RFC 3339 timestamp of successful verification.
    #[serde(default)]
    pub verified_at: String,
}

/// Pipeline state, shared by the API and the detached CLI through the
/// on-disk state JSON and the `update.state` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Idle,
    Checking,
    Downloading,
    Verifying,
    Staged,
    Applying,
    Applied,
    Failed,
    RolledBack,
}

impl UpdateState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Checking => "checking",
            Self::Downloading => "downloading",
            Self::Verifying => "verifying",
            Self::Staged => "staged",
            Self::Applying => "applying",
            Self::Applied => "applied",
            Self::Failed => "failed",
            Self::RolledBack => "rolled_back",
        }
    }
}

/// One on-disk state record (`<update_dir>/state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStateRecord {
    pub state: UpdateState,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// RFC 3339 timestamp of the record.
    pub updated_at: String,
}

impl UpdateStateRecord {
    pub fn new(state: UpdateState, tag: Option<String>, detail: Option<String>) -> Self {
        Self {
            state,
            tag,
            detail,
            updated_at: Utc::now().to_rfc3339(),
        }
    }
}

/// Errors from the update engine. Every variant names the check that
/// failed, so the CLI/API can report *which* verification refused the
/// update instead of a generic failure.
#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("self-update is not configured: UPDATE_REPO is unset")]
    NotConfigured,
    #[error("invalid update repo {0:?}: expected \"owner/repo\"")]
    InvalidRepo(String),
    #[error(
        "no update signing public key configured (UPDATE_SIGNING_PUBLIC_KEY is empty); refusing update"
    )]
    MissingPublicKey,
    #[error("invalid update signing public key: {0}")]
    InvalidPublicKey(String),
    #[error("update HTTP error: {0}")]
    Http(String),
    #[error("invalid response from update server: {0}")]
    InvalidResponse(String),
    #[error("invalid version string {0:?}")]
    InvalidVersion(String),
    #[error("no suitable release found")]
    NoReleaseFound,
    #[error("release has no asset for this architecture (expected {expected})")]
    MissingAsset { expected: String },
    #[error("asset {asset:?} is built for another architecture (this host is {arch})")]
    WrongArch { asset: String, arch: String },
    #[error("unsupported host architecture {0:?}")]
    UnsupportedArch(String),
    #[error("release is missing SHA256SUMS.txt or SHA256SUMS.txt.sig")]
    MissingChecksumFiles,
    #[error("invalid SHA256SUMS.txt: {0}")]
    InvalidChecksumFile(String),
    #[error("SHA256SUMS.txt has no entry for asset {0:?}")]
    ChecksumEntryMissing(String),
    #[error("SHA-256 mismatch for asset {asset:?}: expected {expected}, got {actual}")]
    HashMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
    #[error("Ed25519 signature verification failed for SHA256SUMS.txt")]
    SignatureInvalid,
    #[error("invalid Ed25519 signature length: expected 64 bytes, got {0}")]
    InvalidSignatureLength(usize),
    #[error("download exceeds size cap ({0} bytes)")]
    DownloadTooLarge(u64),
    #[error("update I/O error: {0}")]
    Io(String),
    #[error("update settings error: {0}")]
    Settings(String),
    #[error("insufficient disk space: {available} bytes available, {required} required")]
    InsufficientDiskSpace { available: u64, required: u64 },
    #[error("disk-space check failed: {0}")]
    DiskCheckFailed(String),
    #[error("an update is already in progress (pid {pid})")]
    UpdateInProgress { pid: u32 },
    #[error("update lock error: {0}")]
    LockFailed(String),
    #[error("invalid release tag {0:?}")]
    InvalidTag(String),
    #[error("update state error: {0}")]
    StateError(String),
}

impl From<std::io::Error> for UpdateError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<reqwest::Error> for UpdateError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.to_string())
    }
}

impl From<serde_json::Error> for UpdateError {
    fn from(err: serde_json::Error) -> Self {
        Self::InvalidResponse(err.to_string())
    }
}

impl From<semver::Error> for UpdateError {
    fn from(err: semver::Error) -> Self {
        Self::InvalidVersion(err.to_string())
    }
}

impl From<AppError> for UpdateError {
    fn from(err: AppError) -> Self {
        Self::Settings(err.to_string())
    }
}

impl From<UpdateError> for AppError {
    fn from(err: UpdateError) -> Self {
        match err {
            UpdateError::NotConfigured => {
                AppError::validation("Self-update is not configured (UPDATE_REPO is unset)")
            }
            UpdateError::UpdateInProgress { pid } => AppError::business(
                409,
                0,
                format!("An update is already in progress (pid {pid})"),
            ),
            other => AppError::Internal(anyhow::Error::new(other)),
        }
    }
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

/// Update engine configuration, from env (see [`UpdateConfig::from_env`])
/// or constructed directly (tests / CLI).
#[derive(Debug, Clone)]
pub struct UpdateConfig {
    /// `"owner/repo"` of the configured GitHub repo; `None` => not configured.
    pub repo: Option<String>,
    /// GitHub API base URL. Default `https://api.github.com`; override only
    /// for tests (local stub server).
    pub api_base_url: String,
    /// Staging/state directory. Default `/app/data/updates`, or
    /// `<XBOARD_INSTALL_ROOT>/data/updates` when `UPDATE_DIR` is unset
    /// and `XBOARD_INSTALL_ROOT` is set (host install).
    pub update_dir: PathBuf,
    /// Hex-encoded 32-byte Ed25519 public key; empty => fail closed.
    pub signing_public_key_hex: String,
    /// Accept prerelease releases as update candidates.
    pub allow_prerelease: bool,
}

impl UpdateConfig {
    /// Reads `UPDATE_REPO`, `UPDATE_API_BASE_URL`, `UPDATE_DIR`,
    /// `UPDATE_SIGNING_PUBLIC_KEY`, `UPDATE_ALLOW_PRERELEASE` (`1`/`true`/
    /// `yes`/`on`). Never defaults the repo to upstream.
    pub fn from_env() -> Self {
        let repo = std::env::var("UPDATE_REPO")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        // H12: a custom API base must pass the same https+allowlist
        // validation as download URLs; anything else falls back to
        // the default with a warning (never silently honoured).
        let api_base_url = std::env::var("UPDATE_API_BASE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|candidate| match validate_update_url(&candidate) {
                Ok(_) => Some(candidate),
                Err(e) => {
                    warn!(error = %e, "UPDATE_API_BASE_URL rejected; using default GitHub API base");
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_API_BASE_URL.to_string());
        let update_dir = std::env::var("UPDATE_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                // Host default: stage under the install tree when the
                // systemd unit sets XBOARD_INSTALL_ROOT (e.g.
                // /opt/xboard-rust/data/updates). The Docker default
                // /app/data/updates applies only when no install root is
                // given — Docker sets UPDATE_DIR explicitly anyway, so
                // this never changes the container layout.
                std::env::var("XBOARD_INSTALL_ROOT")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(|root| PathBuf::from(root).join("data").join("updates"))
                    .unwrap_or_else(|| PathBuf::from(DEFAULT_UPDATE_DIR))
            });
        // Empty/whitespace counts as unset (BL-M1): shipped templates
        // historically set the var present-but-empty, which must not
        // shadow the compiled-in operator key. An explicit non-empty
        // value still overrides (trimmed, like the sibling vars).
        // H12: overriding the compiled-in trust anchor requires an
        // explicit second opt-in, so a stray env edit cannot silently
        // re-anchor verification to an attacker's key.
        let signing_override_allowed = std::env::var("UPDATE_ALLOW_SIGNING_KEY_OVERRIDE")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let signing_public_key_hex = std::env::var("UPDATE_SIGNING_PUBLIC_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .and_then(|candidate| {
                if candidate.eq_ignore_ascii_case(DEFAULT_UPDATE_SIGNING_PUBLIC_KEY)
                    || signing_override_allowed
                {
                    Some(candidate)
                } else {
                    warn!("UPDATE_SIGNING_PUBLIC_KEY override ignored: set UPDATE_ALLOW_SIGNING_KEY_OVERRIDE=1 to re-anchor the trust root");
                    None
                }
            })
            .unwrap_or_else(|| DEFAULT_UPDATE_SIGNING_PUBLIC_KEY.to_string());
        let allow_prerelease = std::env::var("UPDATE_ALLOW_PRERELEASE")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        Self {
            repo,
            api_base_url,
            update_dir,
            signing_public_key_hex,
            allow_prerelease,
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (also used by tests / the detached CLI)
// ---------------------------------------------------------------------------

/// Current binary version (workspace Cargo version, e.g. `"0.3.0"`).
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Parses a release tag (`"v0.3.0"` or `"0.3.0"`) as semver. Returns `None`
/// for tags that are not `MAJOR.MINOR.PATCH` — such releases are skipped
/// by the check, never treated as an update candidate.
pub fn parse_release_version(tag: &str) -> Option<semver::Version> {
    semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()
}

/// Architecture suffix used in release asset names, or `None` for an
/// architecture we ship no asset for.
pub fn arch_suffix_for(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("amd64"),
        "aarch64" => Some("arm64"),
        _ => None,
    }
}

/// Expected release-asset file name for a tag on an arch, e.g.
/// `xboard-rust-v0.3.0-linux-amd64.tar.gz`.
pub fn expected_asset_name(tag: &str, arch: &str) -> Result<String, UpdateError> {
    let suffix = arch_suffix_for(arch).ok_or_else(|| UpdateError::UnsupportedArch(arch.into()))?;
    Ok(format!("xboard-rust-{tag}-linux-{suffix}.tar.gz"))
}

/// Validates a release tag for use as a directory name under the update
/// dir. Rejects path separators, `..`, and anything outside
/// `[A-Za-z0-9._-]` (a crafted tag must never escape the staging dir).
pub fn validate_tag(tag: &str) -> Result<(), UpdateError> {
    if tag.is_empty()
        || tag.len() > 128
        || tag == "."
        || tag == ".."
        || !tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err(UpdateError::InvalidTag(tag.to_string()));
    }
    Ok(())
}

/// Validates an `UPDATE_REPO` value (`"owner/repo"`, no whitespace).
fn validate_repo(repo: &str) -> Result<(), UpdateError> {
    let mut parts = repo.split('/');
    let (owner, name, extra) = (parts.next(), parts.next(), parts.next());
    // F-M11: reject "."/".." segments (path traversal in the API URL:
    // `../../` would escape /repos/) and dot/dash-leading segments.
    let segment_ok = |seg: &str| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && !seg.starts_with('.')
            && !seg.starts_with('-')
            && !seg.ends_with('.')
    };
    let ok = matches!((owner, name, extra), (Some(o), Some(n), None) if segment_ok(o) && segment_ok(n))
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    if ok {
        Ok(())
    } else {
        Err(UpdateError::InvalidRepo(repo.to_string()))
    }
}

/// Hosts the updater may ever talk to (H12): the GitHub API, the
/// release download redirect chain, and nothing else. A custom
/// `UPDATE_API_BASE_URL` or a crafted asset URL pointing elsewhere is
/// refused, so the updater cannot be turned into an SSRF/token-leak
/// fetcher. Loopback http is allowed only for local test stubs.
pub const ALLOWED_UPDATE_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "codeload.github.com",
];

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

/// Whether loopback update URLs are allowed at all: only when the
/// operator explicitly opted in for a local stub/mirror
/// (`UPDATE_ALLOW_LOOPBACK=1`) or the configured API base itself is
/// loopback (test stub). F-M11: previously any asset URL could point
/// at 127.0.0.1 in production (SSRF into local services).
pub fn loopback_update_allowed(api_base_url: &str) -> bool {
    if std::env::var("UPDATE_ALLOW_LOOPBACK").is_ok_and(|v| v == "1") {
        return true;
    }
    url::Url::parse(api_base_url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        })
        .is_some_and(|h| is_loopback_host(&h))
}

/// Validates an update URL (API base or asset download): https +
/// allowlisted host. Loopback http is refused unless
/// `UPDATE_ALLOW_LOOPBACK=1` (see [`validate_update_url_with_loopback`]
/// for the configured-stub case). Embedded credentials and
/// non-default ports on allowlisted hosts are refused.
pub fn validate_update_url(raw: &str) -> Result<url::Url, UpdateError> {
    validate_update_url_with_loopback(
        raw,
        std::env::var("UPDATE_ALLOW_LOOPBACK").is_ok_and(|v| v == "1"),
    )
}

pub fn validate_update_url_with_loopback(
    raw: &str,
    allow_loopback: bool,
) -> Result<url::Url, UpdateError> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|_| UpdateError::InvalidResponse("update URL does not parse".to_string()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpdateError::InvalidResponse(
            "update URL must not contain credentials".to_string(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| UpdateError::InvalidResponse("update URL has no host".to_string()))?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if is_loopback_host(&host) {
        if !allow_loopback {
            return Err(UpdateError::InvalidResponse(
                "loopback update URL refused (set UPDATE_ALLOW_LOOPBACK=1 only for a local test stub)"
                    .to_string(),
            ));
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return Ok(parsed);
        }
        return Err(UpdateError::InvalidResponse(
            "loopback update URL must be http(s)".to_string(),
        ));
    }
    if parsed.scheme() != "https" {
        return Err(UpdateError::InvalidResponse(
            "update URL must use https".to_string(),
        ));
    }
    if !ALLOWED_UPDATE_HOSTS.contains(&host.as_str()) {
        return Err(UpdateError::InvalidResponse(format!(
            "update host {host} is not in the allowlist"
        )));
    }
    if let Some(port) = parsed.port()
        && port != 443
    {
        return Err(UpdateError::InvalidResponse(
            "update URL must use the default https port".to_string(),
        ));
    }
    Ok(parsed)
}

/// Anti-downgrade gate (H12): an update target must be strictly newer
/// than the running version. Downgrades only ever happen through the
/// explicit rollback path (which restores the recorded backup), never
/// by applying an old signed release. Prerelease targets additionally
/// require the operator opt-in.
pub fn ensure_update_target_newer(
    tag: &str,
    prerelease: bool,
    allow_prerelease: bool,
) -> Result<semver::Version, UpdateError> {
    let target =
        parse_release_version(tag).ok_or_else(|| UpdateError::InvalidVersion(tag.to_string()))?;
    let current = parse_release_version(current_version())
        .ok_or_else(|| UpdateError::InvalidVersion(current_version().to_string()))?;
    if target <= current {
        return Err(UpdateError::InvalidResponse(format!(
            "refusing to apply {tag}: not newer than current version {current} (downgrade only via rollback)"
        )));
    }
    if (prerelease || !target.pre.is_empty()) && !allow_prerelease {
        return Err(UpdateError::InvalidResponse(format!(
            "refusing to apply prerelease {tag}: UPDATE_ALLOW_PRERELEASE is not set"
        )));
    }
    Ok(target)
}

/// L41: error strings carry host+path only -- never the full URL with
/// query (signed download URLs must not land in logs/status).
pub fn redact_update_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(u) => format!(
            "{}://{}{}",
            u.scheme(),
            u.host_str().unwrap_or("?"),
            u.path()
        ),
        Err(_) => "<unparseable update URL>".to_string(),
    }
}

/// Picks the release asset for `arch` out of an [`UpdateInfo`].
/// Wrong-arch assets are rejected with [`UpdateError::WrongArch`]
/// (distinguished from [`UpdateError::MissingAsset`] so the CLI can say
/// "this release has no build for your architecture" instead of "no asset").
pub fn select_asset_for_arch<'a>(
    info: &'a UpdateInfo,
    arch: &str,
) -> Result<&'a ReleaseAsset, UpdateError> {
    let expected = expected_asset_name(&info.tag, arch)?;
    if let Some(asset) = info.assets.iter().find(|a| a.name == expected) {
        if asset.download_url.is_empty() {
            return Err(UpdateError::MissingAsset { expected });
        }
        return Ok(asset);
    }
    // A same-scheme asset for the *other* arch proves the release exists
    // but has no build for this host.
    if let Some(other) = info.assets.iter().find(|a| {
        a.name.starts_with("xboard-rust-") && a.name.ends_with(".tar.gz") && a.name != expected
    }) {
        return Err(UpdateError::WrongArch {
            asset: other.name.clone(),
            arch: arch.to_string(),
        });
    }
    Err(UpdateError::MissingAsset { expected })
}

/// SHA-256 hex digest of in-memory bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// SHA-256 hex digest of a file, streamed in 64 KiB chunks.
pub fn sha256_file(path: &Path) -> Result<String, UpdateError> {
    use std::io::Read;
    let mut file = File::open(path).map_err(|e| UpdateError::Io(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| UpdateError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Parses a `SHA256SUMS.txt` body into `{file_name: hex_digest}`.
/// Accepts both `"<hex>  <name>"` and `"<hex> *<name>"` forms (and CRLF).
/// Duplicate entries and malformed lines are errors — a checksum file
/// that does not parse exactly is not trusted.
pub fn parse_sha256sums(text: &str) -> Result<HashMap<String, String>, UpdateError> {
    let mut out = HashMap::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let digest = parts.next().ok_or_else(|| {
            UpdateError::InvalidChecksumFile(format!("line {}: missing digest", idx + 1))
        })?;
        let name = parts.next().ok_or_else(|| {
            UpdateError::InvalidChecksumFile(format!("line {}: missing file name", idx + 1))
        })?;
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(UpdateError::InvalidChecksumFile(format!(
                "line {}: digest is not 64 hex chars",
                idx + 1
            )));
        }
        let name = name.strip_prefix('*').unwrap_or(name);
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            return Err(UpdateError::InvalidChecksumFile(format!(
                "line {}: unsafe file name {name:?}",
                idx + 1
            )));
        }
        if out
            .insert(name.to_string(), digest.to_ascii_lowercase())
            .is_some()
        {
            return Err(UpdateError::InvalidChecksumFile(format!(
                "line {}: duplicate entry for {name:?}",
                idx + 1
            )));
        }
    }
    if out.is_empty() {
        return Err(UpdateError::InvalidChecksumFile(
            "empty SHA256SUMS.txt".to_string(),
        ));
    }
    Ok(out)
}

/// Verifies `asset_bytes` against the `SHA256SUMS.txt` entry for
/// `asset_name`. Returns the actual hex digest on success.
pub fn verify_asset_hash(
    asset_bytes: &[u8],
    sums_text: &str,
    asset_name: &str,
) -> Result<String, UpdateError> {
    let expected = checksum_entry(sums_text, asset_name)?;
    check_asset_digest(asset_name, expected, sha256_hex(asset_bytes))
}

fn checksum_entry(text: &str, asset_name: &str) -> Result<String, UpdateError> {
    parse_sha256sums(text)?
        .remove(asset_name)
        .ok_or_else(|| UpdateError::ChecksumEntryMissing(asset_name.to_string()))
}

/// Authenticate the exact release metadata before selecting an asset's digest.
pub fn signed_asset_checksum(
    asset_name: &str,
    sums: &[u8],
    signature: &[u8],
    public_key_hex: &str,
) -> Result<String, UpdateError> {
    verify_signature(sums, signature, public_key_hex)?;
    let text = std::str::from_utf8(sums).map_err(|_| {
        UpdateError::InvalidChecksumFile("SHA256SUMS.txt is not valid UTF-8".to_string())
    })?;
    checksum_entry(text, asset_name)
}

/// Stream the staged file and require the digest from the signed release.
pub fn verify_asset_file(
    path: &Path,
    asset_name: &str,
    expected: String,
) -> Result<String, UpdateError> {
    check_asset_digest(asset_name, expected, sha256_file(path)?)
}

fn check_asset_digest(
    asset_name: &str,
    expected: String,
    actual: String,
) -> Result<String, UpdateError> {
    if actual != expected {
        return Err(UpdateError::HashMismatch {
            asset: asset_name.to_string(),
            expected,
            actual,
        });
    }
    Ok(actual)
}

/// Decodes a hex-encoded 32-byte Ed25519 public key. Empty input fails
/// closed ([`UpdateError::MissingPublicKey`]); bad hex / wrong length
/// fails with [`UpdateError::InvalidPublicKey`].
pub fn decode_public_key(hex_str: &str) -> Result<VerifyingKey, UpdateError> {
    let trimmed = hex_str.trim();
    if trimmed.is_empty() {
        return Err(UpdateError::MissingPublicKey);
    }
    let bytes = hex::decode(trimmed).map_err(|e| UpdateError::InvalidPublicKey(e.to_string()))?;
    let arr: [u8; 32] = bytes.try_into().map_err(|_| {
        UpdateError::InvalidPublicKey(format!(
            "expected 32 bytes, got {}",
            hex_str.trim().len() / 2
        ))
    })?;
    VerifyingKey::from_bytes(&arr).map_err(|e| UpdateError::InvalidPublicKey(e.to_string()))
}

/// Verifies the raw 64-byte Ed25519 signature over the exact bytes of
/// `SHA256SUMS.txt` with the hex-encoded public key. Fails closed on a
/// missing/empty key. Uses strict verification (weak keys and
/// non-canonical `S` rejected).
pub fn verify_signature(
    sums_bytes: &[u8],
    sig_bytes: &[u8],
    public_key_hex: &str,
) -> Result<(), UpdateError> {
    if sig_bytes.len() != 64 {
        return Err(UpdateError::InvalidSignatureLength(sig_bytes.len()));
    }
    let verifying_key = decode_public_key(public_key_hex)?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| UpdateError::InvalidSignatureLength(sig_bytes.len()))?;
    let signature = Signature::from_bytes(&sig_arr);
    verifying_key
        .verify_strict(sums_bytes, &signature)
        .map_err(|_| UpdateError::SignatureInvalid)
}

// ---------------------------------------------------------------------------
// On-disk state + staged manifest
// ---------------------------------------------------------------------------

/// Creates `dir` (0700 on unix) if needed. Update state/backup trees
/// hold paths and DB dumps -- never world-readable (H13/M49).
pub fn ensure_private_dir(dir: &Path) -> Result<(), UpdateError> {
    // F-M13: never chmod through a planted symlink, and never adopt a
    // directory owned by someone else.
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(UpdateError::Io(format!(
                "update directory {} is a symlink; refusing",
                dir.display()
            )));
        }
        if !meta.is_dir() {
            return Err(UpdateError::Io(format!(
                "update path {} exists and is not a directory",
                dir.display()
            )));
        }
    }
    fs::create_dir_all(dir).map_err(|e| UpdateError::Io(e.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir).map_err(|e| UpdateError::Io(e.to_string()))?;
        // Current uid via /proc/self ownership (workspace forbids
        // unsafe, so no getuid FFI).
        let uid = fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0);
        if meta.uid() != uid && uid != 0 {
            return Err(UpdateError::Io(format!(
                "update directory {} is owned by uid {}, not the current user",
                dir.display(),
                meta.uid()
            )));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| UpdateError::Io(e.to_string()))?;
    }
    Ok(())
}

/// Owns an exclusively created update file until publication. Bind the
/// guard before its handle so the handle closes first on early return.
#[must_use]
pub struct PrivateTempFile {
    path: PathBuf,
    published: bool,
}

impl PrivateTempFile {
    pub fn create(path: &Path) -> std::io::Result<(Self, File)> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts.open(path)?;
        Ok((
            Self {
                path: path.to_owned(),
                published: false,
            },
            file,
        ))
    }

    /// Transfer ownership only on successful rename. The caller syncs
    /// the destination directory separately for durability.
    pub fn publish(self, destination: &Path) -> std::io::Result<()> {
        fs::rename(&self.path, destination)?;
        self.keep();
        Ok(())
    }

    fn keep(mut self) {
        self.published = true;
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        if !self.published
            && let Err(err) = fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.path.display(), error = %err, "could not remove temporary update file");
        }
    }
}

/// Atomic private file write (M49): temp file in the same directory
/// (0600 from creation), fsync, rename. Readers never see a torn
/// state file and the file never exists with umask permissions.
pub fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        // Round-8 F8-P2-4: only chmod directories WE create. The
        // old ensure_private_dir call silently tightened pre-existing
        // parents (install root 0755 -> 0700 on .env restore, data/
        // 0750 -> 0700 on marker write), confusing later operations.
        if parent.exists() {
            if let Ok(meta) = fs::symlink_metadata(parent)
                && (meta.file_type().is_symlink() || !meta.is_dir())
            {
                return Err(UpdateError::Io(format!(
                    "parent {} is not a plain directory; refusing",
                    parent.display()
                )));
            }
        } else {
            ensure_private_dir(parent)?;
        }
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    // F-M13: unpredictable temp name + O_EXCL create — a planted
    // symlink at a guessable `.tmp-<pid>-<name>` must never be
    // followed/truncated.
    let mut created = None;
    for attempt in 0..16u32 {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(
            ".tmp-{}-{}-{attempt:x}-{:x}",
            std::process::id(),
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            nonce ^ ((attempt as u128) << 64)
        ));
        match PrivateTempFile::create(&tmp) {
            Ok(output) => {
                created = Some(output);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(UpdateError::Io(e.to_string())),
        }
    }
    let (temp, mut file) = created.ok_or_else(|| {
        UpdateError::Io("could not create a unique temp file for atomic write".to_string())
    })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| UpdateError::Io(e.to_string()))?;
    drop(file);
    temp.publish(path)
        .map_err(|e| UpdateError::Io(e.to_string()))?;
    // Round-15 F15-P2-7 (`round15_atomic_parent_fsync`): rename
    // is not durable until the parent directory is fsynced; a
    // power loss could otherwise drop the marker/state rename
    // while callers already reported success. Failure propagates
    // (marker path must know), it is not swallowed.
    File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| UpdateError::Io(format!("fsync parent {}: {e}", parent.display())))?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// R3 P1-23: read a small state/lock file without following
/// symlinks and without ever blocking on a FIFO or buffering an
/// unbounded file. O_NOFOLLOW makes a planted symlink fail at
/// open; O_NONBLOCK makes a FIFO open succeed so the fstat
/// regular-file check can reject it instead of hanging; the
/// length cap is enforced on the opened fd and again while
/// reading (the file could grow between fstat and read).
pub fn read_private_file_limited(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not a regular file; refusing", path.display()),
        ));
    }
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} exceeds {max_bytes} bytes; refusing", path.display()),
        ));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} exceeds {max_bytes} bytes; refusing", path.display()),
        ));
    }
    Ok(buf)
}

/// Writes `<update_dir>/state.json` (the record the detached CLI and the
/// API both read). Creates the directory if needed.
pub fn write_update_state(dir: &Path, record: &UpdateStateRecord) -> Result<(), UpdateError> {
    ensure_private_dir(dir)?;
    let text = serde_json::to_string_pretty(record).map_err(UpdateError::from)?;
    write_private_file_atomic(&dir.join(STATE_FILE_NAME), text.as_bytes())
}

/// Reads `<update_dir>/state.json`. `Ok(None)` when no state has been
/// written yet; corrupt JSON is an error (never silently treated as Idle).
pub fn read_update_state(dir: &Path) -> Result<Option<UpdateStateRecord>, UpdateError> {
    let path = dir.join(STATE_FILE_NAME);
    match read_private_file_limited(&path, 1024 * 1024) {
        Ok(bytes) => {
            let text =
                String::from_utf8(bytes).map_err(|e| UpdateError::StateError(e.to_string()))?;
            let record: UpdateStateRecord =
                serde_json::from_str(&text).map_err(|e| UpdateError::StateError(e.to_string()))?;
            Ok(Some(record))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(UpdateError::StateError(e.to_string())),
    }
}

/// Writes `<staged_dir>/staged.json` for a verified staged release.
pub fn write_staged_manifest(staged_dir: &Path, staged: &StagedUpdate) -> Result<(), UpdateError> {
    let text = serde_json::to_string_pretty(staged).map_err(UpdateError::from)?;
    write_private_file_atomic(&staged_dir.join(STAGED_MANIFEST_NAME), text.as_bytes())
}

/// Reads `<staged_dir>/staged.json`.
pub fn read_staged_manifest(staged_dir: &Path) -> Result<StagedUpdate, UpdateError> {
    let path = staged_dir.join(STAGED_MANIFEST_NAME);
    let bytes = read_private_file_limited(&path, 1024 * 1024)
        .map_err(|e| UpdateError::Io(e.to_string()))?;
    let text = String::from_utf8(bytes).map_err(|e| UpdateError::Io(e.to_string()))?;
    serde_json::from_str(&text).map_err(UpdateError::from)
}

// ---------------------------------------------------------------------------
// Preflight helpers (called by the CLI; command construction only where noted)
// ---------------------------------------------------------------------------

/// Resolves a system binary to an absolute path (M57): fixed system
/// directories only, never the inherited PATH. Falls back to the bare
/// name only when no known location exists (the exec then fails
/// closed with a clear error rather than running a PATH plant).
pub fn resolve_system_binary(name: &str) -> PathBuf {
    // Operator/test override: an absolute directory set explicitly in
    // the service environment (same trust level as the unit file
    // itself; PATH is never consulted).
    if let Ok(dir) = std::env::var("XBOARD_SYSTEM_BIN_DIR")
        && dir.starts_with('/')
    {
        let candidate = Path::new(&dir).join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    for dir in [
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ] {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from(name)
}

/// Round-15 F15-P2-1 (`round15_probe_timeout`): run a short
/// probe command with a hard timeout. stdout/stderr go to
/// capped temp files (no pipe deadlock); on timeout the child
/// is killed and success=false with a timeout note. Probes
/// (systemctl show / pg_dump --version / df) must never hang
/// the updater while it holds the update lock.
/// F16-P2-4 (`round16_probe_group_kill`): TERM the probe's
/// process group, brief grace, then KILL the group. No libc
/// (workspace forbids unsafe): signal via /bin/sh builtin.
fn kill_probe_group_round16(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pid = child.id();
        for sig in ["TERM", "KILL"] {
            let _ = Command::new("/bin/sh")
                .args(["-c", &format!("kill -{sig} -{pid} 2>/dev/null")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if sig == "TERM" {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub fn run_probe_timeout_round15(
    cmd: Command,
    timeout: Duration,
) -> std::io::Result<(bool, String, String)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::temp_dir().join(format!(
        "xboard-probe-{}-{seq}-{nonce:x}",
        std::process::id()
    ));
    run_probe_with_output_paths(
        cmd,
        timeout,
        &base.with_extension("out"),
        &base.with_extension("err"),
    )
}

fn run_probe_with_output_paths(
    mut cmd: Command,
    timeout: Duration,
    out_path: &Path,
    err_path: &Path,
) -> std::io::Result<(bool, String, String)> {
    let (_stdout, out_file) = PrivateTempFile::create(out_path)?;
    let (_stderr, err_file) = PrivateTempFile::create(err_path)?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    // F16-P2-4 (`round16_probe_group_kill`): own process
    // group so a timeout kills grandchildren too (mirror of
    // update_apply run_command_timeout), and temp outputs are
    // size-watched below (`round16_probe_output_cap`).
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    let spawned = cmd.spawn();
    // Release Command's copies of the output handles even if spawn failed.
    drop(cmd);
    let mut child = spawned?;
    let start = std::time::Instant::now();
    // Round-19 F19-P2-5 (`round19_probe_kill_reserve`): the
    // timeout budget INCLUDES the kill grace (TERM + 200ms
    // + KILL + wait). Reserve it up front so the whole
    // probe returns inside `timeout` instead of overshooting
    // by ~220ms; very small budgets reserve at most half.
    let kill_reserve = Duration::from_millis(250).min(timeout / 2);
    let run_deadline = timeout.saturating_sub(kill_reserve);
    let (success, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.success(), false),
            Err(err) => {
                kill_probe_group_round16(&mut child);
                return Err(err);
            }
            Ok(None) => {
                let out_len = fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
                let err_len = fs::metadata(err_path).map(|m| m.len()).unwrap_or(0);
                if start.elapsed() >= run_deadline
                    || out_len > 16 * 1024 * 1024
                    || err_len > 16 * 1024 * 1024
                {
                    kill_probe_group_round16(&mut child);
                    break (false, true);
                }
                std::thread::sleep(
                    Duration::from_millis(20).min(run_deadline.saturating_sub(start.elapsed())),
                );
            }
        }
    };
    let read_capped = |path: &Path| -> String {
        let Ok(mut f) = File::open(path) else {
            return String::new();
        };
        let mut buf = Vec::new();
        let _ = std::io::Read::by_ref(&mut f)
            .take(64 * 1024)
            .read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    };
    let stdout = read_capped(out_path);
    let mut stderr = read_capped(err_path);
    if timed_out {
        stderr = format!("timed out after {}s: {stderr}", timeout.as_secs());
    }
    Ok((success, stdout, stderr))
}

/// Free bytes available on the filesystem containing `path`.
///
/// Implemented via `df -k --output=avail` (see module docs: the workspace
/// forbids `unsafe_code`, so `libc::statvfs` cannot be called). Requires
/// coreutils `df` in the runtime image — same image that already needs
/// `pg_dump` (see [`build_pg_backup_command`]).
pub fn free_disk_bytes(path: &Path) -> Result<u64, UpdateError> {
    // F15-P2-1: df on a hung filesystem must not hang preflight.
    let mut cmd = Command::new(resolve_system_binary("df"));
    cmd.args(["-k", "--output=avail", "--"]).arg(path);
    let (ok, stdout, stderr) = run_probe_timeout_round15(cmd, Duration::from_secs(30))
        .map_err(|e| UpdateError::DiskCheckFailed(format!("failed to run df: {e}")))?;
    if !ok {
        return Err(UpdateError::DiskCheckFailed(format!(
            "df failed: {}",
            stderr.trim()
        )));
    }
    let text = stdout;
    let mut lines = text.lines();
    let _header = lines
        .next()
        .ok_or_else(|| UpdateError::DiskCheckFailed("df printed no header line".to_string()))?;
    let avail_kib: u64 = lines
        .next()
        .ok_or_else(|| UpdateError::DiskCheckFailed("df printed no data line".to_string()))?
        .trim()
        .parse()
        .map_err(|_| UpdateError::DiskCheckFailed("df output did not parse".to_string()))?;
    Ok(avail_kib.saturating_mul(1024))
}

/// Returns available bytes when `path` has at least `required_bytes` free,
/// else [`UpdateError::InsufficientDiskSpace`].
pub fn check_free_disk_space(path: &Path, required_bytes: u64) -> Result<u64, UpdateError> {
    let available = free_disk_bytes(path)?;
    if available < required_bytes {
        return Err(UpdateError::InsufficientDiskSpace {
            available,
            required: required_bytes,
        });
    }
    Ok(available)
}

/// Disk headroom to require before staging an asset of `asset_size` bytes:
/// the staged archive + the extracted binary + a backup copy of the
/// current binary (3x) plus 64 MiB slack. The CLI calls
/// [`check_free_disk_space`] with this value.
pub fn required_bytes_for_asset(asset_size: u64) -> u64 {
    asset_size
        .saturating_mul(3)
        .saturating_add(64 * 1024 * 1024)
}

/// A held update lock (`<update_dir>/update.lock`).
///
/// R3 P1-23: ownership is an OS advisory lock (`File::try_lock`,
/// flock on Linux) held on the opened fd for the guard's whole
/// life, not merely a pid written in a file. The old stale-cleanup
/// read the pid, judged it dead, then renamed whatever was at the
/// path — a fresh lock created between the read and the rename
/// was renamed away and deleted, letting two updaters run. Now:
/// the file is opened O_NOFOLLOW|O_NONBLOCK (symlink/FIFO plants
/// fail closed), flock decides liveness, and every unlink is
/// identity-checked (dev+inode of the path must still be the fd
/// we hold) while the flock is held. A waiter that opened the
/// file before an unlink re-checks identity after flocking and
/// retries on the new file instead of holding an unlinked inode.
/// The pid/start-time record is kept for diagnostics, re-entrancy
/// detection, and honouring a live legacy (pre-flock) holder.
#[derive(Debug)]
pub struct UpdateLock {
    path: PathBuf,
    pid: u32,
    /// False for a re-entrant acquisition by the lock-holding process
    /// itself (apply holds the lock, then download re-acquires):
    /// dropping it must not release the outer lock.
    owned: bool,
    file: Option<File>,
}

impl UpdateLock {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        if !self.owned {
            return;
        }
        if let Some(file) = &self.file {
            // Unlink only while holding the flock and only if the
            // path still names our inode with our pid record.
            if lock_path_matches_fd(&self.path, file)
                && read_lock_content(file).is_some_and(|c| lock_pid(&c) == Some(self.pid))
            {
                let _ = fs::remove_file(&self.path);
            }
            let _ = file.unlock();
        }
    }
}

/// Linux pid-liveness check via `/proc/<pid>` (no `libc::kill` — same
/// `unsafe_code` reason as [`free_disk_bytes`]).
fn pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// Process start time (field 22 of /proc/<pid>/stat), the pid-reuse
/// discriminator for the update lock (M49).
pub fn proc_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = stat.rsplit_once(") ")?.1;
    // Fields after comm: state is field 3, so starttime (22) is the
    // 20th token here.
    after.split_whitespace().nth(19)?.parse().ok()
}

fn lock_pid(content: &str) -> Option<u32> {
    content
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
}

fn lock_recorded_start(content: &str) -> Option<u64> {
    content
        .lines()
        .find_map(|l| l.trim().strip_prefix("start:"))
        .and_then(|v| v.parse::<u64>().ok())
}

/// Whether `content` names a live holder (pid alive and, when a
/// start time was recorded, still the same process incarnation).
fn lock_content_is_live(content: &str) -> bool {
    let Some(pid) = lock_pid(content) else {
        return false;
    };
    if !pid_alive(pid) {
        return false;
    }
    match (lock_recorded_start(content), proc_start_time(pid)) {
        (Some(recorded), Some(actual)) => recorded == actual,
        _ => true,
    }
}

/// Open the lock file without following symlinks and without
/// blocking on a FIFO; reject anything that is not a regular file.
fn open_lock_file(path: &Path, create: bool) -> Result<File, UpdateError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(create);
    #[cfg(unix)]
    opts.mode(0o600).custom_flags(0o400000 | 0o4000); // O_NOFOLLOW | O_NONBLOCK
    let file = opts
        .open(path)
        .map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    if !meta.is_file() {
        return Err(UpdateError::LockFailed(format!(
            "update lock {} is not a regular file; refusing",
            path.display()
        )));
    }
    Ok(file)
}

/// Whether `path` still names the same inode as the opened `file`
/// (and is not a symlink). The identity check that makes unlink
/// and post-flock acquisition race-safe.
fn lock_path_matches_fd(path: &Path, file: &File) -> bool {
    #[cfg(unix)]
    {
        let Ok(path_meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if path_meta.file_type().is_symlink() || !path_meta.is_file() {
            return false;
        }
        let Ok(fd_meta) = file.metadata() else {
            return false;
        };
        path_meta.dev() == fd_meta.dev() && path_meta.ino() == fd_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        path.is_file()
    }
}

/// Bounded lock-record read from an opened fd (never the path, so
/// no symlink/FIFO can be substituted between check and read).
fn read_lock_content(file: &File) -> Option<String> {
    let mut handle = file.try_clone().ok()?;
    handle.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = Vec::new();
    handle.take(4097).read_to_end(&mut buf).ok()?;
    if buf.len() > 4096 {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn write_lock_record(file: &File, pid: u32) -> Result<(), UpdateError> {
    let mut handle = file
        .try_clone()
        .map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    handle
        .set_len(0)
        .and_then(|()| handle.seek(SeekFrom::Start(0)))
        .map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    writeln!(handle, "{pid}").map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    writeln!(handle, "{}", Utc::now().to_rfc3339())
        .map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    if let Some(start) = proc_start_time(pid) {
        writeln!(handle, "start:{start}").map_err(|e| UpdateError::LockFailed(e.to_string()))?;
    }
    handle
        .sync_all()
        .map_err(|e| UpdateError::LockFailed(e.to_string()))
}

/// Removes the update lock under `dir` when it is stale and reports
/// whether a lock was removed. A lock is stale only when its flock
/// is free AND its pid record is not a live holder (dead pid, or
/// unparsable with an mtime over 5 minutes old, so a concurrent
/// legacy writer mid-write is never mistaken for stale). The
/// unlink happens while holding the flock after an identity
/// check, so a fresh lock can never be deleted by this cleanup.
pub fn clear_stale_update_lock(dir: &Path) -> bool {
    let path = dir.join(LOCK_FILE_NAME);
    let Ok(file) = open_lock_file(&path, false) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(_) => return false, // flock held: a live updater owns it
    }
    let cleared = lock_path_matches_fd(&path, &file) && {
        let content = read_lock_content(&file).unwrap_or_default();
        let stale = if lock_pid(&content).is_some() {
            !lock_content_is_live(&content)
        } else {
            file.metadata()
                .and_then(|m| m.modified())
                .map(|t| t.elapsed().map(|d| d.as_secs() > 300).unwrap_or(false))
                .unwrap_or(false)
        };
        stale && fs::remove_file(&path).is_ok()
    };
    let _ = file.unlock();
    cleared
}

/// Acquires the update lock under `dir` (creating the dir if needed).
/// A flock held by another process, or a live legacy pid record,
/// fails with [`UpdateError::UpdateInProgress`]. Re-acquisition by
/// the holding process itself returns a non-owning guard.
pub fn acquire_update_lock(dir: &Path) -> Result<UpdateLock, UpdateError> {
    ensure_private_dir(dir)?;
    acquire_lock_path(dir.join(LOCK_FILE_NAME), true)
}

fn acquire_lock_path(path: PathBuf, reentrant: bool) -> Result<UpdateLock, UpdateError> {
    let pid = std::process::id();
    // Bounded retries cover the unlink/recreate race: a waiter that
    // flocked an inode another holder just unlinked sees the path
    // identity mismatch and retries against the current file.
    for _ in 0..8 {
        let file = open_lock_file(&path, true)?;
        match file.try_lock() {
            Ok(()) => {
                if !lock_path_matches_fd(&path, &file) {
                    let _ = file.unlock();
                    continue;
                }
                let content = read_lock_content(&file).unwrap_or_default();
                // Honour a live legacy holder that never took the
                // flock (older binary still running an update).
                if lock_pid(&content).is_some_and(|p| p != pid) && lock_content_is_live(&content) {
                    let holder = lock_pid(&content).unwrap_or(0);
                    let _ = file.unlock();
                    return Err(UpdateError::UpdateInProgress { pid: holder });
                }
                write_lock_record(&file, pid)?;
                return Ok(UpdateLock {
                    path,
                    pid,
                    owned: true,
                    file: Some(file),
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let content = read_lock_content(&file).unwrap_or_default();
                // Re-entrant: this process already holds the lock
                // (apply -> download). Compare the recorded start
                // time too: a reused pid equal to ours by
                // coincidence must not look re-entrant.
                let start_matches = match (lock_recorded_start(&content), proc_start_time(pid)) {
                    (Some(recorded), Some(actual)) => recorded == actual,
                    _ => true,
                };
                if reentrant && lock_pid(&content) == Some(pid) && start_matches {
                    return Ok(UpdateLock {
                        path,
                        pid,
                        owned: false,
                        file: None,
                    });
                }
                return Err(UpdateError::UpdateInProgress {
                    pid: lock_pid(&content).unwrap_or(0),
                });
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(UpdateError::LockFailed(e.to_string()));
            }
        }
    }
    Err(UpdateError::LockFailed(
        "update lock kept changing identity during acquisition".to_string(),
    ))
}

/// Output path for the pre-update database backup
/// (`<update_dir>/backup/<tag>/db-backup.dump`).
///
/// Kept OUT of the staged-release dir (`<update_dir>/<tag>/`): a failed
/// download deletes the staged dir, and the backup must survive that.
/// Matches the CLI's `backup_dir()` (`<update_dir>/backup/<tag>/`).
pub fn pg_backup_output_path(update_dir: &Path, tag: &str) -> PathBuf {
    update_dir.join("backup").join(tag).join("db-backup.dump")
}

/// Percent-decode a URL component (`%40` -> `@`, …). Invalid `%xx`
/// sequences are left as-is.
fn percent_decode_component(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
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

/// Builds (does NOT run) the `pg_dump` command for the pre-update backup:
/// `pg_dump --dbname <DATABASE_URL> --format=custom --file <out>
/// --no-password`.
///
/// * Execution is the detached CLI's step, not this engine.
/// * **Runtime image requirement:** `postgresql-client` must be installed
///   (a deployment requirement) — `pg_dump` is not in the Rust image by default.
/// * **Password safety:** when `database_url` contains a password it is
///   stripped from the `--dbname` argument and handed to `pg_dump` via the
///   `PGPASSWORD` environment variable instead — a password in argv would be
///   visible to any local user via `ps`. Callers may pass a raw
///   `DATABASE_URL`; they do NOT need to strip it first (the CLI's own
///   stripping is harmless duplication: a password-free URL leaves
///   `PGPASSWORD` unset here, and the CLI sets it afterwards).
///   Non-URL dbnames (bare database names, `key=value` connection strings)
///   are passed through unchanged.
/// * `--no-password` prevents an interactive password prompt from hanging
///   the detached step. Never log the built command.
pub fn build_pg_backup_command(database_url: &str, output_path: &Path) -> Command {
    let mut cmd = Command::new(resolve_system_binary("pg_dump"));
    let mut dbname = database_url.to_string();
    if let Ok(mut url) = url::Url::parse(database_url)
        && let Some(password) = url.password()
    {
        let password = percent_decode_component(password);
        if !password.is_empty() {
            cmd.env("PGPASSWORD", password);
        }
        let _ = url.set_password(None);
        dbname = url.to_string();
    }
    cmd.arg("--dbname")
        .arg(dbname)
        .arg("--format=custom")
        .arg("--file")
        .arg(output_path)
        .arg("--no-password");
    cmd
}

// ---------------------------------------------------------------------------
// GitHub API shapes (private)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GithubRelease {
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
    assets: Vec<GithubAsset>,
}

#[derive(Debug, Deserialize)]
struct GithubAsset {
    name: String,
    #[serde(default, rename = "browser_download_url")]
    download_url: String,
    #[serde(default)]
    size: u64,
}

// ---------------------------------------------------------------------------
// UpdateService
// ---------------------------------------------------------------------------

/// The self-update engine. Holds the config, a pooled `reqwest` client,
/// and an optional [`SettingService`] (the 24 h check cache + last status
/// live there; `None` means "no cache" — every check hits GitHub, and
/// status is only written to the on-disk state JSON").
#[derive(Clone)]
pub struct UpdateService {
    config: UpdateConfig,
    http: reqwest::Client,
    settings: Option<SettingService>,
}

impl UpdateService {
    pub fn new(
        config: UpdateConfig,
        settings: Option<SettingService>,
    ) -> Result<Self, UpdateError> {
        // Explicit redirect policy (R-L14): `Policy::limited(5)`.
        // `Policy::none()` (as the payment clients use) would break this
        // client — GitHub release-asset downloads legitimately 302 once
        // from `github.com` to object storage (`objects.githubusercontent.com`),
        // so redirects cannot be refused outright. Five is enough for the
        // single redirect GitHub performs and still bounds redirect loops.
        // H12: every redirect hop must stay on the https allowlist
        // (GitHub's one legitimate 302 to object storage included);
        // a redirect off-allowlist is refused, not followed.
        // F-M11: loopback targets only when the configured API base
        // is itself a loopback stub (or explicit env opt-in).
        let allow_loopback = loopback_update_allowed(&config.api_base_url);
        let redirect_policy = Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many update redirects");
            }
            match validate_update_url_with_loopback(attempt.url().as_str(), allow_loopback) {
                Ok(_) => attempt.follow(),
                Err(_) => attempt.error("update redirect left the host allowlist"),
            }
        });
        // F-M11: no 30 s TOTAL timeout (a 100+ MiB tarball on a slow
        // link could never finish); bound connect + per-read stall
        // instead. Byte caps bound the total work.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .redirect(redirect_policy)
            .user_agent(UPDATE_USER_AGENT)
            .build()
            .map_err(|e| UpdateError::Http(format!("failed to build HTTP client: {e}")))?;
        Ok(Self {
            config,
            http,
            settings,
        })
    }

    /// Builds the service from env (`UPDATE_*`, see [`UpdateConfig::from_env`]).
    pub fn from_env(settings: Option<SettingService>) -> Result<Self, UpdateError> {
        Self::new(UpdateConfig::from_env(), settings)
    }

    pub fn is_configured(&self) -> bool {
        self.config.repo.is_some()
    }

    pub fn config(&self) -> &UpdateConfig {
        &self.config
    }

    pub fn update_dir(&self) -> &Path {
        &self.config.update_dir
    }

    /// Current binary version (workspace Cargo version).
    pub fn current_version() -> &'static str {
        current_version()
    }

    /// Selects the release asset for this host's architecture.
    pub fn select_asset_for_arch(info: &UpdateInfo) -> Result<&ReleaseAsset, UpdateError> {
        select_asset_for_arch(info, std::env::consts::ARCH)
    }

    /// Records the pipeline state in the settings store
    /// (`update.state`, the key the detached CLI and the admin API also use). No-op without a settings service; a
    /// settings failure is reported (the caller decides whether it is
    /// fatal — the on-disk state JSON is the authoritative record).
    pub async fn record_status(&self, state: UpdateState) -> Result<(), UpdateError> {
        let Some(settings) = &self.settings else {
            return Ok(());
        };
        settings
            .set(SETTING_STATE, json!(state.as_str()))
            .await
            .map_err(UpdateError::from)?;
        Ok(())
    }

    // -- check ---------------------------------------------------------------

    /// Checks GitHub Releases for a newer version.
    ///
    /// * Repo unset => [`UpdateError::NotConfigured`].
    /// * Fresh (< 24 h) cached info => returned without any HTTP call,
    ///   unless `force` is set (manual check), which always queries
    ///   GitHub live so a just-published release is seen immediately.
    /// * Live check succeeds => info cached (settings) and returned.
    /// * Live check fails => the cached info is returned (even if stale,
    ///   like the PHP original), marked `from_cache` + `check_error`;
    ///   with no cache at all a "no update" default is returned.
    pub async fn check_for_updates(&self, force: bool) -> Result<UpdateInfo, UpdateError> {
        let repo = self.config.repo.clone().ok_or(UpdateError::NotConfigured)?;
        validate_repo(&repo)?;

        // M49: a future/absurd checked_at must not suppress checks
        // for longer than the TTL.
        let now_ts = Utc::now().timestamp();
        if !force
            && let Some((checked_at, mut info)) = self.read_cached_check().await
            && checked_at > 0
            && checked_at <= now_ts + 300
            && now_ts - checked_at < CHECK_CACHE_TTL_SECS
        {
            info.from_cache = true;
            return Ok(info);
        }

        match self.fetch_latest_release(&repo).await {
            Ok(info) => {
                self.write_cached_check(&info).await;
                Ok(info)
            }
            Err(e) => {
                warn!(error = %e, "update: live check failed, falling back to cache");
                if let Some((_checked_at, mut info)) = self.read_cached_check().await {
                    info.from_cache = true;
                    info.check_error = Some(e.to_string());
                    return Ok(info);
                }
                let mut info = default_info();
                info.check_error = Some(e.to_string());
                Ok(info)
            }
        }
    }

    /// Reads the cached check (`update.check_cache` = UpdateInfo JSON
    /// string, `update.check_cached_at` = unix seconds). Returns `None`
    /// when there is no settings service, no cache, or the cache does not
    /// parse — the caller then falls through to a live check.
    async fn read_cached_check(&self) -> Option<(i64, UpdateInfo)> {
        let settings = self.settings.as_ref()?;
        let raw = settings.get_opt_string(SETTING_CHECK_CACHE).await.ok()??;
        let mut info: UpdateInfo = match serde_json::from_str(&raw) {
            Ok(info) => info,
            Err(e) => {
                warn!(error = %e, "update: cached check info did not parse, ignoring");
                return None;
            }
        };
        // The cache outlives the binary that wrote it: after a self-update
        // the cached current_version/has_update describe the OLD version
        // (panel kept showing 0.2.0 + "update available" on 0.3.0 until the
        // 24 h TTL expired). Recompute the derived fields against the
        // running binary; only the release facts come from the cache.
        info.current_version = current_version().to_string();
        if let (Some(latest), Some(current)) = (
            parse_release_version(&info.tag),
            parse_release_version(current_version()),
        ) {
            info.has_update = latest > current;
            info.is_local_newer = current > latest;
        }
        let checked_at = settings
            .get_i64(SETTING_CHECK_CACHED_AT, 0)
            .await
            .unwrap_or(0);
        Some((checked_at, info))
    }

    /// Persists a successful check in the shared layout (raw UpdateInfo
    /// JSON string + unix timestamp). Best-effort: a settings failure is
    /// logged, never fails the check.
    async fn write_cached_check(&self, info: &UpdateInfo) {
        let Some(settings) = &self.settings else {
            return;
        };
        match serde_json::to_string(info) {
            Ok(raw) => {
                if let Err(e) = settings.set(SETTING_CHECK_CACHE, json!(raw)).await {
                    warn!(error = %e, "update: failed to persist check cache");
                }
                if let Err(e) = settings
                    .set(SETTING_CHECK_CACHED_AT, json!(Utc::now().timestamp()))
                    .await
                {
                    warn!(error = %e, "update: failed to persist update.check_cached_at");
                }
            }
            Err(e) => warn!(error = %e, "update: failed to serialize check cache"),
        }
    }

    async fn fetch_latest_release(&self, repo: &str) -> Result<UpdateInfo, UpdateError> {
        use futures_util::StreamExt;
        let current = parse_release_version(current_version())
            .ok_or_else(|| UpdateError::InvalidVersion(current_version().to_string()))?;
        let asset_suffix = arch_suffix_for(std::env::consts::ARCH)
            .ok_or_else(|| UpdateError::UnsupportedArch(std::env::consts::ARCH.to_string()))?;
        let allow_loopback = loopback_update_allowed(&self.config.api_base_url);
        // F-M11: paginate (per_page=100, up to 3 pages) and pick the
        // HIGHEST semver candidate — previously the first 20 in API
        // order, so 20 prereleases could hide a stable release and a
        // backport published later was reported as "latest".
        let mut best: Option<(semver::Version, GithubRelease)> = None;
        for page in 1..=3u32 {
            let url = format!(
                "{}/repos/{}/releases?per_page=100&page={page}",
                self.config.api_base_url.trim_end_matches('/'),
                repo
            );
            validate_update_url_with_loopback(&url, allow_loopback)?;
            let resp = self
                .http
                .get(&url)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?;
            if !resp.status().is_success() {
                return Err(UpdateError::Http(format!(
                    "GET {} -> HTTP {}",
                    redact_update_url(&url),
                    resp.status()
                )));
            }
            // Cap the JSON body (streamed) instead of resp.json().
            const MAX_RELEASES_JSON: u64 = 8 * 1024 * 1024;
            if let Some(len) = resp.content_length()
                && len > MAX_RELEASES_JSON
            {
                return Err(UpdateError::DownloadTooLarge(len));
            }
            let mut stream = resp.bytes_stream();
            let mut body: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if body.len() as u64 + chunk.len() as u64 > MAX_RELEASES_JSON {
                    return Err(UpdateError::DownloadTooLarge(
                        body.len() as u64 + chunk.len() as u64,
                    ));
                }
                body.extend_from_slice(&chunk);
            }
            let releases: Vec<GithubRelease> = serde_json::from_slice(&body)
                .map_err(|e| UpdateError::InvalidResponse(format!("releases JSON: {e}")))?;
            let page_len = releases.len();
            for release in releases {
                if release.draft {
                    continue;
                }
                if release.prerelease && !self.config.allow_prerelease {
                    continue;
                }
                let Some(version) = parse_release_version(&release.tag_name) else {
                    warn!(tag = %release.tag_name, "update: skipping release with unparseable tag");
                    continue;
                };
                // A release with no asset for this arch is NOT a
                // candidate (R-M14).
                let expected_asset = format!(
                    "xboard-rust-{}-linux-{asset_suffix}.tar.gz",
                    release.tag_name
                );
                if !release
                    .assets
                    .iter()
                    .any(|a| a.name == expected_asset && !a.download_url.is_empty())
                {
                    continue;
                }
                if best.as_ref().is_none_or(|(v, _)| version > *v) {
                    best = Some((version, release));
                }
            }
            if page_len < 100 {
                break;
            }
        }
        let (latest, release) = best.ok_or(UpdateError::NoReleaseFound)?;
        let assets: Vec<ReleaseAsset> = release
            .assets
            .iter()
            .filter(|a| !a.download_url.is_empty())
            .map(|a| ReleaseAsset {
                name: a.name.clone(),
                download_url: a.download_url.clone(),
                size: a.size,
            })
            .collect();
        Ok(UpdateInfo {
            has_update: latest > current,
            is_local_newer: current > latest,
            current_version: current.to_string(),
            latest_version: latest.to_string(),
            tag: release.tag_name.clone(),
            prerelease: release.prerelease,
            html_url: release.html_url.clone(),
            release_notes: release.body.clone(),
            published_at: release.published_at.clone(),
            assets,
            from_cache: false,
            check_error: None,
        })
    }

    // -- download ------------------------------------------------------------

    /// Downloads the release asset for this host's architecture into
    /// `<update_dir>/<tag>/`, then SHA-256-verifies it against
    /// `SHA256SUMS.txt` and Ed25519-verifies that file against
    /// `SHA256SUMS.txt.sig`.
    ///
    /// Once staging starts, errors and cancellation clean up the partial
    /// directory and attempt to record `Failed`. Success requires the
    /// signed checksum files, manifest and `Staged` state on disk. `progress`, when
    /// given, is called as `progress(bytes_written, total_bytes)` while the
    /// asset is written to disk (see module docs on the `bytes()` note).
    pub async fn download_release(
        &self,
        info: &UpdateInfo,
        progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    ) -> Result<StagedUpdate, UpdateError> {
        // Fail closed before any network: no pubkey => no download.
        let _ = decode_public_key(&self.config.signing_public_key_hex)?;
        // H12: anti-downgrade + prerelease gate at download time too
        // (not only in the admin API path).
        ensure_update_target_newer(&info.tag, info.prerelease, self.config.allow_prerelease)?;
        let asset = select_asset_for_arch(info, std::env::consts::ARCH)?.clone();
        validate_tag(&info.tag)?;
        // M49: hold the update lock for the whole download so a
        // concurrent apply/download cannot delete the staged dir
        // mid-flight.
        let dir = self.update_dir();
        ensure_private_dir(dir)?;
        // A CLI apply may already hold update.lock. Two concurrent futures
        // in that same process must still never replace each other's files.
        // Claim the non-reentrant lock first, before borrowing an outer lock.
        let _download = acquire_lock_path(dir.join("download.lock"), false)?;
        let _lock = acquire_lock_path(dir.join(LOCK_FILE_NAME), true)?;
        let staged_dir = dir.join(&info.tag);
        if staged_dir.exists() {
            fs::remove_dir_all(&staged_dir).map_err(|e| UpdateError::Io(e.to_string()))?;
        }
        ensure_private_dir(&staged_dir)?;

        // Dropping a pending future skips the code after .await. Keep the
        // cleanup guard inside both locks until publication is durable.
        let mut stage = PendingDownload {
            dir,
            tag: &info.tag,
            failure: Some("download cancelled".to_owned()),
        };
        let result = self
            .download_release_inner(info, &asset, &staged_dir, progress)
            .await
            .and_then(|staged| {
                write_update_state(
                    dir,
                    &UpdateStateRecord::new(UpdateState::Staged, Some(info.tag.clone()), None),
                )?;
                Ok(staged)
            });
        stage.failure = result.as_ref().err().map(ToString::to_string);
        result
    }

    async fn download_release_inner(
        &self,
        info: &UpdateInfo,
        asset: &ReleaseAsset,
        staged_dir: &Path,
        progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    ) -> Result<StagedUpdate, UpdateError> {
        // Round-4 F4-08: fetch + verify the small checksum files
        // BEFORE downloading the large asset, so a release without
        // valid signed sums never costs a full tarball download.
        let sums_asset = info
            .assets
            .iter()
            .find(|a| a.name == SHA256SUMS_NAME)
            .ok_or(UpdateError::MissingChecksumFiles)?;
        let sig_asset = info
            .assets
            .iter()
            .find(|a| a.name == SHA256SUMS_SIG_NAME)
            .ok_or(UpdateError::MissingChecksumFiles)?;
        let sums_bytes = self
            .fetch_bytes(&sums_asset.download_url, MAX_CHECKSUM_FILE_BYTES)
            .await?;
        let sig_bytes = self
            .fetch_bytes(&sig_asset.download_url, MAX_CHECKSUM_FILE_BYTES)
            .await?;
        let expected = signed_asset_checksum(
            &asset.name,
            &sums_bytes,
            &sig_bytes,
            &self.config.signing_public_key_hex,
        )?;
        let asset_path = staged_dir.join(&asset.name);
        self.fetch_to_file(
            &asset.download_url,
            &asset_path,
            MAX_ASSET_BYTES,
            asset.size,
            progress,
        )
        .await?;
        let sha256 = verify_asset_file(&asset_path, &asset.name, expected)?;
        // Offline apply must re-read the same bytes we verified. Publish them
        // under both locks, before a manifest can advertise a usable bundle.
        write_private_file_atomic(&staged_dir.join(SHA256SUMS_NAME), &sums_bytes)?;
        write_private_file_atomic(&staged_dir.join(SHA256SUMS_SIG_NAME), &sig_bytes)?;
        let staged = StagedUpdate {
            tag: info.tag.clone(),
            asset_name: asset.name.clone(),
            sha256,
            staged_dir: staged_dir.to_path_buf(),
            binaries: vec![asset_path],
            verified_at: Utc::now().to_rfc3339(),
        };
        write_staged_manifest(staged_dir, &staged)?;
        Ok(staged)
    }

    /// Fetches a URL (only ever called with URLs from a release's own asset
    /// list) with a byte cap enforced from `Content-Length` and after read.
    async fn fetch_bytes(&self, url: &str, max_bytes: u64) -> Result<Vec<u8>, UpdateError> {
        use futures_util::StreamExt;
        validate_update_url_with_loopback(url, loopback_update_allowed(&self.config.api_base_url))?;
        let resp = self
            .http
            .get(url)
            .header("Accept", "application/octet-stream")
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(UpdateError::Http(format!(
                "GET {} -> HTTP {}",
                redact_update_url(url),
                resp.status()
            )));
        }
        if let Some(len) = resp.content_length()
            && len > max_bytes
        {
            return Err(UpdateError::DownloadTooLarge(len));
        }
        // M48: stream with a running cap -- chunked bodies without a
        // Content-Length abort as soon as they exceed the cap instead
        // of buffering unboundedly.
        let mut stream = resp.bytes_stream();
        let mut out: Vec<u8> = Vec::new();
        // Total deadline: read-stall timeouts alone let a trickling
        // peer hold the update lock forever.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(600);
        while let Some(chunk) = stream.next().await {
            if std::time::Instant::now() > deadline {
                return Err(UpdateError::Http("download deadline exceeded".to_string()));
            }
            let chunk = chunk?;
            if out.len() as u64 + chunk.len() as u64 > max_bytes {
                return Err(UpdateError::DownloadTooLarge(
                    out.len() as u64 + chunk.len() as u64,
                ));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }
}

impl UpdateService {
    /// Streams `url` to `path` with the same cap/allowlist rules as
    /// `fetch_bytes`, reporting progress per chunk (M48).
    async fn fetch_to_file(
        &self,
        url: &str,
        path: &Path,
        max_bytes: u64,
        total_hint: u64,
        mut progress: Option<&mut (dyn FnMut(u64, u64) + Send)>,
    ) -> Result<u64, UpdateError> {
        use futures_util::StreamExt;
        validate_update_url_with_loopback(url, loopback_update_allowed(&self.config.api_base_url))?;
        let resp = self
            .http
            .get(url)
            .header("Accept", "application/octet-stream")
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(UpdateError::Http(format!(
                "GET {} -> HTTP {}",
                redact_update_url(url),
                resp.status()
            )));
        }
        if let Some(len) = resp.content_length()
            && len > max_bytes
        {
            return Err(UpdateError::DownloadTooLarge(len));
        }
        let total = if total_hint > 0 {
            total_hint
        } else {
            resp.content_length().unwrap_or(0)
        };
        // F-M13: O_EXCL — never write through a planted symlink at
        // the asset path. A stale regular file is removed first.
        if let Ok(meta) = fs::symlink_metadata(path)
            && !meta.is_dir()
        {
            let _ = fs::remove_file(path);
        }
        let (asset, mut file) = PrivateTempFile::create(path)?;
        let mut stream = resp.bytes_stream();
        let mut written: u64 = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1800);
        while let Some(chunk) = stream.next().await {
            if std::time::Instant::now() > deadline {
                return Err(UpdateError::Http("download deadline exceeded".to_string()));
            }
            let chunk = chunk?;
            written += chunk.len() as u64;
            if written > max_bytes {
                return Err(UpdateError::DownloadTooLarge(written));
            }
            file.write_all(&chunk)?;
            if let Some(cb) = progress.as_mut() {
                cb(written, total);
            }
        }
        file.sync_all()?;
        drop(file);
        asset.keep();
        Ok(written)
    }
}

struct PendingDownload<'a> {
    dir: &'a Path,
    tag: &'a str,
    failure: Option<String>,
}

impl Drop for PendingDownload<'_> {
    fn drop(&mut self) {
        let Some(detail) = self.failure.take() else {
            return;
        };
        if let Err(error) = fs::remove_dir_all(self.dir.join(self.tag))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            warn!(tag = self.tag, %error, "could not clean up incomplete update");
        }
        let failed =
            UpdateStateRecord::new(UpdateState::Failed, Some(self.tag.to_owned()), Some(detail));
        if let Err(error) = write_update_state(self.dir, &failed) {
            warn!(tag = self.tag, %error, "could not record failed download");
        }
    }
}

fn default_info() -> UpdateInfo {
    let current = current_version().to_string();
    UpdateInfo {
        has_update: false,
        is_local_newer: false,
        current_version: current.clone(),
        latest_version: current,
        tag: String::new(),
        prerelease: false,
        html_url: None,
        release_notes: None,
        published_at: None,
        assets: vec![],
        from_cache: false,
        check_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn test_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("xboard-update-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_private_write_cleans_temp_after_rename_failure() {
        let dir = test_dir("atomic-rename-failure");
        let target = dir.join("state.json");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"original").unwrap();

        assert!(matches!(
            write_private_file_atomic(&target, b"replacement"),
            Err(UpdateError::Io(_))
        ));
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        fs::remove_file(target.join("keep")).unwrap();
        fs::remove_dir(&target).unwrap();
        write_private_file_atomic(&target, b"recovered").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"recovered");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_private_write_replaces_existing_file_without_temp_residue() {
        let dir = test_dir("atomic-replace");
        let target = dir.join("state.json");
        fs::write(&target, b"previous state longer than replacement").unwrap();
        write_private_file_atomic(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Throwaway keypair — test-only, never a production key.
    /// Deterministic (fixed seed via `SigningKey::from_bytes`): rand 0.10
    /// has no `OsRng` in `rand::rngs`, and the engine itself never
    /// generates keys, so tests do not need a live RNG either.
    fn throwaway_keypair() -> (SigningKey, String) {
        throwaway_keypair_seed(0x42)
    }

    fn throwaway_keypair_seed(seed: u8) -> (SigningKey, String) {
        let signing = SigningKey::from_bytes(&[seed; 32]);
        let pubkey_hex = hex::encode(signing.verifying_key().to_bytes());
        (signing, pubkey_hex)
    }

    fn asset_info(tag: &str, asset_names: &[&str]) -> UpdateInfo {
        UpdateInfo {
            has_update: true,
            is_local_newer: false,
            current_version: current_version().to_string(),
            latest_version: tag.trim_start_matches('v').to_string(),
            tag: tag.to_string(),
            release_notes: None,
            html_url: None,
            prerelease: false,
            published_at: None,
            assets: asset_names
                .iter()
                .map(|n| ReleaseAsset {
                    name: n.to_string(),
                    download_url: format!("http://127.0.0.1/dl/{n}"),
                    size: 0,
                })
                .collect(),
            from_cache: false,
            check_error: None,
        }
    }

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

    #[test]
    fn current_version_is_workspace_version() {
        assert_eq!(current_version(), env!("CARGO_PKG_VERSION"));
        assert_eq!(UpdateService::current_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn parse_release_version_strips_leading_v() {
        assert_eq!(
            parse_release_version("v1.2.3").unwrap().to_string(),
            "1.2.3"
        );
        assert_eq!(parse_release_version("0.2.0").unwrap().to_string(), "0.2.0");
        assert!(parse_release_version("v0.2").is_none());
        assert!(parse_release_version("not-a-version").is_none());
    }

    #[test]
    fn expected_asset_name_matches_contract() {
        assert_eq!(
            expected_asset_name("v0.3.0", "x86_64").unwrap(),
            "xboard-rust-v0.3.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            expected_asset_name("v0.3.0", "aarch64").unwrap(),
            "xboard-rust-v0.3.0-linux-arm64.tar.gz"
        );
        assert!(matches!(
            expected_asset_name("v0.3.0", "riscv64"),
            Err(UpdateError::UnsupportedArch(_))
        ));
    }

    #[test]
    fn keypair_sign_verify_round_trip() {
        let (signing, pubkey_hex) = throwaway_keypair();
        let msg = b"line1\nline2\n";
        let sig = signing.sign(msg);
        assert!(verify_signature(msg, &sig.to_bytes(), &pubkey_hex).is_ok());
        // Wrong message fails.
        assert!(matches!(
            verify_signature(b"line1\nlineX\n", &sig.to_bytes(), &pubkey_hex),
            Err(UpdateError::SignatureInvalid)
        ));
        // Wrong key fails.
        let (_, other_pubkey) = throwaway_keypair_seed(0x24);
        assert!(matches!(
            verify_signature(msg, &sig.to_bytes(), &other_pubkey),
            Err(UpdateError::SignatureInvalid)
        ));
        // Truncated signature fails with length, not a verify error.
        assert!(matches!(
            verify_signature(msg, &sig.to_bytes()[..32], &pubkey_hex),
            Err(UpdateError::InvalidSignatureLength(32))
        ));
    }

    #[test]
    fn tampered_sums_fails_signature() {
        let (signing, pubkey_hex) = throwaway_keypair();
        let sums = b"deadbeef  xboard-rust-v0.3.0-linux-amd64.tar.gz\n";
        let sig = signing.sign(sums);
        assert!(verify_signature(sums, &sig.to_bytes(), &pubkey_hex).is_ok());
        let mut tampered = sums.to_vec();
        tampered[0] = b'0';
        assert!(matches!(
            verify_signature(&tampered, &sig.to_bytes(), &pubkey_hex),
            Err(UpdateError::SignatureInvalid)
        ));
    }

    #[test]
    fn missing_pubkey_fails_closed() {
        assert!(matches!(
            verify_signature(b"anything", &[0u8; 64], ""),
            Err(UpdateError::MissingPublicKey)
        ));
        assert!(matches!(
            decode_public_key("   "),
            Err(UpdateError::MissingPublicKey)
        ));
        // The compiled-in default is the operator's real release key:
        // 64 lowercase hex chars decoding to a valid Ed25519 public key.
        assert_eq!(DEFAULT_UPDATE_SIGNING_PUBLIC_KEY.len(), 64);
        assert!(decode_public_key(DEFAULT_UPDATE_SIGNING_PUBLIC_KEY).is_ok());
    }

    #[test]
    fn invalid_pubkey_rejected() {
        assert!(matches!(
            decode_public_key("zz"),
            Err(UpdateError::InvalidPublicKey(_))
        ));
        assert!(matches!(
            decode_public_key("abcd"), // 2 bytes, not 32
            Err(UpdateError::InvalidPublicKey(_))
        ));
        assert!(matches!(
            decode_public_key(&"ab".repeat(31)), // 31 bytes
            Err(UpdateError::InvalidPublicKey(_))
        ));
    }

    #[test]
    fn parse_sha256sums_accepts_both_separators() {
        let text = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  a.tar.gz\n\
                    bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *b.tar.gz\r\n";
        let map = parse_sha256sums(text).unwrap();
        assert_eq!(map.len(), 2);
        assert_eq!(
            map["a.tar.gz"],
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(
            map["b.tar.gz"],
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
    }

    #[test]
    fn parse_sha256sums_rejects_bad_input() {
        assert!(matches!(
            parse_sha256sums(""),
            Err(UpdateError::InvalidChecksumFile(_))
        ));
        assert!(matches!(
            parse_sha256sums("short  a.tar.gz\n"),
            Err(UpdateError::InvalidChecksumFile(_))
        ));
        assert!(matches!(
            parse_sha256sums(
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  ../evil\n"
            ),
            Err(UpdateError::InvalidChecksumFile(_))
        ));
        let dup = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  a.tar.gz\n\
                   aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  a.tar.gz\n";
        assert!(matches!(
            parse_sha256sums(dup),
            Err(UpdateError::InvalidChecksumFile(_))
        ));
    }

    #[test]
    fn tampered_asset_fails_hash() {
        let asset = b"real release bytes";
        let sums = format!("{}  asset.tar.gz\n", sha256_hex(asset));
        assert!(verify_asset_hash(asset, &sums, "asset.tar.gz").is_ok());
        let mut tampered = asset.to_vec();
        tampered[0] ^= 0xff;
        assert!(matches!(
            verify_asset_hash(&tampered, &sums, "asset.tar.gz"),
            Err(UpdateError::HashMismatch { .. })
        ));
        assert!(matches!(
            verify_asset_hash(asset, &sums, "other.tar.gz"),
            Err(UpdateError::ChecksumEntryMissing(_))
        ));
    }

    #[test]
    fn sha256_file_matches_sha256_hex() {
        let dir = test_dir("hash-file");
        let path = dir.join("f.bin");
        let bytes = b"some bytes for hashing";
        fs::write(&path, bytes).unwrap();
        assert_eq!(sha256_file(&path).unwrap(), sha256_hex(bytes));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_asset_picks_runtime_arch_and_rejects_wrong_arch() {
        let tag = "v0.3.0";
        let good = format!("xboard-rust-{tag}-linux-{}.tar.gz", arch_suffix());
        let bad = format!("xboard-rust-{tag}-linux-{}.tar.gz", other_arch_suffix());
        let info = asset_info(tag, &[&good, SHA256SUMS_NAME, SHA256SUMS_SIG_NAME]);
        let picked = select_asset_for_arch(&info, std::env::consts::ARCH).unwrap();
        assert_eq!(picked.name, good);

        let wrong_only = asset_info(tag, &[&bad]);
        assert!(matches!(
            select_asset_for_arch(&wrong_only, std::env::consts::ARCH),
            Err(UpdateError::WrongArch { .. })
        ));

        let empty = asset_info(tag, &[]);
        assert!(matches!(
            select_asset_for_arch(&empty, std::env::consts::ARCH),
            Err(UpdateError::MissingAsset { .. })
        ));
    }

    #[test]
    fn tag_validation_rejects_traversal() {
        assert!(validate_tag("v0.3.0").is_ok());
        assert!(validate_tag("v0.3.0-rc.1").is_ok());
        for bad in [
            "", "..", ".", "../evil", "v1.0/x", "v1.0;rm", "v 1.0", "v1.0\n",
        ] {
            assert!(
                matches!(validate_tag(bad), Err(UpdateError::InvalidTag(_))),
                "tag {bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn lock_acquire_release_and_stale_recovery() {
        let dir = test_dir("lock");
        // Live pid (another process: our parent) blocks acquisition.
        let lock_path = dir.join(LOCK_FILE_NAME);
        fs::write(&lock_path, "1\n").unwrap();
        assert!(matches!(
            acquire_update_lock(&dir),
            Err(UpdateError::UpdateInProgress { .. })
        ));
        let _ = fs::remove_file(&lock_path);

        // Normal acquire + drop releases. Re-acquisition by the SAME
        // process is re-entrant (apply -> download) and must not
        // remove the outer lock when the inner guard drops (M49).
        let lock = acquire_update_lock(&dir).unwrap();
        assert!(lock_path.exists());
        let inner = acquire_update_lock(&dir).unwrap();
        drop(inner);
        assert!(lock_path.exists(), "inner drop must not release outer lock");
        drop(lock);
        assert!(!lock_path.exists());

        // Stale pid (cannot exist) is recovered.
        fs::write(&lock_path, format!("{}\n", u32::MAX)).unwrap();
        assert!(!Path::new(&format!("/proc/{}", u32::MAX)).exists());
        let _lock2 = acquire_update_lock(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn lock_and_state_refuse_symlink_and_fifo() {
        // R3 P1-23: planted symlink/FIFO at lock/state paths must
        // fail closed, never be followed or block the reader.
        let dir = test_dir("lock-symlink");
        let target = dir.join("target.txt");
        fs::write(&target, "1\n").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(LOCK_FILE_NAME)).unwrap();
        assert!(acquire_update_lock(&dir).is_err());
        assert!(!clear_stale_update_lock(&dir));
        assert_eq!(fs::read_to_string(&target).unwrap(), "1\n");
        fs::remove_file(dir.join(LOCK_FILE_NAME)).unwrap();

        let fifo = dir.join(LOCK_FILE_NAME);
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        assert!(acquire_update_lock(&dir).is_err());
        assert!(!clear_stale_update_lock(&dir));
        fs::remove_file(&fifo).unwrap();

        std::os::unix::fs::symlink(&target, dir.join(STATE_FILE_NAME)).unwrap();
        assert!(read_update_state(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_space_helpers() {
        let dir = test_dir("disk");
        let free = free_disk_bytes(&dir).unwrap();
        assert!(free > 0, "df should report free space on {dir:?}");
        // NOTE: do NOT assert exact equality against a second `df` call —
        // free space moves while other tests run in parallel (writes to the
        // same filesystem between the two invocations flaked this test
        // under full workspace runs). A 1 GiB tolerance covers test I/O.
        let again = check_free_disk_space(&dir, 1).unwrap();
        assert!(
            again.abs_diff(free) < 1024 * 1024 * 1024,
            "two df reads 1s apart should agree within 1 GiB: {free} vs {again}"
        );
        assert!(matches!(
            check_free_disk_space(&dir, u64::MAX),
            Err(UpdateError::InsufficientDiskSpace { .. })
        ));
        assert_eq!(required_bytes_for_asset(100), 300 + 64 * 1024 * 1024);
        assert_eq!(
            required_bytes_for_asset(10 * 1024 * 1024),
            30 * 1024 * 1024 + 64 * 1024 * 1024
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pg_backup_command_builder() {
        let dir = test_dir("pgdump");
        let out = pg_backup_output_path(&dir, "v0.3.0");
        // Backup lives under backup/<tag>/, NOT the staged dir (a failed
        // download deletes the staged dir; the backup must survive that).
        assert_eq!(
            out,
            dir.join("backup").join("v0.3.0").join("db-backup.dump")
        );
        let cmd = build_pg_backup_command("postgres://user:pass@db:5432/xboard", &out);
        // resolve_system_binary returns an absolute path when pg_dump is
        // installed (CI runners) and the bare name otherwise; assert the
        // file name, not the exact program string.
        let program = Path::new(cmd.get_program())
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        assert_eq!(program, "pg_dump");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        // Password is stripped from argv and handed over via PGPASSWORD.
        assert_eq!(
            args,
            vec![
                "--dbname",
                "postgres://user@db:5432/xboard",
                "--format=custom",
                "--file",
                out.to_string_lossy().as_ref(),
                "--no-password",
            ]
        );
        assert!(!args.iter().any(|a| a.contains("user:pass@")));
        assert!(!args.iter().any(|a| a == "pass"));
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                v.map(|v| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect();
        assert!(envs.iter().any(|(k, v)| k == "PGPASSWORD" && v == "pass"));
        // A password-free URL leaves PGPASSWORD unset (callers may set it).
        let clean = build_pg_backup_command("postgres://user@db:5432/xboard", &out);
        assert!(
            clean
                .get_envs()
                .all(|(k, _)| k.to_string_lossy() != "PGPASSWORD")
        );
        // Non-URL dbnames pass through unchanged.
        let bare = build_pg_backup_command("xboard", &out);
        let bare_args: Vec<String> = bare
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        assert_eq!(bare_args[1], "xboard");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn staged_manifest_and_state_json_round_trip() {
        let dir = test_dir("manifest");
        let staged = StagedUpdate {
            tag: "v0.3.0".to_string(),
            asset_name: "xboard-rust-v0.3.0-linux-amd64.tar.gz".to_string(),
            sha256: "ab".repeat(32),
            staged_dir: dir.clone(),
            binaries: vec![dir.join("xboard-rust-v0.3.0-linux-amd64.tar.gz")],
            verified_at: "2026-12-07T00:00:00Z".to_string(),
        };
        write_staged_manifest(&dir, &staged).unwrap();
        assert_eq!(read_staged_manifest(&dir).unwrap(), staged);

        assert!(read_update_state(&dir).unwrap().is_none());
        let record = UpdateStateRecord::new(UpdateState::Staged, Some("v0.3.0".into()), None);
        write_update_state(&dir, &record).unwrap();
        let back = read_update_state(&dir).unwrap().unwrap();
        assert_eq!(back.state, UpdateState::Staged);
        assert_eq!(back.tag.as_deref(), Some("v0.3.0"));

        // Corrupt state JSON is an error, never silently Idle.
        fs::write(dir.join(STATE_FILE_NAME), "{not json").unwrap();
        assert!(matches!(
            read_update_state(&dir),
            Err(UpdateError::StateError(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_state_names_are_stable() {
        assert_eq!(UpdateState::Staged.as_str(), "staged");
        assert_eq!(UpdateState::RolledBack.as_str(), "rolled_back");
        assert_eq!(
            serde_json::to_string(&UpdateState::Failed).unwrap(),
            "\"failed\""
        );
    }

    // ---- R-M14 / R-L14: release selection + redirect policy ------------

    /// Minimal raw HTTP stub: `handler` receives the request target
    /// (path + query) and returns the full raw response. Serves up to 16
    /// requests on a loopback port. Dropping the set cancels a pending accept.
    async fn spawn_http_stub<F>(handler: F) -> (u16, tokio::task::JoinSet<()>)
    where
        F: Fn(&str) -> String + Send + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(async move {
            for _ in 0..16 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf));
                let Ok(Ok(n)) = read.await else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let resp = handler(req.split_whitespace().nth(1).unwrap_or("/"));
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        (port, tasks)
    }

    fn http_response(status: u16, reason: &str, headers: &[(&str, &str)], body: &[u8]) -> String {
        let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
        for (k, v) in headers {
            out.push_str(&format!("{k}: {v}\r\n"));
        }
        out.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ));
        out.push_str(&String::from_utf8_lossy(body));
        out
    }

    fn stub_service(port: u16, dir_name: &str) -> UpdateService {
        UpdateService::new(
            UpdateConfig {
                repo: Some("example/xboard-rust".to_string()),
                api_base_url: format!("http://127.0.0.1:{port}"),
                update_dir: test_dir(dir_name),
                signing_public_key_hex: String::new(),
                allow_prerelease: false,
            },
            None,
        )
        .unwrap()
    }

    fn releases_json(releases: &[(&str, &[&str])]) -> String {
        let mut out = String::from("[");
        for (i, (tag, assets)) in releases.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"tag_name\":\"{tag}\",\"prerelease\":false,\"draft\":false,\"assets\":["
            ));
            for (j, name) in assets.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                out.push_str(&format!(
                    "{{\"name\":\"{name}\",\"browser_download_url\":\"http://127.0.0.1/x/{name}\",\"size\":1}}"
                ));
            }
            out.push_str("]}");
        }
        out.push(']');
        out
    }

    #[tokio::test]
    async fn download_size_limit_preserves_existing_file_and_cleans_partial_stream() {
        let (port, _server) = spawn_http_stub(|target| match target {
            "/chunked" => "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n".to_string(),
            _ => http_response(200, "OK", &[], b"abcde"),
        }).await;
        let service = stub_service(port, "download-limit");
        let path = service.update_dir().join("asset");
        let url = &service.config().api_base_url;
        fs::write(&path, b"previous").unwrap();
        assert!(matches!(
            service.fetch_to_file(url, &path, 4, 0, None).await,
            Err(UpdateError::DownloadTooLarge(5))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        fs::remove_file(&path).unwrap();
        let chunked = format!("{url}/chunked");
        assert!(matches!(
            service.fetch_to_file(&chunked, &path, 4, 0, None).await,
            Err(UpdateError::DownloadTooLarge(5))
        ));
        assert!(!path.exists());
        assert_eq!(
            service
                .fetch_to_file(&chunked, &path, 5, 0, None)
                .await
                .unwrap(),
            5
        );
        assert_eq!(fs::read(&path).unwrap(), b"abcde");
        fs::remove_dir_all(service.update_dir()).unwrap();
    }

    #[tokio::test]
    async fn fetch_latest_release_skips_releases_without_an_asset_for_this_arch() {
        // Newest release (v0.9.0) ships only the OTHER arch's asset; the
        // older release (v0.8.0) has this arch's asset. The check must
        // fall through to v0.8.0 instead of returning v0.9.0 and failing
        // later at download with MissingAsset.
        let body = releases_json(&[
            (
                "v0.9.0",
                &[&format!(
                    "xboard-rust-v0.9.0-linux-{}.tar.gz",
                    other_arch_suffix()
                )],
            ),
            (
                "v0.8.0",
                &[&format!(
                    "xboard-rust-v0.8.0-linux-{}.tar.gz",
                    arch_suffix()
                )],
            ),
        ]);
        let (port, _h) = spawn_http_stub(move |_target| {
            http_response(
                200,
                "OK",
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            )
        })
        .await;
        let info = stub_service(port, "stub-arch")
            .check_for_updates(false)
            .await
            .unwrap();
        assert_eq!(info.tag, "v0.8.0");
        assert_eq!(info.latest_version, "0.8.0");
        assert!(info.has_update);
    }

    #[tokio::test]
    async fn fetch_latest_release_with_no_asset_for_this_arch_reports_no_release() {
        let body = releases_json(&[(
            "v0.9.0",
            &[&format!(
                "xboard-rust-v0.9.0-linux-{}.tar.gz",
                other_arch_suffix()
            )],
        )]);
        let (port, _h) = spawn_http_stub(move |_target| {
            http_response(
                200,
                "OK",
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            )
        })
        .await;
        // No cache exists, so the failure surfaces as check_error with an
        // empty tag (the shape the API route must turn into an error, not
        // a false "no update" — R-M14).
        let info = stub_service(port, "stub-noasset")
            .check_for_updates(false)
            .await
            .unwrap();
        assert!(info.check_error.is_some());
        assert!(info.tag.is_empty());
        assert!(!info.has_update);
    }

    #[tokio::test]
    async fn http_client_follows_a_single_redirect_but_bounds_loops() {
        // A single 302 (the GitHub asset-download shape: api host ->
        // object storage) must be followed — Policy::none() would break
        // this client.
        let body = releases_json(&[(
            "v0.3.0",
            &[&format!(
                "xboard-rust-v0.3.0-linux-{}.tar.gz",
                arch_suffix()
            )],
        )]);
        let (port, _h) = spawn_http_stub(move |target| {
            if target.contains("releases?per_page=20") {
                http_response(302, "Found", &[("Location", "/final")], b"")
            } else {
                http_response(
                    200,
                    "OK",
                    &[("Content-Type", "application/json")],
                    body.as_bytes(),
                )
            }
        })
        .await;
        let info = stub_service(port, "stub-redirect")
            .check_for_updates(false)
            .await
            .unwrap();
        assert_eq!(info.tag, "v0.3.0");

        // A redirect loop must terminate (Policy::limited(5)) instead of
        // following redirects forever: the check fails with check_error.
        let (port2, _h2) = spawn_http_stub(|_target| {
            http_response(
                302,
                "Found",
                &[(
                    "Location",
                    "/repos/example/xboard-rust/releases?per_page=20",
                )],
                b"",
            )
        })
        .await;
        let info2 = stub_service(port2, "stub-loop")
            .check_for_updates(false)
            .await
            .unwrap();
        assert!(info2.check_error.is_some());
        assert!(info2.tag.is_empty());
    }

    #[test]
    fn clear_stale_update_lock_removes_only_dead_locks() {
        let dir = test_dir("lock-clear");
        let lock_path = dir.join(LOCK_FILE_NAME);
        // Dead pid -> cleared.
        fs::write(&lock_path, format!("{}\n", u32::MAX)).unwrap();
        assert!(clear_stale_update_lock(&dir));
        assert!(!lock_path.exists());
        // Live pid (ourselves) -> kept.
        fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
        assert!(!clear_stale_update_lock(&dir));
        assert!(lock_path.exists());
        // No lock -> nothing to clear.
        fs::remove_file(&lock_path).unwrap();
        assert!(!clear_stale_update_lock(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- Host default for UPDATE_DIR -------------------------------------
    //
    // The host systemd unit sets XBOARD_INSTALL_ROOT but does NOT set
    // UPDATE_DIR, so the engine default must derive the staging dir
    // under the install root instead of falling back to the Docker path
    // /app/data/updates (which the xboard user could not create on a
    // host). Env mutation goes through temp_env (set_var is unsafe fn in
    // edition 2024 and the workspace forbids unsafe_code).

    #[test]
    fn signing_key_env_empty_or_whitespace_falls_back_to_compiled_in_default() {
        // BL-M1: templates historically shipped the var present-but-
        // empty; that must not shadow the compiled-in operator key.
        // temp_env serializes env mutation (see UPDATE_DIR test below).
        for raw in ["", "   ", "\t \n"] {
            temp_env::with_vars([("UPDATE_SIGNING_PUBLIC_KEY", Some(raw))], || {
                assert_eq!(
                    UpdateConfig::from_env().signing_public_key_hex,
                    DEFAULT_UPDATE_SIGNING_PUBLIC_KEY,
                    "raw={raw:?}"
                );
            });
        }
        // Unset likewise uses the compiled-in default.
        temp_env::with_vars([("UPDATE_SIGNING_PUBLIC_KEY", None::<&str>)], || {
            assert_eq!(
                UpdateConfig::from_env().signing_public_key_hex,
                DEFAULT_UPDATE_SIGNING_PUBLIC_KEY
            );
        });
        // H12: an explicit value overrides ONLY with the second
        // opt-in; without it the compiled-in key wins.
        let explicit = "ab".repeat(32);
        temp_env::with_vars(
            [
                (
                    "UPDATE_SIGNING_PUBLIC_KEY",
                    Some(format!("  {explicit}  ").as_str()),
                ),
                ("UPDATE_ALLOW_SIGNING_KEY_OVERRIDE", None::<&str>),
            ],
            || {
                assert_eq!(
                    UpdateConfig::from_env().signing_public_key_hex,
                    DEFAULT_UPDATE_SIGNING_PUBLIC_KEY
                );
            },
        );
        temp_env::with_vars(
            [
                (
                    "UPDATE_SIGNING_PUBLIC_KEY",
                    Some(format!("  {explicit}  ").as_str()),
                ),
                ("UPDATE_ALLOW_SIGNING_KEY_OVERRIDE", Some("1")),
            ],
            || {
                assert_eq!(UpdateConfig::from_env().signing_public_key_hex, explicit);
            },
        );
    }

    #[test]
    fn update_dir_default_derives_from_install_root_on_host() {
        temp_env::with_vars(
            [
                ("UPDATE_DIR", None::<&str>),
                ("XBOARD_INSTALL_ROOT", Some("/opt/xboard-rust")),
            ],
            || {
                // Host shape: install root set, UPDATE_DIR unset.
                assert_eq!(
                    UpdateConfig::from_env().update_dir,
                    PathBuf::from("/opt/xboard-rust/data/updates")
                );
                // Explicit UPDATE_DIR still wins over the derivation.
                temp_env::with_vars([("UPDATE_DIR", Some("/var/lib/xboard/updates"))], || {
                    assert_eq!(
                        UpdateConfig::from_env().update_dir,
                        PathBuf::from("/var/lib/xboard/updates")
                    );
                });
            },
        );
        // Neither set: the Docker default is preserved.
        temp_env::with_vars(
            [
                ("UPDATE_DIR", None::<&str>),
                ("XBOARD_INSTALL_ROOT", None::<&str>),
            ],
            || {
                assert_eq!(
                    UpdateConfig::from_env().update_dir,
                    PathBuf::from(DEFAULT_UPDATE_DIR)
                );
            },
        );
    }

    #[test]
    fn validate_update_url_allowlist() {
        assert!(validate_update_url("https://api.github.com/repos/a/b/releases/latest").is_ok());
        assert!(validate_update_url("https://objects.githubusercontent.com/x?sig=1").is_ok());
        assert!(validate_update_url("http://api.github.com/x").is_err());
        assert!(validate_update_url("https://evil.example.com/x").is_err());
        assert!(validate_update_url("https://api.github.com.evil.com/x").is_err());
        assert!(validate_update_url("https://user:pass@api.github.com/x").is_err());
        assert!(validate_update_url("https://api.github.com:8443/x").is_err());
        // F-M11: loopback refused by default, allowed only for a
        // configured stub.
        assert!(validate_update_url("http://127.0.0.1:8080/x").is_err());
        assert!(validate_update_url_with_loopback("http://127.0.0.1:8080/x", true).is_ok());
    }

    #[test]
    fn ensure_update_target_newer_gates() {
        let cur = current_version();
        assert!(ensure_update_target_newer(&format!("v{cur}"), false, false).is_err());
        assert!(ensure_update_target_newer("v0.0.1", false, false).is_err());
        assert!(ensure_update_target_newer("v999.0.0", false, false).is_ok());
        assert!(ensure_update_target_newer("v999.0.0-beta.1", true, false).is_err());
        assert!(ensure_update_target_newer("v999.0.0-beta.1", true, true).is_ok());
    }

    #[test]
    fn redact_update_url_strips_query() {
        assert_eq!(
            redact_update_url("https://objects.githubusercontent.com/a/b?sig=secret"),
            "https://objects.githubusercontent.com/a/b"
        );
    }

    #[test]
    fn probe_spawn_failure_cleans_both_output_files() {
        let dir = test_dir("probe-spawn-failure");
        let out = dir.join("probe.out");
        let err = dir.join("probe.err");
        let result = run_probe_with_output_paths(
            Command::new(dir.join("missing-executable")),
            Duration::from_secs(1),
            &out,
            &err,
        );
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(!out.exists(), "spawn failure left stdout behind");
        assert!(!err.exists(), "spawn failure left stderr behind");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn probe_second_output_failure_cleans_only_its_own_file() {
        let dir = test_dir("probe-second-output-failure");
        let out = dir.join("probe.out");
        let err = dir.join("probe.err");
        fs::write(&err, b"existing output from another operation").unwrap();
        let result = run_probe_with_output_paths(
            Command::new(dir.join("missing-executable")),
            Duration::from_secs(1),
            &out,
            &err,
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(!out.exists(), "second create failure left stdout behind");
        assert_eq!(
            fs::read(&err).unwrap(),
            b"existing output from another operation"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn probe_releases_both_outputs_after_reading_status_and_diagnostics() {
        let dir = test_dir("probe-result");
        for code in [0, 7] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                &format!("printf result; printf diagnostic >&2; exit {code}"),
            ]);
            let result = run_probe_with_output_paths(
                cmd,
                Duration::from_secs(3),
                &dir.join("stdout"),
                &dir.join("stderr"),
            )
            .unwrap();
            assert_eq!(result, (code == 0, "result".into(), "diagnostic".into()));
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn round16_probe_timeout_kills_grandchildren() {
        // F16-P2-4: probe timeout kills the whole process group,
        // not just the leader.
        let pidfile = std::env::temp_dir().join(format!(
            "xboard-probe-grandchild-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            &format!("sleep 30 & echo $! > {}; wait", pidfile.display()),
        ]);
        let (ok, _out, err) = run_probe_timeout_round15(cmd, Duration::from_secs(1)).unwrap();
        assert!(!ok);
        assert!(err.contains("timed out"), "{err}");
        let pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = |pid: u32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map(|s| {
                    s.rsplit_once(") ")
                        .map(|(_, rest)| rest.split_whitespace().next() != Some("Z"))
                        .unwrap_or(true)
                })
                .unwrap_or(false)
        };
        for _ in 0..30 {
            if !alive(pid) {
                let _ = std::fs::remove_file(&pidfile);
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("probe grandchild {pid} still alive after group kill");
    }

    #[test]
    fn round19_probe_timeout_includes_kill_grace() {
        // F19-P2-5: total probe wall time (run + TERM grace
        // + KILL + wait) stays inside the timeout budget
        // (small scheduling slack allowed), instead of
        // timeout + ~220ms.
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        let start = std::time::Instant::now();
        let (ok, _out, err) = run_probe_timeout_round15(cmd, Duration::from_millis(800)).unwrap();
        let elapsed = start.elapsed();
        assert!(!ok);
        assert!(err.contains("timed out"), "{err}");
        assert!(
            elapsed < Duration::from_millis(1_050),
            "probe overshot its 800ms budget: {elapsed:?}"
        );
    }
}
