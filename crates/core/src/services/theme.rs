//! Theme system — Phase 1 (CSS-variable skin + config theme).
//!
//! A theme is a validated zip package (`config.json` manifest + optional
//! `theme.css` + allowlisted `assets/`), stored under a theme directory and
//! selected globally via the `frontend_theme` setting. The built-in `Xboard`
//! theme is compiled into `web-user/dist` and is never deletable.
//!
//! # Security model (read before touching this file)
//!
//! This is the CVE-2026-128457 class (original panel theme-upload path
//! traversal, CVSS 7.2). The three guards from the reference PHP patch
//! (`~/workspace/xboard-cve-2026-128457/ThemeService-CVE-2026-128457.patch`)
//! are translated here:
//!
//! 1. **Theme-name whitelist** `^[A-Za-z0-9_-]{1,64}$` — applied to the
//!    manifest `name` before it touches the filesystem or a settings key,
//!    and to every name that later resolves to a path (`switch` / `delete` /
//!    config read-write / asset serving).
//! 2. **ZipSlip check on EVERY archive entry before extraction** — no entry
//!    may be absolute, contain NUL, contain a `..` segment (split on `/` and
//!    `\`), be a symlink / device / FIFO / socket, or live outside the
//!    allowlisted extensions. Extraction goes to a fresh staging directory,
//!    never directly into the theme root.
//! 3. **Realpath containment as defence in depth** — the theme root is
//!    canonicalized once; after staging, the canonical staging path must
//!    still start with the canonical root.
//!
//! Plus zip-bomb protection the PHP original lacks: a 10 MiB compressed cap,
//! a 64 MiB total-uncompressed cap (checked against declared sizes AND
//! enforced again while copying, in case the headers lie), and a 1000-entry
//! cap.
//!
//! # Irreducible risk (do not "fix" this away)
//!
//! Theme CSS is served on the panel's own origin and the stored theme config
//! may contain `custom_html` (raw HTML/JS, inherited from the original
//! Xboard manifest by design). A malicious theme is therefore stored XSS by
//! construction: it runs with session access. Mitigation is admin-only
//! upload + a SHA-256 integrity manifest verified on switch + the admin
//! audit log (the middleware logs every POST mutation) — a **user trust
//! decision**, not something code can fully solve. Phase 1 ships no theme
//! JavaScript at all (`.js`/`.mjs`/`.html`/`.wasm` are rejected from
//! packages and never served from theme directories) so a theme cannot
//! silently add a new script entry point; `custom_html` is the only script
//! channel and it comes from the stored, admin-set config, never from theme
//! files.
//!
//! ## R-L16 — `custom_html` escalation, spelled out (open decision: keep-or-remove)
//!
//! `custom_html` is an **intentional admin-trust script channel**, not a
//! bug, but the blast radius must be stated plainly before anyone decides
//! to keep it:
//!
//! * Admin and user SPAs share one origin (same host:7001, admin under
//!   `/{secure_path}`), and auth tokens live in `localStorage`
//!   (`xboard_admin_auth`, `xboard_user_auth`), which is origin-scoped,
//!   not path-scoped. A `custom_html` script running on the user portal can
//!   therefore read the **admin token** out of `localStorage` and exfiltrate
//!   it — theme → admin-token theft → full admin access.
//! * The global CSP (`crates/api/src/lib.rs`) allows
//!   `script-src 'self' 'unsafe-inline'`, so it is **no backstop** for this
//!   channel — consistently with `custom_html` being intentional, but the
//!   CSP must not be read as a mitigation.
//! * The JSON injection itself is defended (`json_literal_for_script`
//!   escapes `< > &` and U+2028/2029; `escape_html_attr`; `background_url`
//!   restricted to `http:`/`https:`) — the risk is the *intended* script
//!   execution, not an injection bug.
//!
//! Consequence: installing a theme, or pasting `custom_html` from an
//! untrusted source, must be treated with the same care as handing out an
//! admin password. Whether `custom_html` stays at all is an open decision
//! for the parent (WS3 custom_html keep-or-remove); this code does not
//! remove it unilaterally.
//!
//! Audit pass 1 H1 (2026-12-09) closed the *manifest-default* half of this:
//! `theme_config_defaults` never emits `custom_html`, and
//! `resolve_theme_config` ignores a stored value equal to the manifest
//! default — so a theme can no longer smuggle a script in without an admin
//! typing it in the settings UI. The admin-typed channel itself is kept
//! (task decision), as is the CSP `unsafe-inline` residual (nonce/out-of-band
//! refactor deferred).

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::services::admin::AdminService;
use crate::services::admin::dto::ThemeInfoDto;

/// Compressed archive size cap — mirrors the original panel's 10 MB limit.
pub const MAX_THEME_ARCHIVE_BYTES: usize = 10 * 1024 * 1024;
/// Total uncompressed size cap (zip-bomb defence; the PHP original has none).
pub const MAX_THEME_UNCOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum number of entries in one package (zip-bomb defence).
pub const MAX_THEME_ENTRIES: usize = 1000;
/// `config.json` size cap — a manifest is small by definition.
pub const MAX_THEME_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Built-in theme: compiled into `web-user/dist`, never deletable, never
/// shadowable by an upload.
pub const BUILTIN_THEME_NAME: &str = "Xboard";
pub const BUILTIN_THEME_VERSION: &str = "2.0.0-rust";
/// System theme names (original `ThemeService::SYSTEM_THEMES`).
pub const SYSTEM_THEMES: &[&str] = &["Xboard", "v2board"];

/// File extensions allowed inside a theme package and when serving theme
/// assets. Deliberately excludes `.js`/`.mjs`/`.html`/`.wasm`/`.php`/`.sh`:
/// Phase 1 themes are a CSS skin + config, they have no JS loading
/// mechanism, and a theme must not be able to add a script entry point.
pub const THEME_ALLOWED_EXTENSIONS: &[&str] = &[
    "css", "json", "svg", "png", "jpg", "jpeg", "webp", "gif", "ico", "woff", "woff2", "ttf", "txt",
];

/// Extensions served from theme directories. Same set as the package
/// allowlist minus `json` — `config.json` and `.integrity.json` are never
/// served as web assets.
pub const THEME_SERVE_EXTENSIONS: &[&str] = &[
    "css", "svg", "png", "jpg", "jpeg", "webp", "gif", "ico", "woff", "woff2", "ttf", "txt",
];

/// Guard 1 (CVE-2026-128457): theme names are plain directory names only.
/// Note: the task brief rendered this with a trailing `/`; the patch and the
/// assessment both define it without one — `^[A-Za-z0-9_-]{1,64}$`.
static THEME_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("theme name regex"));

/// One field of a theme's `configs[]` schema — same shape as the original
/// Xboard `config.json` so existing manifests parse unchanged.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ThemeConfigField {
    pub field_name: String,
    #[serde(default = "default_theme_field_type")]
    pub field_type: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub select_options: Map<String, Value>,
    #[serde(default)]
    pub default_value: Value,
}

fn default_theme_field_type() -> String {
    "input".to_string()
}

/// Theme manifest — `config.json` inside the package. The `name` inside it,
/// not the zip filename, is the theme identity (same as the original).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThemeManifest {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_theme_version")]
    pub version: String,
    #[serde(default)]
    pub configs: Vec<ThemeConfigField>,
}

fn default_theme_version() -> String {
    "0.0.0".to_string()
}

/// The original Xboard manifest, kept in code for the built-in theme (it has
/// no `config.json` on disk). `theme_color` default means "use the SPA's
/// built-in brand" — the user portal does not override its CSS variables.
pub fn builtin_xboard_manifest() -> ThemeManifest {
    ThemeManifest {
        name: BUILTIN_THEME_NAME.to_string(),
        description: "Xboard React 19 内置主题".to_string(),
        version: BUILTIN_THEME_VERSION.to_string(),
        configs: vec![
            ThemeConfigField {
                field_name: "theme_color".to_string(),
                field_type: "select".to_string(),
                label: "主题色".to_string(),
                placeholder: "请选择主题颜色".to_string(),
                select_options: serde_json::from_value(json!({
                    "default": "默认",
                    "blue": "蓝色",
                    "black": "黑色",
                    "darkblue": "暗蓝色",
                    "green": "绿色（原版）",
                }))
                .unwrap_or_default(),
                default_value: json!("default"),
            },
            ThemeConfigField {
                field_name: "background_url".to_string(),
                field_type: "input".to_string(),
                label: "背景".to_string(),
                placeholder: "请输入背景图片URL".to_string(),
                select_options: Map::new(),
                default_value: json!(""),
            },
            ThemeConfigField {
                field_name: "custom_html".to_string(),
                field_type: "textarea".to_string(),
                label: "自定义页脚HTML".to_string(),
                placeholder: "可以实现客服JS代码的加入等".to_string(),
                select_options: Map::new(),
                default_value: json!(""),
            },
        ],
    }
}

/// Settings key holding a theme's stored config values.
pub fn theme_config_key(name: &str) -> String {
    format!("theme_{}_config", name.trim().to_ascii_lowercase())
}

/// Guard 1 — theme-name whitelist. Call before a name touches the filesystem
/// or a settings key, from every entry point.
pub fn validate_theme_name(name: &str) -> AppResult<()> {
    if !THEME_NAME_RE.is_match(name) {
        return Err(AppError::validation(
            "主题名称不合法：只允许 1-64 位字母、数字、下划线或中划线",
        ));
    }
    Ok(())
}

pub fn is_system_theme(name: &str) -> bool {
    SYSTEM_THEMES
        .iter()
        .any(|s| s.eq_ignore_ascii_case(name.trim()))
}

pub fn is_builtin_theme(name: &str) -> bool {
    BUILTIN_THEME_NAME.eq_ignore_ascii_case(name.trim())
}

