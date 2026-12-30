use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use std::time::Duration;

use lettre::message::{Mailbox, MultiPart, SinglePart, header::ContentType};
use lettre::transport::smtp::PoolConfig;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::{error, warn};

use crate::error::AppResult;
use crate::models::MailTemplate;
use crate::redis_pool::RuntimeRedisCache;
use crate::security::{ensure_safe_outbound_host, is_forbidden_ssrf_ip};
use crate::services::cache_keys;
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Outgoing email dispatch request (`App\Services\MailService::sendEmail`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMailRequest {
    pub email: String,
    pub subject: String,
    pub template_name: String,
    pub template_vars: HashMap<String, String>,
}

/// Cached or DB-fetched custom email template data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomMailTemplate {
    pub subject: String,
    pub content: String,
}

/// Persistence & template cache store for `MailService`.
pub trait MailStore: Send + Sync {
    fn get_custom_template(
        &self,
        template_name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>>;

    fn record_mail_log<'a>(
        &'a self,
        email: &'a str,
        subject: &'a str,
        template_name: &'a str,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>>;

    /// Evicts a template from local L1 and optional L2 Redis caches after admin edits.
    fn invalidate_template(&self, _template_name: &str) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

/// Production PostgreSQL + L1 `moka` + optional L2 Redis store for `MailService`.
pub struct PgRedisMailStore {
    db: PgPool,
    redis: RuntimeRedisCache,
    local_cache: Cache<String, Option<CustomMailTemplate>>,
}

impl PgRedisMailStore {
    pub fn new(db: PgPool, redis: RuntimeRedisCache) -> Self {
        let local_cache = Cache::builder()
            .max_capacity(128)
            .time_to_live(Duration::from_secs(30))
            .build();
        Self {
            db,
            redis,
            local_cache,
        }
    }
}

impl MailStore for PgRedisMailStore {
    fn get_custom_template(
        &self,
        template_name: &str,
    ) -> BoxFuture<'_, AppResult<Option<CustomMailTemplate>>> {
        let name = template_name.to_string();
        Box::pin(async move {
            // L1: Short process-local memory cache (30s TTL)
            if let Some(hit) = self.local_cache.get(&name).await {
                return Ok(hit);
            }

            // L2: Optional shared Redis cache (skipped automatically when disabled or in fallback)
            let cache_key = cache_keys::mail_template(&name);
            if let Some(cached) = self.redis.get_string(&cache_key).await {
                if cached == "none" {
                    self.local_cache.insert(name, None).await;
                    return Ok(None);
                }
                if let Ok(parsed) = serde_json::from_str::<CustomMailTemplate>(&cached) {
                    self.local_cache.insert(name, Some(parsed.clone())).await;
                    return Ok(Some(parsed));
                }
            }

            // L3: PostgreSQL source of truth
            let row: Option<MailTemplate> =
                sqlx::query_as("SELECT * FROM v2_mail_templates WHERE name = $1")
                    .bind(&name)
                    .fetch_optional(&self.db)
                    .await?;

            match row {
                Some(tpl) => {
                    let custom = CustomMailTemplate {
                        subject: tpl.subject,
                        content: tpl.content,
                    };
                    self.local_cache.insert(name, Some(custom.clone())).await;
                    if let Ok(json) = serde_json::to_string(&custom) {
                        self.redis.set_string(&cache_key, &json, 3600).await;
                    }
                    Ok(Some(custom))
                }
                None => {
                    self.local_cache.insert(name, None).await;
                    // L38: short negative cache so a newly-created template appears fast.
                    self.redis.set_string(&cache_key, "none", 60).await;
                    Ok(None)
                }
            }
        })
    }

    fn invalidate_template(&self, template_name: &str) -> BoxFuture<'_, ()> {
        let name = template_name.to_string();
        Box::pin(async move {
            self.local_cache.invalidate(&name).await;
            self.redis.del(&cache_keys::mail_template(&name)).await;
        })
    }

    fn record_mail_log<'a>(
        &'a self,
        email: &'a str,
        subject: &'a str,
        template_name: &'a str,
        error: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<()>> {
        Box::pin(async move {
            sqlx::query(
                r#"
                INSERT INTO v2_mail_log (email, subject, template_name, error, created_at, updated_at)
                VALUES ($1, $2, $3, $4, NOW(), NOW())
                "#,
            )
            .bind(email)
            .bind(subject)
            .bind(template_name)
            .bind(error)
            .execute(&self.db)
            .await?;
            Ok(())
        })
    }
}

