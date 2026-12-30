use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG,
    HOST, IF_NONE_MATCH, VARY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use moka::future::Cache;
use xboard_core::error::AppError;
use xboard_core::services::theme::{THEME_SERVE_EXTENSIONS, ThemeServeInfo, validate_theme_name};

use crate::response::ApiError;
use crate::routes::client::handle_short_subscribe_request;
use crate::state::AppState;
use xboard_core::crypto::constant_time_eq_str;

const MAX_CACHED_ASSET_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per hashed asset
const MAX_STATIC_CACHE_TOTAL_BYTES: u64 = 64 * 1024 * 1024; // 64 MiB total RAM cap

/// Bounded RAM cache for immutable hashed frontend assets (`assets/*`, including pre-compressed `.zst`/`.br`/`.gz`).
static IMMUTABLE_ASSET_CACHE: LazyLock<Cache<PathBuf, Arc<Vec<u8>>>> = LazyLock::new(|| {
    Cache::builder()
        .max_capacity(MAX_STATIC_CACHE_TOTAL_BYTES)
        .weigher(|_k: &PathBuf, v: &Arc<Vec<u8>>| u32::try_from(v.len().max(1)).unwrap_or(u32::MAX))
        .time_to_live(Duration::from_secs(3600))
        .build()
});

#[derive(Debug, Clone)]
pub struct StaticSpaDirs {
    pub user_dist: PathBuf,
    pub admin_dist: PathBuf,
    /// On-disk root for uploaded themes (WS3). Served read-only under
    /// `/theme/{name}/…`; the built-in theme lives in `user_dist`.
    pub themes_dir: PathBuf,
    /// On-disk root for ticket image uploads. Served read-only under
    /// `/uploads/ticket/…` (strict filename shape only).
    pub uploads_dir: PathBuf,
}

impl Default for StaticSpaDirs {
    fn default() -> Self {
        Self {
            user_dist: PathBuf::from("./web-user/dist"),
            admin_dist: PathBuf::from("./web-admin/dist"),
            themes_dir: PathBuf::from("./data/themes"),
            uploads_dir: PathBuf::from("./data/uploads/ticket"),
        }
    }
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Resolves a relative URL sub-path inside `base_dir`, strictly rejecting any `..`, root, or prefix components.
fn safe_join_dist(base_dir: &Path, rel_path: &str) -> Option<PathBuf> {
    let trimmed = rel_path.trim_matches('/');
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }

    let mut joined = base_dir.to_path_buf();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => joined.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(joined)
}

/// Checks whether an `Accept-Encoding` header allows `target` (respecting `;q=0` rejections).
fn accepts_encoding(accept_encoding: Option<&str>, target: &str) -> bool {
    let Some(header) = accept_encoding else {
        return false;
    };
    for part in header.split(',') {
        let mut segments = part.split(';');
        let Some(name) = segments.next().map(str::trim) else {
            continue;
        };
        if !name.eq_ignore_ascii_case(target) {
            continue;
        }
        let mut rejected = false;
        for param in segments {
            let trimmed = param.trim();
            if let Some(q_val) = trimmed
                .strip_prefix("q=")
                .or_else(|| trimmed.strip_prefix("Q="))
                && q_val.trim().parse::<f32>().is_ok_and(|q| q <= 0.0)
            {
                rejected = true;
            }
        }
        return !rejected;
    }
    false
}

fn with_appended_extension(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

async fn read_asset_bytes(path: &Path, is_immutable: bool) -> Option<Vec<u8>> {
    if is_immutable && let Some(cached) = IMMUTABLE_ASSET_CACHE.get(path).await {
        return Some((*cached).clone());
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    if is_immutable && bytes.len() <= MAX_CACHED_ASSET_BYTES {
        IMMUTABLE_ASSET_CACHE
            .insert(path.to_path_buf(), Arc::new(bytes.clone()))
            .await;
    }
    Some(bytes)
}

async fn try_serve_static_file(
    base_dir: &Path,
    rel_path: &str,
    accept_encoding: Option<&str>,
    is_head: bool,
) -> Option<Response> {
    // R7/C2-L2: no dotfiles/dot-dirs, extension allowlist only
    // (a misplaced backup/.map/.env in dist must not be public).
    if rel_path
        .split('/')
        .any(|seg| seg.starts_with('.') && seg.len() > 1)
    {
        return None;
    }
    let ext = rel_path
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    // R3 P1-5 (C-M6): html/htm are deliberately NOT static-served.
    // `/index.html` used to be served verbatim here, bypassing the
    // safe_mode host check, the rendered title/theme injection, the
    // strict HTML CSP, and no-cache headers (it got public
    // max-age=3600 instead). HTML always goes through the SPA
    // shell rendering below; same for `/{secure_path}/index.html`.
    const STATIC_EXTENSIONS: &[&str] = &[
        "js", "mjs", "css", "json", "svg", "png", "jpg", "jpeg", "webp", "gif", "ico", "avif",
        "bmp", "woff2", "woff", "ttf", "otf", "wasm", "txt", "mp4", "webm", "xml",
    ];
    if !rel_path.contains('.') || !STATIC_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let file_path = safe_join_dist(base_dir, rel_path)?;
    // M52: canonical containment — a symlink planted inside dist/uploads
    // must not serve files outside the base directory.
    let canonical_base = tokio::fs::canonicalize(base_dir).await.ok()?;
    let canonical_file = tokio::fs::canonicalize(&file_path).await.ok()?;
    if !canonical_file.starts_with(&canonical_base) {
        return None;
    }
    let meta = tokio::fs::metadata(&canonical_file).await.ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 * 1024 {
        return None;
    }
    let file_path = canonical_file;

    let is_immutable = rel_path.trim_start_matches('/').starts_with("assets/");

    // Prefer pre-compressed siblings (`.zst`, `.br`, `.gz`) when client accepts them so
    // `CompressionLayer` skips redundant per-request compression on static frontend bundles.
    let mut chosen_path = file_path.clone();
    let mut chosen_encoding: Option<&'static str> = None;
    for (enc, ext) in [("zstd", ".zst"), ("br", ".br"), ("gzip", ".gz")] {
        if accepts_encoding(accept_encoding, enc) {
            let candidate = with_appended_extension(&file_path, ext);
            if let Ok(canon) = tokio::fs::canonicalize(&candidate).await
                && canon.starts_with(&canonical_base)
                && let Ok(c_meta) = tokio::fs::metadata(&canon).await
                && c_meta.is_file()
                // R7/C2-L2: pre-compressed siblings get the same cap.
                && c_meta.len() <= 64 * 1024 * 1024
            {
                let candidate = canon;
                chosen_path = candidate;
                chosen_encoding = Some(enc);
                break;
            }
        }
    }

    let bytes = if is_head {
        Vec::new()
    } else {
        read_asset_bytes(&chosen_path, is_immutable).await?
    };

    let mime = mime_for_path(&file_path);
    let cache_ctrl = if is_immutable {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };

    let mut res = (StatusCode::OK, bytes).into_response();
    res.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(mime));
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_ctrl));
    res.headers_mut()
        .insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    res.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // R7/C2-L8: dist SVG opened directly must not script this origin.
    if ext == "svg" {
        res.headers_mut().insert(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'none'; sandbox"),
        );
    }
    if let Some(enc) = chosen_encoding {
        res.headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static(enc));
    }
    Some(res)
}

fn escape_html_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escapes text for an HTML element body (`<title>`): `&`, `<`, `>` only.
/// Quotes need no escaping in element text.
fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Case-insensitive substring search returning the byte index of the match.
fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let ndl = needle.as_bytes();
    if ndl.is_empty() || hay.len() < ndl.len() {
        return None;
    }
    hay.windows(ndl.len())
        .position(|w| w.eq_ignore_ascii_case(ndl))
}

/// Replaces the `<title>…</title>` text of the served user-portal HTML with
/// the site display name (`app_name` setting). A blank name falls back to
/// "Xboard". The name is HTML-escaped so a value containing `<`/`&` cannot
/// break out of the title element. If the document has no `<title>`, one is
/// inserted right after `<head>`; if it has no `<head>` either, the HTML is
/// returned unchanged.
pub fn replace_html_title(raw_html: &str, app_name: &str) -> String {
    let name = {
        let trimmed = app_name.trim();
        if trimmed.is_empty() {
            "Xboard"
        } else {
            trimmed
        }
    };
    let escaped = escape_html_text(name);

    if let Some(start) = find_ascii_case_insensitive(raw_html, "<title") {
        if let Some(open_end) = raw_html[start..].find('>') {
            let content_start = start + open_end + 1;
            if let Some(close_rel) =
                find_ascii_case_insensitive(&raw_html[content_start..], "</title>")
            {
                let close_start = content_start + close_rel;
                let mut out = String::with_capacity(raw_html.len() + escaped.len());
                out.push_str(&raw_html[..content_start]);
                out.push_str(&escaped);
                out.push_str(&raw_html[close_start..]);
                return out;
            }
        }
        // A malformed `<title` with no closing tag: leave the document alone
        // rather than inserting a second title the browser would ignore.
        return raw_html.to_string();
    }
    // No <title>: insert one after the opening <head> tag. The tag may
    // carry attributes (`<head lang="en" data-x="y">`), so parse up to
    // the next `>`; a `<head` inside an HTML comment is not a tag.
    if let Some(insert_pos) = find_head_tag_end(raw_html) {
        let mut out = String::with_capacity(raw_html.len() + escaped.len() + 16);
        out.push_str(&raw_html[..insert_pos]);
        out.push_str(&format!("<title>{escaped}</title>"));
        out.push_str(&raw_html[insert_pos..]);
        return out;
    }
    raw_html.to_string()
}

/// Returns the byte index just past the `>` of the document's opening
/// `<head ...>` tag, or `None` when there is no such tag. Skips
/// `<head` matches inside `<!-- -->` comments and rejects `<header`
/// (the character after `<head` must be `>`, whitespace, or `/`).
fn find_head_tag_end(html: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = find_ascii_case_insensitive(&html[search_from..], "<head") {
        let start = search_from + rel;
        let after = start + "<head".len();
        // Inside a comment when the nearest `<!--` before this match
        // has no `-->` before the match.
        let before = &html[..start];
        if let Some(comment_open) = before.rfind("<!--")
            && !before[comment_open..].contains("-->")
        {
            search_from = after;
            continue;
        }
        match bytes.get(after) {
            Some(b'>') => return Some(after + 1),
            Some(b) if b.is_ascii_whitespace() || *b == b'/' => {
                if let Some(gt) = html[after..].find('>') {
                    return Some(after + gt + 1);
                }
                return None;
            }
            _ => {
                // `<header`, `<headfoo`, ... — not the head tag.
                search_from = after;
            }
        }
    }
    None
}

/// Injects dynamic `<base href="/{secure_path}/" />` and `window.__XBOARD_SECURE_PATH__`
/// into `web-admin/dist/index.html` so changing `secure_path` at runtime requires zero rebuilds.
pub fn render_admin_index_html(raw_html: &str, secure_path: &str) -> String {
    let clean_sp = secure_path.trim().trim_matches('/');
    let escaped_attr = escape_html_attr(clean_sp);
    let json_literal = json_literal_for_script(&serde_json::json!(clean_sp));
    let snippet = format!(
        "<base href=\"/{escaped_attr}/\" /><script>window.__XBOARD_SECURE_PATH__={json_literal};</script>"
    );

    if let Some(idx) = raw_html.find("<head>") {
        let insert_pos = idx + "<head>".len();
        let mut out = String::with_capacity(raw_html.len() + snippet.len());
        out.push_str(&raw_html[..insert_pos]);
        out.push_str(&snippet);
        out.push_str(&raw_html[insert_pos..]);
        out
    } else {
        format!("{snippet}{raw_html}")
    }
}