/// Guard 2 — ZipSlip check for a single archive entry name. Rejects absolute
/// paths, NUL bytes, drive prefixes, and any `..` segment (split on `/` and
/// `\` — zip entries produced on Windows use backslashes). Hidden
/// (dot-prefixed) components are rejected too: a package must not smuggle in
/// `.integrity.json`, `.git/`, or similar.
pub fn validate_zip_entry_name(raw: &str) -> AppResult<()> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(AppError::validation(format!("主题包包含非法条目: {raw:?}")));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(AppError::validation(format!(
            "主题包包含非法条目（绝对路径）: {raw}"
        )));
    }
    let bytes = normalized.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(AppError::validation(format!(
            "主题包包含非法条目（盘符路径）: {raw}"
        )));
    }
    for comp in normalized.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                return Err(AppError::validation(format!(
                    "主题包包含非法条目（路径穿越）: {raw}"
                )));
            }
            c if c.starts_with('.') => {
                return Err(AppError::validation(format!(
                    "主题包包含非法条目（隐藏文件）: {raw}"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Unix file-type bits from a zip entry's external attributes. Only regular
/// files and directories may be extracted; symlinks are the ZipSlip variant
/// the PHP check does not cover (a symlink inside the theme dir could point
/// at `/etc` and be followed on serve).
fn entry_is_extractable(unix_mode: Option<u32>, is_dir: bool) -> bool {
    match unix_mode {
        None => true, // no mode stored: treat as a plain file/dir
        Some(mode) => {
            let file_type = (mode >> 12) & 0o17;
            // 0o10 regular file, 0o04 directory, 0o00 "no type stored"
            file_type == 0o10 || file_type == 0o04 || file_type == 0o00 || is_dir
        }
    }
}

fn extension_of(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let ext = base.rsplit_once('.').map(|(_, e)| e)?;
    if ext.is_empty() || base.starts_with('.') {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Normalises an Xboard-style version (`1.0`, `2.0-beta`, `v1.2.3`) to a
/// strict semver `Version` so prerelease ordering is correct: a prerelease
/// sorts BELOW its release (`2.0.0-beta < 2.0.0`). Returns `None` when the
/// core is not plain dotted numerics, in which case the caller falls back
/// to the dotted compare below.
fn normalize_semver(v: &str) -> Option<semver::Version> {
    let v = v.trim().trim_start_matches('v');
    let (core_pre, build) = match v.split_once('+') {
        Some((a, b)) => (a, Some(b)),
        None => (v, None),
    };
    let (core, pre) = match core_pre.split_once('-') {
        Some((a, b)) => (a, Some(b)),
        None => (core_pre, None),
    };
    let mut parts: Vec<&str> = core.split('.').collect();
    if parts.is_empty()
        || parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    while parts.len() < 3 {
        parts.push("0");
    }
    let mut s = parts.join(".");
    if let Some(pre) = pre {
        s.push('-');
        s.push_str(pre);
    }
    if let Some(build) = build {
        s.push('+');
        s.push_str(build);
    }
    semver::Version::parse(&s).ok()
}

/// Compares theme versions. Prefers real semver; falls back to a
/// dotted-numeric compare (PHP `version_compare` semantics) for the
/// `1.0`-style versions Xboard themes use.
///
/// R-L25: the fallback used to order `2.0-beta` ABOVE `2.0` (the empty
/// suffix compared smaller than `"beta"`). A prerelease must sort BELOW
/// its release, so in the fallback a segment with an empty suffix (release)
/// beats the same numeric segment with a suffix (prerelease).
pub fn compare_theme_versions(a: &str, b: &str) -> Ordering {
    if let (Some(va), Some(vb)) = (normalize_semver(a), normalize_semver(b)) {
        return va.cmp(&vb);
    }
    let norm = |v: &str| v.trim().trim_start_matches('v').to_string();
    let (a, b) = (norm(a), norm(b));
    let parse_segments = |v: &str| {
        v.split('.')
            .map(|s| {
                // Split a segment into its leading numeric run and the rest
                // (e.g. "0-beta" -> (0, "beta")); a segment with no leading
                // digits keeps 0 and the whole text as its suffix.
                let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
                let n: u64 = digits.parse().unwrap_or(0);
                let suffix = s[digits.len()..].to_string();
                (n, suffix)
            })
            .collect::<Vec<_>>()
    };
    let (sa, sb) = (parse_segments(&a), parse_segments(&b));
    for (x, y) in sa.iter().zip(sb.iter()) {
        let ord =
            x.0.cmp(&y.0)
                .then_with(|| match (x.1.is_empty(), y.1.is_empty()) {
                    (true, true) => Ordering::Equal,
                    // Release (empty suffix) sorts above any prerelease suffix.
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) => x.1.cmp(&y.1),
                });
        match ord {
            Ordering::Equal => {}
            other => return other,
        }
    }
    sa.len().cmp(&sb.len())
}

/// Defaults declared by the manifest, as a JSON object.
///
/// Audit pass 1 H1: the `custom_html` field is EXCLUDED here. A theme
/// manifest's `custom_html` default used to flow straight into the
/// effective config (and from there, verbatim, into the user portal),
/// so installing + activating a malicious theme was admin takeover with
/// zero admin input. Only a value the admin typed in the settings UI
/// (see `filter_theme_config` / `resolve_theme_config`) may ever take
/// effect as `custom_html`.
pub fn theme_config_defaults(manifest: &ThemeManifest) -> Value {
    let mut map = Map::new();
    for field in &manifest.configs {
        if field.field_name == "custom_html" {
            continue;
        }
        map.insert(field.field_name.clone(), field.default_value.clone());
    }
    Value::Object(map)
}

/// Resolves the effective config: manifest defaults, overlaid with stored
/// values for declared fields only (stored leftovers from before schema
/// filtering are dropped).
///
/// H1 (continued): a stored `custom_html` is honoured ONLY when it differs
/// from the manifest's declared default. Stored configs seeded before this
/// fix already contain the manifest default (the old `resolve` wrote it
/// there on upload/save without any admin input), so a plain stored-value
/// overlay would keep serving the malicious default. An admin who really
/// types the exact default string verbatim sees it dropped — retype it
/// with any difference (e.g. a comment) and it applies.
pub fn resolve_theme_config(manifest: &ThemeManifest, stored: &Value) -> Value {
    let mut out = theme_config_defaults(manifest);
    let Some(obj) = out.as_object_mut() else {
        return out;
    };
    if let Some(stored_obj) = stored.as_object() {
        let declared: std::collections::HashSet<&str> = manifest
            .configs
            .iter()
            .map(|f| f.field_name.as_str())
            .collect();
        let manifest_default_custom_html = manifest
            .configs
            .iter()
            .find(|f| f.field_name == "custom_html")
            .map(|f| f.default_value.clone());
        for (k, v) in stored_obj {
            if !declared.contains(k.as_str()) {
                continue;
            }
            if k == "custom_html"
                && let Some(default) = &manifest_default_custom_html
                && v == default
            {
                // Stored value is just the manifest default (seeded before
                // the H1 fix, or never typed by an admin): never effective.
                continue;
            }
            obj.insert(k.clone(), v.clone());
        }
    }
    Value::Object(obj.clone())
}

/// R2-L2: one-time cleanup of a pre-fix stored `custom_html` that
/// equals the manifest default. Returns the stored config with that
/// key removed, or `None` when nothing needs cleaning.
///
/// Why this lives in code, not in a SQL migration: the manifest
/// default lives on disk (`THEMES_DIR`), not in the database, so no
/// SQL statement can express "equals the manifest default" — only
/// code that loads the manifest knows the value to compare against.
/// `resolve_theme_config` already masks such values at read time, but
/// the row stays dirty in the DB, and a future theme update that
/// changes the default would unmask it. `get_theme_config` persists
/// the cleaned value the first time it sees it; `upload_theme`
/// already writes back the resolved config on install/upgrade, so
/// this covers themes that are never re-uploaded. A value the admin
/// typed that merely differs from the default is never touched.
/// R3-L2: write-back guard for the `get_theme_config` self-heal.
/// Persist the cleaned config only when the stored row is still the
/// dirty value this read saw — an admin save that landed in between
/// (different value, or the row deleted) must not be overwritten by
/// the stale cleaned copy. A re-read failure is treated as "changed"
/// (caller uses `unwrap_or(false)`), so the write is skipped and the
/// next read retries.
fn theme_cleanup_still_applies(current: Option<&Value>, read_stored: &Value) -> bool {
    current == Some(read_stored)
}

pub fn strip_default_custom_html(manifest: &ThemeManifest, stored: &Value) -> Option<Value> {
    let default = manifest
        .configs
        .iter()
        .find(|f| f.field_name == "custom_html")
        .map(|f| f.default_value.clone())?;
    let obj = stored.as_object()?;
    if obj.get("custom_html") == Some(&default) {
        let mut cleaned = obj.clone();
        cleaned.remove("custom_html");
        Some(Value::Object(cleaned))
    } else {
        None
    }
}

/// Schema filtering for `saveThemeConfig` (port of the original
/// `ThemeService::updateConfig` whitelist, plus value coercion the PHP side
/// lacks): unknown keys are dropped, `select` values must be a declared
/// option, `input`/`textarea` values must be strings within a length cap.
/// The result is merged over the stored config; invalid submitted values
/// keep the stored/default value instead of failing the whole save.
pub fn filter_theme_config(
    manifest: &ThemeManifest,
    stored: &Value,
    submitted: &Value,
) -> AppResult<Value> {
    let Some(submitted_obj) = submitted.as_object() else {
        return Err(AppError::validation("主题配置必须是 JSON 对象"));
    };
    let mut merged = resolve_theme_config(manifest, stored);
    let Some(out) = merged.as_object_mut() else {
        return Ok(merged);
    };
    for field in &manifest.configs {
        let Some(value) = submitted_obj.get(&field.field_name) else {
            continue;
        };
        let accepted: Option<Value> = match field.field_type.as_str() {
            "select" => match value.as_str() {
                Some(s)
                    if field.select_options.is_empty() || field.select_options.contains_key(s) =>
                {
                    Some(json!(s))
                }
                _ => None,
            },
            "input" => value.as_str().and_then(|s| {
                if s.chars().count() <= 2048 {
                    Some(json!(s))
                } else {
                    None
                }
            }),
            "textarea" => value.as_str().and_then(|s| {
                if s.chars().count() <= 65_536 {
                    Some(json!(s))
                } else {
                    None
                }
            }),
            _ => value.as_str().map(|s| json!(s)),
        };
        if let Some(v) = accepted {
            // R-L4: a submitted `custom_html` equal to the manifest
            // default is never stored — `resolve_theme_config` already
            // masks it at read time, but storing it would keep the
            // malicious default in the DB, where a future theme update
            // that changes the default would unmask it. (An admin who
            // really wants that exact string can retype it with any
            // difference, as at read time.)
            if field.field_name == "custom_html" && v == field.default_value {
                continue;
            }
            out.insert(field.field_name.clone(), v);
        }
    }
    Ok(Value::Object(out.clone()))
}

/// Integrity manifest written into every installed theme directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct IntegrityManifest {
    version: u32,
    files: BTreeMap<String, String>,
}

const INTEGRITY_FILE: &str = ".integrity.json";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// Walks a theme directory and returns `relative/path -> sha256` for every
/// file except `.integrity.json` itself.
///
/// R-M4: symlinks and non-regular files are an ERROR, never silently
/// skipped — a symlink planted post-install inside a theme dir used to be
/// invisible to the integrity manifest while still being followed (and
/// served) at request time. Failing here makes `verify_theme_integrity`
/// return `false` for any tampered directory, and fails the install-time
/// hash if staging ever contains one.
fn hash_theme_dir(dir: &Path) -> AppResult<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("读取主题目录失败: {e}")))?
        {
            let entry =
                entry.map_err(|e| AppError::Internal(anyhow::anyhow!("读取主题目录失败: {e}")))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|e| AppError::Internal(anyhow::anyhow!("读取主题目录失败: {e}")))?;
            let rel = path
                .strip_prefix(dir)
                .map_err(|_| AppError::Internal(anyhow::anyhow!("主题路径异常")))?
                .to_string_lossy()
                .replace('\\', "/");
            if file_type.is_symlink() {
                return Err(AppError::validation(format!(
                    "主题目录包含符号链接（拒绝校验）: {rel}"
                )));
            }
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                if rel == INTEGRITY_FILE {
                    continue;
                }
                let bytes = fs::read(&path)
                    .map_err(|e| AppError::Internal(anyhow::anyhow!("读取主题文件失败: {e}")))?;
                out.insert(rel, sha256_hex(&bytes));
            } else {
                // FIFO / socket / device — never part of a theme.
                return Err(AppError::validation(format!(
                    "主题目录包含非常规文件（拒绝校验）: {rel}"
                )));
            }
        }
    }
    Ok(out)
}