/// Pluggable SMTP delivery backend (`LettreSmtpTransport` in production, memory recorder in tests).
pub trait MailTransport: Send + Sync {
    fn send_html<'a>(
        &'a self,
        to_email: &'a str,
        subject: &'a str,
        html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SmtpTransportKey {
    host: String,
    port: u16,
    encryption: String,
    username: String,
    password: String,
    allow_insecure: bool,
}

/// Dynamic pooled SMTP transport powered by `lettre` + `rustls`, reading live SMTP settings from
/// `SettingService` and reusing a pooled `AsyncSmtpTransport` until configuration changes.
pub struct LettreMailTransport {
    settings: SettingService,
    cached: tokio::sync::RwLock<Option<(SmtpTransportKey, AsyncSmtpTransport<Tokio1Executor>)>>,
}

impl LettreMailTransport {
    pub fn new(settings: SettingService) -> Self {
        Self {
            settings,
            cached: tokio::sync::RwLock::new(None),
        }
    }

    fn build_pooled_transport(
        key: &SmtpTransportKey,
    ) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
        // L26: Strictly require TLS or STARTTLS unless `email_encryption == "none"` AND `ALLOW_INSECURE_SMTP=true`
        let mut builder = match key.encryption.as_str() {
            "ssl" | "smtps" | "" => AsyncSmtpTransport::<Tokio1Executor>::relay(&key.host)
                .map_err(|_| "SMTP TLS relay configuration error".to_string())?
                .port(key.port),
            // Laravel/original semantics: "tls" = STARTTLS (587), "ssl" = implicit (465).
            "tls" | "starttls" => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&key.host)
                .map_err(|_| "SMTP STARTTLS relay configuration error".to_string())?
                .port(key.port),
            "none" if key.allow_insecure => {
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&key.host).port(key.port)
            }
            _ => {
                return Err(
                    "Plain unencrypted SMTP is disabled; configure TLS or STARTTLS".to_string(),
                );
            }
        };

        if !key.username.is_empty() {
            builder =
                builder.credentials(Credentials::new(key.username.clone(), key.password.clone()));
        }

        let pool_cfg = PoolConfig::new()
            .max_size(8)
            .idle_timeout(Duration::from_secs(60));
        Ok(builder
            .pool_config(pool_cfg)
            .timeout(Some(Duration::from_secs(15)))
            .build())
    }

    async fn get_or_build_transport(
        &self,
        key: SmtpTransportKey,
    ) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
        {
            let guard = self.cached.read().await;
            if let Some((cached_key, cached_transport)) = guard.as_ref()
                && *cached_key == key
            {
                return Ok(cached_transport.clone());
            }
        }

        let mut guard = self.cached.write().await;
        if let Some((cached_key, cached_transport)) = guard.as_ref()
            && *cached_key == key
        {
            return Ok(cached_transport.clone());
        }

        let transport = Self::build_pooled_transport(&key)?;
        *guard = Some((key, transport.clone()));
        Ok(transport)
    }
}

impl MailTransport for LettreMailTransport {
    fn send_html<'a>(
        &'a self,
        to_email: &'a str,
        subject: &'a str,
        html_body: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let host = self
                .settings
                .get_string("email_host", "")
                .await
                .map_err(|e| e.to_string())?;
            let trimmed_host = host.trim();
            if trimmed_host.is_empty() {
                warn!(recipient = %mask_email_for_log(to_email), "SMTP email_host is not configured; skipping network send");
                return Err("SMTP email_host is not configured".to_string());
            }

            let allow_insecure_smtp = std::env::var("ALLOW_INSECURE_SMTP")
                .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
                .unwrap_or(false);

            // H10: Block private/loopback/metadata SMTP host literals unless explicitly allowed in dev
            if !allow_insecure_smtp {
                let lower_host = trimmed_host.to_ascii_lowercase();
                if lower_host == "localhost"
                    || lower_host.ends_with(".local")
                    || lower_host.ends_with(".internal")
                    || trimmed_host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(is_forbidden_ssrf_ip)
                {
                    return Err("SMTP host points to a restricted internal address".to_string());
                }
            }

