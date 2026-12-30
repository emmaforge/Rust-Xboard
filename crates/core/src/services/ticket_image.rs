//! Direct image attachments for support tickets (no image host).
//!
//! Two ways an image can appear in a ticket message:
//!
//! 1. **Uploaded** — the user picks a file in the ticket composer; the
//!    file is validated, compressed server-side and stored under
//!    `./data/uploads/ticket/` (see [`store_ticket_image`]). The message
//!    stores the relative `/uploads/ticket/<random>.<ext>` URLs in its
//!    `images` JSONB column.
//! 2. **Linked** — an image-host URL pasted into the message body. The
//!    body text is never rewritten; instead [`extract_allowed_image_links`]
//!    pulls out the image URLs that pass the same allowlist the Telegram
//!    Suite uses ([`image_url_allowed`]) and the frontend renders them as
//!    thumbnails next to the text.
//!
//! Storage safety rules (enforced here, not in the caller):
//! * only PNG / JPEG / GIF / WebP, checked by magic bytes, never by the
//!   client-supplied extension or MIME type;
//! * at most 5 MiB before compression;
//! * compression failures reject the upload — the original is never stored;
//! * stored filenames are random 32-hex names, so nothing user-supplied
//!   ever reaches the filesystem; serving only allows that exact shape
//!   (see the `/uploads/` branch of `spa_fallback_handler` in the API
//!   crate, which also adds `X-Content-Type-Options: nosniff`).

use std::io::Cursor;
use std::path::Path;
use std::sync::LazyLock;

use image::codecs::gif::GifDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{
    AnimationDecoder, DynamicImage, ExtendedColorType, GenericImageView, ImageEncoder, ImageFormat,
};
use regex::Regex;

use crate::error::{AppError, AppResult};
use crate::services::random_hex_32;
use crate::services::telegram_suite::self_service::image_url_allowed;
use crate::settings::SettingService;

/// Setting key for the global "allow ticket image uploads" switch.
/// Default `true`; read live on every upload (no restart needed).
pub const TICKET_IMAGE_UPLOAD_ENABLE_KEY: &str = "ticket_image_upload_enable";

/// Reads the global `ticket_image_upload_enable` switch live (default
/// `true`). Setting changes take effect on the next upload — no restart.
pub async fn ticket_image_upload_enabled(settings: &SettingService) -> AppResult<bool> {
    settings
        .get_bool(TICKET_IMAGE_UPLOAD_ENABLE_KEY, true)
        .await
}

/// Settings key holding the Telegram Suite image-host allowlist
/// (`telegram_suite_ticket_image_hosts`).
pub const TICKET_IMAGE_HOSTS_SETTING_KEY: &str = "telegram_suite_ticket_image_hosts";

/// Settings key for the Telegram Suite domain-allowlist switch
/// (`telegram_suite_ticket_image_hosts_enabled`, default true). When off,
/// the allowlist is skipped (any public image domain renders) while the
/// HTTPS / non-IP safety baseline in [`image_url_allowed`] still applies.
pub const TICKET_IMAGE_HOSTS_ENABLED_SETTING_KEY: &str =
    "telegram_suite_ticket_image_hosts_enabled";

/// Settings key for the ticket-image retention period in days
/// (`ticket_image_retention_days`, default 180). `0` disables the daily
/// cleanup entirely; values are clamped to
/// `0..=MAX_TICKET_IMAGE_RETENTION_DAYS`. Read live on every cleanup run,
/// so an admin change takes effect on the next run — no restart.
pub const TICKET_IMAGE_RETENTION_DAYS_KEY: &str = "ticket_image_retention_days";

/// Default retention for ticket images, in days.
pub const DEFAULT_TICKET_IMAGE_RETENTION_DAYS: i64 = 180;

/// Longest retention an admin can configure, in days (10 years).
pub const MAX_TICKET_IMAGE_RETENTION_DAYS: i64 = 3650;

/// Clamps a raw retention value to `0..=MAX_TICKET_IMAGE_RETENTION_DAYS`.
/// Negative values clamp to `0` (cleanup disabled).
pub fn clamp_retention_days(days: i64) -> i64 {
    days.clamp(0, MAX_TICKET_IMAGE_RETENTION_DAYS)
}

/// Reads the global `ticket_image_retention_days` setting live (default
/// 180 days). Setting changes take effect on the next cleanup run.
pub async fn ticket_image_retention_days(settings: &SettingService) -> AppResult<i64> {
    let days = settings
        .get_i64(
            TICKET_IMAGE_RETENTION_DAYS_KEY,
            DEFAULT_TICKET_IMAGE_RETENTION_DAYS,
        )
        .await?;
    Ok(clamp_retention_days(days))
}

/// Cutoff for the daily cleanup: tickets closed before this instant lose
/// their image files. Returns `None` when retention is `0` (cleanup
/// disabled) — the caller must then delete nothing.
pub fn retention_cutoff(
    days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let days = clamp_retention_days(days);
    if days == 0 {
        None
    } else {
        Some(now - chrono::Duration::days(days))
    }
}

/// Default on-disk root for ticket uploads (mirrors `THEMES_DIR`).
pub const DEFAULT_TICKET_UPLOADS_DIR: &str = "./data/uploads/ticket";

/// URL prefix under which ticket images are served (`/uploads/ticket/<name>`).
pub const TICKET_IMAGE_URL_PREFIX: &str = "/uploads/ticket/";

/// Hard cap on one uploaded file, checked **before** compression.
pub const TICKET_IMAGE_MAX_BYTES: usize = 5 * 1024 * 1024;

/// Long edge above this is scaled down proportionally before encoding.
pub const TICKET_IMAGE_MAX_EDGE: u32 = 1600;

/// JPEG re-encode quality (0–100).
pub const TICKET_IMAGE_JPEG_QUALITY: u8 = 80;

/// At most this many uploaded images may be attached to one message.
pub const MAX_IMAGES_PER_MESSAGE: usize = 5;

/// M53: pre-decode pixel caps (decompression-bomb defence). Checked from
/// the image header via `ImageReader::into_dimensions` BEFORE any full
/// decode, and enforced again through decoder `Limits`.
pub const TICKET_IMAGE_MAX_PIXELS: u64 = 25_000_000;
pub const TICKET_IMAGE_MAX_DIMENSION: u32 = 10_000;