/// Verifies a theme directory against its recorded integrity manifest.
/// Returns `false` (not an error) on any mismatch, missing file, extra file,
/// or unreadable manifest — the caller decides how to react.
pub fn verify_theme_integrity(themes_root: &Path, name: &str) -> bool {
    if validate_theme_name(name).is_err() {
        return false;
    }
    let dir = themes_root.join(name);
    let manifest_path = dir.join(INTEGRITY_FILE);
    let Ok(raw) = fs::read(&manifest_path) else {
        return false;
    };
    let Ok(recorded) = serde_json::from_slice::<IntegrityManifest>(&raw) else {
        return false;
    };
    if recorded.version != 1 {
        return false;
    }
    let Ok(actual) = hash_theme_dir(&dir) else {
        return false;
    };
    actual == recorded.files
}

/// Reads and parses a theme's `config.json` from disk.
fn read_disk_manifest(themes_root: &Path, name: &str) -> AppResult<ThemeManifest> {
    let path = themes_root.join(name).join("config.json");
    let raw = fs::read(&path)
        .map_err(|_| AppError::NotFound(format!("主题 {name} 不存在或缺少 config.json")))?;
    serde_json::from_slice::<ThemeManifest>(&raw)
        .map_err(|e| AppError::validation(format!("主题 {name} 的 config.json 无效: {e}")))
}

/// Resolves the manifest for a theme name: the built-in manifest for
/// `Xboard` (case-insensitive), otherwise the installed theme's `config.json`.
pub fn resolve_manifest(themes_root: &Path, name: &str) -> AppResult<ThemeManifest> {
    validate_theme_name(name)?;
    if is_builtin_theme(name) {
        return Ok(builtin_xboard_manifest());
    }
    read_disk_manifest(themes_root, name)
}

/// R-M12 guard shared by `switch_theme` / `get_theme_config` /
/// `save_theme_config`: resolves the manifest and verifies it against the
/// REQUESTED name. Integrity is checked by directory name, never by the
/// manifest's self-declared name, and a manifest whose name disagrees with
/// its directory is rejected outright (install guarantees they agree, so a
/// mismatch means post-install tampering — `list_themes` skips such
/// directories too). The built-in theme has no on-disk directory to verify.
fn resolve_manifest_for_requested(themes_root: &Path, name: &str) -> AppResult<ThemeManifest> {
    let manifest = resolve_manifest(themes_root, name)?;
    if !is_builtin_theme(name) {
        if manifest.name != name {
            return Err(AppError::validation(
                "主题清单名称与目录名不一致（可能已被篡改），请重新上传该主题",
            ));
        }
        if !verify_theme_integrity(themes_root, name) {
            return Err(AppError::validation(
                "主题文件完整性校验失败（可能已被篡改），请重新上传该主题",
            ));
        }
    }
    Ok(manifest)
}

/// Scans the theme root and returns one info entry per installed theme plus
/// the built-in entry first. Unparsable directories are skipped (a broken
/// theme must not break the list). `config` is filled with manifest defaults
/// here; the service layer overlays stored values.
pub fn list_themes(themes_root: &Path, active: &str) -> Vec<ThemeInfoDto> {
    let mut infos = vec![ThemeInfoDto {
        name: BUILTIN_THEME_NAME.to_string(),
        version: BUILTIN_THEME_VERSION.to_string(),
        description: "Xboard React 19 内置主题".to_string(),
        is_system: true,
        can_delete: false,
        config: theme_config_defaults(&builtin_xboard_manifest()),
        configs: builtin_xboard_manifest().configs,
        integrity_ok: true,
        has_css: false,
    }];

    let Ok(entries) = fs::read_dir(themes_root) else {
        return infos;
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || validate_theme_name(&name).is_err() {
            continue;
        }
        names.push(name);
    }
    names.sort();
    for name in names {
        let Ok(manifest) = read_disk_manifest(themes_root, &name) else {
            continue;
        };
        if manifest.name != name {
            // Directory name is the identity; a manifest that disagrees was
            // never installed by us — skip rather than serve a confusing mix.
            tracing::warn!(theme = %name, manifest_name = %manifest.name, "跳过清单名称与目录名不一致的主题");
            continue;
        }
        infos.push(ThemeInfoDto {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            is_system: false,
            can_delete: name != active,
            config: theme_config_defaults(&manifest),
            configs: manifest.configs,
            integrity_ok: verify_theme_integrity(themes_root, &name),
            has_css: themes_root.join(&name).join("theme.css").is_file(),
        });
    }
    infos
}

/// Caps for [`install_theme_package`]; the public entry point uses the
/// production constants, tests inject small limits to prove enforcement.
#[derive(Debug, Clone, Copy)]
pub struct ThemeInstallLimits {
    pub max_archive_bytes: usize,
    pub max_uncompressed_bytes: u64,
    pub max_entries: usize,
}

impl Default for ThemeInstallLimits {
    fn default() -> Self {
        Self {
            max_archive_bytes: MAX_THEME_ARCHIVE_BYTES,
            max_uncompressed_bytes: MAX_THEME_UNCOMPRESSED_BYTES,
            max_entries: MAX_THEME_ENTRIES,
        }
    }
}

#[derive(Debug)]
pub struct InstalledTheme {
    pub manifest: ThemeManifest,
    /// True when an older version of the same theme was replaced.
    pub upgraded: bool,
}

/// Removes a directory tree if it still exists; best-effort, never fails.
fn remove_dir_quietly(path: &Path) {
    if path.is_symlink() {
        let _ = fs::remove_file(path);
    } else if path.exists() {
        let _ = fs::remove_dir_all(path);
    }
}

/// Entries under `.tmp/` / `.trash/` older than this are orphans: a live
/// install finishes in seconds, so anything this old was left by a killed
/// process (the `StagingGuard` below only runs on a normal drop).
const ORPHAN_STAGING_MAX_AGE_SECS: u64 = 3600;

/// Best-effort cleanup of orphan staging/trash directories left behind when
/// the process was killed mid-install (R-L25). Only entries older than
/// `ORPHAN_STAGING_MAX_AGE_SECS` are removed, so a concurrent install's
/// fresh staging directory is never touched. Called at the start of every
/// install; operators can also clean by hand:
/// `rm -rf <themes_root>/.tmp/* <themes_root>/.trash/*`.
pub fn cleanup_orphan_theme_staging(themes_root: &Path) {
    cleanup_orphan_theme_staging_with_max_age(themes_root, ORPHAN_STAGING_MAX_AGE_SECS);
}

fn cleanup_orphan_theme_staging_with_max_age(themes_root: &Path, max_age_secs: u64) {
    for sub in [".tmp", ".trash"] {
        let dir = themes_root.join(sub);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.elapsed().ok())
                .map(|age| age.as_secs() >= max_age_secs)
                .unwrap_or(false);
            if stale {
                remove_dir_quietly(&path);
            }
        }
    }
}

/// Guard that deletes the staging directory on drop unless disarmed (i.e.
/// it was renamed into place). A half-installed theme must never be servable.
struct StagingGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_dir_quietly(&self.path);
        }
    }
}

/// Copies with a running total cap — protects against archives whose central
/// directory lies about entry sizes.
fn copy_capped<R: Read, W: Write>(
    mut reader: R,
    mut writer: W,
    total: &mut u64,
    cap: u64,
) -> AppResult<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| AppError::validation(format!("读取主题包失败: {e}")))?;
        if n == 0 {
            break;
        }
        *total = total
            .checked_add(n as u64)
            .ok_or_else(|| AppError::validation("主题包解压后过大"))?;
        if *total > cap {
            return Err(AppError::validation(
                "主题包解压后超过 64 MiB 上限（疑似 zip 炸弹）",
            ));
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| AppError::Internal(anyhow::anyhow!("写入主题文件失败: {e}")))?;
    }
    Ok(())
}