            let port = self
                .settings
                .get_i64("email_port", 465)
                .await
                .map_err(|e| e.to_string())?;
            // L38: invalid port is a config error, not a silent 465.
            let port_u16 = u16::try_from(port)
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("Invalid SMTP port: {port}"))?;

            // R-L7: a hostname resolving to a private IP must fail too —
            // resolve and check, same posture as getBotInfo's
            // `ensure_safe_outbound_url`. The literal check above stays:
            // it rejects before DNS and covers the `.local`/`.internal`
            // suffixes the resolver would not. Residual: lettre
            // re-resolves at connect and exposes no peer address, so no
            // post-connect check exists for SMTP (see
            // `ensure_safe_outbound_host`).
            if !allow_insecure_smtp {
                ensure_safe_outbound_host(trimmed_host, port_u16, true)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            let encryption = self
                .settings
                .get_string("email_encryption", "tls")
                .await
                .map_err(|e| e.to_string())?;
            let username = self
                .settings
                .get_string("email_username", "")
                .await
                .map_err(|e| e.to_string())?;
            let password = self
                .settings
                .get_string("email_password", "")
                .await
                .map_err(|e| e.to_string())?;
            let from_addr = self
                .settings
                .get_string("email_from_address", &username)
                .await
                .map_err(|e| e.to_string())?;
            let app_name = self
                .settings
                .get_string("app_name", "XBoard")
                .await
                .map_err(|e| e.to_string())?;

            let from_mailbox = Mailbox::new(
                Some(app_name),
                from_addr
                    .parse()
                    .map_err(|_| "Invalid SMTP sender address".to_string())?,
            );
            let to_mailbox: Mailbox = to_email
                .parse()
                .map_err(|_| "Invalid recipient email address".to_string())?;

            // L38: multipart/alternative with a plain-text part derived
            // from the HTML (tag-stripped) for text-only clients/filters.
            let text_body = html_to_plain_text(html_body);
            let message = Message::builder()
                .from(from_mailbox)
                .to(to_mailbox)
                .subject(subject.replace(['\r', '\n'], " "))
                .multipart(
                    MultiPart::alternative()
                        .singlepart(
                            SinglePart::builder()
                                .header(ContentType::TEXT_PLAIN)
                                .body(text_body),
                        )
                        .singlepart(
                            SinglePart::builder()
                                .header(ContentType::TEXT_HTML)
                                .body(html_body.to_string()),
                        ),
                )
                .map_err(|_| "Failed to construct email message".to_string())?;

            let key = SmtpTransportKey {
                host: trimmed_host.to_string(),
                port: port_u16,
                encryption: encryption.trim().to_ascii_lowercase(),
                username,
                password,
                allow_insecure: allow_insecure_smtp,
            };
            let mailer = self.get_or_build_transport(key).await?;
            // M51: lettre re-resolves at connect and exposes no peer
            // address, so true pinning is impossible here. Re-check
            // resolution immediately before send to shrink the
            // rebinding window (residual recorded in the batch report).
            if !allow_insecure_smtp {
                ensure_safe_outbound_host(trimmed_host, port_u16, true)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            mailer
                .send(message)
                .await
                .map(|_| ())
                .map_err(|_| "SMTP delivery error".to_string())
        })
    }
}

/// Crude HTML -> plain text for the text/plain alternative part.
pub fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Escapes HTML special characters (`e()` in Laravel Blade).
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#039;"),
            other => out.push(other),
        }
    }
    out
}

/// Renders `{{key}}` and `{{key|default}}` placeholders (`MailService::renderPlaceholders`).
pub fn render_placeholders(template: &str, vars: &HashMap<String, String>) -> String {
    if template.is_empty() {
        return String::new();
    }
    let mut result = String::with_capacity(template.len());
    let mut rest = template;

    while let Some(start) = rest.find("{{") {
        result.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find("}}") else {
            result.push_str(&rest[start..]);
            return result;
        };

        let inner = after_open[..end].trim();
        // Also support Blade-style `{{$name}}` by stripping an optional leading `$`
        let inner_clean = inner.strip_prefix('$').unwrap_or(inner);
        let (key, fallback) = match inner_clean.split_once('|') {
            Some((k, def)) => (k.trim(), Some(def.trim())),
            None => (inner_clean.trim(), None),
        };

        match vars.get(key).filter(|v| !v.is_empty()) {
            Some(val) => result.push_str(val),
            None => match fallback {
                Some(def) => result.push_str(def),
                None => {
                    result.push_str("{{");
                    result.push_str(&after_open[..end]);
                    result.push_str("}}");
                }
            },
        }

        rest = &after_open[end + 2..];
    }
    result.push_str(rest);
    result
}

