/**
 * Tests for web-user/src/lib/captcha.ts — the pure captcha-config helpers
 * behind the CaptchaWidget (no React, no DOM).
 *
 * Run: `npm test` (or `node --test tests/captcha.test.mjs`).
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';

import {
  captchaRequestFields,
  resolveCaptchaConfig,
} from '../src/lib/captcha.ts';

test('disabled captcha resolves to not enabled and no widget config', () => {
  assert.deepEqual(resolveCaptchaConfig({ is_captcha: 0, captcha_type: 'turnstile' }), {
    enabled: false,
    type: null,
    siteKey: null,
  });
  assert.deepEqual(resolveCaptchaConfig(undefined), {
    enabled: false,
    type: null,
    siteKey: null,
  });
});

test('turnstile picks the turnstile site key', () => {
  assert.deepEqual(
    resolveCaptchaConfig({
      is_captcha: 1,
      captcha_type: 'turnstile',
      turnstile_site_key: '  0x4AAAAAAA  ',
      recaptcha_site_key: 'wrong-key',
    }),
    { enabled: true, type: 'turnstile', siteKey: '0x4AAAAAAA' },
  );
});

test('recaptcha v2 and v3 each pick their own site key', () => {
  assert.deepEqual(
    resolveCaptchaConfig({
      is_captcha: 1,
      captcha_type: 'recaptcha',
      recaptcha_site_key: 'v2-key',
      recaptcha_v3_site_key: 'v3-key',
    }),
    { enabled: true, type: 'recaptcha', siteKey: 'v2-key' },
  );
  assert.deepEqual(
    resolveCaptchaConfig({
      is_captcha: 1,
      captcha_type: 'recaptcha-v3',
      recaptcha_site_key: 'v2-key',
      recaptcha_v3_site_key: 'v3-key',
    }),
    { enabled: true, type: 'recaptcha-v3', siteKey: 'v3-key' },
  );
});

test('enabled but missing site key resolves to null key (widget warns)', () => {
  assert.deepEqual(
    resolveCaptchaConfig({ is_captcha: 1, captcha_type: 'turnstile' }),
    { enabled: true, type: 'turnstile', siteKey: null },
  );
});

test('unknown captcha type resolves to null type (widget warns)', () => {
  assert.deepEqual(
    resolveCaptchaConfig({ is_captcha: 1, captcha_type: 'hcaptcha' }),
    { enabled: true, type: null, siteKey: null },
  );
});

test('token maps to the backend field for its type, and only that field', () => {
  assert.deepEqual(captchaRequestFields('turnstile', 'tok'), {
    turnstile_token: 'tok',
  });
  assert.deepEqual(captchaRequestFields('recaptcha', 'tok'), {
    recaptcha_data: 'tok',
  });
  assert.deepEqual(captchaRequestFields('recaptcha-v3', 'tok'), {
    recaptcha_v3_token: 'tok',
  });
});

test('missing token or type maps to no fields (caller must block the request)', () => {
  assert.deepEqual(captchaRequestFields('turnstile', null), {});
  assert.deepEqual(captchaRequestFields('turnstile', '   '), {});
  assert.deepEqual(captchaRequestFields(null, 'tok'), {});
});

test('admin audience uses is_admin_captcha, user audience is_captcha', () => {
  const cfg = {
    is_captcha: 0,
    is_admin_captcha: 1,
    captcha_type: 'turnstile',
    turnstile_site_key: 'k',
  };
  assert.equal(resolveCaptchaConfig(cfg).enabled, false);
  assert.deepEqual(resolveCaptchaConfig(cfg, 'admin'), {
    enabled: true,
    type: 'turnstile',
    siteKey: 'k',
  });
});
