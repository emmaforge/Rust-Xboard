/**
 * Captcha (human verification) helpers for web-admin (admin login page).
 *
 * Copied from web-user's `@/lib/captcha` — the admin login reuses the
 * same provider configuration (`captcha_type` + site keys) as the user
 * login, so the widget, script URLs and token-field mapping are
 * identical. The only difference is the enable flag: the admin page
 * reads `is_admin_captcha` (`admin_captcha_enable` setting) from the
 * guest config endpoint (`GET /api/v1/guest/comm/config`) instead of
 * `is_captcha`. See `resolveAdminCaptchaConfig` below.
 *
 * The backend (`CaptchaService::verify_if_enabled`, wired into the
 * shared `login()`) accepts exactly one token field depending on the
 * `captcha_type` setting, and rejects the request with 400001 when the
 * matching token is missing. Admin accounts are gated on
 * `admin_captcha_enable`; everyone else on `captcha_enable`.
 *
 * Supported `captcha_type` values (see `crates/core/src/services/captcha.rs`
 * and the admin settings validation in `crates/core/src/services/admin`):
 *   - `turnstile`      → Cloudflare Turnstile, token field `turnstile_token`
 *   - `recaptcha`      → Google reCAPTCHA v2, token field `recaptcha_data`
 *   - `recaptcha-v3`   → Google reCAPTCHA v3, token field `recaptcha_v3_token`
 *
 * Tokens are single-use: once the backend has verified a token (or rejected
 * it), the same token must not be sent again — the widget has to be reset so
 * the user solves a fresh challenge. Callers reset the widget in the
 * mutation's `onSettled`.
 *
 * This module is pure (no React, no DOM) so it can be unit-tested with plain
 * `node --test`; the widget lives in `@/components/CaptchaWidget`.
 */

export type CaptchaType = 'turnstile' | 'recaptcha' | 'recaptcha-v3';

export const CAPTCHA_TYPES: readonly CaptchaType[] = [
  'turnstile',
  'recaptcha',
  'recaptcha-v3',
];

/** Script URLs for the three providers. `render=explicit` keeps rendering under our control. */
export const TURNSTILE_SCRIPT_URL =
  'https://challenges.cloudflare.com/turnstile/v0/api.js?render=explicit';
export const RECAPTCHA_V2_SCRIPT_URL =
  'https://www.google.com/recaptcha/api.js?render=explicit';
export function recaptchaV3ScriptUrl(siteKey: string): string {
  return `https://www.google.com/recaptcha/api.js?render=${encodeURIComponent(siteKey)}`;
}

/** The captcha-related subset of the guest comm config. */
export interface GuestCaptchaConfig {
  is_captcha?: number | null;
  /** Admin-login captcha flag (`admin_captcha_enable` setting). */
  is_admin_captcha?: number | null;
  captcha_type?: string | null;
  turnstile_site_key?: string | null;
  recaptcha_site_key?: string | null;
  recaptcha_v3_site_key?: string | null;
}

export interface ResolvedCaptchaConfig {
  /** Enable flag from the guest config (`is_captcha` / `is_admin_captcha`). */
  enabled: boolean;
  /** Normalised type, or `null` when the configured type is unknown. */
  type: CaptchaType | null;
  /** Site key for the configured type, or `null` when not configured. */
  siteKey: string | null;
}

function normaliseType(raw: string | null | undefined): CaptchaType | null {
  const value = raw?.trim().toLowerCase();
  return (CAPTCHA_TYPES as readonly string[]).includes(value ?? '')
    ? (value as CaptchaType)
    : null;
}

function siteKeyFor(
  type: CaptchaType | null,
  config: GuestCaptchaConfig,
): string | null {
  const raw =
    type === 'turnstile'
      ? config.turnstile_site_key
      : type === 'recaptcha'
        ? config.recaptcha_site_key
        : type === 'recaptcha-v3'
          ? config.recaptcha_v3_site_key
          : null;
  const key = raw?.trim();
  return key ? key : null;
}

/**
 * Resolve the guest config into what the widget needs. Returns
 * `enabled: false` when the config is absent/loading, so nothing renders
 * before the config arrives; callers render the widget only when
 * `enabled` is true.
 */
export function resolveCaptchaConfig(
  config: GuestCaptchaConfig | null | undefined,
): ResolvedCaptchaConfig {
  const enabled = config?.is_captcha === 1;
  const type = enabled ? normaliseType(config?.captcha_type) : null;
  return {
    enabled,
    type,
    siteKey: enabled ? siteKeyFor(type, config ?? {}) : null,
  };
}

/**
 * Admin-login variant of `resolveCaptchaConfig`: enabled when
 * `is_admin_captcha === 1` (`admin_captcha_enable` setting). The
 * provider type and site key are the same shared configuration as the
 * user login, so the same widget renders.
 */
export function resolveAdminCaptchaConfig(
  config: GuestCaptchaConfig | null | undefined,
): ResolvedCaptchaConfig {
  const enabled = config?.is_admin_captcha === 1;
  const type = enabled ? normaliseType(config?.captcha_type) : null;
  return {
    enabled,
    type,
    siteKey: enabled ? siteKeyFor(type, config ?? {}) : null,
  };
}

/** Request-body token fields for one captcha type, matching the backend DTOs. */
export interface CaptchaRequestFields {
  turnstile_token?: string;
  recaptcha_data?: string;
  recaptcha_v3_token?: string;
}

/**
 * Map a solved token to the backend field for the configured type.
 * Returns `{}` when there is no token (caller must block the request and
 * ask the user to complete the challenge instead of sending an empty body).
 */
export function captchaRequestFields(
  type: CaptchaType | null,
  token: string | null | undefined,
): CaptchaRequestFields {
  const clean = token?.trim();
  if (!clean || !type) return {};
  if (type === 'turnstile') return { turnstile_token: clean };
  if (type === 'recaptcha') return { recaptcha_data: clean };
  return { recaptcha_v3_token: clean };
}