/// M53: bounds concurrent decode/compress work; excess uploads queue
/// instead of saturating every async worker with CPU-bound decoding.
static COMPRESS_SEMAPHORE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Round-8 E8-P2-12: per-user daily upload quota (count + stored
/// bytes) and a post-re-encode size cap. Quota ledger is one
/// append-only file per owner per UTC day inside the uploads dir
/// (never served: serving requires the strict random-name shape).
pub const MAX_TICKET_IMAGE_UPLOADS_PER_DAY: usize = 50;
pub const MAX_TICKET_IMAGE_BYTES_PER_DAY: u64 = 100 * 1024 * 1024;
pub const MAX_STORED_TICKET_IMAGE_BYTES: usize = 8 * 1024 * 1024;
static QUOTA_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn quota_ledger_path(uploads_dir: &Path, owner_id: i64) -> std::path::PathBuf {
    let day = chrono::Utc::now().format("%Y%m%d");
    uploads_dir.join(format!(".quota-{owner_id}-{day}"))
}

/// Round-9 E9-P2-4 + round-10 E10-P2-2: settle a pre-compress
/// quota claim by the stored-vs-input byte difference, in the
/// SAME day-ledger the claim used (cross-midnight safe). Settle
/// lines carry an `s` prefix so a positive delta is not counted
/// as another upload. A settle that would push the day total
/// over the byte cap is rejected WITHOUT writing (caller refuses
/// the store); write failures are logged, never silent.
/// Returns whether the delta actually landed in the ledger
/// (E12观察: a failed settle write leaves the ledger holding the
/// input bytes, so a later cancel must refund that amount, not
/// the compressed size).
async fn settle_quota_delta(path: &Path, delta: i64) -> AppResult<bool> {
    if delta == 0 {
        return Ok(true);
    }
    let _guard = QUOTA_LOCK.lock().await;
    let existing = tokio::fs::read_to_string(path).await.unwrap_or_default();
    let (_, total) = parse_quota_ledger(&existing);
    if delta > 0 && total.saturating_add(delta as u64) > MAX_TICKET_IMAGE_BYTES_PER_DAY {
        return Err(AppError::business(
            429,
            429,
            "今日图片上传已达上限，请明日再试",
        ));
    }
    use tokio::io::AsyncWriteExt;
    let write = async {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        file.write_all(format!("s{delta}\n").as_bytes()).await
    };
    match write.await {
        Ok(()) => Ok(true),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "ticket image quota settle write failed");
            Ok(false)
        }
    }
}

/// Ledger parse: plain non-negative lines are claims (count +
/// bytes); `s<delta>` lines and legacy negative lines are settle
/// adjustments (bytes only, never counted as uploads);
/// `c<bytes>` lines cancel a claim outright (count - 1 and the
/// claim's bytes back, floored at zero -- round-11 E11-P2-1).
fn parse_quota_ledger(existing: &str) -> (usize, u64) {
    let mut count = 0usize;
    let mut total = 0u64;
    for line in existing.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('c') {
            if let Ok(n) = rest.parse::<u64>() {
                count = count.saturating_sub(1);
                total = total.saturating_sub(n);
            }
            continue;
        }
        let (is_settle, num) = match line.strip_prefix('s') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        if let Ok(n) = num.parse::<i64>() {
            if !is_settle && n >= 0 {
                count += 1;
            }
            total = if n >= 0 {
                total.saturating_add(n as u64)
            } else {
                total.saturating_sub(n.unsigned_abs())
            };
        }
    }
    (count, total)
}

/// Round-11 E11-P2-1: cancel a quota claim entirely -- both the
/// upload count and its bytes come back. Used when the upload
/// never stored (compress/store failure) and when settle rejects
/// over the byte cap, so a failed upload burns neither budget.
/// `bytes` is the amount the ledger currently holds for the claim
/// (input bytes before settle, stored bytes after).
async fn cancel_quota_claim(path: &Path, bytes: u64) {
    let _guard = QUOTA_LOCK.lock().await;
    use tokio::io::AsyncWriteExt;
    let write = async {
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        file.write_all(format!("c{bytes}\n").as_bytes()).await
    };
    if let Err(e) = write.await {
        tracing::warn!(error = %e, path = %path.display(), "ticket image quota cancel write failed");
    }
}

async fn check_and_record_quota(
    uploads_dir: &Path,
    owner_id: i64,
    stored_bytes: u64,
) -> AppResult<std::path::PathBuf> {
    let _guard = QUOTA_LOCK.lock().await;
    let path = quota_ledger_path(uploads_dir, owner_id);
    let existing = tokio::fs::read_to_string(&path).await.unwrap_or_default();
    let (count, total) = parse_quota_ledger(&existing);
    if count >= MAX_TICKET_IMAGE_UPLOADS_PER_DAY
        || total.saturating_add(stored_bytes) > MAX_TICKET_IMAGE_BYTES_PER_DAY
    {
        return Err(AppError::business(
            429,
            429,
            "今日图片上传已达上限，请明日再试",
        ));
    }
    use tokio::io::AsyncWriteExt;
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("图片配额记录失败: {e}")))?;
    file.write_all(format!("{stored_bytes}\n").as_bytes())
        .await
        .map_err(|e| AppError::Internal(anyhow::anyhow!("图片配额记录失败: {e}")))?;
    Ok(path)
}

/// Header-only dimension check (no pixel decode).
pub fn check_image_dimensions(bytes: &[u8]) -> AppResult<(u32, u32)> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| AppError::validation(format!("图片解码失败: {e}")))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| AppError::validation(format!("图片解码失败: {e}")))?;
    if w > TICKET_IMAGE_MAX_DIMENSION
        || h > TICKET_IMAGE_MAX_DIMENSION
        || u64::from(w) * u64::from(h) > TICKET_IMAGE_MAX_PIXELS
    {
        return Err(AppError::validation("图片尺寸过大"));
    }
    Ok((w, h))
}

/// At most this many linked (image-host) images are rendered per message.
pub const MAX_LINKED_IMAGES_PER_MESSAGE: usize = 10;

/// Image extensions the uploader accepts (lowercase, no dot).
pub const TICKET_IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp"];

// ---------------------------------------------------------------------------
// Format detection (magic bytes — never trust the extension or MIME type)
// ---------------------------------------------------------------------------

