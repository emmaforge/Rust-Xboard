use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::error::{AppError, AppResult};
use crate::settings::SettingService;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Captcha tokens extracted from an incoming Guest/Passport request.
#[derive(Debug, Clone, Default)]
pub struct CaptchaPayload {
    pub turnstile_token: Option<String>,
    pub recaptcha_data: Option<String>,
    pub recaptcha_v3_token: Option<String>,
    pub remote_ip: Option<String>,
}

/// Outcome returned by a remote Captcha verification API.
#[derive(Debug, Clone, Copy)]
pub struct CaptchaRemoteResult {
    pub success: bool,
    /// Score in basis points (`0..=10000`, where `5000` represents `0.50`) for reCAPTCHA v3.
    pub score_bps: Option<u32>,
}

/// Remote HTTP adapter trait for Turnstile and Google reCAPTCHA v2/v3.
pub trait CaptchaProvider: Send + Sync {
    fn verify_turnstile<'a>(
        &'a self,
        secret: &'a str,
        token: &'a str,
        remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>>;

    fn verify_recaptcha<'a>(
        &'a self,
        secret: &'a str,
        token: &'a str,
        remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>>;
}

#[derive(Debug, Deserialize)]
struct SiteVerifyResponse {
    #[serde(default)]
    success: bool,
    /// Parsed via `serde_json::Number` string representation to avoid float arithmetic in business logic.
    score: Option<serde_json::Number>,
}

/// Parses a decimal string like `"0.5"` or `"0.75"` into basis points (`0..=10000`, `1.0` = `10000`)
/// using pure integer arithmetic.
pub fn parse_decimal_to_bps(raw: &str, default_bps: u32) -> u32 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default_bps;
    }
    let Some((whole_str, frac_str)) = trimmed.split_once('.') else {
        return trimmed
            .parse::<u32>()
            .ok()
            .map(|w| w.saturating_mul(10_000))
            .unwrap_or(default_bps);
    };
    let Ok(whole) = whole_str.parse::<u32>() else {
        return default_bps;
    };
    let mut padded = String::with_capacity(4);
    for ch in frac_str.chars().take(4) {
        if !ch.is_ascii_digit() {
            return default_bps;
        }
        padded.push(ch);
    }
    while padded.len() < 4 {
        padded.push('0');
    }
    let frac = padded.parse::<u32>().unwrap_or(0);
    whole.saturating_mul(10_000).saturating_add(frac)
}

/// Production Captcha verifier sharing a single pooled `reqwest::Client` (`rustls`).
#[derive(Clone)]
pub struct ReqwestCaptchaProvider {
    client: reqwest::Client,
}

impl ReqwestCaptchaProvider {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }

    pub fn with_default_client() -> AppResult<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|err| {
                AppError::Internal(anyhow::anyhow!("Failed to build reqwest client: {err}"))
            })?;
        Ok(Self { client })
    }
}

impl CaptchaProvider for ReqwestCaptchaProvider {
    fn verify_turnstile<'a>(
        &'a self,
        secret: &'a str,
        token: &'a str,
        remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async move {
            let mut form = vec![("secret", secret), ("response", token)];
            if let Some(ip) = remote_ip {
                form.push(("remoteip", ip));
            }
            let resp = self
                .client
                .post("https://challenges.cloudflare.com/turnstile/v0/siteverify")
                .form(&form)
                .send()
                .await
                .map_err(|err| {
                    AppError::Internal(anyhow::anyhow!("Turnstile verification HTTP error: {err}"))
                })?;

            let parsed: SiteVerifyResponse = resp.json().await.map_err(|err| {
                AppError::Internal(anyhow::anyhow!("Turnstile JSON decode error: {err}"))
            })?;

            Ok(CaptchaRemoteResult {
                success: parsed.success,
                score_bps: None,
            })
        })
    }

    fn verify_recaptcha<'a>(
        &'a self,
        secret: &'a str,
        token: &'a str,
        remote_ip: Option<&'a str>,
    ) -> BoxFuture<'a, AppResult<CaptchaRemoteResult>> {
        Box::pin(async move {
            let mut form = vec![("secret", secret), ("response", token)];
            if let Some(ip) = remote_ip {
                form.push(("remoteip", ip));
            }
            let resp = self
                .client
                .post("https://www.google.com/recaptcha/api/siteverify")
                .form(&form)
                .send()
                .await
                .map_err(|err| {
                    AppError::Internal(anyhow::anyhow!("reCAPTCHA verification HTTP error: {err}"))
                })?;

            let parsed: SiteVerifyResponse = resp.json().await.map_err(|err| {
                AppError::Internal(anyhow::anyhow!("reCAPTCHA JSON decode error: {err}"))
            })?;

            let score_bps = parsed
                .score
                .as_ref()
                .map(|num| parse_decimal_to_bps(&num.to_string(), 0));

            Ok(CaptchaRemoteResult {
                success: parsed.success,
                score_bps,
            })
        })
    }
}

