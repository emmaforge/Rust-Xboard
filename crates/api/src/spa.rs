use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, HOST, VARY,
    X_CONTENT_TYPE_OPTIONS,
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
    let file_path = safe_join_dist(base_dir, rel_path)?;
    let meta = tokio::fs::metadata(&file_path).await.ok()?;
    if !meta.is_file() {
        return None;
    }

    let is_immutable = rel_path.trim_start_matches('/').starts_with("assets/");

    // Prefer pre-compressed siblings (`.zst`, `.br`, `.gz`) when client accepts them so
    // `CompressionLayer` skips redundant per-request compression on static frontend bundles.
    let mut chosen_path = file_path.clone();
    let mut chosen_encoding: Option<&'static str> = None;
    for (enc, ext) in [("zstd", ".zst"), ("br", ".br"), ("gzip", ".gz")] {
        if accepts_encoding(accept_encoding, enc) {
            let candidate = with_appended_extension(&file_path, ext);
            if let Ok(c_meta) = tokio::fs::metadata(&candidate).await
                && c_meta.is_file()
            {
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
    let json_literal = serde_json::to_string(clean_sp).unwrap_or_else(|_| "\"admin\"".to_string());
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

fn html_no_cache_response(body: String, is_head: bool) -> Response {
    let payload = if is_head { String::new() } else { body };
    let mut res = (StatusCode::OK, payload).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    res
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

/// Injects the active theme into `web-user/dist/index.html` at serve time
/// (same technique as `render_admin_index_html`): a `<link>` to the theme's
/// `theme.css` (cache-busted by mtime+size) plus `window.__XBOARD_THEME__`
/// (name + merged config), and the admin-set `custom_html` before `</body>`.
///
/// `custom_html` is raw admin-controlled HTML/JS by design (inherited from
/// the original Xboard manifest) — see the trust note in
/// `crates/core/src/services/theme.rs`. It comes only from the stored,
/// schema-filtered config, never from theme files.
///
/// R-L16 — escalation, spelled out: admin and user SPAs share one origin
/// and auth tokens live in `localStorage` (`xboard_admin_auth`,
/// `xboard_user_auth`), which is origin-scoped, not path-scoped. A
/// `custom_html` script running on the user portal can therefore read the
/// admin token and exfiltrate it — theme → admin-token theft → full admin.
/// The global CSP allows `script-src 'self' 'unsafe-inline'`, so it is no
/// backstop for this channel. Installing a theme or pasting `custom_html`
/// must be treated with the same care as handing out an admin password.
/// Whether `custom_html` stays at all is an open decision (WS3 keep-or-
/// remove); this code does not remove it unilaterally.
pub fn render_user_index_html(raw_html: &str, theme: &ThemeServeInfo) -> String {
    let mut head_snippet = String::new();
    if let Some(css_version) = &theme.css_version {
        head_snippet.push_str(&format!(
            "<link rel=\"stylesheet\" href=\"/theme/{}/theme.css?v={}\" />",
            escape_html_attr(&theme.name),
            escape_html_attr(css_version)
        ));
    }
    let theme_json = serde_json::json!({ "name": theme.name, "config": theme.config });
    head_snippet.push_str(&format!(
        "<script>window.__XBOARD_THEME__={};</script>",
        json_literal_for_script(&theme_json)
    ));

    let mut out = if let Some(idx) = raw_html.find("<head>") {
        let insert_pos = idx + "<head>".len();
        let mut out = String::with_capacity(raw_html.len() + head_snippet.len());
        out.push_str(&raw_html[..insert_pos]);
        out.push_str(&head_snippet);
        out.push_str(&raw_html[insert_pos..]);
        out
    } else {
        format!("{head_snippet}{raw_html}")
    };

    if let Some(custom_html) = &theme.custom_html
        && !custom_html.trim().is_empty()
    {
        if let Some(idx) = out.rfind("</body>") {
            out.insert_str(idx, custom_html);
        } else {
            out.push_str(custom_html);
        }
    }
    out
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
    if !meta.is_file() {
        return None;
    }
    let bytes = if is_head {
        Vec::new()
    } else {
        tokio::fs::read(&canonical_file).await.ok()?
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
        if let Some(asset_res) =
            try_serve_theme_file(&state.static_dirs.themes_dir, admin_sub_path, is_head).await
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
            // Random filenames are content-addressed in practice: once
            // stored, a name never changes content, so the response is
            // immutable.
            res.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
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

    // `safe_mode_enable` Host Check on User Portal Root `GET /` (`routes/web.php` lines 23–30)
    if trimmed.is_empty()
        && let Some(client_svc) = state.client.as_ref()
    {
        let host_hdr = req.headers().get(HOST).and_then(|v| v.to_str().ok());
        match client_svc.is_root_host_allowed(host_hdr).await {
            Ok(true) => {}
            Ok(false) => {
                return ApiError(AppError::Forbidden("Forbidden".to_string())).into_response();
            }
            Err(err) => return ApiError(err).into_response(),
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
            // WS3: inject the active theme (theme.css link + window.__XBOARD_THEME__
            // + admin-set custom_html). Best-effort: any resolution failure serves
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
    fn render_user_index_html_injects_theme_css_config_and_custom_html() {
        let theme = ThemeServeInfo {
            name: "Ocean".to_string(),
            config: serde_json::json!({
                "theme_color": "blue",
                "background_url": "https://x.example/bg.png",
                "custom_html": "<!-- support -->",
            }),
            css_version: Some("123-456".to_string()),
            custom_html: Some("<!-- support -->".to_string()),
        };
        let raw = "<!doctype html><html><head><title>U</title></head><body>APP</body></html>";
        let rendered = render_user_index_html(raw, &theme);
        assert!(
            rendered
                .contains("<link rel=\"stylesheet\" href=\"/theme/Ocean/theme.css?v=123-456\" />")
        );
        assert!(rendered.contains("window.__XBOARD_THEME__="));
        assert!(rendered.contains("\"theme_color\":\"blue\""));
        assert!(rendered.contains("<!-- support --></body>"));

        // A `</script>` inside a config value must not break out of the
        // injected script element.
        let hostile = ThemeServeInfo {
            name: "Ocean".to_string(),
            config: serde_json::json!({ "custom_html": "</script><script>alert(1)</script>" }),
            css_version: None,
            custom_html: None,
        };
        let rendered = render_user_index_html(raw, &hostile);
        assert!(!rendered.contains("</script><script>alert(1)"));
        assert!(rendered.contains("\\u003c/script\\u003e"));

        // No CSS file -> no <link>, but the bootstrap script is still there.
        let no_css = ThemeServeInfo {
            name: "Xboard".to_string(),
            config: serde_json::json!({}),
            css_version: None,
            custom_html: None,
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
        tokio::fs::write(themes_dir.join("assets/logo.png"), b"\x89PNG")
            .await
            .unwrap();
        // Files that must never be served from a theme directory.
        tokio::fs::write(themes_dir.join("config.json"), "{\"name\":\"Ocean\"}")
            .await
            .unwrap();
        tokio::fs::write(themes_dir.join(".integrity.json"), "{}")
            .await
            .unwrap();
        tokio::fs::write(themes_dir.join("evil.js"), "alert(1)")
            .await
            .unwrap();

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

        // The real theme file still serves.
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

        let _ = tokio::fs::remove_dir_all(&base_tmp).await;
    }
}