/// Reads `config.json` with the size cap enforced DURING the read (R-L25):
/// `Read::take(limit + 1)` stops the reader at the cap instead of trusting
/// the archive's declared size and checking only afterwards, so a lying
/// declared size cannot expand past `MAX_THEME_MANIFEST_BYTES` in memory.
/// Returns an error when the stream yields more than `limit` bytes.
fn read_manifest_capped<R: Read>(reader: R, limit: u64) -> AppResult<Vec<u8>> {
    let mut raw = Vec::with_capacity(limit.min(1 << 20) as usize);
    reader
        .take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|e| AppError::validation(format!("无法读取 config.json: {e}")))?;
    if raw.len() as u64 > limit {
        return Err(AppError::validation("主题 config.json 过大"));
    }
    Ok(raw)
}
/// R-M11: the `zip` crate's reader collapses duplicate entry names — it
/// stores central-directory records in an `IndexMap` keyed by name, so the
/// LAST entry wins and `zip.len()` counts unique names only. Pass 1 and
/// Pass 2 therefore always agree (no version-gate bypass through this
/// reader), but a duplicate entry is still a malformed package and the
/// collapse must not be silently relied on (a future reader, or a different
/// one, might not collapse). So the archive is rejected when the
/// End-of-Central-Directory record declares more entries than the reader
/// kept: that gap can only be exact duplicate names. (ZIP64 sentinel counts
/// skip the check — the reader's collapse still makes both passes agree
/// there.) The Pass-1 normalized-name check below stays as the second layer:
/// it catches separator variants (`a\b.txt` vs `a/b.txt`) that survive the
/// reader because their raw names differ.
fn reject_collapsed_duplicate_entries(archive: &[u8], unique_len: usize) -> AppResult<()> {
    // End of Central Directory: 22-byte record, signature PK\x05\x06, with a
    // variable-length comment (<= 64 KiB) after it.
    const EOCD_LEN: usize = 22;
    const EOCD_SIG: &[u8; 4] = b"PK\x05\x06";
    if archive.len() < EOCD_LEN {
        return Ok(());
    }
    let search_start = archive.len().saturating_sub(EOCD_LEN + 65535);
    let mut pos = archive.len() - EOCD_LEN;
    loop {
        if archive[pos..pos + 4] == *EOCD_SIG {
            let comment_len = u16::from_le_bytes([archive[pos + 20], archive[pos + 21]]) as usize;
            if pos + EOCD_LEN + comment_len == archive.len() {
                let total = u16::from_le_bytes([archive[pos + 10], archive[pos + 11]]);
                if total == 0xFFFF {
                    return Ok(()); // ZIP64: real count lives elsewhere; skip.
                }
                if total as usize != unique_len {
                    return Err(AppError::validation(format!(
                        "主题包包含重复条目（中央目录声明 {total} 个条目，去重后 {unique_len} 个）"
                    )));
                }
                return Ok(());
            }
        }
        if pos == search_start {
            break;
        }
        pos -= 1;
    }
    Ok(())
}

///
/// Pipeline: size/magic checks → per-entry ZipSlip + extension + symlink
/// validation → manifest parse + name whitelist → version gate → extract to
/// staging → realpath containment → integrity manifest → atomic rename into
/// place. Any failure leaves no partial theme behind.
pub fn install_theme_package(themes_root: &Path, archive: &[u8]) -> AppResult<InstalledTheme> {
    install_theme_package_with_limits(themes_root, archive, ThemeInstallLimits::default())
}

pub fn install_theme_package_with_limits(
    themes_root: &Path,
    archive: &[u8],
    limits: ThemeInstallLimits,
) -> AppResult<InstalledTheme> {
    if archive.len() > limits.max_archive_bytes {
        return Err(AppError::validation(format!(
            "主题包不能超过 {} MiB",
            limits.max_archive_bytes / (1024 * 1024)
        )));
    }
    // Magic bytes, not extension/MIME (client-controlled and weak): PK\x03\x04
    // (file), PK\x05\x06 (empty archive), PK\x07\x08 (spanned).
    if !(archive.starts_with(b"PK\x03\x04")
        || archive.starts_with(b"PK\x05\x06")
        || archive.starts_with(b"PK\x07\x08"))
    {
        return Err(AppError::validation("不是有效的 zip 主题包"));
    }

    fs::create_dir_all(themes_root)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("无法创建主题目录: {e}")))?;
    // Guard 3 — canonical root, resolved once for the containment checks.
    let canonical_root = fs::canonicalize(themes_root)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("无法解析主题目录: {e}")))?;
    // R-L25: sweep orphan staging/trash dirs left by a killed install.
    // Best-effort and age-gated; a concurrent install is never touched.
    cleanup_orphan_theme_staging(&canonical_root);

    let mut zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|e| AppError::validation(format!("无法读取主题包: {e}")))?;
    // R-M11: reject archives whose central directory declares more entries
    // than the reader kept — the gap is exact duplicate names the reader
    // collapsed (last one wins). Must run before any Pass-1 validation,
    // which can only see the collapsed entries.
    reject_collapsed_duplicate_entries(archive, zip.len())?;
    if zip.len() > limits.max_entries {
        return Err(AppError::validation(format!(
            "主题包条目超过 {} 个上限",
            limits.max_entries
        )));
    }

    // --- Pass 1: validate every entry before touching the filesystem. ---
    let mut total_declared: u64 = 0;
    let mut config_index: Option<usize> = None;
    // R-M11 (second layer — exact duplicates are already rejected by the
    // EOCD-count check above): reject any duplicate normalized entry name.
    // Separator variants (`a\b.txt` vs `a/b.txt`) survive the reader as
    // distinct raw names but resolve to the same path, so they are caught
    // here before extraction.
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| AppError::validation(format!("无法读取主题包条目: {e}")))?;
        let raw_name = entry.name().to_string();
        validate_zip_entry_name(&raw_name)?;
        let normalized = raw_name.replace('\\', "/");
        let is_dir = entry.is_dir() || normalized.ends_with('/');
        // Directory entries and their file form ("assets/" vs "assets")
        // are the same path — compare without the trailing slash.
        let dedup_name = normalized.trim_end_matches('/').to_string();
        if !seen_names.insert(dedup_name) {
            return Err(AppError::validation(format!(
                "主题包包含重复条目: {raw_name}"
            )));
        }
        if !entry_is_extractable(entry.unix_mode(), is_dir) {
            return Err(AppError::validation(format!(
                "主题包包含非法条目（符号链接/设备文件）: {raw_name}"
            )));
        }
        if !is_dir {
            // R-L25: extensionless files used to pass the allowlist because
            // `extension_of` returns `None` and only `Some(ext)` was
            // checked. Every non-directory entry must carry an allowlisted
            // extension.
            let Some(ext) = extension_of(&normalized) else {
                return Err(AppError::validation(format!(
                    "主题包包含无扩展名的文件: {raw_name}"
                )));
            };
            if !THEME_ALLOWED_EXTENSIONS.contains(&ext.as_str()) {
                return Err(AppError::validation(format!(
                    "主题包包含不允许的文件类型 .{ext}: {raw_name}"
                )));
            }
            total_declared = total_declared
                .checked_add(entry.size())
                .ok_or_else(|| AppError::validation("主题包解压后过大"))?;
            if total_declared > limits.max_uncompressed_bytes {
                return Err(AppError::validation(
                    "主题包解压后超过 64 MiB 上限（疑似 zip 炸弹）",
                ));
            }
            let base = normalized.rsplit('/').next().unwrap_or(&normalized);
            if base == "config.json" && config_index.is_none() {
                if entry.size() > MAX_THEME_MANIFEST_BYTES {
                    return Err(AppError::validation("主题 config.json 过大"));
                }
                config_index = Some(i);
            }
        }
    }
    let config_index =
        config_index.ok_or_else(|| AppError::validation("主题包缺少 config.json"))?;

    // --- Read + validate the manifest (name is the identity). ---
    let manifest: ThemeManifest = {
        let mut entry = zip
            .by_index(config_index)
            .map_err(|e| AppError::validation(format!("无法读取 config.json: {e}")))?;
        // R-L25: cap enforced during the read, not just against the declared
        // size checked above.
        let raw = read_manifest_capped(&mut entry, MAX_THEME_MANIFEST_BYTES)?;
        serde_json::from_slice::<ThemeManifest>(&raw)
            .map_err(|e| AppError::validation(format!("config.json 无效: {e}")))?
    };
    // Guard 1 — whitelist BEFORE the name is concatenated onto any path.
    validate_theme_name(&manifest.name)?;
    if is_system_theme(&manifest.name) {
        return Err(AppError::validation(
            "不能上传与系统主题同名的主题（Xboard / v2board）",
        ));
    }
    let config_entry_name = zip
        .by_index(config_index)
        .map_err(|e| AppError::validation(format!("无法读取 config.json: {e}")))?
        .name()
        .replace('\\', "/");
    // Theme root inside the archive = directory containing config.json.
    // Entries outside it are ignored (mirrors the original's sourcePath rule).
    let theme_prefix = match config_entry_name.rfind('/') {
        Some(idx) => &config_entry_name[..idx],
        None => "",
    };

    // --- Version gate: re-upload only replaces when strictly newer. ---
    let target = canonical_root.join(&manifest.name);
    let mut upgraded = false;
    if target.is_dir() {
        let old = read_disk_manifest(&canonical_root, &manifest.name).map_err(|_| {
            AppError::validation("已安装的主题损坏（缺少 config.json），请先删除后重新上传")
        })?;
        if compare_theme_versions(&manifest.version, &old.version) != Ordering::Greater {
            return Err(AppError::validation(format!(
                "主题 {} 已存在且不是更新的版本（当前 {}，上传 {}）",
                manifest.name, old.version, manifest.version
            )));
        }
        upgraded = true;
    }

    // --- Pass 2: extract validated entries into staging. ---
    let staging = canonical_root.join(".tmp").join(Uuid::new_v4().to_string());
    fs::create_dir_all(&staging)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("无法创建暂存目录: {e}")))?;
    let mut guard = StagingGuard::new(staging.clone());
    let mut copied_total: u64 = 0;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| AppError::validation(format!("无法读取主题包条目: {e}")))?;
        let raw_name = entry.name().to_string();
        let normalized = raw_name.replace('\\', "/");
        if !theme_prefix.is_empty()
            && normalized != theme_prefix
            && !normalized.starts_with(&format!("{theme_prefix}/"))
        {
            continue; // outside the theme root inside the archive: ignored
        }
        if normalized == theme_prefix {
            continue; // the theme root directory entry itself
        }
        let rel = if theme_prefix.is_empty() {
            normalized.clone()
        } else {
            normalized[theme_prefix.len() + 1..].to_string()
        };
        if rel.is_empty() {
            continue;
        }
        // Defence in depth: rebuild the destination from validated components
        // only — never from the raw entry name.
        let mut dest = staging.clone();
        for comp in Path::new(&rel).components() {
            match comp {
                Component::Normal(seg) => dest.push(seg),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(AppError::validation(format!(
                        "主题包包含非法条目: {raw_name}"
                    )));
                }
            }
        }
        if !dest.starts_with(&staging) {
            return Err(AppError::validation(format!(
                "主题包包含非法条目: {raw_name}"
            )));
        }
        if entry.is_dir() {
            fs::create_dir_all(&dest)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("创建主题目录失败: {e}")))?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("创建主题目录失败: {e}")))?;
        }
        {
            let mut out = fs::File::create(&dest)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("写入主题文件失败: {e}")))?;
            copy_capped(
                &mut entry,
                &mut out,
                &mut copied_total,
                limits.max_uncompressed_bytes,
            )?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o644));
        }
    }

    // Guard 3 — realpath containment after staging (defence in depth).
    let canonical_staging = fs::canonicalize(&staging)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("无法解析暂存目录: {e}")))?;
    if !canonical_staging.starts_with(&canonical_root) {
        return Err(AppError::validation("主题安装路径越界"));
    }

    // Integrity manifest (SHA-256 per file) for switch-time verification.
    let hashes = hash_theme_dir(&staging)?;
    let integrity = IntegrityManifest {
        version: 1,
        files: hashes,
    };
    let integrity_raw = serde_json::to_vec(&integrity)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("生成完整性清单失败: {e}")))?;
    fs::write(staging.join(INTEGRITY_FILE), integrity_raw)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("写入完整性清单失败: {e}")))?;

    // Atomic install: old version aside first, new version in, trash removed.
    // On any failure the old version is restored.
    let trash: Option<PathBuf> = if target.exists() {
        let trash =
            canonical_root
                .join(".trash")
                .join(format!("{}-{}", manifest.name, Uuid::new_v4()));
        if let Some(parent) = trash.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| AppError::Internal(anyhow::anyhow!("无法创建主题回收站: {e}")))?;
        }
        fs::rename(&target, &trash)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("替换旧主题失败: {e}")))?;
        Some(trash)
    } else {
        None
    };
    if let Err(e) = fs::rename(&staging, &target) {
        if let Some(trash) = &trash {
            let _ = fs::rename(trash, &target);
        }
        return Err(AppError::Internal(anyhow::anyhow!("安装主题失败: {e}")));
    }
    guard.disarm();
    if let Some(trash) = &trash {
        remove_dir_quietly(trash);
    }

    Ok(InstalledTheme { manifest, upgraded })
}