/// Human verification service aligned 1:1 with `App\Services\CaptchaService`.
#[derive(Clone)]
pub struct CaptchaService {
    settings: SettingService,
    provider: Arc<dyn CaptchaProvider>,
}

impl CaptchaService {
    pub fn new(settings: SettingService, provider: Arc<dyn CaptchaProvider>) -> Self {
        Self { settings, provider }
    }

    pub async fn verify(&self, payload: &CaptchaPayload) -> AppResult<()> {
        let enabled = self.settings.get_bool("captcha_enable", false).await?;
        self.verify_if_enabled(enabled, payload).await
    }

    /// Verify the token only when `enabled` is true; a no-op otherwise.
    /// `verify` reads the user-login `captcha_enable` switch. Admin login
    /// gates on the effective admin switch instead (explicit
    /// `admin_captcha_enable`, else following `captcha_enable`), so it
    /// calls this directly with its own switch.
    pub async fn verify_if_enabled(
        &self,
        enabled: bool,
        payload: &CaptchaPayload,
    ) -> AppResult<()> {
        if !enabled {
            return Ok(());
        }

        let captcha_type = self
            .settings
            .get_string("captcha_type", "recaptcha")
            .await?;

        match captcha_type.trim() {
            "turnstile" => {
                let token = payload
                    .turnstile_token
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| AppError::business(400, 400001, "Invalid code is incorrect"))?;
                let secret = self.settings.get_string("turnstile_secret_key", "").await?;
                let res = self
                    .provider
                    .verify_turnstile(&secret, token, payload.remote_ip.as_deref())
                    .await?;
                if !res.success {
                    return Err(AppError::business(400, 400001, "Invalid code is incorrect"));
                }
                Ok(())
            }
            "recaptcha-v3" => {
                let token = payload
                    .recaptcha_v3_token
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| AppError::business(400, 400001, "Invalid code is incorrect"))?;
                let secret = self
                    .settings
                    .get_string("recaptcha_v3_secret_key", "")
                    .await?;
                let res = self
                    .provider
                    .verify_recaptcha(&secret, token, payload.remote_ip.as_deref())
                    .await?;
                if !res.success {
                    return Err(AppError::business(400, 400001, "Invalid code is incorrect"));
                }
                let threshold_str = self
                    .settings
                    .get_string("recaptcha_v3_score_threshold", "0.5")
                    .await?;
                let threshold_bps = parse_decimal_to_bps(&threshold_str, 5000);
                if res.score_bps.unwrap_or(0) < threshold_bps {
                    return Err(AppError::business(400, 400001, "Invalid code is incorrect"));
                }
                Ok(())
            }
            "recaptcha" => {
                let token = payload
                    .recaptcha_data
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| AppError::business(400, 400001, "Invalid code is incorrect"))?;
                let secret = self.settings.get_string("recaptcha_key", "").await?;
                let res = self.provider.verify_recaptcha(&secret, token, None).await?;
                if !res.success {
                    return Err(AppError::business(400, 400001, "Invalid code is incorrect"));
                }
                Ok(())
            }
            _ => Err(AppError::business(400, 400001, "Invalid captcha type")),
        }
    }
}