/// Renders built-in default HTML templates aligned with `resources/views/mail/default/*.blade.php`.
fn render_default_template(template_name: &str, safe_vars: &HashMap<String, String>) -> String {
    let name = safe_vars
        .get("name")
        .map(String::as_str)
        .unwrap_or("XBoard");
    let url = safe_vars.get("url").map(String::as_str).unwrap_or("#");

    match template_name {
        "verify" => {
            let code = safe_vars.get("code").map(String::as_str).unwrap_or("");
            format!(
                r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="UTF-8"><title>邮箱验证码</title></head><body style="margin:0;padding:40px 20px;background:#f4f4f5;font-family:sans-serif;"><div style="max-width:560px;margin:0 auto;"><div style="text-align:center;padding-bottom:24px;font-size:20px;font-weight:700;color:#18181b;">{name}</div><div style="background:#ffffff;border-radius:12px;border:1px solid #e4e4e7;padding:40px;"><h2 style="margin:0 0 8px;color:#18181b;">邮箱验证码</h2><p style="color:#52525b;line-height:1.6;">请使用以下验证码完成验证，有效期 5 分钟。如非本人操作，请忽略此邮件。</p><div style="text-align:center;margin:28px 0;"><span style="display:inline-block;background:#f4f4f5;border:1px solid #e4e4e7;border-radius:8px;padding:16px 40px;font-size:32px;font-weight:700;letter-spacing:6px;color:#18181b;font-family:monospace;">{code}</span></div></div><div style="text-align:center;padding-top:24px;font-size:12px;color:#a1a1aa;"><a href="{url}" style="color:#a1a1aa;text-decoration:none;">{url}</a></div></div></body></html>"#
            )
        }
        "mailLogin" => {
            let link = safe_vars.get("link").map(String::as_str).unwrap_or("#");
            format!(
                r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="UTF-8"><title>邮箱登录</title></head><body style="margin:0;padding:40px 20px;background:#f4f4f5;font-family:sans-serif;"><div style="max-width:560px;margin:0 auto;"><div style="text-align:center;padding-bottom:24px;font-size:20px;font-weight:700;color:#18181b;">{name}</div><div style="background:#ffffff;border-radius:12px;border:1px solid #e4e4e7;padding:40px;"><h2 style="margin:0 0 8px;color:#18181b;">登录确认</h2><p style="color:#52525b;line-height:1.7;">点击下方按钮登录到 {name}，链接有效期 5 分钟。如非本人操作，请忽略此邮件。</p><div style="text-align:center;margin:28px 0;"><a href="{link}" style="display:inline-block;background:#18181b;color:#ffffff;font-size:14px;font-weight:600;text-decoration:none;padding:14px 36px;border-radius:8px;">确认登录</a></div><p style="font-size:13px;color:#71717a;word-break:break-all;">{link}</p></div><div style="text-align:center;padding-top:24px;font-size:12px;color:#a1a1aa;"><a href="{url}" style="color:#a1a1aa;text-decoration:none;">{url}</a></div></div></body></html>"#
            )
        }
        "remindExpire" => {
            format!(
                r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="UTF-8"><title>服务到期提醒</title></head><body style="margin:0;padding:40px 20px;background:#f4f4f5;font-family:sans-serif;"><div style="max-width:560px;margin:0 auto;background:#ffffff;border-radius:12px;border:1px solid #e4e4e7;padding:40px;"><h2 style="margin:0 0 16px;color:#18181b;">{name} - 服务到期提醒</h2><p style="color:#52525b;line-height:1.7;">尊敬的用户您好！您的服务即将在 24 小时内到期，如需继续使用请及时续费。</p><div style="margin-top:24px;"><a href="{url}" style="color:#18181b;">返回 {name}</a></div></div></body></html>"#
            )
        }
        "remindTraffic" => {
            format!(
                r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="UTF-8"><title>流量使用提醒</title></head><body style="margin:0;padding:40px 20px;background:#f4f4f5;font-family:sans-serif;"><div style="max-width:560px;margin:0 auto;background:#ffffff;border-radius:12px;border:1px solid #e4e4e7;padding:40px;"><h2 style="margin:0 0 16px;color:#18181b;">{name} - 流量使用提醒</h2><p style="color:#52525b;line-height:1.7;">尊敬的用户您好！您的流量使用已达到 80%，请注意流量使用情况。</p><div style="margin-top:24px;"><a href="{url}" style="color:#18181b;">返回 {name}</a></div></div></body></html>"#
            )
        }
        _ => {
            let content = safe_vars.get("content").map(String::as_str).unwrap_or("");
            format!(
                r#"<!DOCTYPE html><html lang="zh-CN"><head><meta charset="UTF-8"><title>{name}</title></head><body style="margin:0;padding:40px 20px;background:#f4f4f5;font-family:sans-serif;"><div style="max-width:560px;margin:0 auto;background:#ffffff;border-radius:12px;border:1px solid #e4e4e7;padding:40px;"><h2 style="margin:0 0 16px;color:#18181b;">{name}</h2><div style="color:#52525b;line-height:1.7;">{content}</div></div></body></html>"#
            )
        }
    }
}