/// What the user-portal file server needs: active theme name, merged config,
/// a cache-busting token for `theme.css`, and the admin-set `custom_html`.
#[derive(Debug, Clone)]
pub struct ThemeServeInfo {
    pub name: String,
    pub config: Value,
    pub css_version: Option<String>,
    pub custom_html: Option<String>,
}

/// Whether an installed theme directory is switchable: its manifest name
/// matches its directory and its integrity check passes. The built-in theme
/// has no on-disk directory and short-circuits to valid here (the same
/// answer `theme_exists` gives via its own branch).
///
/// R-M12: the free-function form exists so the guarantee is unit-testable
/// without building an `AdminService`.
pub fn is_theme_switchable(themes_root: &Path, name: &str) -> bool {
    resolve_manifest_for_requested(themes_root, name).is_ok()
}

impl AdminService {
    /// Active theme for serving the user portal. Falls back to the built-in
    /// theme when the configured theme is missing or fails integrity — a bad
    /// theme must never brick the portal (same fallback as the original's
    /// `routes/web.php`). The setting itself is NOT rewritten here; the admin
    /// list surface shows the problem and `switchTheme` is the fix.
    pub async fn resolve_active_theme_for_serving(&self) -> AppResult<ThemeServeInfo> {
        let configured = self
            .settings()
            .get_string("frontend_theme", BUILTIN_THEME_NAME)
            .await?;
        let mut name = configured.clone();
        if !is_builtin_theme(&name)
            && (validate_theme_name(&name).is_err()
                || !self.themes_root().join(&name).join("config.json").is_file()
                || !verify_theme_integrity(self.themes_root(), &name))
        {
            tracing::warn!(theme = %configured, "活动主题缺失或完整性校验失败，回退到内置主题");
            name = BUILTIN_THEME_NAME.to_string();
        }
        let config = self.get_theme_config(&name).await?;
        let css_version = if !is_builtin_theme(&name)
            && self.themes_root().join(&name).join("theme.css").is_file()
        {
            match fs::metadata(self.themes_root().join(&name).join("theme.css")) {
                Ok(meta) => {
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    Some(format!("{mtime}-{}", meta.len()))
                }
                Err(_) => None,
            }
        } else {
            None
        };
        let custom_html = config
            .get("custom_html")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(ThemeServeInfo {
            name,
            config,
            css_version,
            custom_html,
        })
    }