/// Returns `(extension, mime)` for a recognised image, else `None`.
pub fn detect_image_format(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        Some(("png", "image/png"))
    } else if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        Some(("jpeg", "image/jpeg"))
    } else if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        Some(("gif", "image/gif"))
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(("webp", "image/webp"))
    } else {
        None
    }
}

/// Validates size + magic bytes. Returns the detected extension on success.
pub fn validate_image_bytes(bytes: &[u8]) -> AppResult<&'static str> {
    if bytes.len() > TICKET_IMAGE_MAX_BYTES {
        return Err(AppError::validation("图片不能超过 5MB"));
    }
    if bytes.is_empty() {
        return Err(AppError::validation("图片文件为空"));
    }
    detect_image_format(bytes)
        .map(|(ext, _)| ext)
        .ok_or_else(|| AppError::validation("仅支持 PNG / JPEG / GIF / WebP 图片"))
}

// ---------------------------------------------------------------------------
// Compression
// ---------------------------------------------------------------------------

/// Number of frames in a GIF (only the first two are decoded — all we
/// need is "animated or not").
fn gif_frame_count(bytes: &[u8]) -> AppResult<usize> {
    let decoder = GifDecoder::new(Cursor::new(bytes))
        .map_err(|e| AppError::validation(format!("图片解码失败: {e}")))?;
    Ok(decoder.into_frames().take(2).count())
}

fn resize_if_needed(img: DynamicImage) -> DynamicImage {
    let (w, h) = img.dimensions();
    let long_edge = w.max(h);
    if long_edge <= TICKET_IMAGE_MAX_EDGE {
        return img;
    }
    let scale = TICKET_IMAGE_MAX_EDGE as f32 / long_edge as f32;
    let new_w = ((w as f32 * scale).round() as u32).max(1);
    let new_h = ((h as f32 * scale).round() as u32).max(1);
    DynamicImage::ImageRgba8(image::imageops::resize(
        &img,
        new_w,
        new_h,
        FilterType::Lanczos3,
    ))
}

/// Decodes, resizes (long edge > 1600px) and re-encodes the image.
/// Returns `(compressed_bytes, extension)`.
///
/// * No alpha channel → JPEG quality 80.
/// * Alpha channel → PNG (lossless, keeps transparency).
/// * Animated GIF (> 1 frame) → kept byte-for-byte: re-encoding would
///   destroy the animation, and GIFs are small already.
/// * Any decode/encode failure → `Err`: the caller must reject the
///   upload and never store the original.
pub fn compress_image(bytes: &[u8]) -> AppResult<(Vec<u8>, &'static str)> {
    let (ext, _) = detect_image_format(bytes)
        .ok_or_else(|| AppError::validation("仅支持 PNG / JPEG / GIF / WebP 图片"))?;
    check_image_dimensions(bytes)?;
    if ext == "gif" {
        let frames = gif_frame_count(bytes)?;
        if frames > 1 {
            return Ok((bytes.to_vec(), "gif"));
        }
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| AppError::validation(format!("图片解码失败: {e}")))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(TICKET_IMAGE_MAX_DIMENSION);
    limits.max_image_height = Some(TICKET_IMAGE_MAX_DIMENSION);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let img = reader
        .decode()
        .map_err(|e| AppError::validation(format!("图片解码失败: {e}")))?;
    let has_alpha = img.color().has_alpha();
    let img = resize_if_needed(img);
    if has_alpha {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .map_err(|e| AppError::validation(format!("图片编码失败: {e}")))?;
        Ok((out, "png"))
    } else {
        let rgb = img.to_rgb8();
        let mut out = Vec::new();
        let encoder = JpegEncoder::new_with_quality(&mut out, TICKET_IMAGE_JPEG_QUALITY);
        encoder
            .write_image(
                rgb.as_raw(),
                rgb.width(),
                rgb.height(),
                ExtendedColorType::Rgb8,
            )
            .map_err(|e| AppError::validation(format!("图片编码失败: {e}")))?;
        Ok((out, "jpeg"))
    }
}

// ---------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------

/// Validates + compresses one uploaded file and stores it under
/// `<uploads_dir>/<32-hex>.<ext>`. Returns `(relative_url, stored_bytes)`.
/// The URL is `/uploads/ticket/<name>`. Never stores the original bytes.
pub async fn store_ticket_image(uploads_dir: &Path, bytes: &[u8]) -> AppResult<(String, usize)> {
    store_ticket_image_owned(uploads_dir, bytes, None).await
}