/// Email rendering, DB template override, SMTP dispatch, and `v2_mail_log` audit service.
#[derive(Clone)]
pub struct MailService {
    store: Arc<dyn MailStore>,
    transport: Arc<dyn MailTransport>,
}

impl MailService {
    pub fn new(store: Arc<dyn MailStore>, transport: Arc<dyn MailTransport>) -> Self {
        Self { store, transport }
    }

    pub fn from_pg_redis(db: PgPool, redis: RuntimeRedisCache, settings: SettingService) -> Self {
        Self {
            store: Arc::new(PgRedisMailStore::new(db, redis)),
            transport: Arc::new(LettreMailTransport::new(settings)),
        }
    }

    pub async fn invalidate_template(&self, template_name: &str) {
        self.store.invalidate_template(template_name).await;
    }

    /// Renders template variables safely, sends HTML mail, and logs result
    /// to `v2_mail_log`. Returns `Ok(Some(err))` on transport failure —
    /// callers MUST check it (only `Ok(None)` means delivered).
    pub async fn send_email(&self, req: SendMailRequest) -> AppResult<Option<String>> {
        let mut safe_vars = HashMap::with_capacity(req.template_vars.len());
        for (k, v) in &req.template_vars {
            // `content` is the admin-authored HTML body channel (mass
            // mail, Telegram Suite security/reminder mails): escaping it
            // would show raw markup as visible code in the inbox. Every
            // other variable is escaped.
            if k == "content" {
                safe_vars.insert(k.clone(), v.clone());
            } else {
                safe_vars.insert(k.clone(), escape_html(v));
            }
        }

        let (final_subject, html_body, logged_tpl_name) =
            match self.store.get_custom_template(&req.template_name).await? {
                Some(custom) => {
                    // L38: subject is a header, not HTML — render with RAW
                    // vars (no &amp; entities) and strip CR/LF.
                    let rendered_subj = render_placeholders(&custom.subject, &req.template_vars)
                        .replace(['\r', '\n'], " ");
                    let subj = if rendered_subj.trim().is_empty() {
                        req.subject.clone()
                    } else {
                        rendered_subj
                    };
                    let body = render_placeholders(&custom.content, &safe_vars);
                    (subj, body, format!("db:{}", req.template_name))
                }
                None => {
                    let body = render_default_template(&req.template_name, &safe_vars);
                    (
                        req.subject.clone(),
                        body,
                        format!("mail.default.{}", req.template_name),
                    )
                }
            };

        let send_err = match self
            .transport
            .send_html(&req.email, &final_subject, &html_body)
            .await
        {
            Ok(()) => None,
            Err(err_msg) => {
                error!(recipient = %mask_email_for_log(&req.email), template = %logged_tpl_name, error = %err_msg, "Email delivery failed");
                Some(err_msg)
            }
        };

        if let Err(log_err) = self
            .store
            .record_mail_log(
                &req.email,
                &final_subject,
                &logged_tpl_name,
                send_err.as_deref(),
            )
            .await
        {
            error!(error = %log_err, "Failed to insert v2_mail_log record");
        }

        Ok(send_err)
    }
}

/// M56: mask an email for logs (`a***@example.com`) -- full addresses
/// do not belong in log files.
pub fn mask_email_for_log(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) if !local.is_empty() => {
            // chars(), not byte slicing: a multi-byte first char
            // must not panic the mail path (cf. C01).
            format!("{}***@{}", local.chars().next().unwrap_or('*'), domain)
        }
        _ => "***".to_string(),
    }
}