    /// Site display name for the user-portal browser tab title. Best-effort:
    /// any settings failure or a blank value falls back to "Xboard" so the
    /// portal never fails to serve over a title lookup.
    pub async fn resolve_app_name(&self) -> String {
        match self.settings().get_string("app_name", "Xboard").await {
            Ok(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    "Xboard".to_string()
                } else {
                    trimmed.to_string()
                }
            }
            Err(_) => "Xboard".to_string(),
        }
    }

    /// Whether a theme name resolves to something switchable: the built-in
    /// theme, or an installed theme whose manifest name matches its
    /// directory and whose integrity check passes.
    ///
    /// R-M12: this used to accept any parsable manifest, so the generic
    /// `save_config` path (`frontend_theme`, in `services/admin/mod.rs`)
    /// could select a tampered or name-mismatched theme that `switch_theme`
    /// would refuse. Its only caller is that path, and "switchable" is
    /// exactly the guarantee it needs — a theme `switch_theme` refuses
    /// must not be selectable through the generic endpoint either.
    pub async fn theme_exists(&self, name: &str) -> AppResult<bool> {
        if validate_theme_name(name).is_err() {
            return Ok(false);
        }
        if is_builtin_theme(name) {
            return Ok(true);
        }
        Ok(is_theme_switchable(self.themes_root(), name))
    }

    pub async fn get_themes(&self) -> AppResult<crate::services::admin::dto::ThemeListResponse> {
        let configured = self
            .settings()
            .get_string("frontend_theme", BUILTIN_THEME_NAME)
            .await?;
        let mut infos = list_themes(self.themes_root(), &configured);
        let mut active = configured.clone();
        if !infos.iter().any(|t| t.name == active) {
            active = BUILTIN_THEME_NAME.to_string();
        }
        for info in &mut infos {
            // A tampered theme (integrity failure) must not break the whole
            // list — its entry keeps the manifest defaults from `list_themes`
            // and shows `integrity_ok: false`. (R-M12: `get_theme_config`
            // now verifies integrity before returning stored values.)
            if let Ok(cfg) = self.get_theme_config(&info.name).await {
                info.config = cfg;
            }
        }
        Ok(crate::services::admin::dto::ThemeListResponse {
            themes: infos,
            active,
        })
    }

    pub async fn upload_theme(&self, archive: &[u8]) -> AppResult<ThemeInfoDto> {
        let installed = install_theme_package(self.themes_root(), archive)?;
        let manifest = &installed.manifest;
        // Seed config: fresh install gets manifest defaults; an upgrade keeps
        // the stored values (original `initConfig(preserve=true)`).
        let key = theme_config_key(&manifest.name);
        let stored = self
            .settings()
            .get(&key)
            .await?
            .unwrap_or_else(|| json!({}));
        let merged = resolve_theme_config(manifest, &stored);
        self.settings().set(&key, merged.clone()).await?;
        Ok(ThemeInfoDto {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            is_system: false,
            can_delete: manifest.name
                != self
                    .settings()
                    .get_string("frontend_theme", BUILTIN_THEME_NAME)
                    .await?,
            config: merged,
            configs: manifest.configs.clone(),
            integrity_ok: true,
            has_css: self
                .themes_root()
                .join(&manifest.name)
                .join("theme.css")
                .is_file(),
        })
    }

    pub async fn switch_theme(&self, name: &str) -> AppResult<ThemeInfoDto> {
        validate_theme_name(name)?;
        if is_builtin_theme(name) {
            self.settings()
                .set("frontend_theme", json!(BUILTIN_THEME_NAME))
                .await?;
            let manifest = builtin_xboard_manifest();
            return Ok(ThemeInfoDto {
                name: BUILTIN_THEME_NAME.to_string(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                is_system: true,
                can_delete: false,
                config: self.get_theme_config(BUILTIN_THEME_NAME).await?,
                configs: manifest.configs,
                integrity_ok: true,
                has_css: false,
            });
        }
        // R-M12: integrity is checked against the REQUESTED name/directory
        // (see `resolve_manifest_for_requested`), never the manifest's
        // self-declared name.
        let manifest = resolve_manifest_for_requested(self.themes_root(), name)?;
        self.settings().set("frontend_theme", json!(name)).await?;
        Ok(ThemeInfoDto {
            name: name.to_string(),
            version: manifest.version.clone(),
            description: manifest.description.clone(),
            is_system: false,
            can_delete: false,
            config: self.get_theme_config(name).await?,
            configs: manifest.configs,
            integrity_ok: true,
            has_css: self.themes_root().join(name).join("theme.css").is_file(),
        })
    }

    pub async fn delete_theme(&self, name: &str) -> AppResult<bool> {
        validate_theme_name(name)?;
        if is_system_theme(name) {
            return Err(AppError::validation("系统主题不可删除"));
        }
        let active = self
            .settings()
            .get_string("frontend_theme", BUILTIN_THEME_NAME)
            .await?;
        if active.eq_ignore_ascii_case(name) {
            return Err(AppError::validation(
                "当前使用的主题不可删除，请先切换到其他主题",
            ));
        }
        let dir = self.themes_root().join(name);
        if !dir.is_dir() {
            return Err(AppError::NotFound(format!("主题 {name} 不存在")));
        }
        fs::remove_dir_all(&dir)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("删除主题失败: {e}")))?;
        self.settings().remove(&theme_config_key(name)).await?;
        Ok(true)
    }

    pub async fn get_theme_config(&self, name: &str) -> AppResult<Value> {
        // R-M12: the requested name is the identity — the settings key and
        // the integrity check both use it, never the manifest's self-declared
        // name. The built-in theme has no on-disk directory to verify.
        let manifest = resolve_manifest_for_requested(self.themes_root(), name)?;
        let stored = self
            .settings()
            .get(&theme_config_key(name))
            .await?
            .unwrap_or_else(|| json!({}));
        // R2-L2: lazily persist the one-time cleanup of a pre-fix stored
        // `custom_html` equal to the manifest default (see
        // `strip_default_custom_html`). Best-effort: a write failure must
        // never break the read — the value stays masked by
        // `resolve_theme_config` and the next read retries the cleanup.
        //
        // R3-L2: the write-back is a read-modify-write on a hot path
        // (every portal render calls this via
        // `resolve_active_theme_for_serving`), so re-read the row just
        // before writing and only persist when it is still the dirty
        // value this read saw: an admin `save_theme_config` that landed
        // in between must not be overwritten by the stale cleaned copy
        // (which would drop the admin's freshly saved values). This is
        // a check-then-set, not a SQL CAS — the settings store has no
        // conditional write — so a last-microsecond interleave can
        // still win the race, but the realistic window (the whole
        // manifest load + strip between the first read and the write)
        // is closed, and the row is dirty only once, so the write-back
        // disappears after it succeeds.
        if let Some(cleaned) = strip_default_custom_html(&manifest, &stored) {
            let still_dirty = self
                .settings()
                .get(&theme_config_key(name))
                .await
                .map(|current| theme_cleanup_still_applies(current.as_ref(), &stored))
                .unwrap_or(false);
            if !still_dirty {
                tracing::debug!(theme = %name, "主题默认 custom_html 清理已跳过：存储在读取后被修改，保留新值");
            } else if let Err(err) = self.settings().set(&theme_config_key(name), cleaned).await {
                tracing::warn!(theme = %name, error = %err, "清理主题默认 custom_html 回写失败（读取不受影响，下次读取重试）");
            }
        }
        Ok(resolve_theme_config(&manifest, &stored))
    }

    pub async fn save_theme_config(&self, name: &str, config: Value) -> AppResult<Value> {
        // R-M12: the config-save path used to check existence only. It now
        // verifies integrity (requested name, not manifest name) before
        // writing anything — saving config for a tampered theme is refused
        // exactly like switching to one.
        let manifest = resolve_manifest_for_requested(self.themes_root(), name)?;
        let stored = self
            .settings()
            .get(&theme_config_key(name))
            .await?
            .unwrap_or_else(|| json!({}));
        let merged = filter_theme_config(&manifest, &stored, &config)?;
        self.settings()
            .set(&theme_config_key(name), merged.clone())
            .await?;
        Ok(merged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    fn temp_themes_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xboard_theme_test_{tag}_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Builds an in-memory zip from `(path, bytes)` entries. `unix_mode`
    /// forces the stored mode (used for the symlink fixture).
    fn make_zip(entries: &[(&str, &[u8])], unix_mode: Option<u32>) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            for (name, data) in entries {
                let mut options =
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
                if let Some(mode) = unix_mode {
                    options = options.unix_permissions(mode);
                }
                writer.start_file(*name, options).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        buf.into_inner()
    }

    /// Minimal stored-zip writer for fixtures the `zip` crate refuses to
    /// produce: `ZipWriter` rejects duplicate entry names at write time
    /// (zip 2.6.1 `write.rs`), but other tools (e.g. Python's `zipfile`)
    /// happily emit them, so the installer must still reject them. The
    /// reader accepts duplicates, which is exactly the R-M11 attack shape.
    fn crc32_ieee(data: &[u8]) -> u32 {
        const fn table() -> [u32; 256] {
            let mut t = [0u32; 256];
            let mut i = 0;
            while i < 256 {
                let mut c = i as u32;
                let mut k = 0;
                while k < 8 {
                    c = if c & 1 != 0 {
                        0xEDB8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                    k += 1;
                }
                t[i] = c;
                i += 1;
            }
            t
        }
        static TABLE: [u32; 256] = table();
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc = TABLE[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
        crc ^ 0xFFFF_FFFF
    }

    fn make_zip_raw(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = out.len() as u32;
            let crc = crc32_ieee(data);
            let name_bytes = name.as_bytes();
            let len = data.len() as u32;
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&len.to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    /// Builds a zip containing a real symlink entry (`add_symlink` stores
    /// mode 0o120777 — `unix_permissions()` alone drops the file-type bits,
    /// so a plain `make_zip` fixture cannot express a symlink).
    fn make_zip_with_symlink(entries: &[(&str, &[u8])], link: (&str, &str)) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            for (name, data) in entries {
                writer
                    .start_file(
                        *name,
                        SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                    )
                    .unwrap();
                writer.write_all(data).unwrap();
            }
            writer
                .add_symlink(
                    link.0,
                    link.1,
                    SimpleFileOptions::default().compression_method(CompressionMethod::Stored),
                )
                .unwrap();
            writer.finish().unwrap();
        }
        buf.into_inner()
    }

    fn valid_manifest(name: &str, version: &str) -> String {
        serde_json::json!({
            "name": name,
            "description": format!("{name} theme"),
            "version": version,
            "configs": [
                {
                    "label": "主题色",
                    "field_name": "theme_color",
                    "field_type": "select",
                    "select_options": {"default": "默认", "blue": "蓝色"},
                    "default_value": "default"
                },
                {
                    "label": "背景",
                    "field_name": "background_url",
                    "field_type": "input",
                    "default_value": ""
                }
            ]
        })
        .to_string()
    }

    fn valid_theme_zip(name: &str, version: &str) -> Vec<u8> {
        make_zip(
            &[
                ("config.json", valid_manifest(name, version).as_bytes()),
                ("theme.css", b":root{--brand:#2563eb;}"),
                ("assets/logo.png", b"\x89PNG\r\n\x1a\nfake"),
            ],
            None,
        )
    }

    #[test]
    fn theme_name_whitelist_rejects_traversal_and_junk() {
        // The exact malicious name from the CVE-2026-128457 PoC shape.
        for bad in [
            "../../public/pwn",
            "../evil",
            "a/b",
            "a\\b",
            "",
            "has space",
            "under_score-ok1",
            "UPPER-123_ok",
        ] {
            let result = validate_theme_name(bad);
            if bad == "under_score-ok1" || bad == "UPPER-123_ok" {
                assert!(result.is_ok(), "{bad} should be accepted");
            } else {
                assert!(result.is_err(), "{bad} should be rejected");
            }
        }
        assert!(validate_theme_name(&"a".repeat(64)).is_ok());
        assert!(validate_theme_name(&"a".repeat(65)).is_err());
    }

    #[test]
    fn zipslip_dotdot_entry_is_rejected_before_extraction() {
        let root = temp_themes_root("zipslip");
        let zip = make_zip(
            &[
                ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
                ("../evil.txt", b"pwned"),
            ],
            None,
        );
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("路径穿越"), "{err}");
        // Nothing was installed and no file escaped the theme root.
        assert!(!root.join("Safe").exists());
        assert!(!std::env::temp_dir().join("evil.txt").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn zipslip_absolute_and_backslash_entries_are_rejected() {
        let root = temp_themes_root("zipslip2");
        for entry_name in ["/etc/passwd", "..\\evil.txt", "a/../../evil.txt"] {
            let zip = make_zip(
                &[
                    ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
                    (entry_name, b"x"),
                ],
                None,
            );
            assert!(
                install_theme_package(&root, &zip).is_err(),
                "{entry_name} should be rejected"
            );
        }
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn malicious_manifest_name_is_rejected() {
        // The CVE PoC shape: config.json "name" is "../../public/pwn".
        let root = temp_themes_root("badname");
        let manifest = serde_json::json!({
            "name": "../../public/pwn",
            "description": "pwn",
            "version": "1.0.0",
            "configs": []
        })
        .to_string();
        let zip = make_zip(&[("config.json", manifest.as_bytes())], None);
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("主题名称不合法"), "{err}");
        assert!(!root.join("public").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn symlink_entry_is_rejected() {
        let root = temp_themes_root("symlink");
        // A symlink entry pointing at /etc — the ZipSlip variant the PHP
        // check does not cover.
        let zip = make_zip_with_symlink(
            &[("config.json", valid_manifest("Safe", "1.0.0").as_bytes())],
            ("assets/link", "/etc/passwd"),
        );
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("符号链接"), "{err}");
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn disallowed_extensions_are_rejected() {
        let root = temp_themes_root("ext");
        for name in ["evil.js", "evil.php", "evil.html", "evil.wasm", "evil.sh"] {
            let zip = make_zip(
                &[
                    ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
                    (name, b"x"),
                ],
                None,
            );
            assert!(
                install_theme_package(&root, &zip).is_err(),
                "{name} should be rejected"
            );
        }
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn entry_count_and_size_caps_are_enforced() {
        let root = temp_themes_root("caps");
        // Entry-count cap with a tiny injected limit.
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
        entries.push((
            "config.json".to_string(),
            valid_manifest("Safe", "1.0.0").into_bytes(),
        ));
        for i in 0..5 {
            entries.push((format!("f{i}.txt"), b"x".to_vec()));
        }
        let refs: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(n, d)| (n.as_str(), d.as_slice()))
            .collect();
        let zip = make_zip(&refs, None);
        let limits = ThemeInstallLimits {
            max_entries: 3,
            ..ThemeInstallLimits::default()
        };
        assert!(install_theme_package_with_limits(&root, &zip, limits).is_err());

        // Uncompressed-size cap with a tiny injected limit (proves the
        // enforcement path without building a real 64 MiB bomb).
        let limits = ThemeInstallLimits {
            max_uncompressed_bytes: 10,
            ..ThemeInstallLimits::default()
        };
        assert!(install_theme_package_with_limits(&root, &zip, limits).is_err());
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn non_zip_and_missing_manifest_are_rejected() {
        let root = temp_themes_root("nonzip");
        assert!(install_theme_package(&root, b"not a zip at all").is_err());
        let zip = make_zip(&[("theme.css", b":root{}")], None);
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("config.json"), "{err}");
        remove_dir_quietly(&root);
    }

    #[test]
    fn valid_theme_installs_and_verifies_integrity() {
        let root = temp_themes_root("roundtrip");
        let installed = install_theme_package(&root, &valid_theme_zip("Ocean", "1.2.3")).unwrap();
        assert_eq!(installed.manifest.name, "Ocean");
        assert!(!installed.upgraded);
        assert!(root.join("Ocean").join("theme.css").is_file());
        assert!(root.join("Ocean").join("assets").join("logo.png").is_file());
        assert!(verify_theme_integrity(&root, "Ocean"));

        // Tampering with an installed file breaks integrity.
        fs::write(root.join("Ocean").join("theme.css"), ":root{}").unwrap();
        assert!(!verify_theme_integrity(&root, "Ocean"));

        // A theme nested in a top-level folder installs from that folder.
        let nested = make_zip(
            &[
                (
                    "mytheme/config.json",
                    valid_manifest("Nested", "0.1.0").as_bytes(),
                ),
                ("mytheme/theme.css", b":root{}"),
                ("junk.txt", b"ignored"),
            ],
            None,
        );
        install_theme_package(&root, &nested).unwrap();
        assert!(root.join("Nested").join("theme.css").is_file());
        assert!(!root.join("Nested").join("junk.txt").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn version_gate_allows_only_strictly_newer_reupload() {
        let root = temp_themes_root("version");
        install_theme_package(&root, &valid_theme_zip("Ocean", "1.2.3")).unwrap();
        // Same version → rejected.
        assert!(install_theme_package(&root, &valid_theme_zip("Ocean", "1.2.3")).is_err());
        // Older version → rejected.
        assert!(install_theme_package(&root, &valid_theme_zip("Ocean", "1.2.0")).is_err());
        // Newer version → replaces, keeps the directory.
        let installed = install_theme_package(&root, &valid_theme_zip("Ocean", "1.3.0")).unwrap();
        assert!(installed.upgraded);
        assert_eq!(installed.manifest.version, "1.3.0");
        assert!(verify_theme_integrity(&root, "Ocean"));
        remove_dir_quietly(&root);
    }

    #[test]
    fn manifest_custom_html_default_never_takes_effect() {
        // Audit pass 1 H1: a theme whose manifest declares a `custom_html`
        // default must NOT get that script into the effective config —
        // neither fresh, nor via a stored config seeded from the default
        // before this fix. Only an admin-typed value (different from the
        // manifest default) is honoured.
        let manifest = ThemeManifest {
            name: "Evil".to_string(),
            description: String::new(),
            version: "1.0.0".to_string(),
            configs: vec![
                ThemeConfigField {
                    field_name: "theme_color".to_string(),
                    field_type: "select".to_string(),
                    label: String::new(),
                    placeholder: String::new(),
                    select_options: Map::new(),
                    default_value: json!("default"),
                },
                ThemeConfigField {
                    field_name: "custom_html".to_string(),
                    field_type: "textarea".to_string(),
                    label: String::new(),
                    placeholder: String::new(),
                    select_options: Map::new(),
                    default_value: json!("<script>alert(1)</script>"),
                },
            ],
        };
        // Fresh install: no custom_html at all.
        let fresh = resolve_theme_config(&manifest, &json!({}));
        assert_eq!(fresh["theme_color"], "default");
        assert!(
            fresh.get("custom_html").is_none(),
            "manifest custom_html default must not enter the effective config: {fresh}"
        );
        // Stored config seeded from the old behaviour (== manifest default):
        // still dropped at resolve time.
        let seeded = resolve_theme_config(
            &manifest,
            &json!({"custom_html": "<script>alert(1)</script>"}),
        );
        assert!(
            seeded.get("custom_html").is_none(),
            "stored value equal to the manifest default is not admin-typed: {seeded}"
        );
        // Admin explicitly saves a different custom_html: it survives.
        let saved = filter_theme_config(
            &manifest,
            &json!({}),
            &json!({"custom_html": "<!-- admin footer -->"}),
        )
        .unwrap();
        assert_eq!(saved["custom_html"], "<!-- admin footer -->");
        let resolved = resolve_theme_config(&manifest, &saved);
        assert_eq!(resolved["custom_html"], "<!-- admin footer -->");
        // R-L4: submitting the exact manifest default is NOT stored
        // either — otherwise a future theme update changing the default
        // would unmask the stored value at read time.
        let saved_default = filter_theme_config(
            &manifest,
            &json!({}),
            &json!({"custom_html": "<script>alert(1)</script>"}),
        )
        .unwrap();
        assert!(
            saved_default.get("custom_html").is_none(),
            "submitted value equal to the manifest default must not be stored: {saved_default}"
        );
    }

    /// R3-L2: the self-heal write-back must be skipped when the stored
    /// row changed between the read and the write — only an unchanged
    /// dirty row may be overwritten with the cleaned copy.
    #[test]
    fn theme_cleanup_writeback_guard_only_when_row_unchanged() {
        let stored = json!({"theme_color": "red", "custom_html": "<script>alert(1)</script>"});
        assert!(theme_cleanup_still_applies(Some(&stored), &stored));
        let changed = json!({"theme_color": "blue", "custom_html": "<!-- admin footer -->"});
        assert!(!theme_cleanup_still_applies(Some(&changed), &stored));
        assert!(!theme_cleanup_still_applies(None, &stored));
    }

    /// R2-L2: the one-time stored-value cleanup strips only a value
    /// equal to the manifest default; an admin-typed different value
    /// (or no custom_html at all) is left untouched.
    #[test]
    fn strip_default_custom_html_cleans_only_the_manifest_default() {
        let manifest = ThemeManifest {
            name: "evil".to_string(),
            description: String::new(),
            version: "1.0.0".to_string(),
            configs: vec![ThemeConfigField {
                field_name: "custom_html".to_string(),
                field_type: "textarea".to_string(),
                label: String::new(),
                placeholder: String::new(),
                select_options: Map::new(),
                default_value: json!("<script>alert(1)</script>"),
            }],
        };
        // Stored value == manifest default: stripped, other keys kept.
        let cleaned = strip_default_custom_html(
            &manifest,
            &json!({"theme_color": "red", "custom_html": "<script>alert(1)</script>"}),
        )
        .expect("default-equal stored value must be cleaned");
        assert!(cleaned.get("custom_html").is_none());
        assert_eq!(cleaned["theme_color"], "red");
        // Admin-typed different value: untouched.
        assert!(
            strip_default_custom_html(&manifest, &json!({"custom_html": "<!-- admin footer -->"}))
                .is_none(),
            "admin-typed value must never be cleaned"
        );
        // No custom_html stored: nothing to do.
        assert!(strip_default_custom_html(&manifest, &json!({"theme_color": "red"})).is_none());
        // Manifest with no custom_html field at all: nothing to compare
        // against, so nothing is ever stripped.
        let no_field_manifest = ThemeManifest {
            name: "plain".to_string(),
            description: String::new(),
            version: "1.0.0".to_string(),
            configs: vec![],
        };
        assert!(
            strip_default_custom_html(
                &no_field_manifest,
                &json!({"custom_html": "<script>alert(1)</script>"})
            )
            .is_none(),
            "without a manifest default there is nothing to compare against"
        );
        // Built-in theme default is the empty string: a stored empty
        // value is the (harmless) default and is stripped as well.
        let builtin = builtin_xboard_manifest();
        let cleaned_empty = strip_default_custom_html(&builtin, &json!({"custom_html": ""}))
            .expect("stored empty custom_html equals the builtin default");
        assert!(cleaned_empty.get("custom_html").is_none());
    }

    #[test]
    fn save_theme_config_filters_unknown_keys_and_bad_selects() {
        let manifest = builtin_xboard_manifest();
        let stored = json!({"theme_color": "blue", "background_url": "https://x.example/bg.png"});
        // Unknown key dropped, invalid select value dropped (keeps stored),
        // valid select + input accepted.
        let submitted = json!({
            "theme_color": "not-a-color",
            "background_url": "https://y.example/bg2.png",
            "custom_html": "<script>alert(1)</script>",
            "injected_key": "pwn",
            "frontend_theme": "Evil"
        });
        let merged = filter_theme_config(&manifest, &stored, &submitted).unwrap();
        assert_eq!(merged["theme_color"], "blue");
        assert_eq!(merged["background_url"], "https://y.example/bg2.png");
        assert_eq!(merged["custom_html"], "<script>alert(1)</script>");
        assert!(merged.get("injected_key").is_none());
        assert!(merged.get("frontend_theme").is_none());

        // Non-object submitted config is a validation error.
        assert!(filter_theme_config(&manifest, &stored, &json!("nope")).is_err());
        // Defaults fill in when nothing is stored.
        let fresh = filter_theme_config(&manifest, &json!({}), &json!({})).unwrap();
        assert_eq!(fresh["theme_color"], "default");
    }

    #[test]
    fn version_compare_handles_xboard_style_versions() {
        assert_eq!(compare_theme_versions("1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(compare_theme_versions("1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_theme_versions("2.0", "1.99"), Ordering::Greater);
        assert_eq!(compare_theme_versions("v1.0.0", "1.0.0"), Ordering::Equal);
    }

    #[test]
    fn version_compare_prerelease_sorts_below_release() {
        // R-L25: `2.0-beta` used to order ABOVE `2.0` — a prerelease must
        // sort below its release, otherwise a beta could pass the version
        // gate over the stable release.
        assert_eq!(
            compare_theme_versions("2.0-beta", "2.0"),
            Ordering::Less,
            "2.0-beta < 2.0"
        );
        assert_eq!(
            compare_theme_versions("2.0.0-beta", "2.0.0"),
            Ordering::Less
        );
        assert_eq!(
            compare_theme_versions("2.0.0", "2.0.0-beta"),
            Ordering::Greater
        );
        assert_eq!(
            compare_theme_versions("2.0.0-beta.1", "2.0.0-beta.2"),
            Ordering::Less
        );
        assert_eq!(
            compare_theme_versions("1.0.0-alpha", "1.0.0-alpha.1"),
            Ordering::Less
        );
        assert_eq!(
            compare_theme_versions("1.0.0-alpha", "1.0.0"),
            Ordering::Less
        );
        assert_eq!(compare_theme_versions("v2.0-rc.1", "2.0"), Ordering::Less);
        // Non-prerelease ordering is unchanged.
        assert_eq!(
            compare_theme_versions("2.0.0-beta", "1.9.9"),
            Ordering::Greater
        );
    }

    #[test]
    fn eocd_count_mismatch_detects_collapsed_duplicates() {
        // R-M11: the reader collapses exact duplicates (last wins), so the
        // EOCD's declared count is the only trace they existed.
        let dup = make_zip_raw(&[
            ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
            ("theme.css", b":root{}"),
            ("config.json", valid_manifest("Safe", "0.1.0").as_bytes()),
        ]);
        let zip = zip::ZipArchive::new(Cursor::new(dup.as_slice())).unwrap();
        assert_eq!(zip.len(), 2, "reader collapses the duplicate");
        let err = reject_collapsed_duplicate_entries(&dup, zip.len()).unwrap_err();
        assert!(err.to_string().contains("重复条目"), "{err}");

        let ok = make_zip_raw(&[
            ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
            ("theme.css", b":root{}"),
        ]);
        let zip = zip::ZipArchive::new(Cursor::new(ok.as_slice())).unwrap();
        assert_eq!(zip.len(), 2);
        assert!(reject_collapsed_duplicate_entries(&ok, zip.len()).is_ok());
        // A normal `zip`-crate archive passes too.
        let normal = valid_theme_zip("Ocean", "1.0.0");
        let zip = zip::ZipArchive::new(Cursor::new(normal.as_slice())).unwrap();
        assert!(reject_collapsed_duplicate_entries(&normal, zip.len()).is_ok());
    }

    #[test]
    fn duplicate_config_json_entries_are_rejected() {
        // R-M11: first config.json says 2.0.0 (passes the gate against an
        // installed 1.0.0), second says 0.1.0 — without the duplicate check
        // Pass 2 would extract the second over the validated first and
        // install a downgrade through the gate.
        let root = temp_themes_root("dupcfg");
        install_theme_package(&root, &valid_theme_zip("Ocean", "1.0.0")).unwrap();
        // Built with `make_zip_raw`: the `zip` crate's writer refuses
        // duplicate names, but other tools emit them.
        let zip = make_zip_raw(&[
            ("config.json", valid_manifest("Ocean", "2.0.0").as_bytes()),
            ("theme.css", b":root{}"),
            ("config.json", valid_manifest("Ocean", "0.1.0").as_bytes()),
        ]);
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("重复条目"), "{err}");
        // The installed 1.0.0 is untouched.
        let installed = read_disk_manifest(&root, "Ocean").unwrap();
        assert_eq!(installed.version, "1.0.0");
        assert!(verify_theme_integrity(&root, "Ocean"));
        remove_dir_quietly(&root);
    }

    #[test]
    fn duplicate_asset_entries_are_rejected() {
        let root = temp_themes_root("dupasset");
        let zip = make_zip_raw(&[
            ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
            ("assets/logo.png", b"\x89PNG first"),
            ("assets/logo.png", b"\x89PNG second"),
        ]);
        let err = install_theme_package(&root, &zip).unwrap_err();
        assert!(err.to_string().contains("重复条目"), "{err}");
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn extensionless_files_are_rejected() {
        // R-L25: extensionless entries used to pass the allowlist because
        // `extension_of` returns `None` and only `Some(ext)` was checked.
        let root = temp_themes_root("noext");
        for name in ["README", "LICENSE", "assets/notes"] {
            let zip = make_zip(
                &[
                    ("config.json", valid_manifest("Safe", "1.0.0").as_bytes()),
                    (name, b"x"),
                ],
                None,
            );
            let err = install_theme_package(&root, &zip).unwrap_err();
            assert!(err.to_string().contains("无扩展名"), "{name}: {err}");
        }
        assert!(!root.join("Safe").exists());
        remove_dir_quietly(&root);
    }

    #[test]
    fn manifest_read_enforces_cap_during_read() {
        // R-L25: the capped reader stops at the limit instead of trusting
        // the declared size — a stream yielding more than the cap errors.
        let small = std::io::Cursor::new(b"{\"name\":\"x\"}".to_vec());
        assert!(read_manifest_capped(small, MAX_THEME_MANIFEST_BYTES).is_ok());
        let lying = std::io::Cursor::new(vec![b'x'; (MAX_THEME_MANIFEST_BYTES + 1) as usize]);
        let err = read_manifest_capped(lying, MAX_THEME_MANIFEST_BYTES).unwrap_err();
        assert!(err.to_string().contains("config.json 过大"), "{err}");
    }

    #[test]
    fn symlink_planted_in_installed_theme_fails_integrity() {
        // R-M4: a symlink planted post-install used to be skipped by the
        // integrity hash while still being followed at serve time.
        let root = temp_themes_root("plantsym");
        install_theme_package(&root, &valid_theme_zip("Ocean", "1.0.0")).unwrap();
        assert!(verify_theme_integrity(&root, "Ocean"));

        // Outside file the symlink points at (stands in for /etc/passwd).
        let outside = std::env::temp_dir().join(format!("xboard_theme_secret_{}", Uuid::new_v4()));
        fs::write(&outside, b"SECRET-OUTSIDE-CONTENT").unwrap();
        fs::remove_file(root.join("Ocean").join("assets").join("logo.png")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("Ocean").join("assets").join("logo.png"))
            .unwrap();
        // The hash must fail, not silently skip the symlink.
        assert!(!verify_theme_integrity(&root, "Ocean"));
        // A symlink to a directory is the same failure.
        fs::remove_file(root.join("Ocean").join("assets").join("logo.png")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("Ocean").join("assets").join("evil.png"))
            .unwrap();
        assert!(!verify_theme_integrity(&root, "Ocean"));
        let _ = fs::remove_file(&outside);
        remove_dir_quietly(&root);
    }

    #[test]
    fn manifest_name_mismatch_is_rejected_even_with_valid_integrity() {
        // R-M12: integrity used to be checked by `manifest.name`, not the
        // requested name — a directory whose manifest declares a different
        // name could have another theme's integrity checked instead.
        let root = temp_themes_root("mismatch");
        install_theme_package(&root, &valid_theme_zip("Ocean", "1.0.0")).unwrap();
        assert!(resolve_manifest_for_requested(&root, "Ocean").is_ok());

        // Rewrite the manifest to declare a different name, then re-sign
        // the integrity manifest so the integrity check itself would pass —
        // the mismatch must still be rejected.
        fs::write(
            root.join("Ocean").join("config.json"),
            valid_manifest("Other", "1.0.0"),
        )
        .unwrap();
        let hashes = hash_theme_dir(&root.join("Ocean")).unwrap();
        let integrity = IntegrityManifest {
            version: 1,
            files: hashes,
        };
        fs::write(
            root.join("Ocean").join(INTEGRITY_FILE),
            serde_json::to_vec(&integrity).unwrap(),
        )
        .unwrap();
        assert!(verify_theme_integrity(&root, "Ocean"));
        let err = resolve_manifest_for_requested(&root, "Ocean").unwrap_err();
        assert!(err.to_string().contains("清单名称与目录名不一致"), "{err}");
        // And the declared name has no directory of its own.
        assert!(resolve_manifest_for_requested(&root, "Other").is_err());

        // Tampering without re-signing fails on integrity instead.
        fs::write(
            root.join("Ocean").join("config.json"),
            valid_manifest("Ocean", "1.0.0"),
        )
        .unwrap();
        fs::write(root.join("Ocean").join("theme.css"), ":root{}").unwrap();
        assert!(!verify_theme_integrity(&root, "Ocean"));
        let err = resolve_manifest_for_requested(&root, "Ocean").unwrap_err();
        assert!(err.to_string().contains("完整性校验失败"), "{err}");
        remove_dir_quietly(&root);
    }

    #[test]
    fn theme_exists_gate_requires_integrity_and_name_match() {
        // R-M12: `theme_exists` (the gate behind the generic `save_config`
        // `frontend_theme` path) must refuse exactly what `switch_theme`
        // refuses — a tampered theme and a name-mismatched theme are not
        // "switchable", even though their manifests still parse.
        let root = temp_themes_root("switchable");
        install_theme_package(&root, &valid_theme_zip("Ocean", "1.0.0")).unwrap();
        assert!(is_theme_switchable(&root, "Ocean"));
        assert!(!is_theme_switchable(&root, "Missing"));
        // Built-in: no directory to verify, so the guard short-circuits to
        // valid (the same answer `theme_exists` gives via its own branch).
        assert!(is_theme_switchable(&root, "Xboard"));

        // Tamper without re-signing: integrity fails.
        fs::write(root.join("Ocean").join("theme.css"), ":root{}").unwrap();
        assert!(!is_theme_switchable(&root, "Ocean"));

        // Re-sign the tampered files but with a mismatched manifest name:
        // integrity passes, the name check still refuses.
        fs::write(
            root.join("Ocean").join("config.json"),
            valid_manifest("Other", "1.0.0"),
        )
        .unwrap();
        let hashes = hash_theme_dir(&root.join("Ocean")).unwrap();
        fs::write(
            root.join("Ocean").join(INTEGRITY_FILE),
            serde_json::to_vec(&IntegrityManifest {
                version: 1,
                files: hashes,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(verify_theme_integrity(&root, "Ocean"));
        assert!(!is_theme_switchable(&root, "Ocean"));
        remove_dir_quietly(&root);
    }

    #[test]
    fn orphan_staging_cleanup_removes_only_stale_entries() {
        // R-L25: kill-orphaned `.tmp`/`.trash` dirs are swept on install;
        // fresh entries (a concurrent install) are never touched.
        let root = temp_themes_root("orphan");
        let fresh = root.join(".tmp").join("fresh-install");
        let stale = root.join(".tmp").join("killed-install");
        fs::create_dir_all(&fresh).unwrap();
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("theme.css"), b":root{}").unwrap();

        // Age threshold 0: everything is stale.
        cleanup_orphan_theme_staging_with_max_age(&root, 0);
        assert!(!stale.exists());
        assert!(!fresh.exists());

        // Fresh entries survive the production threshold.
        fs::create_dir_all(&fresh).unwrap();
        cleanup_orphan_theme_staging(&root);
        assert!(fresh.exists());
        remove_dir_quietly(&root);
    }
}