/// Like [`store_ticket_image`], plus an owner sidecar (`<stem>.owner`)
/// recording the uploading user id for attachment-ownership checks (M53).
/// Decode/compress runs on a blocking thread behind a semaphore.
pub async fn store_ticket_image_owned(
    uploads_dir: &Path,
    bytes: &[u8],
    owner_id: Option<i64>,
) -> AppResult<(String, usize)> {
    validate_image_bytes(bytes)?;
    check_image_dimensions(bytes)?;
    // Round-9 E9-P2-4: claim quota BEFORE decode/compress so an
    // over-quota user cannot burn CPU with endless uploads. The
    // claim uses input bytes; settle adjusts to stored bytes.
    let mut quota_claim: Option<std::path::PathBuf> = None;
    if let Some(owner) = owner_id {
        tokio::fs::create_dir_all(uploads_dir)
            .await
            .map_err(|e| AppError::Internal(anyhow::anyhow!("无法创建上传目录: {e}")))?;
        quota_claim = Some(check_and_record_quota(uploads_dir, owner, bytes.len() as u64).await?);
    }
    // Round-10 E 观察 + round-11 E11-P2-1: a failed compress/store
    // cancels the claim (count and bytes) instead of burning the
    // day's quota.
    let refund_claim = |claim: &Option<std::path::PathBuf>, held_len: usize| {
        let claim = claim.clone();
        async move {
            if let Some(path) = claim {
                cancel_quota_claim(&path, held_len as u64).await;
            }
        }
    };
    let _permit = match COMPRESS_SEMAPHORE.acquire().await {
        Ok(p) => p,
        Err(_) => {
            refund_claim(&quota_claim, bytes.len()).await;
            return Err(AppError::validation("图片处理繁忙，请稍后重试"));
        }
    };
    let owned = bytes.to_vec();
    let compress_result = tokio::task::spawn_blocking(move || compress_image(&owned)).await;
    let (compressed, ext) = match compress_result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            refund_claim(&quota_claim, bytes.len()).await;
            return Err(e);
        }
        Err(e) => {
            refund_claim(&quota_claim, bytes.len()).await;
            return Err(AppError::Internal(anyhow::anyhow!("图片处理任务失败: {e}")));
        }
    };
    // Post-re-encode cap: a pathological image must not store
    // larger than the input cap class.
    if compressed.len() > MAX_STORED_TICKET_IMAGE_BYTES {
        refund_claim(&quota_claim, bytes.len()).await;
        return Err(AppError::validation("图片过大，请压缩后重试"));
    }
    let filename = format!("{}.{ext}", random_hex_32());
    if let Err(e) = tokio::fs::create_dir_all(uploads_dir).await {
        refund_claim(&quota_claim, bytes.len()).await;
        return Err(AppError::Internal(anyhow::anyhow!("无法创建上传目录: {e}")));
    }
    // Ledger-held bytes for this claim: input until settle lands.
    let mut held_len = bytes.len();
    if let Some(claim_path) = &quota_claim {
        match settle_quota_delta(claim_path, compressed.len() as i64 - bytes.len() as i64).await {
            Ok(true) => held_len = compressed.len(),
            Ok(false) => {}
            Err(e) => {
                // E11-P2-1: settle over the byte cap stores
                // nothing, so the claim cancels in full.
                refund_claim(&quota_claim, bytes.len()).await;
                return Err(e);
            }
        }
    }
    let path = uploads_dir.join(&filename);
    let stored_len = compressed.len();
    if let Err(e) = tokio::fs::write(&path, &compressed).await {
        refund_claim(&quota_claim, held_len).await;
        return Err(AppError::Internal(anyhow::anyhow!("图片保存失败: {e}")));
    }
    if let Some(owner) = owner_id {
        let stem = filename
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(&filename);
        let _ =
            tokio::fs::write(uploads_dir.join(format!("{stem}.owner")), owner.to_string()).await;
    }
    Ok((format!("{TICKET_IMAGE_URL_PREFIX}{filename}"), stored_len))
}

/// Strict shape of a stored ticket-image URL: the fixed prefix, a 32-hex
/// random name, and an allowlisted extension. Anything else (including
/// `..`, subdirectories or foreign hosts) is rejected.
pub fn ticket_image_url_filename(url: &str) -> Option<String> {
    let name = url.strip_prefix(TICKET_IMAGE_URL_PREFIX)?;
    if name.contains('/') || name.contains('\\') {
        return None;
    }
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.len() != 32
        || !stem.bytes().all(|b| b.is_ascii_hexdigit())
        || !TICKET_IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
    {
        return None;
    }
    Some(name.to_string())
}

/// Validates the image URLs a user attaches to a create/reply request:
/// at most [`MAX_IMAGES_PER_MESSAGE`], each in the strict stored shape,
/// each file actually present on disk. Attachment itself does not prove
/// ownership — the caller's ticket must still belong to the user (the
/// ticket transaction enforces that).
pub async fn validate_attached_urls(urls: &[String], uploads_dir: &Path) -> AppResult<()> {
    validate_attached_urls_owned(urls, uploads_dir, None, true).await
}

/// M53 ownership: when an owner sidecar exists, only that user (or an
/// admin) may attach the image. Legacy files without a sidecar are
/// allowed (pre-existing uploads) — new uploads always write one.
pub async fn validate_attached_urls_owned(
    urls: &[String],
    uploads_dir: &Path,
    owner_id: Option<i64>,
    is_admin: bool,
) -> AppResult<()> {
    if urls.len() > MAX_IMAGES_PER_MESSAGE {
        return Err(AppError::validation(format!(
            "一次最多上传 {MAX_IMAGES_PER_MESSAGE} 张图片"
        )));
    }
    // Round-11 E observation: two passes -- validate shape,
    // existence and ownership for ALL urls before refreshing any
    // mtime, so a batch that fails on a later image does not
    // keep the earlier ones alive past the orphan sweep.
    let mut names = Vec::with_capacity(urls.len());
    for url in urls {
        let Some(name) = ticket_image_url_filename(url) else {
            return Err(AppError::validation("图片链接无效"));
        };
        let exists = tokio::fs::try_exists(uploads_dir.join(&name))
            .await
            .unwrap_or(false);
        if !exists {
            return Err(AppError::validation("图片不存在或已被清理"));
        }
        if !is_admin {
            let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
            if let Ok(raw) =
                tokio::fs::read_to_string(uploads_dir.join(format!("{stem}.owner"))).await
            {
                let recorded: Option<i64> = raw.trim().parse().ok();
                if recorded.is_some() && recorded != owner_id {
                    return Err(AppError::validation("图片不存在或已被清理"));
                }
            }
        }
        names.push(name);
    }
    for name in &names {
        // Round-9 E9-P2-5 + round-10 E10-P2-3: attaching refreshes
        // mtime (orphan-sweep protection) ONLY after ownership
        // passes -- a non-owner probe must not keep another
        // user's unattached file alive.
        if let Ok(file) = std::fs::File::options()
            .write(true)
            .open(uploads_dir.join(name))
        {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
    }
    Ok(())
}

/// Best-effort deletion of the files behind `urls` (only the strict
/// stored shape is ever removed, so a crafted URL cannot delete
/// anything else). Returns how many files were actually removed.
/// Missing files are not an error — this is used by the daily cleanup
/// job and by any future ticket/message delete path. (Today there is no
/// ticket/message delete path anywhere in the codebase — tickets are
/// only closed — so the delete-path wiring is the daily job below plus
/// this helper, ready for any future delete endpoint.)
pub async fn delete_ticket_image_files(urls: &[String], uploads_dir: &Path) -> u64 {
    let mut removed = 0_u64;
    for url in urls {
        let Some(name) = ticket_image_url_filename(url) else {
            continue;
        };
        if let Some((stem, _)) = name.rsplit_once('.') {
            let _ = tokio::fs::remove_file(uploads_dir.join(format!("{stem}.owner"))).await;
        }
        match tokio::fs::remove_file(uploads_dir.join(&name)).await {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!(url = %url, error = %e, "failed to delete ticket image file");
            }
        }
    }
    removed
}