/// R7/C2-L3: per-response CSP nonce. Index HTML gets a CSP without
/// script 'unsafe-inline'; every inline <script> in the rendered
/// document (theme/secure-path injection + the dist theme/branding
/// bootstraps) is stamped with the nonce.
fn html_no_cache_response(body: String, is_head: bool) -> Response {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let stamped = stamp_inline_script_nonce(&body, &nonce);
    let payload = if is_head { String::new() } else { stamped };
    let mut res = (StatusCode::OK, payload).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let csp = format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; style-src 'self' 'unsafe-inline'; img-src 'self' data: https:; font-src 'self' data:; connect-src 'self' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; frame-src 'self' https://challenges.cloudflare.com https://www.google.com https://www.gstatic.com; frame-ancestors 'none'; base-uri 'self'; object-src 'none'; form-action 'self'"
    );
    if let Ok(value) = HeaderValue::from_str(&csp) {
        res.headers_mut().insert(CONTENT_SECURITY_POLICY, value);
    }
    res
}

/// Adds `nonce="..."` to every inline `<script>` tag (no src=).
fn stamp_inline_script_nonce(html: &str, nonce: &str) -> String {
    let mut out = String::with_capacity(html.len() + 64);
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    while let Some(rel) = lower[i..].find("<script") {
        let start = i + rel;
        let after = start + "<script".len();
        // Tag name boundary.
        match html.as_bytes().get(after) {
            Some(b) if b.is_ascii_alphanumeric() => {
                out.push_str(&html[i..after]);
                i = after;
                continue;
            }
            _ => {}
        }
        let Some(gt_rel) = html[after..].find('>') else {
            break;
        };
        let tag = &html[start..after + gt_rel];
        out.push_str(&html[i..start]);
        if tag.to_ascii_lowercase().contains("src=") || tag.contains("nonce=") {
            out.push_str(&html[start..after + gt_rel + 1]);
        } else {
            out.push_str(&format!("<script nonce=\"{nonce}\""));
            out.push_str(&html[after..after + gt_rel + 1]);
        }
        i = after + gt_rel + 1;
    }
    out.push_str(&html[i..]);
    out
}

/// Serializes JSON for embedding inside a `<script>` block: `<`, `>`, `&`,
/// U+2028/2029 are escaped so a `</script>` inside an admin-set theme config
/// value cannot break out of the script element.
fn json_literal_for_script(value: &serde_json::Value) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
    raw.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Injects the active theme into `web-user/dist/index.html`: theme.css link
/// plus `window.__XBOARD_THEME__` (name + merged config). `custom_html` was
/// removed (owner decision 2026-12-28) — nothing raw is injected, and a
/// legacy `custom_html` key in the config is stripped defensively here too.
pub fn render_user_index_html(raw_html: &str, theme: &ThemeServeInfo) -> String {
    let mut head_snippet = String::new();
    if let Some(css_version) = &theme.css_version {
        head_snippet.push_str(&format!(
            "<link rel=\"stylesheet\" href=\"/theme/{}/theme.css?v={}\" />",
            escape_html_attr(&theme.name),
            escape_html_attr(css_version)
        ));
    }
    let mut config = theme.config.clone();
    if let Some(obj) = config.as_object_mut() {
        obj.retain(|k, _| !xboard_core::services::theme::is_custom_html_field(k));
    }
    let theme_json = serde_json::json!({ "name": theme.name, "config": config });
    head_snippet.push_str(&format!(
        "<script>window.__XBOARD_THEME__={};</script>",
        json_literal_for_script(&theme_json)
    ));
    if let Some(idx) = raw_html.find("<head>") {
        let insert_pos = idx + "<head>".len();
        let mut out = String::with_capacity(raw_html.len() + head_snippet.len());
        out.push_str(&raw_html[..insert_pos]);
        out.push_str(&head_snippet);
        out.push_str(&raw_html[insert_pos..]);
        out
    } else {
        format!("{head_snippet}{raw_html}")
    }
}

/// R7/C2-M2: strip external references from theme CSS at serve time.
/// A theme stylesheet loads same-origin on user pages; any external
/// `@import`, `url(...)` (background/font/cursor beacons), or
/// `image-set("...")` string would make every visitor fetch a
/// third-party URL (tracking / content swap after install).
/// Same-origin relative references and `data:` URIs are kept
/// (except `@import data:`, which can nest a whole stylesheet).
/// The scanner is comment/string aware and decodes CSS escapes for
/// detection, so multi-line/tab/comment-separated forms cannot slip
/// past the old line-based check. R3 P1-4 (C-M1): non-UTF8 CSS is
/// lossy-decoded and stripped like any other — it used to pass
/// through verbatim, and a browser honouring a legacy charset
/// would still fetch the external references inside it.
fn strip_external_css_imports(raw: &[u8]) -> Vec<u8> {
    strip_external_css(&String::from_utf8_lossy(raw)).into_bytes()
}

/// Decodes CSS escapes (`\68 `, `\:`) for URL/keyword detection.
fn css_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        // Hex escape: 1-6 hex digits + optional whitespace terminator.
        let mut hex = String::new();
        while hex.len() < 6 {
            match chars.peek() {
                Some(h) if h.is_ascii_hexdigit() => {
                    hex.push(*h);
                    chars.next();
                }
                _ => break,
            }
        }
        if !hex.is_empty() {
            // Round-20 E20-P2-1: one whitespace terminator is
            // consumed; CRLF counts as a single terminator.
            if matches!(chars.peek(), Some(w) if w.is_whitespace()) {
                let term = chars.next();
                if term == Some('\r') && chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                out.push(ch);
            }
        } else if let Some(next) = chars.next()
            && next != '\n'
            && next != '\r'
        {
            out.push(next);
        }
    }
    out
}

/// True when a CSS reference target leaves this origin (or escapes
/// the theme directory): absolute scheme (except data:),
/// protocol-relative, root-absolute path (could reach admin/API
/// paths), or any `..` path segment. Plain relative paths inside
/// the theme directory are kept.
///
/// R3 P1-4 (C-M1) normalisation, mirroring WHATWG URL parsing:
/// tab/LF/CR are removed everywhere (`ht\ttps:` is https to a
/// browser), leading C0 controls/space are trimmed, backslashes
/// count as slashes, and `%2e`/`%2f`/`%5c` are decoded before the
/// `..`-segment check (`%2e%2e%2f` traverses just the same).
fn css_ref_is_external(target: &str) -> bool {
    css_ref_is_external_ctx(target, false)
}

/// `is_import`: `@import data:...` is rejected even though
/// `url(data:...)` for images/fonts is kept — an imported data:
/// stylesheet can itself reference external URLs.
fn css_ref_is_external_ctx(target: &str, is_import: bool) -> bool {
    let decoded = css_unescape(target);
    let no_tabs: String = decoded
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let v = no_tabs
        .trim_matches(|c: char| (c as u32) <= 0x20)
        .trim_matches(|c| c == '"' || c == '\'')
        .trim_matches(|c: char| (c as u32) <= 0x20);
    let lower = v.to_ascii_lowercase();
    if lower.starts_with("data:") {
        return is_import;
    }
    if v.starts_with("//") || v.starts_with('/') || v.starts_with('\\') {
        return true;
    }
    // scheme:  (http:, https:, javascript:, blob:, file:, ...)
    let mut seen_alpha = false;
    for c in lower.chars() {
        if c == ':' {
            if seen_alpha {
                return true;
            }
            break;
        }
        if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') {
            seen_alpha = true;
        } else {
            break;
        }
    }
    // `..` traversal out of the theme directory (relative refs are
    // resolved against /theme/{name}/, so ../ reaches other themes
    // and beyond). Percent-encoded dots/slashes count.
    let path_part = lower.split(['?', '#']).next().unwrap_or("");
    let normalised = path_part
        .replace("%2e", ".")
        .replace("%2f", "/")
        .replace("%5c", "/")
        .replace('\\', "/");
    normalised.split('/').any(|seg| seg == "..")
}

/// Round-20 E20-P2-1 (`round20_import_keyword_escape`):
/// escape-aware CSS identifier consumption. A hex escape's
/// single whitespace terminator (space/tab/LF/CR/FF, CRLF as
/// one) is part of the escape, NOT an identifier boundary:
/// `@\69 mport` is the at-keyword `import` to a browser.
/// The old @import scan stopped at that whitespace, decoded
/// only `i`, and left a string-target external import in
/// place. Returns the end index of the identifier starting
/// at `start` (== start when no identifier is present).
fn css_ident_end_round20(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            // Backslash-newline is not a valid escape; the
            // identifier ends before it.
            if matches!(bytes.get(i + 1), None | Some(b'\n' | b'\r' | 0x0c)) {
                break;
            }
            i += 1;
            let mut hex = 0;
            while i < bytes.len() && hex < 6 && bytes[i].is_ascii_hexdigit() {
                i += 1;
                hex += 1;
            }
            if hex == 0 {
                // Escaped literal char (one byte; a multi-byte
                // char's remaining bytes are >= 0x80 and are
                // consumed as identifier bytes below).
                i += 1;
            } else if i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | 0x0c) {
                i += 1;
            } else if i < bytes.len() && bytes[i] == b'\r' {
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
            }
        } else if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_') || b >= 0x80 {
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// Round-25 E25-P2-2 (`round25_css_ident_linear`): decoded
/// keyword with a length cap. Keyword判定 only ever needs a
/// bounded prefix (longest name `-webkit-image-set`, 17 chars);
/// decoding a whole attacker-sized ident at every scanner
/// offset was O(n^2) CPU + allocation. Returns the lowercased
/// decode when it fits `max` chars; when it exceeds, returns
/// the first `max` chars plus a sentinel that cannot equal any
/// keyword but preserves a `--` prefix (custom-function
/// detection in the substitution scan must still fire on a
/// long `--name(`).
fn css_decoded_keyword_round25(raw: &str, max: usize) -> String {
    // One decoded char costs at most 8 raw bytes (`\` + 6 hex +
    // terminator), so a raw ident longer than 8*max certainly
    // decodes past the cap: decode only a bounded prefix (the
    // prefix still yields > max chars) instead of allocating a
    // decode of the whole attacker-sized ident.
    let prefix = if raw.len() > max.saturating_mul(8) {
        let mut cut = (max + 2).saturating_mul(8).min(raw.len());
        while cut > 0 && !raw.is_char_boundary(cut) {
            cut -= 1;
        }
        &raw[..cut]
    } else {
        raw
    };
    let decoded = css_unescape(prefix);
    let lower = decoded.to_ascii_lowercase();
    if prefix.len() == raw.len() && lower.chars().count() <= max {
        return lower;
    }
    let mut out: String = lower.chars().take(max).collect();
    out.push('\u{1}');
    out
}

/// Round-25 E25-P2-1 (`round25_css_url_trailing_depth`):
/// depth-aware trailing scan for a quoted url() -- the ONE
/// helper both `skip_css_url_token_round24` and `parse_css_url`
/// use, so the two cannot drift. A quoted url is a function
/// token and may carry request modifiers
/// (`cross-origin(anonymous)`, `integrity("...")`,
/// `referrer-policy(no-referrer)`): nested `()`/`[]`/`{}`
/// count depth, strings/comments/escapes skip whole, and the
/// end is the `)` matching the url `(` -- not the first `)`
/// (a modifier's close used to truncate the span/body/inner
/// copy and leave a following external image-set option
/// verbatim). `j` starts just past the quoted target; returns
/// the index past the matching `)` (EOF if unterminated).
/// Round-26 E26-P2-1 (`round26_css_trailing_url_atomic`):
/// if an UNQUOTED url token starts at `i`, its atomic end
/// (first unescaped `)` inclusive, EOF if unterminated).
/// A browser consumes `url(a/*)` as one token -- the `/*`,
/// quote, `[` or `{` inside never opens a comment / string
/// / block. A QUOTED nested url returns None: the trailing
/// scan's generic depth stack already handles it
/// (`(` pushes, string skips whole, `)` pops), so no
/// recursion -- and no attacker-controlled recursion depth
/// from deeply nested quoted urls -- is needed at all.
fn css_unquoted_url_token_end_round26(css: &str, i: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    if !bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'\\')
    {
        return None;
    }
    let kw_end = css_ident_end_round20(bytes, i);
    if kw_end == i || css_decoded_keyword_round25(&css[i..kw_end], 3) != "url" {
        return None;
    }
    let mut j = kw_end;
    loop {
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if let Some(end) = skip_css_comment_round23(css, j) {
            j = end;
        } else {
            break;
        }
    }
    if bytes.get(j) != Some(&b'(') {
        return None;
    }
    j += 1;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
        return None; // quoted: generic depth-stack handling
    }
    while j < bytes.len() && bytes[j] != b')' {
        if bytes[j] == b'\\' {
            j += 1 + css[j + 1..].chars().next().map_or(0, |ch| ch.len_utf8());
        } else {
            j += css[j..].chars().next().map_or(1, |ch| ch.len_utf8());
        }
    }
    Some(if j < bytes.len() { j + 1 } else { j })
}