/// Daily cleanup: deletes the image files attached to tickets that have
/// been closed for a long time (`closed_before`, e.g. now − retention
/// days). Only files are deleted — ticket records and messages are untouched.
/// Returns how many files were removed.
///
/// Chunked (`LIMIT 500` per batch) so a large backlog cannot hold one
/// huge result set in memory. Callers should use
/// [`cleanup_old_closed_ticket_images_with_settings`], which reads the
/// retention from the `ticket_image_retention_days` setting; this function
/// is the raw primitive (cutoff supplied by the caller).
pub async fn cleanup_old_closed_ticket_images(
    db: &sqlx::PgPool,
    uploads_dir: &Path,
    closed_before: chrono::DateTime<chrono::Utc>,
) -> AppResult<u64> {
    let mut deleted: u64 = 0;
    let mut offset: i64 = 0;
    loop {
        let rows: Vec<(serde_json::Value,)> = sqlx::query_as(
            r#"
            SELECT m.images
            FROM v2_ticket_message m
            JOIN v2_ticket t ON t.id = m.ticket_id
            WHERE t.status = 1
              AND t.updated_at < $1
              AND m.images IS NOT NULL
              AND m.images <> '[]'::jsonb
            ORDER BY m.id ASC
            LIMIT 500 OFFSET $2
            "#,
        )
        .bind(closed_before)
        .bind(offset)
        .fetch_all(db)
        .await?;
        if rows.is_empty() {
            break;
        }
        offset += rows.len() as i64;
        for (images,) in rows {
            let urls: Vec<String> = serde_json::from_value(images).unwrap_or_default();
            deleted += delete_ticket_image_files(&urls, uploads_dir).await;
        }
    }
    Ok(deleted)
}

/// Daily cleanup driven by the `ticket_image_retention_days` setting
/// (default 180 days; `0` disables it). Reads the setting live on every
/// run, so an admin change takes effect on the next run without a restart.
/// Returns how many files were removed (`0` when disabled).
///
/// Wiring: call this from the jobs crate (`crates/jobs`) once a day
/// (04:00 Beijing, i.e. 20:00 UTC, same slot pattern as the other daily cleanups) with the
/// configured ticket uploads dir.
pub async fn cleanup_old_closed_ticket_images_with_settings(
    db: &sqlx::PgPool,
    uploads_dir: &Path,
    settings: &SettingService,
) -> AppResult<u64> {
    let days = ticket_image_retention_days(settings).await?;
    let mut removed = 0;
    if let Some(closed_before) = retention_cutoff(days, chrono::Utc::now()) {
        removed += cleanup_old_closed_ticket_images(db, uploads_dir, closed_before).await?;
    }
    // Round-8 E8-P2-12: orphan sweep (uploaded but never attached)
    // runs even when closed-ticket retention is disabled.
    removed += cleanup_orphan_ticket_images(db, uploads_dir, 30).await?;
    Ok(removed)
}

/// Deletes strict-shape image files older than `orphan_days` that
/// no ticket message references, plus their owner sidecars and
/// stale quota ledgers. Referenced names come from one DISTINCT
/// jsonb scan; the directory scan is capped per run.
pub async fn cleanup_orphan_ticket_images(
    db: &sqlx::PgPool,
    uploads_dir: &Path,
    orphan_days: i64,
) -> AppResult<u64> {
    // Round-9 E9-P2-5: collect old candidates first (bounded scan),
    // then ask the DB only about THOSE names in chunks -- the old
    // code loaded every referenced URL into memory unbounded. Each
    // chunk is re-checked right before deletion, closing the
    // attach-after-snapshot race.
    let cutoff = std::time::SystemTime::now()
        - std::time::Duration::from_secs((orphan_days.max(1) as u64) * 86400);
    let mut candidates: Vec<(String, bool)> = Vec::new();
    let Ok(mut entries) = tokio::fs::read_dir(uploads_dir).await else {
        return Ok(0);
    };
    let mut scanned = 0usize;
    while let Ok(Some(entry)) = entries.next_entry().await {
        scanned += 1;
        if scanned > 200_000 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let is_quota = name.starts_with(".quota-");
        let is_image =
            ticket_image_url_filename(&format!("{TICKET_IMAGE_URL_PREFIX}{name}")).is_some();
        if !is_quota && !is_image {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if meta.modified().map(|t| t >= cutoff).unwrap_or(true) {
            continue;
        }
        candidates.push((name, is_image));
    }
    let mut removed = 0u64;
    for chunk in candidates.chunks(1000) {
        let urls: Vec<String> = chunk
            .iter()
            .filter(|(_, is_image)| *is_image)
            .map(|(name, _)| format!("{TICKET_IMAGE_URL_PREFIX}{name}"))
            .collect();
        let referenced: std::collections::HashSet<String> = if urls.is_empty() {
            Default::default()
        } else {
            sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT jsonb_array_elements_text(images) FROM v2_ticket_message \
                 WHERE images IS NOT NULL AND images <> '[]'::jsonb \
                   AND images ?| $1",
            )
            .bind(&urls)
            .fetch_all(db)
            .await?
            .into_iter()
            .filter_map(|u| ticket_image_url_filename(&u))
            .collect()
        };
        for (name, is_image) in chunk {
            if *is_image && referenced.contains(name) {
                continue;
            }
            // Re-check mtime: an attach since the scan refreshed it.
            if let Ok(meta) = tokio::fs::metadata(uploads_dir.join(name)).await
                && meta.modified().map(|t| t >= cutoff).unwrap_or(true)
            {
                continue;
            }
            if tokio::fs::remove_file(uploads_dir.join(name)).await.is_ok() {
                removed += 1;
                if *is_image && let Some((stem, _)) = name.rsplit_once('.') {
                    let _ = tokio::fs::remove_file(uploads_dir.join(format!("{stem}.owner"))).await;
                }
            }
        }
    }
    Ok(removed)
}