fn skip_css_url_trailing_round25(css: &str, mut j: usize) -> usize {
    let bytes = css.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    while j < bytes.len() {
        if let Some(end) = skip_css_comment_round23(css, j) {
            j = end;
            continue;
        }
        // Round-26 E26-P2-1: a nested unquoted url token in
        // the trailing segment is atomic (see helper above);
        // reinterpreting its insides over-extended the scan
        // to EOF and kept a following external rule verbatim.
        // Other idents are consumed whole so a `url` suffix
        // inside a longer ident is never mistaken for a token.
        if bytes[j].is_ascii_alphabetic() || bytes[j] == b'\\' {
            if let Some(end) = css_unquoted_url_token_end_round26(css, j) {
                j = end;
                continue;
            }
            let end = css_ident_end_round20(bytes, j);
            if end > j {
                j = end;
                continue;
            }
        }
        match bytes[j] {
            b'"' | b'\'' => {
                j = skip_css_string_round23(css, j).0;
            }
            b'\\' => {
                j += 1 + css[j + 1..].chars().next().map_or(0, |ch| ch.len_utf8());
            }
            b'(' | b'[' | b'{' => {
                stack.push(bytes[j]);
                j += 1;
            }
            b')' | b']' | b'}' => {
                let want = match bytes[j] {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                if stack.last() == Some(&want) {
                    stack.pop();
                    j += 1;
                } else if bytes[j] == b')' && stack.is_empty() {
                    return j + 1;
                } else {
                    // Mismatched closer: ordinary trailing junk
                    // (browser-invalid modifier shape); keep
                    // scanning for the url's own close.
                    j += 1;
                }
            }
            _ => {
                j += css[j..].chars().next().map_or(1, |ch| ch.len_utf8());
            }
        }
    }
    j
}

/// Round-25 E25-P2-2 (`round25_css_ident_linear`): is this byte
/// part of an identifier run a scanner should consume whole
/// (once) instead of retrying keyword detection at every
/// offset inside it?
fn css_ident_byte_round25(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'\\') || b >= 0x80
}

/// Round-23 E23-P2-1 (`round23_css_boundary_scan`): shared
/// boundary scanners. Every string/comment scan in the CSS
/// stripper goes through these two helpers -- the three
/// bypass forms were each a private scan that forgot one
/// boundary kind (comment inside @import, string/comment in
/// url() trailing junk, bare-newline bad-string).
/// `skip_css_comment_round23`: end past `*/` (EOF if
/// unterminated), None when no comment starts at `i`.
fn skip_css_comment_round23(css: &str, i: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'*') {
        Some(css[i + 2..].find("*/").map_or(css.len(), |e| i + 2 + e + 2))
    } else {
        None
    }
}

/// `skip_css_string_round23`: (end, bad) for the string whose
/// quote is at `i`. Escape-aware (escaped quote / escaped
/// newline continuation stay inside); a BARE LF/CR/FF ends a
/// CSS bad-string token before the newline (bad=true) --
/// browsers resume tokenizing there, so the scanner must too.
fn skip_css_string_round23(css: &str, i: usize) -> (usize, bool) {
    let bytes = css.as_bytes();
    let quote = bytes[i];
    let mut j = i + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => {
                // Escaped char whole (incl. CRLF continuation).
                let mut k = j + 1;
                if bytes.get(k) == Some(&b'\r') && bytes.get(k + 1) == Some(&b'\n') {
                    k += 2;
                } else {
                    k += css[k..].chars().next().map_or(0, |ch| ch.len_utf8());
                }
                j = k.min(bytes.len());
            }
            b'\n' | b'\r' | 0x0c => return (j, true),
            b if b == quote => return (j + 1, false),
            _ => {
                j += css[j..].chars().next().map_or(1, |ch| ch.len_utf8());
            }
        }
    }
    (bytes.len(), false)
}

/// Round-24 E24-P2-1 (`round24_css_url_token_atomic`): shared
/// url-token skip. An unquoted url(...) is ONE atomic token to
/// a browser: `/*`, `(` or `"` inside it are ordinary chars or
/// turn it into a bad-url token whose remnants run to the
/// first unescaped `)` -- they never open a comment / paren
/// depth / string. Every auxiliary scanner (import stmt end,
/// function span, substitution body, comment strip) must skip
/// the whole token or it swallows following real rules into a
/// "judged relative, keep verbatim" span. Quoted target: a
/// function token -- string helper plus trailing scan to `)`.
/// Returns end past `)` (EOF if unterminated), None when no
/// url token starts at `i`.
fn skip_css_url_token_round24(css: &str, i: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    if !(bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'\\'))
    {
        return None;
    }
    let kw_end = css_ident_end_round20(bytes, i);
    if kw_end == i || css_decoded_keyword_round25(&css[i..kw_end], 3) != "url" {
        return None;
    }
    let mut j = kw_end;
    loop {
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if let Some(end) = skip_css_comment_round23(css, j) {
            j = end;
        } else {
            break;
        }
    }
    if bytes.get(j) != Some(&b'(') {
        return None;
    }
    j += 1;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
        // Quoted target: string, then depth-aware trailing scan
        // (request modifiers nest functions) to the matching
        // close -- shared with parse_css_url (round-25).
        j = skip_css_string_round23(css, j).0;
        return Some(skip_css_url_trailing_round25(css, j));
    }
    // Unquoted / bad-url: atomic to first unescaped `)`.
    while j < bytes.len() && bytes[j] != b')' {
        if bytes[j] == b'\\' {
            j += 1 + css[j + 1..].chars().next().map_or(0, |ch| ch.len_utf8());
        } else {
            j += css[j..].chars().next().map_or(1, |ch| ch.len_utf8());
        }
    }
    Some(if j < bytes.len() { j + 1 } else { j })
}

/// Round-21 E21-P2-1 (`round21_css_var_indirect`): end index
/// (past the closing paren) of the function whose `(` is at
/// `open`, string/comment aware; unterminated runs to EOF.
fn css_function_span_end_round21(css: &str, open: usize) -> usize {
    // Round-22 E22-P2-1/P2-2 (`round22_css_escape_span`):
    // failure cells this scan must not have -- (a) an escaped
    // paren `url(local\).png)` outside a string counted as a
    // close paren, truncating the span so a later var() /
    // literal-string option escaped neutralization; (b) a
    // non-ASCII char inside the function (Chinese filename /
    // custom property) advanced one byte at a time and the
    // next `css[i..]` slice panicked mid-char. Hence:
    // escape-aware skipping everywhere, byte-wise comment
    // detection (never slice at an unchecked index), and
    // escaped chars skipped whole.
    let bytes = css.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        if let Some(end) = skip_css_comment_round23(css, i) {
            i = end;
            continue;
        }
        // Round-24: url token is atomic (no depth/comment/string
        // reinterpretation inside it).
        if let Some(end) = skip_css_url_token_round24(css, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            // Round-25 (`round25_css_ident_linear`): consume a
            // non-url ident whole, once -- retrying url-token
            // detection at every offset inside a long ident was
            // O(n^2).
            b if css_ident_byte_round25(b) => {
                let end = css_ident_end_round20(bytes, i);
                i = if end > i { end } else { i + 1 };
            }
            b'"' | b'\'' => {
                i = skip_css_string_round23(css, i).0;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    css.len()
}

/// Round-21 E21-P2-1 (`round21_css_var_indirect`): does this
/// image-function body contain a substitution function --
/// `var(`, `env(`, or a custom function `--*(` -- at any
/// depth? Names are CSS-unescaped before matching, so
/// `v\\61r(--u)` counts. Strings and comments are skipped
/// (a "var(" inside a string is content, not substitution).
fn css_body_has_substitution_round21(body: &str) -> bool {
    // Round-22 (`round22_css_escape_span`): byte-wise comment
    // check -- `body[i..]` sliced mid-char on non-ASCII body
    // content (E22-P2-2). Substitution names also align with
    // the Sanitize GHSA list (attr/if/inherit added; attr()
    // is taint-blocked in browsers and inherit() unshipped,
    // so this is defence in depth at ~zero compat cost).
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end) = skip_css_comment_round23(body, i) {
            i = end;
            continue;
        }
        // Round-24: a var( inside an unquoted url token is
        // token content, and a /* inside it must not comment
        // out a following real var(.
        if let Some(end) = skip_css_url_token_round24(body, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_css_string_round23(body, i).0;
            }
            b if css_ident_byte_round25(b) => {
                if let Some(name) = css_function_name_at(&body[i..])
                    && (matches!(name.as_str(), "var" | "env" | "attr" | "if" | "inherit")
                        || name.starts_with("--"))
                {
                    return true;
                }
                let end = css_ident_end_round20(bytes, i);
                i = if end > i { end } else { i + 1 };
            }
            _ => i += 1,
        }
    }
    false
}