/// Splits a `ticket_image_hosts` setting value the same way the Telegram
/// Suite does (whitespace / `,` / `;` separated, lowercased).
pub fn parse_image_hosts(raw: &str) -> Vec<String> {
    raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Linked image-host URLs inside a message body
// ---------------------------------------------------------------------------

/// Removes fenced code blocks (``` / ~~~) line-wise, then inline
/// `` `code` `` spans. Image links inside code must never render.
fn strip_code_spans(text: &str) -> String {
    static INLINE_CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"`[^`\n]+`").expect("inline code regex"));
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<(char, usize)> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some((ch, len)) = fence {
            let leading = trimmed.chars().take_while(|c| *c == ch).count();
            if leading >= len {
                fence = None;
            }
            continue;
        }
        let (fence_char, fence_len) = if trimmed.starts_with("```") {
            ('`', trimmed.chars().take_while(|c| *c == '`').count())
        } else if trimmed.starts_with("~~~") {
            ('~', trimmed.chars().take_while(|c| *c == '~').count())
        } else {
            out.push_str(line);
            continue;
        };
        fence = Some((fence_char, fence_len));
    }
    INLINE_CODE.replace_all(&out, "").into_owned()
}

static MD_IMAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\((https://[^)\s]+)\)").expect("md image regex"));
static IMG_TAG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<img\b[^>]*?\bsrc\s*=\s*["'](https://[^"']+)["']"#).expect("img tag regex")
});
static BBCODE_IMG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\[img\](https://[^\s\[]+)\[/img\]").expect("bbcode img regex")
});
static BARE_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https://[^\s<>"'\]\)]+"#).expect("bare url regex"));

/// Image extensions a bare link must end with (checked on the URL
/// *path*, so `?x=1.png` in the query string does not count).
fn bare_url_has_image_path(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let path = parsed.path().to_ascii_lowercase();
    TICKET_IMAGE_EXTENSIONS
        .iter()
        .any(|ext| path.ends_with(&format!(".{ext}")))
}

/// Extracts image-host URLs from a ticket message body that are safe to
/// render as images, in order of appearance, deduplicated, capped at
/// [`MAX_LINKED_IMAGES_PER_MESSAGE`].
///
/// Recognised forms (mirroring the original plugin's `mediaFromBody`):
/// Markdown `![](https://...)`, `<img src="https://...">`,
/// `[img]https://...[/img]`, and bare `https://....png|jpg|jpeg|gif|webp`
/// links. Every candidate must pass [`image_url_allowed`]: HTTPS, port
/// 443, not an IP/localhost always; the host allowlist (panel `app_url`
/// domain or one of `allowed_hosts`) only when `hosts_enabled` is true.
/// Code blocks and inline code are ignored. The body text itself is
/// never rewritten — callers render the returned URLs as thumbnails
/// next to the original text.
pub fn extract_allowed_image_links(
    body: &str,
    app_url: Option<&str>,
    allowed_hosts: &[String],
    hosts_enabled: bool,
) -> Vec<String> {
    let cleaned = strip_code_spans(body);
    let mut found: Vec<(usize, String)> = Vec::new();
    for caps in MD_IMAGE_RE.captures_iter(&cleaned) {
        if let Some(m) = caps.get(1) {
            found.push((m.start(), m.as_str().to_string()));
        }
    }
    for caps in IMG_TAG_RE.captures_iter(&cleaned) {
        if let Some(m) = caps.get(1) {
            found.push((m.start(), m.as_str().to_string()));
        }
    }
    for caps in BBCODE_IMG_RE.captures_iter(&cleaned) {
        if let Some(m) = caps.get(1) {
            found.push((m.start(), m.as_str().to_string()));
        }
    }
    for m in BARE_URL_RE.find_iter(&cleaned) {
        let mut candidate = m.as_str().trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if let Some(stripped) = candidate.strip_suffix([')', ']']) {
            candidate = stripped;
        }
        if bare_url_has_image_path(candidate) {
            found.push((m.start(), candidate.to_string()));
        }
    }
    found.sort_by_key(|(pos, _)| *pos);
    let mut out: Vec<String> = Vec::new();
    for (_, url) in found {
        if out.len() >= MAX_LINKED_IMAGES_PER_MESSAGE {
            break;
        }
        if out.contains(&url) {
            continue;
        }
        if image_url_allowed(&url, app_url, allowed_hosts, hosts_enabled) {
            out.push(url);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use image::{ImageBuffer, Rgb};

    use crate::settings::SettingStore;

    /// Same shape as the private alias in `crate::settings` (not exported).
    type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

    /// Minimal in-memory `SettingStore` for the retention-reader tests.
    #[derive(Default)]
    struct MapSettingStore {
        rows: Mutex<HashMap<String, Option<String>>>,
    }

    impl SettingStore for MapSettingStore {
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
            Box::pin(async move { Ok(self.rows.lock().unwrap().clone()) })
        }

        fn upsert_entries(
            &self,
            entries: &[(String, Option<String>)],
        ) -> BoxFuture<'_, AppResult<()>> {
            let owned = entries.to_vec();
            Box::pin(async move {
                let mut rows = self.rows.lock().unwrap();
                for (k, v) in owned {
                    rows.insert(k, v);
                }
                Ok(())
            })
        }

        fn delete_entry(&self, name: &str) -> BoxFuture<'_, AppResult<()>> {
            let key = name.to_ascii_lowercase();
            Box::pin(async move {
                self.rows.lock().unwrap().remove(&key);
                Ok(())
            })
        }
    }

    #[test]
    fn retention_days_clamped() {
        assert_eq!(clamp_retention_days(180), 180);
        assert_eq!(clamp_retention_days(0), 0);
        assert_eq!(clamp_retention_days(-5), 0);
        assert_eq!(clamp_retention_days(MAX_TICKET_IMAGE_RETENTION_DAYS), 3650);
        assert_eq!(clamp_retention_days(99_999), 3650);
    }

    #[test]
    fn retention_cutoff_disabled_at_zero() {
        let now = chrono::Utc::now();
        assert_eq!(retention_cutoff(0, now), None);
        assert_eq!(retention_cutoff(-30, now), None);
        let cutoff = retention_cutoff(180, now).expect("180 days is enabled");
        assert_eq!(cutoff, now - chrono::Duration::days(180));
    }

    #[tokio::test]
    async fn retention_days_read_from_settings() {
        let store = Arc::new(MapSettingStore::default());
        let settings = SettingService::with_store(store, std::time::Duration::from_secs(60));
        // Absent → default 180.
        assert_eq!(ticket_image_retention_days(&settings).await.unwrap(), 180);
        // A normal value is honoured.
        settings
            .set(TICKET_IMAGE_RETENTION_DAYS_KEY, serde_json::json!(90))
            .await
            .unwrap();
        assert_eq!(ticket_image_retention_days(&settings).await.unwrap(), 90);
        // 0 disables the cleanup.
        settings
            .set(TICKET_IMAGE_RETENTION_DAYS_KEY, serde_json::json!(0))
            .await
            .unwrap();
        assert_eq!(ticket_image_retention_days(&settings).await.unwrap(), 0);
        // Over the max clamps to 3650.
        settings
            .set(TICKET_IMAGE_RETENTION_DAYS_KEY, serde_json::json!(99_999))
            .await
            .unwrap();
        assert_eq!(ticket_image_retention_days(&settings).await.unwrap(), 3650);
        // Garbage falls back to the default.
        settings
            .set(TICKET_IMAGE_RETENTION_DAYS_KEY, serde_json::json!("abc"))
            .await
            .unwrap();
        assert_eq!(ticket_image_retention_days(&settings).await.unwrap(), 180);
    }

    /// Deterministic noisy RGB image (a solid colour would compress to
    /// almost nothing and prove nothing about the size target).
    fn noisy_image(w: u32, h: u32) -> DynamicImage {
        let mut state: u32 = 0x1234_5678;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state & 0xFF) as u8
        };
        let buf: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(w, h, |_, _| Rgb([next(), next(), next()]));
        DynamicImage::ImageRgb8(buf)
    }

    /// Screenshot-like fixture: mostly flat UI areas (highly
    /// compressible) plus one photographic patch of noise. Pure random
    /// noise is incompressible by construction (~1.8 MB as JPEG q80 at
    /// 1600x960) and proves nothing about real screenshots, so it is
    /// not used here.
    fn screenshot_like_image(w: u32, h: u32) -> DynamicImage {
        let mut state: u32 = 0x1234_5678;
        let mut rnd = |n: u32| -> u32 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state % n
        };
        let mut buf: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(w, h, |_, _| Rgb([232, 234, 238]));
        // Solid UI rectangles.
        for _ in 0..24 {
            let x0 = rnd(w * 3 / 4);
            let y0 = rnd(h * 3 / 4);
            let rw = 40 + rnd(300);
            let rh = 20 + rnd(120);
            let c = Rgb([rnd(256) as u8, rnd(256) as u8, rnd(256) as u8]);
            for y in y0..(y0 + rh).min(h) {
                for x in x0..(x0 + rw).min(w) {
                    buf.put_pixel(x, y, c);
                }
            }
        }
        // One photographic patch: noise, a third of the frame.
        let px0 = w / 3;
        let py0 = h / 3;
        let pw = w / 3;
        let ph = h / 3;
        for y in py0..(py0 + ph).min(h) {
            for x in px0..(px0 + pw).min(w) {
                buf.put_pixel(x, y, Rgb([rnd(256) as u8, rnd(256) as u8, rnd(256) as u8]));
            }
        }
        DynamicImage::ImageRgb8(buf)
    }

    fn png_bytes(img: &DynamicImage) -> Vec<u8> {
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn detect_magic_bytes() {
        assert_eq!(
            detect_image_format(b"\x89PNG\r\n\x1a\nxxxx"),
            Some(("png", "image/png"))
        );
        assert_eq!(
            detect_image_format(b"\xFF\xD8\xFF\xE0xxxx"),
            Some(("jpeg", "image/jpeg"))
        );
        assert_eq!(
            detect_image_format(b"GIF89axxxx"),
            Some(("gif", "image/gif"))
        );
        assert_eq!(
            detect_image_format(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some(("webp", "image/webp"))
        );
        assert_eq!(detect_image_format(b"not an image at all"), None);
        assert_eq!(detect_image_format(b""), None);
        // PNG magic truncated by one byte must not match.
        assert_eq!(detect_image_format(b"\x89PNG\r\n\x1a"), None);
    }

    #[test]
    fn validate_rejects_oversize_and_non_images() {
        assert!(validate_image_bytes(b"hello").is_err());
        let big = vec![0u8; TICKET_IMAGE_MAX_BYTES + 1];
        assert!(validate_image_bytes(&big).is_err());
        let png = png_bytes(&noisy_image(16, 16));
        assert_eq!(validate_image_bytes(&png).unwrap(), "png");
    }

    #[test]
    fn compress_large_screenshot_down_to_jpeg() {
        // 2000x1200 screenshot-like PNG ≈ a phone screenshot (1–3 MB class).
        let original = png_bytes(&screenshot_like_image(2000, 1200));
        assert!(
            original.len() > 1_000_000,
            "fixture too small: {}",
            original.len()
        );
        let (compressed, ext) = compress_image(&original).unwrap();
        assert_eq!(ext, "jpeg");
        let decoded = image::load_from_memory(&compressed).unwrap();
        assert_eq!(decoded.dimensions(), (1600, 960));
        assert!(
            compressed.len() < 600_000,
            "compressed too big: {}",
            compressed.len()
        );
        assert!(compressed.len() < original.len());
    }

    #[test]
    fn compress_small_image_keeps_dimensions() {
        let original = png_bytes(&noisy_image(800, 600));
        let (compressed, ext) = compress_image(&original).unwrap();
        assert_eq!(ext, "jpeg");
        assert_eq!(
            image::load_from_memory(&compressed).unwrap().dimensions(),
            (800, 600)
        );
    }

    #[test]
    fn compress_alpha_png_stays_png() {
        let buf: ImageBuffer<image::Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_fn(100, 100, |x, _| image::Rgba([x as u8, 100, 200, 128]));
        let img = DynamicImage::ImageRgba8(buf);
        let original = png_bytes(&img);
        let (compressed, ext) = compress_image(&original).unwrap();
        assert_eq!(ext, "png");
        let decoded = image::load_from_memory(&compressed).unwrap();
        assert!(decoded.color().has_alpha());
    }

    #[test]
    fn compress_corrupt_bytes_rejected() {
        // Valid PNG magic but garbage afterwards: decode must fail, and
        // the caller must never store the original.
        let mut bad = b"\x89PNG\r\n\x1a\n".to_vec();
        bad.extend_from_slice(b"garbagegarbagegarbage");
        assert!(compress_image(&bad).is_err());
    }

    #[test]
    fn url_filename_shape() {
        assert_eq!(
            ticket_image_url_filename("/uploads/ticket/0123456789abcdef0123456789abcdef.png"),
            Some("0123456789abcdef0123456789abcdef.png".to_string())
        );
        assert_eq!(ticket_image_url_filename("/uploads/ticket/short.png"), None);
        assert_eq!(
            ticket_image_url_filename("/uploads/ticket/0123456789abcdef0123456789abcdef.exe"),
            None
        );
        assert_eq!(
            ticket_image_url_filename("/uploads/ticket/../secret.png"),
            None
        );
        assert_eq!(
            ticket_image_url_filename(
                "https://evil.com/uploads/ticket/0123456789abcdef0123456789abcdef.png"
            ),
            None
        );
        assert_eq!(
            ticket_image_url_filename("/uploads/ticket/0123456789abcdef0123456789abcdef.PNG"),
            Some("0123456789abcdef0123456789abcdef.PNG".to_string())
        );
    }

    fn allowlist() -> (Option<&'static str>, Vec<String>) {
        (
            Some("https://panel.example.com"),
            vec!["img.example.com".to_string()],
        )
    }

    #[test]
    fn extract_four_legal_forms() {
        let (app_url, hosts) = allowlist();
        let body = "看图 ![](https://panel.example.com/a.png) 还有 \
            <img src=\"https://img.example.com/b.jpg\"> 以及 \
            [img]https://img.example.com/c.webp[/img] 最后 \
            https://panel.example.com/d.gif";
        let out = extract_allowed_image_links(body, app_url, &hosts, true);
        assert_eq!(
            out,
            vec![
                "https://panel.example.com/a.png",
                "https://img.example.com/b.jpg",
                "https://img.example.com/c.webp",
                "https://panel.example.com/d.gif",
            ]
        );
    }

    #[test]
    fn extract_rejects_false_positives() {
        let (app_url, hosts) = allowlist();
        // Normal web link: no image extension, not an explicit form.
        let out = extract_allowed_image_links(
            "看这个 https://panel.example.com/page.html 很重要",
            app_url,
            &hosts,
            true,
        );
        assert!(out.is_empty(), "{out:?}");
        // Image suffix only in the query string must not count.
        let out = extract_allowed_image_links(
            "链接 https://panel.example.com/page?x=1.png 看一下",
            app_url,
            &hosts,
            true,
        );
        assert!(out.is_empty(), "{out:?}");
        // Image link inside a fenced code block.
        let out = extract_allowed_image_links(
            "```\n![](https://panel.example.com/a.png)\n```\n正文",
            app_url,
            &hosts,
            true,
        );
        assert!(out.is_empty(), "{out:?}");
        // Image link inside inline code.
        let out = extract_allowed_image_links(
            "运行 `![](https://panel.example.com/a.png)` 试试",
            app_url,
            &hosts,
            true,
        );
        assert!(out.is_empty(), "{out:?}");
        // Off-whitelist domain, even with a real image path.
        let out = extract_allowed_image_links("图 https://evil.com/a.png", app_url, &hosts, true);
        assert!(out.is_empty(), "{out:?}");
        // HTTP (not HTTPS) and IP hosts are rejected by the allowlist.
        let out = extract_allowed_image_links(
            "图 http://panel.example.com/a.png 和 https://127.0.0.1/a.png",
            app_url,
            &hosts,
            true,
        );
        assert!(out.is_empty(), "{out:?}");
        // Bare URL with an image extension in the path but a query
        // string after it IS a real image link.
        let out = extract_allowed_image_links(
            "图 https://panel.example.com/a.png?size=large",
            app_url,
            &hosts,
            true,
        );
        assert_eq!(out, vec!["https://panel.example.com/a.png?size=large"]);
    }

    #[test]
    fn extract_allowlist_off_lifts_only_the_domain_check() {
        let (app_url, hosts) = allowlist();
        // Any public image domain renders when the allowlist is off.
        let out = extract_allowed_image_links(
            "图 https://evil.com/a.png 和 https://any-host.example/b.jpg",
            app_url,
            &hosts,
            false,
        );
        assert_eq!(
            out,
            vec!["https://evil.com/a.png", "https://any-host.example/b.jpg",]
        );
        // But HTTP, IP (incl. private) and localhost still do not render.
        let out = extract_allowed_image_links(
            "图 http://evil.com/a.png https://127.0.0.1/a.png https://192.168.1.10/a.png https://localhost/a.png",
            app_url,
            &hosts,
            false,
        );
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn quota_ledger_settle_not_counted() {
        // claim 100, settle +50 (stored bigger), claim 10, refund -10.
        let (count, total) = parse_quota_ledger("100\ns50\n10\ns-10\n");
        assert_eq!(count, 2);
        assert_eq!(total, 150);
        // Legacy negative settle lines still adjust bytes only.
        let (count, total) = parse_quota_ledger("100\n-30\n");
        assert_eq!(count, 1);
        assert_eq!(total, 70);
    }

    #[test]
    fn quota_ledger_cancel_refunds_count_and_bytes_round11() {
        // claim -> cancel returns both budgets to zero.
        let (count, total) = parse_quota_ledger("100\nc100\n");
        assert_eq!(count, 0);
        assert_eq!(total, 0);
        // Settle-then-cancel with stored bytes; floors at zero.
        let (count, total) = parse_quota_ledger("100\ns50\nc150\nc10\n");
        assert_eq!(count, 0);
        assert_eq!(total, 0);
        // A surviving claim is untouched by another's cancel.
        let (count, total) = parse_quota_ledger("100\n40\nc100\n");
        assert_eq!(count, 1);
        assert_eq!(total, 40);
    }

    #[test]
    fn extract_dedups_and_caps() {
        let (app_url, hosts) = allowlist();
        let body = (0..12)
            .map(|i| format!("https://panel.example.com/{i}.png"))
            .collect::<Vec<_>>()
            .join(" ")
            + " https://panel.example.com/0.png";
        let out = extract_allowed_image_links(&body, app_url, &hosts, true);
        assert_eq!(out.len(), MAX_LINKED_IMAGES_PER_MESSAGE);
        assert_eq!(out[0], "https://panel.example.com/0.png");
    }
}