fn strip_external_css(css: &str) -> String {
    let bytes = css.as_bytes();
    let mut out = String::with_capacity(css.len());
    let mut i = 0usize;
    // Round-24: comment skipping unified on the shared helper
    // (was a private duplicate closure here).
    // Read a quoted string starting at i (quote char), returns
    // (content, end index past closing quote).
    let read_string = |from: usize| -> Option<(String, usize)> {
        let quote = bytes[from];
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        // Round-23 (`round23_css_boundary_scan`): shared
        // scanner -- bad-string ends at the bare newline.
        let (end, bad) = skip_css_string_round23(css, from);
        let content_end = if bad || end == from + 1 {
            end
        } else if bytes.get(end - 1) == Some(&quote) {
            end - 1
        } else {
            end
        };
        Some((css[from + 1..content_end].to_string(), end))
    };
    while i < bytes.len() {
        // Comments pass through (but cannot hide keywords: detection
        // below skips them when looking for @import/url).
        if let Some(end) = skip_css_comment_round23(css, i) {
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        let rest = &css[i..];
        // @import statement (escapes/comments/whitespace tolerant).
        if rest.starts_with('@') {
            // Decode the at-keyword. Round-20 E20-P2-1:
            // escape-aware ident consumption -- the whitespace
            // terminating a hex escape (`@\69 mport`) does not
            // end the keyword.
            let kw_end = css_ident_end_round20(bytes, i + 1) - i;
            let keyword = css_decoded_keyword_round25(&rest[1..kw_end], 6);
            if keyword == "import" {
                // Statement runs to the first ';' outside strings
                // (a data: URI contains ';' of its own), or block end.
                let stmt_end = css_import_stmt_end(rest);
                let stmt = &rest[..stmt_end];
                // Extract target: url(...) content or first string.
                let target = extract_css_ref_target(stmt);
                if target
                    .as_deref()
                    .is_none_or(|t| css_ref_is_external_ctx(t, true))
                {
                    i += stmt_end;
                    continue;
                }
                out.push_str(stmt);
                i += stmt_end;
                continue;
            }
        }
        // url(...) function (case/escape tolerant keyword, e.g.
        // u\\72l(...)); parse_css_url validates the decoded keyword.
        if (bytes[i].is_ascii_alphabetic() || bytes[i] == b'\\')
            && let Some((target, end)) = parse_css_url(css, i)
        {
            if css_ref_is_external(&target) {
                out.push_str("url(data:,)");
            } else {
                out.push_str(&css[i..end]);
            }
            i = end;
            continue;
        }
        // image-set("https://...") / cross-fade / image() string
        // forms. R3 P1-4: the function name is CSS-unescaped before
        // matching — `im\\61ge-set(...)` is image-set to a browser
        // and used to slip past the literal prefix check.
        if css_function_name_at(rest).is_some_and(|name| {
            matches!(
                name.as_str(),
                "image-set" | "-webkit-image-set" | "cross-fade" | "image"
            )
        }) {
            // Round-21 E21-P2-1 (`round21_css_var_indirect`):
            // a substitution function anywhere inside an image
            // function makes its argument unknowable at strip
            // time -- `:root{--u:"https://evil/i.png"}` +
            // `image-set(var(--u) 1x)` has no literal external
            // reference in either place, yet the browser
            // substitutes and fetches. The definition may live
            // in another rule, another sheet, or inline style,
            // so tracking definitions is unreliable: neutralize
            // the WHOLE function fail-closed. Compatibility
            // cost, accepted deliberately: legitimate var()
            // uses inside image functions (a gradient colour
            // `image-set(linear-gradient(var(--c),red) 1x)`, a
            // resolution `image-set("local.png" var(--r))`) are
            // neutralized too. Position-aware parsing could
            // keep those, but distinguishing image position
            // from resolution/colour position across
            // image-set/cross-fade/image grammar variants is
            // exactly where a missed position reopens the
            // bypass; theme CSS is admin-uploaded and the
            // strip layer's promise is no known external fetch.
            let open = rest.find('(').unwrap_or(0);
            let span_end = css_function_span_end_round21(css, i + open);
            if css_body_has_substitution_round21(&css[i + open + 1..span_end]) {
                out.push_str("url(data:,)");
                i = span_end;
                continue;
            }
            // Copy the function, neutralizing external string args.
            out.push_str(&rest[..=open]);
            i += open + 1;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if let Some(end) = skip_css_comment_round23(css, i) {
                    out.push_str(&css[i..end]);
                    i = end;
                    continue;
                }
                match bytes[i] {
                    // Round-22 E22-P2-1 (`round22_css_escape_span`):
                    // an escaped paren is content, not depth --
                    // `url(local\).png)` used to close the image
                    // function early and the rest was copied
                    // unchecked. Round-25 (`round25_css_ident_linear`):
                    // a non-url ident (escapes included) is copied
                    // whole, once, instead of retrying parse_css_url
                    // at every offset inside it.
                    b if css_ident_byte_round25(b) => {
                        if let Some((target, end)) = parse_css_url(css, i) {
                            if css_ref_is_external(&target) {
                                out.push_str("url(data:,)");
                            } else {
                                out.push_str(&css[i..end]);
                            }
                            i = end;
                        } else {
                            let end = css_ident_end_round20(bytes, i);
                            let end = if end > i { end } else { i + 1 };
                            out.push_str(&css[i..end]);
                            i = end;
                        }
                    }
                    b'(' => {
                        depth += 1;
                        out.push('(');
                        i += 1;
                    }
                    b')' => {
                        depth -= 1;
                        out.push(')');
                        i += 1;
                    }
                    b'"' | b'\'' => {
                        if let Some((content, end)) = read_string(i) {
                            if css_ref_is_external(&content) {
                                out.push_str("\"data:,\"");
                            } else {
                                out.push_str(&css[i..end]);
                            }
                            i = end;
                        } else {
                            out.push(bytes[i] as char);
                            i += 1;
                        }
                    }
                    _ => {
                        let ch_len = css[i..].chars().next().map_or(1, |ch| ch.len_utf8());
                        out.push_str(&css[i..i + ch_len]);
                        i += ch_len;
                    }
                }
            }
            continue;
        }
        // Round-25 E25-P2-2 (`round25_css_ident_linear`): a
        // non-url, non-image ident is copied whole, once.
        // Retrying parse_css_url / css_function_name_at at every
        // offset inside a long ident was O(n^2) (16k ident =
        // 1.1s CPU per unauthenticated request, no cache).
        if css_ident_byte_round25(bytes[i]) {
            let end = css_ident_end_round20(bytes, i);
            if end > i {
                out.push_str(&css[i..end]);
                i = end;
                continue;
            }
        }
        // Quoted strings elsewhere (content: "...") pass through.
        if (bytes[i] == b'"' || bytes[i] == b'\'')
            && let Some((_, end)) = read_string(i)
        {
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }
        let ch_len = css[i..].chars().next().map_or(1, |ch| ch.len_utf8());
        out.push_str(&css[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Decoded CSS function name at the start of `rest`, if an
/// identifier (escapes allowed) is immediately followed by `(`.
fn css_function_name_at(rest: &str) -> Option<String> {
    let bytes = rest.as_bytes();
    // Round-20 E20-P2-1: shared escape-aware ident scan.
    let i = css_ident_end_round20(bytes, 0);
    if i == 0 || i >= bytes.len() || bytes[i] != b'(' {
        return None;
    }
    Some(css_decoded_keyword_round25(&rest[..i], 17))
}

/// End index (past ';') of an @import statement, ignoring ';'
/// inside quoted strings and parentheses.
fn css_import_stmt_end(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        // Round-23 (`round23_css_boundary_scan`): comments
        // are skipped whole -- a `(` or quote inside one
        // must not inflate depth / open a string.
        if let Some(end) = skip_css_comment_round23(rest, i) {
            i = end;
            continue;
        }
        // Round-24: url token atomic -- `/*`/`(`/`"` inside an
        // unquoted target must not swallow the rest of the sheet.
        if let Some(end) = skip_css_url_token_round24(rest, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            // Round-22 (`round22_css_escape_span`): escaped
            // `)`/`;`/`}` outside a string are content.
            // Round-25 (`round25_css_ident_linear`): a non-url
            // ident is consumed whole, once.
            b if css_ident_byte_round25(b) => {
                let end = css_ident_end_round20(bytes, i);
                i = if end > i { end } else { i + 1 };
                continue;
            }
            b'"' | b'\'' => {
                i = skip_css_string_round23(rest, i).0;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return i + 1,
            b'}' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    rest.len()
}

/// Round-19 E19-P2-1 (`round19_css_comment_decoy`): replace
/// `/* ... */` comments with a single space, string-aware
/// (a `/*` inside a quoted string is content, not a
/// comment). An unterminated comment runs to EOF, as in a
/// browser.
fn strip_css_comments_round19(stmt: &str) -> String {
    let bytes = stmt.as_bytes();
    let mut out = String::with_capacity(stmt.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // Round-24: url token copied verbatim -- a /* inside an
        // unquoted target is not a comment.
        if let Some(end) = skip_css_url_token_round24(stmt, i) {
            out.push_str(&stmt[i..end]);
            i = end;
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                let end = skip_css_string_round23(stmt, i).0;
                out.push_str(&stmt[i..end]);
                i = end;
            }
            // Round-25 (`round25_css_ident_linear`): copy a
            // non-url ident whole, once.
            b if css_ident_byte_round25(b) => {
                let end = css_ident_end_round20(bytes, i);
                let end = if end > i { end } else { i + 1 };
                out.push_str(&stmt[i..end]);
                i = end;
            }
            b'/' if skip_css_comment_round23(stmt, i).is_some() => {
                let end = skip_css_comment_round23(stmt, i).unwrap();
                out.push(' ');
                i = end;
            }
            _ => {
                let ch_len = stmt[i..].chars().next().map_or(1, |ch| ch.len_utf8());
                out.push_str(&stmt[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

/// First reference target inside a statement: `url(...)` content or
/// the first quoted string. The url keyword may be CSS-escaped
/// (`u\\72l(...)`), so every identifier start is tried.
/// Round-19 E19-P2-1: comments are stripped first -- a decoy
/// target inside `/* ... */` (`@import /*url(a.css)*/
/// url(https://evil.example/x.css);`) used to be extracted
/// and judged relative, keeping the whole statement while
/// the browser imported the external sheet.
fn extract_css_ref_target(stmt: &str) -> Option<String> {
    // Round-24 E24-P2-1 (`round24_css_url_token_atomic`): take
    // ONLY the first component value after the @import keyword
    // (string -> that string, url -> that target, anything else
    // -> None, whole statement dropped). The old whole-statement
    // url-first search let a supports()/in-string url(local)
    // decoy keep an external string-target import.
    let stmt_owned = strip_css_comments_round19(stmt);
    let stmt = stmt_owned.as_str();
    let bytes = stmt.as_bytes();
    let mut i = 0usize;
    if bytes.get(i) == Some(&b'@') {
        i += 1;
        i = css_ident_end_round20(bytes, i);
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' || bytes[i] == b'\'' {
        let quote = bytes[i];
        let (end, bad) = skip_css_string_round23(stmt, i);
        if bad {
            return Some(stmt[i + 1..end].to_string());
        }
        if end > i + 1 && bytes[end - 1] == quote {
            return Some(stmt[i + 1..end - 1].to_string());
        }
        return Some(stmt[i + 1..end].to_string());
    }
    if let Some((target, _)) = parse_css_url(stmt, i) {
        return Some(target);
    }
    None
}

/// Parses `url(...)` at `start` (keyword may contain CSS escapes and
/// comments/whitespace may separate keyword, paren, and target).
/// Returns (raw target, end index past `)`).
fn parse_css_url(css: &str, start: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let mut i = start;
    // Keyword: letters and escapes, decoded must equal "url".
    let kw_start = i;
    // Round-20 E20-P2-1: shared escape-aware ident scan.
    i = css_ident_end_round20(bytes, i);
    if css_decoded_keyword_round25(&css[kw_start..i], 3) != "url" {
        return None;
    }
    // Skip whitespace/comments, expect '('.
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if let Some(end) = skip_css_comment_round23(css, i) {
            if end >= css.len() && !css[i..].contains("*/") {
                return None;
            }
            i = end;
        } else {
            break;
        }
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let target;
    if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
        let quote = bytes[i];
        let (end, bad) = skip_css_string_round23(css, i);
        let content_end = if !bad && end > i + 1 && bytes[end - 1] == quote {
            end - 1
        } else {
            end
        };
        target = css[i + 1..content_end].to_string();
        i = end;
    } else {
        // Round-22 E22-P2-1 (`round22_css_escape_span`): an
        // unquoted target may contain escaped parens
        // (`url(local\).png)` is the relative file
        // `local).png`); only an unescaped `)` ends it.
        let content_start = i;
        while i < bytes.len() && bytes[i] != b')' {
            if bytes[i] == b'\\' {
                i += 1 + css[i + 1..].chars().next().map_or(0, |ch| ch.len_utf8());
            } else {
                i += css[i..].chars().next().map_or(1, |ch| ch.len_utf8());
            }
        }
        target = css[content_start..i].trim().to_string();
    }
    // Round-23 (`round23_css_boundary_scan`) + round-25
    // E25-P2-1 (`round25_css_url_trailing_depth`): trailing
    // scan is the shared depth-aware helper -- strings/comments
    // whole, nested modifier functions counted, end at the
    // `)` matching the url `(`.
    i = skip_css_url_trailing_round25(css, i);
    Some((target, i))
}

/// Serves one file from an installed theme (`/theme/{name}/{file}`).
/// Deliberately separate from `try_serve_static_file`: theme files are
/// small, change on re-upload, and must never be served from the immutable
/// hashed-asset cache (which is keyed by path and would go stale across
/// versions of the same theme name). Read fresh from disk every time with a
/// 1 h browser cache. Dotfiles (`.integrity.json`), `config.json`, and any
/// extension outside the serve allowlist are never served.
async fn try_serve_theme_file(
    themes_dir: &Path,
    rel_path: &str,
    is_head: bool,
    if_none_match: Option<&str>,
) -> Option<Response> {
    let (name, file) = rel_path.split_once('/')?;
    if validate_theme_name(name).is_err() || file.is_empty() {
        return None;
    }
    if file.split('/').any(|c| c.starts_with('.')) {
        return None;
    }
    let ext = file
        .rsplit('.')
        .next()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !THEME_SERVE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    // E7-P2-20: integrity-failed themes are not served at all
    // (inactive-but-intact themes still serve: assets are public
    // files, and only the active theme is linked from the portal).
    if !xboard_core::services::theme::verify_theme_integrity_cached_fast(themes_dir, name) {
        return None;
    }
    let file_path = safe_join_dist(&themes_dir.join(name), file)?;
    // R-M4: resolve symlinks and enforce containment on the CANONICAL path.
    // `safe_join_dist` is lexical only, and a symlink planted inside a theme
    // dir would otherwise be followed by `metadata`/`read` below and serve
    // arbitrary outside content under the requested name's MIME type. The
    // integrity hash also rejects symlinks now (theme.rs), so a planted link
    // fails integrity too — this is the serve-time backstop.
    let canonical_theme_dir = tokio::fs::canonicalize(themes_dir.join(name)).await.ok()?;
    let canonical_file = tokio::fs::canonicalize(&file_path).await.ok()?;
    if !canonical_file.starts_with(&canonical_theme_dir) {
        return None;
    }
    let meta = tokio::fs::metadata(&canonical_file).await.ok()?;
    // M52: theme assets are read whole into memory per request;
    // cap the size (fonts/images in a theme are far below this).
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return None;
    }
    // Round-8 E8-P2-6: ETag/304 so repeat asset loads skip the
    // body read entirely.
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // Round-27 (`round27_css_strip_version`): CSS ETag mixes
    // the stripping-logic version (see theme.rs).
    let etag = if ext == "css" {
        format!(
            "\"{:x}-{:x}-{}\"",
            meta.len(),
            mtime_nanos,
            xboard_core::services::theme::CSS_STRIP_VERSION_ROUND27
        )
    } else {
        format!("\"{:x}-{:x}\"", meta.len(), mtime_nanos)
    };
    if if_none_match.is_some_and(|v| v.trim() == etag || v.trim() == "*") {
        let mut res = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(v) = HeaderValue::from_str(&etag) {
            res.headers_mut().insert(ETAG, v);
        }
        res.headers_mut().insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=3600"),
        );
        return Some(res);
    }
    let bytes = if is_head {
        Vec::new()
    } else {
        let raw = tokio::fs::read(&canonical_file).await.ok()?;
        if ext == "css" {
            strip_external_css_imports(&raw)
        } else {
            raw
        }
    };
    let mut res = (StatusCode::OK, bytes).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static(mime_for_path(&file_path)),
    );
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=3600"),
    );
    if let Ok(v) = HeaderValue::from_str(&etag) {
        res.headers_mut().insert(ETAG, v);
    }
    // H07: theme SVG opened directly must not script this origin.
    res.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    res.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Some(res)
}

fn is_missing_hashed_asset(rel_path: &str) -> bool {
    let trimmed = rel_path.trim_start_matches('/');
    trimmed.starts_with("assets/")
}

/// Unified Axum fallback handler serving:
/// 1. JSON `404` for any unmatched `/api/*` route.
/// 2. `web-admin/dist` static assets & SPA `index.html` under dynamic `/{secure_path}` (constant-time checked).
/// 3. Installed theme assets under `/theme/{name}/…` (WS3, allowlisted extensions only).
/// 4. Dynamic short subscription route `GET /{subscribe_path}/{token}` (default `/s/{token}`).
/// 5. `web-user/dist` static assets & SPA `index.html` for `/` (with `safe_mode_enable` host check) and user routes.
pub async fn spa_fallback_handler(State(state): State<AppState>, req: Request) -> Response {
    let method = req.method().clone();
    let is_head = method == Method::HEAD;
    let raw_path = req.uri().path().to_string();

    if raw_path == "/api" || raw_path.starts_with("/api/") {
        return ApiError(AppError::NotFound("Not Found".to_string())).into_response();
    }

    if method != Method::GET && !is_head {
        return ApiError(AppError::NotFound("Not Found".to_string())).into_response();
    }

    let expected_secure_path = match state.admin.as_ref() {
        Some(admin_svc) => match admin_svc.resolve_secure_path().await {
            Ok(sp) => sp,
            Err(err) => return ApiError(err).into_response(),
        },
        None => "admin".to_string(),
    };

    let trimmed = raw_path.trim_start_matches('/');
    let (first_seg, admin_sub_path) = match trimmed.split_once('/') {
        Some((first, rest)) => (first, rest),
        None => (trimmed, ""),
    };

    let accept_encoding = req
        .headers()
        .get(ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    // Dynamic `/{secure_path}` Admin Console Hosting
    if !expected_secure_path.is_empty() && constant_time_eq_str(first_seg, &expected_secure_path) {
        if !admin_sub_path.is_empty() {
            if let Some(asset_res) = try_serve_static_file(
                &state.static_dirs.admin_dist,
                admin_sub_path,
                accept_encoding.as_deref(),
                is_head,
            )
            .await
            {
                return asset_res;
            }
            if is_missing_hashed_asset(admin_sub_path) {
                return ApiError(AppError::NotFound("Asset not found".to_string())).into_response();
            }
        }

        let admin_index = state.static_dirs.admin_dist.join("index.html");
        return match tokio::fs::read_to_string(&admin_index).await {
            Ok(raw_html) => {
                let rendered = render_admin_index_html(&raw_html, &expected_secure_path);
                // Tab title follows the site name, same rule as the
                // login-page brand strings: only the "Xboard" token is
                // swapped for app_name, the "Admin Console" suffix stays.
                // Best-effort: any failure resolves to "Xboard" inside
                // `resolve_app_name`, so the title stays "Xboard Admin
                // Console" rather than failing the page.
                let app_name = match state.admin.as_ref() {
                    Some(admin_svc) => admin_svc.resolve_app_name().await,
                    None => "Xboard".to_string(),
                };
                let admin_title = format!("{app_name} Admin Console");
                html_no_cache_response(replace_html_title(&rendered, &admin_title), is_head)
            }
            Err(_) => ApiError(AppError::NotFound("Not Found".to_string())).into_response(),
        };
    }

    // Theme assets (`/theme/{name}/theme.css`, `/theme/{name}/assets/…`) —
    // WS3 Phase 1. Serves only allowlisted extensions from installed themes;
    // anything else is a JSON 404, never the SPA shell.
    if first_seg == "theme" {
        let inm = req
            .headers()
            .get(IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if let Some(asset_res) = try_serve_theme_file(
            &state.static_dirs.themes_dir,
            admin_sub_path,
            is_head,
            inm.as_deref(),
        )
        .await
        {
            return asset_res;
        }
        return ApiError(AppError::NotFound("Theme asset not found".to_string())).into_response();
    }

    // Ticket image uploads (`/uploads/ticket/{random}.{ext}`) — read-only,
    // strict filename shape only; anything else is 404 so the upload
    // directory can never be traversed or used to serve other files.
    if first_seg == "uploads" {
        // `raw_path` is the full `/uploads/ticket/{random}.{ext}` URL;
        // the validator enforces that exact shape (no traversal).
        let Some(file) = xboard_core::services::ticket_image::ticket_image_url_filename(&raw_path)
        else {
            return ApiError(AppError::NotFound("Ticket image not found".to_string()))
                .into_response();
        };
        if let Some(mut res) = try_serve_static_file(
            &state.static_dirs.uploads_dir,
            file.as_str(),
            accept_encoding.as_deref(),
            is_head,
        )
        .await
        {
            // M53: ticket images are private user content — never let a
            // shared cache keep them; sandbox CSP stops SVG scripting.
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=86400"),
            );
            res.headers_mut().insert(
                CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; sandbox"),
            );
            return res;
        }
        return ApiError(AppError::NotFound("Ticket image not found".to_string())).into_response();
    }

    // Dynamic `/{subscribe_path}/{token}` Short Subscription Route (`routes/web.php` line 90)
    if let Some(client_svc) = state.client.as_ref() {
        let sub_path = match client_svc.resolve_subscribe_path().await {
            Ok(sp) => sp,
            Err(err) => return ApiError(err).into_response(),
        };
        let clean_trimmed = trimmed.trim_end_matches('/');
        if !sub_path.is_empty()
            && sub_path != "assets"
            && let Some(rest) = clean_trimmed.strip_prefix(&sub_path)
            && let Some(route_token) = rest.strip_prefix('/')
            && !route_token.is_empty()
            && !route_token.contains('/')
        {
            // Same real-IP resolution as the `ClientIp` extractor used by
            // the /api/v1|v2/client/subscribe handlers (CF-Connecting-IP >
            // XFF > peer; CF only from `CLOUDFLARE_TRUSTED_PROXIES`, R2-M1).
            let peer_ip = req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip());
            let real_ip = xboard_core::security::resolve_real_client_ip(
                peer_ip,
                req.headers()
                    .get("cf-connecting-ip")
                    .and_then(|v| v.to_str().ok()),
                req.headers()
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok()),
                req.headers().get("x-real-ip").and_then(|v| v.to_str().ok()),
                &state.trusted_proxies,
                &state.cloudflare_proxies,
                state.real_ip_resolve_enabled().await,
            );
            return handle_short_subscribe_request(
                &state,
                route_token,
                req.uri(),
                req.headers(),
                real_ip,
                peer_ip,
                is_head,
            )
            .await;
        }
    }

    // User Portal Hosting (`/` and SPA client routes)
    if !trimmed.is_empty() {
        if let Some(asset_res) = try_serve_static_file(
            &state.static_dirs.user_dist,
            trimmed,
            accept_encoding.as_deref(),
            is_head,
        )
        .await
        {
            return asset_res;
        }
        if is_missing_hashed_asset(trimmed) {
            return ApiError(AppError::NotFound("Asset not found".to_string())).into_response();
        }
    }

    // M09: safe_mode host binding applies to EVERY user-portal HTML route,
    // not just `/` (deep links like /login used to bypass it).
    if let Some(client_svc) = state.client.as_ref() {
        let host_hdr = req.headers().get(HOST).and_then(|v| v.to_str().ok());
        match client_svc.is_root_host_allowed(host_hdr).await {
            Ok(true) => {}
            Ok(false) => {
                return ApiError(AppError::Forbidden("Forbidden".to_string())).into_response();
            }
            Err(err) => return ApiError(err).into_response(),
        }
    }
    let user_index = state.static_dirs.user_dist.join("index.html");
    match tokio::fs::read_to_string(&user_index).await {
        Ok(raw_html) => {
            // Tab title follows the site name (`app_name` setting). Best-effort:
            // any failure resolves to "Xboard" inside `resolve_app_name`, so
            // the portal still serves.
            let app_name = match state.admin.as_ref() {
                Some(admin_svc) => admin_svc.resolve_app_name().await,
                None => "Xboard".to_string(),
            };
            // Inject the active theme (theme.css link + window.__XBOARD_THEME__).
            // Best-effort: any resolution failure serves
            // the plain built-in shell rather than failing the portal.
            let rendered = match state.admin.as_ref() {
                Some(admin_svc) => match admin_svc.resolve_active_theme_for_serving().await {
                    Ok(theme) => render_user_index_html(&raw_html, &theme),
                    Err(_) => raw_html,
                },
                None => raw_html,
            };
            html_no_cache_response(replace_html_title(&rendered, &app_name), is_head)
        }
        Err(_) => ApiError(AppError::NotFound("Not Found".to_string())).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    use uuid::Uuid;
    use xboard_core::auth::{AuthRepository, AuthService, AuthenticatedUser, JwtManager};
    use xboard_core::error::AppResult;
    use xboard_core::models::{Server, ServerMachine, ServerType};

    use super::*;
    use crate::build_router;

    struct DummyAuthRepo;

    impl AuthRepository for DummyAuthRepo {
        fn find_user_by_id(
            &self,
            _user_id: i64,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<AuthenticatedUser>>> + Send + '_>>
        {
            Box::pin(async { Ok(None) })
        }

        fn find_user_by_sanctum_hash(
            &self,
            _token_sha256_hex: &str,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<AuthenticatedUser>>> + Send + '_>>
        {
            Box::pin(async { Ok(None) })
        }

        fn find_server(
            &self,
            _node_id: &str,
            _node_type: Option<ServerType>,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<Server>>> + Send + '_>> {
            Box::pin(async { Ok(None) })
        }

        fn find_machine(
            &self,
            _machine_id: i64,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<ServerMachine>>> + Send + '_>> {
            Box::pin(async { Ok(None) })
        }

        fn find_machine_node(
            &self,
            _machine_id: i64,
            _node_id: i64,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<Server>>> + Send + '_>> {
            Box::pin(async { Ok(None) })
        }

        fn touch_machine_seen(
            &self,
            _machine_id: i64,
        ) -> Pin<Box<dyn Future<Output = AppResult<()>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }

        fn get_server_token(
            &self,
        ) -> Pin<Box<dyn Future<Output = AppResult<Option<String>>> + Send + '_>> {
            Box::pin(async { Ok(None) })
        }
    }

    #[test]
    fn safe_join_blocks_traversal_and_allows_nested_assets() {
        let root = Path::new("/tmp/dist");
        assert!(safe_join_dist(root, "../secret.txt").is_none());
        assert!(safe_join_dist(root, "assets/../../etc/passwd").is_none());
        assert!(safe_join_dist(root, "").is_none());
        assert_eq!(
            safe_join_dist(root, "assets/index-abc.js"),
            Some(root.join("assets").join("index-abc.js"))
        );
    }

    #[tokio::test]
    async fn serves_user_and_admin_spas_with_fallbacks_and_api_404() {
        let base_tmp = std::env::temp_dir().join(format!("xboard_spa_test_{}", Uuid::new_v4()));
        let user_dir = base_tmp.join("user");
        let admin_dir = base_tmp.join("admin");
        tokio::fs::create_dir_all(user_dir.join("assets"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(admin_dir.join("assets"))
            .await
            .unwrap();

        tokio::fs::write(
            user_dir.join("index.html"),
            "<!doctype html><html><head><title>User</title></head><body>USER_SPA</body></html>",
        )
        .await
        .unwrap();
        tokio::fs::write(user_dir.join("assets/app.js"), "console.log('user');")
            .await
            .unwrap();

        tokio::fs::write(
            admin_dir.join("index.html"),
            "<!doctype html><html><head><title>Admin</title></head><body>ADMIN_SPA</body></html>",
        )
        .await
        .unwrap();
        tokio::fs::write(admin_dir.join("assets/admin.js"), "console.log('admin');")
            .await
            .unwrap();

        let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
        let auth = AuthService::new(Arc::new(DummyAuthRepo), jwt);
        let state = AppState::from_auth_only(auth).with_static_dirs(&user_dir, &admin_dir);
        let app = build_router(state);

        // 1. User SPA root and deep client route fallback
        for uri in ["/", "/orders/TRADE_20261201"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body = String::from_utf8(to_bytes(res.into_body(), 65536).await.unwrap().to_vec())
                .unwrap();
            assert!(body.contains("USER_SPA"));
        }

        // 2. User hashed static JS asset
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/app.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );

        // 3. Admin SPA under `/admin` and nested `/admin/nodes/groups` injects `<base>` & runtime global
        for uri in ["/admin", "/admin/nodes/groups"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body = String::from_utf8(to_bytes(res.into_body(), 65536).await.unwrap().to_vec())
                .unwrap();
            assert!(body.contains("<base href=\"/admin/\" />"));
            assert!(body.contains("window.__XBOARD_SECURE_PATH__=\"admin\""));
            assert!(body.contains("ADMIN_SPA"));
        }

        // 4. Admin static JS asset under `/admin/assets/admin.js`
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/assets/admin.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let js_body =
            String::from_utf8(to_bytes(res.into_body(), 65536).await.unwrap().to_vec()).unwrap();
        assert_eq!(js_body, "console.log('admin');");

        // 5. Unknown `/api/*` endpoint must still return JSON 404 (not SPA HTML)
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v1/unknown-endpoint")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert_eq!(res.headers().get(CONTENT_TYPE).unwrap(), "application/json");

        let _ = tokio::fs::remove_dir_all(&base_tmp).await;
    }

    #[tokio::test]
    async fn serves_precompressed_siblings_with_content_encoding_and_vary() {
        let base_tmp = std::env::temp_dir().join(format!("xboard_spa_precomp_{}", Uuid::new_v4()));
        let user_dir = base_tmp.join("user");
        let admin_dir = base_tmp.join("admin");
        tokio::fs::create_dir_all(user_dir.join("assets"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(&admin_dir).await.unwrap();

        tokio::fs::write(user_dir.join("assets/bundle.js"), b"console.log('raw');")
            .await
            .unwrap();
        tokio::fs::write(user_dir.join("assets/bundle.js.gz"), b"FAKE_GZ_BYTES")
            .await
            .unwrap();
        tokio::fs::write(user_dir.join("assets/bundle.js.zst"), b"FAKE_ZST_BYTES")
            .await
            .unwrap();

        let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
        let auth = AuthService::new(Arc::new(DummyAuthRepo), jwt);
        let state = AppState::from_auth_only(auth).with_static_dirs(&user_dir, &admin_dir);
        let app = build_router(state);

        // 1. Client accepting gzip receives `.gz` directly without re-compression
        let gz_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .header(ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gz_res.status(), StatusCode::OK);
        assert_eq!(gz_res.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(
            gz_res.headers().get(CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert!(
            gz_res
                .headers()
                .get(VARY)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Accept-Encoding")
        );
        let gz_body = to_bytes(gz_res.into_body(), 4096).await.unwrap();
        assert_eq!(&gz_body[..], b"FAKE_GZ_BYTES");

        // 2. Client accepting zstd + gzip prefers `.zst`
        let zst_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .header(ACCEPT_ENCODING, "gzip, zstd")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(zst_res.headers().get(CONTENT_ENCODING).unwrap(), "zstd");
        let zst_body = to_bytes(zst_res.into_body(), 4096).await.unwrap();
        assert_eq!(&zst_body[..], b"FAKE_ZST_BYTES");

        // 3. Client rejecting gzip (`q=0`) receives raw JS
        let raw_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/assets/bundle.js")
                    .header(ACCEPT_ENCODING, "gzip;q=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(raw_res.headers().get(CONTENT_ENCODING).is_none());
        let raw_body = to_bytes(raw_res.into_body(), 4096).await.unwrap();
        assert_eq!(&raw_body[..], b"console.log('raw');");

        let _ = tokio::fs::remove_dir_all(&base_tmp).await;
    }

    #[test]
    fn replace_html_title_uses_app_name_and_escapes_it() {
        let raw = "<!doctype html><html><head><title>Xboard</title></head><body>APP</body></html>";
        assert_eq!(
            replace_html_title(raw, "Example Cloud"),
            "<!doctype html><html><head><title>Example Cloud</title></head><body>APP</body></html>"
        );

        // Blank name falls back to "Xboard"; surrounding whitespace is trimmed.
        assert!(replace_html_title(raw, "").contains("<title>Xboard</title>"));
        assert!(replace_html_title(raw, "   ").contains("<title>Xboard</title>"));
        assert!(replace_html_title(raw, "  My Panel  ").contains("<title>My Panel</title>"));

        // A hostile name cannot break out of the title element.
        let rendered = replace_html_title(raw, "A</title><script>alert(1)</script>");
        assert!(
            rendered
                .contains("<title>A&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt;</title>")
        );
        assert!(!rendered.contains("</title><script>alert(1)"));

        // No <title> at all: one is inserted after <head>.
        let no_title = "<!doctype html><html><head></head><body>APP</body></html>";
        assert_eq!(
            replace_html_title(no_title, "Example Cloud"),
            "<!doctype html><html><head><title>Example Cloud</title></head><body>APP</body></html>"
        );

        // No <head> and no <title>: document returned unchanged.
        let bare = "<html><body>APP</body></html>";
        assert_eq!(replace_html_title(bare, "Example Cloud"), bare);

        // P3-L2: <head> with attributes — the title goes after the
        // whole opening tag, not after a bare `<head>`.
        let attr_head = "<!doctype html><html><head lang=\"en\" data-x=\"y\"><meta charset=\"utf-8\"></head><body>APP</body></html>";
        assert_eq!(
            replace_html_title(attr_head, "Example Cloud"),
            "<!doctype html><html><head lang=\"en\" data-x=\"y\"><title>Example Cloud</title><meta charset=\"utf-8\"></head><body>APP</body></html>"
        );
        // A <head> inside a comment is not a tag: no insertion.
        let commented = "<!doctype html><html><!-- <head> --><body>APP</body></html>";
        assert_eq!(replace_html_title(commented, "Example Cloud"), commented);
        // `<header` is not `<head>`.
        let header_only = "<!doctype html><html><header></header><body>APP</body></html>";
        assert_eq!(
            replace_html_title(header_only, "Example Cloud"),
            header_only
        );
    }

    #[test]
    fn render_user_index_html_injects_theme_css_and_config_never_custom_html() {
        let theme = ThemeServeInfo {
            name: "Ocean".to_string(),
            config: serde_json::json!({
                "theme_color": "blue",
                "background_url": "https://x.example/bg.png",
                "custom_html": "<!-- support -->",
            }),
            css_version: Some("123-456".to_string()),
        };
        let raw = "<!doctype html><html><head><title>U</title></head><body>APP</body></html>";
        let rendered = render_user_index_html(raw, &theme);
        assert!(
            rendered
                .contains("<link rel=\"stylesheet\" href=\"/theme/Ocean/theme.css?v=123-456\" />")
        );
        assert!(rendered.contains("window.__XBOARD_THEME__="));
        assert!(rendered.contains("\"theme_color\":\"blue\""));
        assert!(
            !rendered.contains("<!-- support -->"),
            "custom_html must never be injected: {rendered}"
        );

        // A `</script>` inside a config value must not break out of the
        // injected script element.
        let hostile = ThemeServeInfo {
            name: "Ocean".to_string(),
            config: serde_json::json!({ "custom_html": "</script><script>alert(1)</script>" }),
            css_version: None,
        };
        let rendered = render_user_index_html(raw, &hostile);
        assert!(
            !rendered.contains("alert(1)"),
            "legacy custom_html key stripped: {rendered}"
        );

        // No CSS file -> no <link>, but the bootstrap script is still there.
        let no_css = ThemeServeInfo {
            name: "Xboard".to_string(),
            config: serde_json::json!({}),
            css_version: None,
        };
        let rendered = render_user_index_html(raw, &no_css);
        assert!(!rendered.contains("theme.css"));
        assert!(rendered.contains("window.__XBOARD_THEME__="));
    }

    #[tokio::test]
    async fn serves_theme_assets_and_blocks_dotfiles_and_scripts() {
        let base_tmp = std::env::temp_dir().join(format!("xboard_spa_theme_{}", Uuid::new_v4()));
        let user_dir = base_tmp.join("user");
        let admin_dir = base_tmp.join("admin");
        let themes_dir = base_tmp.join("themes").join("Ocean");
        tokio::fs::create_dir_all(user_dir.join("assets"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(&admin_dir).await.unwrap();
        tokio::fs::create_dir_all(themes_dir.join("assets"))
            .await
            .unwrap();

        tokio::fs::write(
            user_dir.join("index.html"),
            "<!doctype html><html><head><title>User</title></head><body>USER_SPA</body></html>",
        )
        .await
        .unwrap();
        tokio::fs::write(
            admin_dir.join("index.html"),
            "<!doctype html><html><head><title>Admin</title></head><body>ADMIN_SPA</body></html>",
        )
        .await
        .unwrap();
        tokio::fs::write(themes_dir.join("theme.css"), ":root{--brand:#2563eb;}")
            .await
            .unwrap();
        tokio::fs::write(themes_dir.join("assets/evil.svg"), "<svg onload=alert(1)>")
            .await
            .unwrap();
        tokio::fs::write(themes_dir.join("assets/logo.png"), b"\x89PNG")
            .await
            .unwrap();
        // Files that must never be served from a theme directory.
        tokio::fs::write(themes_dir.join("config.json"), "{\"name\":\"Ocean\"}")
            .await
            .unwrap();
        tokio::fs::write(themes_dir.join("evil.js"), "alert(1)")
            .await
            .unwrap();
        // E7-P2-20: serving requires a valid integrity manifest.
        xboard_core::services::theme::write_theme_integrity(&themes_dir).unwrap();

        let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
        let auth = AuthService::new(Arc::new(DummyAuthRepo), jwt);
        let state = AppState::from_auth_only(auth)
            .with_static_dirs(&user_dir, &admin_dir)
            .with_themes_dir(base_tmp.join("themes"));
        let app = build_router(state);

        // 1. theme.css is served as CSS with a 1h browser cache.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/theme/Ocean/theme.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(CONTENT_TYPE).unwrap(),
            "text/css; charset=utf-8"
        );
        assert_eq!(
            res.headers().get(CACHE_CONTROL).unwrap(),
            "public, max-age=3600"
        );

        // 2. Theme asset under assets/ is served.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/theme/Ocean/assets/logo.png")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get(CONTENT_TYPE).unwrap(), "image/png");

        // 2b. H07: theme SVG carries sandbox CSP + nosniff.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/theme/Ocean/assets/evil.svg")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get(CONTENT_SECURITY_POLICY).unwrap(),
            "default-src 'none'; sandbox"
        );
        assert_eq!(
            res.headers().get(X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );

        // 3. config.json, .integrity.json and .js are never served.
        for uri in [
            "/theme/Ocean/config.json",
            "/theme/Ocean/.integrity.json",
            "/theme/Ocean/evil.js",
            "/theme/../secret.txt",
            "/theme/Ocean/",
            "/theme/NoSuch/theme.css",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        let _ = tokio::fs::remove_dir_all(&base_tmp).await;
    }

    #[tokio::test]
    async fn theme_symlink_cannot_escape_theme_dir() {
        // R-M4: a symlink planted inside a theme dir pointing outside it
        // must never serve the target's content, even under an allowlisted
        // extension and requested name.
        let base_tmp =
            std::env::temp_dir().join(format!("xboard_spa_theme_symlink_{}", Uuid::new_v4()));
        let user_dir = base_tmp.join("user");
        let admin_dir = base_tmp.join("admin");
        let themes_dir = base_tmp.join("themes").join("Ocean");
        tokio::fs::create_dir_all(user_dir.join("assets"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(&admin_dir).await.unwrap();
        tokio::fs::create_dir_all(themes_dir.join("assets"))
            .await
            .unwrap();

        tokio::fs::write(
            user_dir.join("index.html"),
            "<!doctype html><html><head><title>User</title></head><body>USER_SPA</body></html>",
        )
        .await
        .unwrap();
        tokio::fs::write(
            admin_dir.join("index.html"),
            "<!doctype html><html><head><title>Admin</title></head><body>ADMIN_SPA</body></html>",
        )
        .await
        .unwrap();
        // A real file served normally, plus an outside secret file.
        tokio::fs::write(themes_dir.join("theme.css"), ":root{--brand:#2563eb;}")
            .await
            .unwrap();
        let outside = base_tmp.join("secret.txt");
        tokio::fs::write(&outside, b"SECRET-OUTSIDE-CONTENT")
            .await
            .unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, themes_dir.join("assets").join("logo.png"))
                .unwrap();
            std::os::unix::fs::symlink(&outside, themes_dir.join("evil.css")).unwrap();
        }

        let jwt = JwtManager::new("0123456789abcdef0123456789abcdef", 3600).unwrap();
        let auth = AuthService::new(Arc::new(DummyAuthRepo), jwt);
        let state = AppState::from_auth_only(auth)
            .with_static_dirs(&user_dir, &admin_dir)
            .with_themes_dir(base_tmp.join("themes"));
        let app = build_router(state);

        // Symlinked asset and symlinked css: 404, never the outside bytes.
        for uri in ["/theme/Ocean/assets/logo.png", "/theme/Ocean/evil.css"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
            let body = to_bytes(res.into_body(), 65536).await.unwrap();
            assert!(
                !body
                    .windows(b"SECRET-OUTSIDE-CONTENT".len())
                    .any(|w| w == b"SECRET-OUTSIDE-CONTENT"),
                "{uri} served outside content"
            );
        }

        // E7-P2-20: a symlink fails integrity for the whole theme,
        // so even the real theme file is not served.
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/theme/Ocean/theme.css")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let _ = tokio::fs::remove_dir_all(&base_tmp).await;
    }

    #[test]
    fn theme_css_external_imports_stripped() {
        let css =
            b"@import url(https://evil.example/x.css);\n@import 'local.css';\nbody{color:red}\n";
        let out = String::from_utf8(strip_external_css_imports(css)).unwrap();
        assert!(!out.contains("evil.example"), "{out}");
        assert!(out.contains("local.css"), "{out}");
        assert!(out.contains("body{color:red}"), "{out}");
    }

    #[test]
    fn theme_css_external_bypasses_stripped() {
        // R7/C2-M2 bypass corpus: multiline, tab, comment-separated,
        // escapes, url() beacons, font-face, image-set strings.
        let cases = [
            "@import\nurl(https://evil.example/a.css);",
            "@import url(\t//evil.example/b.css);",
            "@import/*x*/'//evil.example/c.css';",
            "@import url(https\\3a //evil.example/d.css);",
            "body{background:url(https://evil.example/beacon)}",
            "@font-face{src:url(https://evil.example/f.woff2)}",
            "a{cursor:url(//evil.example/c.cur),auto}",
            "div{background:image-set(\"https://evil.example/i.png\" 1x)}",
            "div{background:u\\72l(https://evil.example/e.png)}",
            // R3 P1-4 corpus: WHATWG tab-in-scheme, C0 prefix,
            // escaped image-set name, ../ traversal (plain,
            // percent-encoded, backslash), @import data: nesting,
            // escaped url keyword inside @import.
            "body{background:url(ht\ttps://evil.example/tab.png)}",
            "body{background:url(\u{1}https://evil.example/c0.png)}",
            "div{background:im\\61ge-set(\"https://evil.example/esc.png\" 1x)}",
            "body{background:url(../other-theme/secret.png)}",
            "body{background:url(%2e%2e%2fsecret.png)}",
            "body{background:url(..\\secret.png)}",
            "@import url(data:text/css;base64,aW1wb3J0);",
            "@import u\\72l(https://evil.example/esc-import.css);",
            // Round-19 E19-P2-1: comment decoy targets.
            "@import /*url(a.css)*/ url(https://evil.example/decoy1.css);",
            "@import /*'a.css'*/ 'https://evil.example/decoy2.css';",
            "@import /* url( local.css ) */ url(//evil.example/decoy3.css);",
            "div{background:image(\"https://evil.example/img.png\")}",
            // Round-20 E20-P2-1: @import keyword hex-escape
            // whitespace terminator, string target (first /
            // middle / six-digit escape; space/tab/LF/CR/FF/
            // CRLF terminators).
            "@\\69 mport 'https://evil.example/esc1.css';",
            "@i\\6d port \"//evil.example/esc2.css\";",
            "@\\000069 mport 'https://evil.example/esc3.css';",
            "@\\69\tmport 'https://evil.example/esc4.css';",
            "@\\69\nmport 'https://evil.example/esc5.css';",
            "@\\69\rmport 'https://evil.example/esc6.css';",
            "@\\69\u{c}mport 'https://evil.example/esc7.css';",
            "@\\69\r\nmport 'https://evil.example/esc8.css';",
            "@impor\\74 'https://evil.example/esc9.css';",
            // Round-21 E21-P2-1: substitution-indirect forms.
            // The string definition itself is inert content and
            // may stay; the image function must be neutralized
            // (asserted separately below, since --u's definition
            // legitimately contains the URL as a string).
        ];
        for css in cases {
            let out = strip_external_css(css);
            assert!(!out.contains("evil.example"), "{css} -> {out}");
        }
        // Relative + data: kept; content strings untouched.
        let keep = "body{background:url(./bg.png)} @font-face{src:url(data:font/woff2;base64,AA)} a::after{content:\"https://example.com\"}";
        let out = strip_external_css(keep);
        assert!(out.contains("./bg.png"), "{out}");
        assert!(out.contains("data:font/woff2"), "{out}");
        assert!(out.contains("https://example.com"), "{out}");
        // R3 P1-4: non-UTF8 CSS is stripped too, not passed through.
        let mut raw = b"body{background:url(https://evil.example/nonutf8.png)}/*".to_vec();
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(b"*/");
        let out = String::from_utf8(strip_external_css_imports(&raw)).unwrap();
        assert!(!out.contains("evil.example"), "{out}");
        // Relative refs inside the theme dir survive (incl. subdirs
        // and a filename merely containing dots).
        // Round-19: decoy comment + relative real target is
        // kept; a string containing comment markers is content.
        let keep_decoy = "@import /*url(https://evil.example/x.css)*/ 'local.css';";
        let out = strip_external_css(keep_decoy);
        assert!(out.contains("local.css"), "{out}");
        // Round-20 E20-P2-1 keep forms: escaped keyword with
        // a relative target, and the ordinary relative form,
        // both survive.
        for keep_esc in [
            "@\\69 mport 'local.css';",
            "@import 'local.css';",
            "@\\69 mport url(local.css);",
        ] {
            let out = strip_external_css(keep_esc);
            assert!(out.contains("local.css"), "{keep_esc} -> {out}");
        }
        // Round-21 E21-P2-1 (`round21_css_var_indirect`):
        // var/env/custom-function substitution inside an image
        // function neutralizes the whole function, in every
        // spelling (escaped name included).
        for css in [
            ":root{--u:\"https://evil.example/i.png\"} div{background:image-set(var(--u) 1x)}",
            "div{background:-webkit-image-set(var(--u) 1x)}",
            "div{background:image(var(--u))}",
            "div{background:cross-fade(var(--u) 50%, red)}",
            "div{background:image-set(env(--u) 1x)}",
            "@function --f() returns <string>{result:\"https://evil.example/i.png\"} div{background:image-set(--f() 1x)}",
            "div{background:image-set(v\\61r(--u) 1x)}",
            "div{background:image-set(var(--u,\"local.png\") 1x)}",
        ] {
            let out = strip_external_css(css);
            assert!(
                out.contains("url(data:,)")
                    && !out.contains("image-set(var")
                    && !out.contains("image(var")
                    && !out.contains("cross-fade(var")
                    && !out.contains("--f() 1x"),
                "{css} -> {out}"
            );
        }
        // Keep: ordinary relative image-set, and var() outside
        // any image function, survive untouched.
        for keep_var in [
            "div{background:image-set(\"local.png\" 1x)}",
            ":root{--c:red} div{color:var(--c)}",
            "div{background:linear-gradient(var(--c),red)}",
        ] {
            let out = strip_external_css(keep_var);
            assert_eq!(out, keep_var, "{keep_var} -> {out}");
        }
        // Round-22 E22-P2-1 (`round22_css_escape_span`):
        // escaped-paren decoy forms -- var-indirect, literal
        // string, definition-site, nested cross-fade, and
        // -webkit/image() spellings must all neutralize.
        for css in [
            ":root{--u:\"https://evil.example/i.png\"} div{background:image-set(url(local\\).png) 1x, var(--u) 2x)}",
            "div{background:image-set(url(local\\).png) 1x, \"https://evil.example/i.png\" 2x)}",
            ":root{--x:image-set(url(a\\).png) 1x, var(--u) 2x)} div{background:var(--x)}",
            "div{background:cross-fade(image-set(url(a\\).png) 1x, var(--u) 2x) 50%, red)}",
            "div{background:-webkit-image-set(url(a\\).png) 1x, var(--u) 2x)}",
            "div{background:image(url(a\\).png), var(--u))}",
            "div{background:image-set(url(a\\).png) 1x, attr(data-u) 2x)}",
        ] {
            let out = strip_external_css(css);
            assert!(
                !out.contains("var(--u) 2x")
                    && !out.contains("attr(data-u)")
                    && (out.contains("url(data:,)") || out.contains("\"data:,\""))
                    && !out.contains("evil.example/i.png\" 2x"),
                "{css} -> {out}"
            );
        }
        // Keep: single-option escaped-paren relative target
        // survives verbatim, in and out of image functions.
        for keep_esc_paren in [
            "div{background:image-set(url(local\\).png) 1x)}",
            "div{background:url(local\\).png)}",
            "@import url(local\\).css);",
        ] {
            let out = strip_external_css(keep_esc_paren);
            assert_eq!(out, keep_esc_paren, "{keep_esc_paren} -> {out}");
        }
        // Round-22 E22-P2-2: non-ASCII inside image functions
        // and escaped multi-byte chars must not panic; the
        // relative Chinese filename and the content string
        // survive, var(--图片) is neutralized.
        for keep_zh in [
            "div{background:image-set(url(图片.png) 1x)}",
            "div{background:image-set(\"图片.png\" 1x)}",
            "a{content:\"\\é\"}",
            "div{background:image-set(url(图片\\)x.png) 1x)}",
        ] {
            let out = strip_external_css(keep_zh);
            assert_eq!(out, keep_zh, "{keep_zh} -> {out}");
        }
        let out = strip_external_css("div{background:image-set(var(--图片) 1x)}");
        assert_eq!(out, "div{background:url(data:,)}", "{out}");
        // Round-21 compatibility cost, now in corpus so the
        // accepted trade-off cannot drift silently: gradient
        // colour var and resolution var inside an image
        // function are neutralized with the whole function.
        for css in [
            "div{background:image-set(linear-gradient(var(--c),red) 1x)}",
            "div{background:image-set(\"local.png\" var(--r))}",
        ] {
            let out = strip_external_css(css);
            assert_eq!(out, "div{background:url(data:,)}", "{css} -> {out}");
        }
        // Round-23 E23-P2-1 (`round23_css_boundary_scan`):
        // (1) comment inside @import carrying `(`/quote;
        // (2) url() trailing string/comment carrying `)`;
        // (3) bad-string (bare newline) swallowing the rest.
        for css in [
            "@import url(https://evil.example/a.css) /* (note */ ; div{background:url(https://evil.example/b.png)}",
            "@import url(https://evil.example/a.css) /* \" */ ; div{color:red}",
            "@import 'https://evil.example/a.css' /* ( */ ; div{color:red}",
            "div{background:url(https://evil.example/a.png \")\")}",
            "div{background:url(https://evil.example/a.png /* ) */)}",
            "a{content:\"unterminated\n} div{background:url(https://evil.example/b.png)}",
            "a{content:'bad\r} div{background:url(https://evil.example/b.png)}",
            "@import \"https://evil.example/a.css\n; div{background:url(https://evil.example/b.png)}",
            "div{background:image-set(if(style(--x:1): var(--u); else: \"local.png\") 1x)}",
            "div{background:image-set(inherit(--u) 1x)}",
        ] {
            let out = strip_external_css(css);
            assert!(!out.contains("evil.example"), "{css} -> {out}");
        }
        for keep23 in [
            "@import url(local.css) /* (note) */; div{background:url(local.png)}",
            "a{content:\"line\\\ncontinuation\"}",
            "div{background:url(\"local.png\")}",
            "div{background:url(local.png /* ) */)}",
        ] {
            let out = strip_external_css(keep23);
            assert_eq!(out, keep23, "{keep23} -> {out}");
        }
        // Round-24 E24-P2-1 (`round24_css_url_token_atomic`):
        // unquoted url token internals (/*, (, ") are atomic;
        // extract takes the first component value only.
        for css in [
            "@import url(local/*); div{background:url(https://evil.example/i.png)}",
            "@import url(local/*);div{background:url(https://evil.example/i.png)}/*x*/",
            "@import url(local(x); div{background:url(https://evil.example/i.png)}",
            "@import url(local\"x); div{background:url(https://evil.example/i.png)}",
            "@import \"https://evil.example/x.css\" supports(background: url(local.png));",
            "@import \"https://evil.example/x.css?url(local.png)\";",
            // Round-23 original LOCAL-decoy forms (corpus gap:
            // round-23 corpus used external-first shapes).
            "@import url(local.css) /* ( */; div{background:url(https://evil.example/i.png)}",
            "@import url(local.css) /* \" */; div{background:url(https://evil.example/i.png)}",
            "a{background:url(\"local.png\" \")\")} b{background:url(https://evil.example/i.png)}",
        ] {
            let out = strip_external_css(css);
            assert!(!out.contains("evil.example"), "{css} -> {out}");
        }
        // image-set var hidden behind url-token /* must
        // neutralize the whole function.
        let out = strip_external_css("div{background:image-set(url(local/*) 1x, var(--u) 2x)}");
        assert_eq!(out, "div{background:url(data:,)}", "{out}");
        for keep24 in [
            "@import url(local/*); div{background:url(local.png)}",
            "div{background:image-set(url(local/*) 1x, \"local.png\" 2x)}",
            "@import \"local.css\" supports(background:url(local.png));",
        ] {
            let out = strip_external_css(keep24);
            assert_eq!(out, keep24, "{keep24} -> {out}");
        }
        let keep2 = "a{background:url(assets/bg.png)} b{background:url(./a..b.png)}";
        let out = strip_external_css(keep2);
        assert!(out.contains("assets/bg.png"), "{out}");
        assert!(out.contains("./a..b.png"), "{out}");
        // Round-25 E25-P2-1 (`round25_css_url_trailing_depth`):
        // quoted url with a nested request modifier must not
        // truncate span/body/inner copy -- the external option
        // after it is neutralized (all three modifiers, string
        // and var options, cross-fade, nested image()).
        for css in [
            "div{background:image-set(url(\"local.png\" cross-origin(anonymous)) 1x, \"https://evil.example/i.png\" 2x)}",
            "div{background:image-set(url(\"local.png\" cross-origin(anonymous)) 2x, \"https://evil.example/i.png\" 1x)}",
            ":root{--u:\"https://evil.example/i.png\"} div{background:image-set(url(\"local.png\" cross-origin(anonymous)) 1x, var(--u) 2x)}",
            "div{background:image-set(url(\"local.png\" referrer-policy(no-referrer)) 1x, \"https://evil.example/i.png\" 2x)}",
            "div{background:image-set(url(\"local.png\" integrity(\"sha256-abc\")) 1x, \"https://evil.example/i.png\" 2x)}",
            "div{background:cross-fade(url(\"local.png\" cross-origin(anonymous)) 50%, var(--u) 50%)}",
            "div{background:image-set(image(url(\"local.png\" cross-origin(anonymous))) 1x, \"https://evil.example/i.png\" 2x)}",
        ] {
            let out = strip_external_css(css);
            assert!(
                !out.contains("evil.example/i.png\" 2x")
                    && !out.contains("evil.example/i.png\" 1x")
                    && !out.contains("var(--u)"),
                "{css} -> {out}"
            );
        }
        // Keep: local modifier + local options verbatim; plain
        // modifier url verbatim; @import with modifier local.
        for keep25 in [
            "div{background:image-set(url(\"local.png\" cross-origin(anonymous)) 1x, \"local2.png\" 2x)}",
            "div{background:url(\"local.png\" cross-origin(anonymous))}",
            "@import url(\"local.css\" cross-origin(anonymous)); div{background:url(local.png)}",
        ] {
            let out = strip_external_css(keep25);
            assert_eq!(out, keep25, "{keep25} -> {out}");
        }
        // External modifier url still neutralized whole.
        let out = strip_external_css(
            "div{background:url(\"https://evil.example/i.png\" cross-origin(anonymous))}",
        );
        assert_eq!(out, "div{background:url(data:,)}", "{out}");
    }

    #[test]
    fn round26_css_trailing_url_atomic() {
        // E26-P2-1: nested UNQUOTED url token inside a quoted
        // url's trailing segment is atomic; its /*, quote, [
        // or { must not over-extend the scan and keep the
        // following external rule verbatim. All auditor
        // shapes A-D/F/G + image-set + @import routes.
        for css in [
            "div{background:url(\"local.png\" foo(url(a/*)))} div{background:url(https://evil.example/i.png)} /*x*/",
            "div{background:url(\"local.png\" cross-origin(url(a/*)))} div{background:url(https://evil.example/i.png)}",
            "@import url(\"local.css\" foo(url(a/*))); div{background:url(https://evil.example/i.png)} /*x*/",
            "div{background:image-set(url(\"local.png\" foo(url(a/*))) 1x)} div{background:url(https://evil.example/i.png)} /*x*/",
            "div{background:url(\"local.png\" foo(url(a\")))} div{background:url(https://evil.example/i.png)} div{content:\"x\"}",
            "div{background:url(\"local.png\" foo(url(a[)))} div{background:url(https://evil.example/i.png)}",
            "div{background:url(\"local.png\" foo(url(a{)))} div{background:url(https://evil.example/i.png)}",
        ] {
            let out = strip_external_css(css);
            assert!(!out.contains("evil.example"), "{css} -> {out}");
        }
        // Keep shapes: nested QUOTED url in trailing, plain
        // modifiers, and a longer ident ending in url.
        for keep in [
            "div{background:url(\"local.png\" cross-origin(anonymous))}",
            "div{background:image-set(url(\"local.png\" cross-origin(anonymous)) 1x, \"local2.png\" 2x)}",
        ] {
            assert_eq!(strip_external_css(keep), keep, "{keep}");
        }
        // Deep nested quoted urls in trailing: iterative,
        // no stack overflow, external tail neutralized.
        let mut deep = String::from("div{background:url(\"local.png\" ");
        for _ in 0..10_000 {
            deep.push_str("foo(url(\"x.png\" ");
        }
        for _ in 0..10_000 {
            deep.push_str("))");
        }
        deep.push_str(")} div{background:url(https://evil.example/i.png)}");
        let out = strip_external_css(&deep);
        assert!(!out.contains("evil.example"), "deep nested kept external");
    }

    #[test]
    fn round25_css_long_ident_linear() {
        // E25-P2-2 (`round25_css_ident_linear`): a 100k-char
        // ident used to cost ~43s CPU (quadratic); whole-ident
        // skipping + capped keyword decode must keep every
        // scanner near-linear. Generous bound for slow CI --
        // still orders below the quadratic shape.
        let long = "a".repeat(100_000);
        let long_custom = format!("--{}", "b".repeat(100_000));
        for css in [
            format!("div{{background:{long}}}"),
            format!("@import url(local.css) {long}; div{{color:red}}"),
            format!("div{{background:image-set({long} 1x, \"local.png\" 2x)}}"),
            format!("div{{background:image-set({long_custom}(--u) 1x)}}"),
            format!(
                "div{{background:image-set(url(\"local.png\" {long}(x)) 1x, \"local2.png\" 2x)}}"
            ),
        ] {
            let start = std::time::Instant::now();
            let out = strip_external_css(&css);
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "long ident strip took {elapsed:?} (quadratic regression?)"
            );
            assert!(!out.is_empty());
        }
        // Escaped keywords still detected after the cap.
        let out = strip_external_css("@\\69 mport \"https://evil.example/x.css\";");
        assert!(!out.contains("evil.example"), "{out}");
        let out = strip_external_css("div{background:u\\72l(https://evil.example/i.png)}");
        assert!(!out.contains("evil.example"), "{out}");
        let out =
            strip_external_css("div{background:im\\61ge-set(\"https://evil.example/i.png\" 1x)}");
        assert!(!out.contains("evil.example"), "{out}");
    }

    #[test]
    fn inline_script_nonce_stamped() {
        let html = "<script>var a=1</script><script src=\"/x.js\"></script><script type=\"module\">b()</script>";
        let out = stamp_inline_script_nonce(html, "abc123");
        assert!(out.contains("<script nonce=\"abc123\">var a=1"), "{out}");
        assert!(out.contains("<script src=\"/x.js\">"), "{out}");
        assert!(out.contains("nonce=\"abc123\" type="), "{out}");
    }
}
