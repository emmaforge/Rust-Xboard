const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const deferred = () => {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
};
const config = { app_name: 'Fixture', admin_captcha_enable: 0 };
const qr = { otpauth_url: 'otpauth://totp/fixture', secret: 'FIXTURE',
  qr_svg: '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><path d="M0 0h10v10H0z"/></svg>' };

async function fixture(browser, touch, options = {}) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 568 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(({ authenticated, locale }) => {
    localStorage.setItem('xboard_admin_locale', locale);
    if (authenticated) localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  }, { authenticated: Boolean(options.authenticated), locale: options.locale || 'en' });
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (/^\/admin\/(login|settings|dashboard)$/.test(file)) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = (code, message) => route.fulfill({ status: 400, json: { status: 'fail', code, message } });
    if (options.handle && await options.handle({ route, req, file, ok, fail })) return;
    if (file.endsWith('/guest/comm/config')) return ok(config);
    if (file.endsWith('/twoFactor/status')) return ok(options.status || {
      enabled: false, globally_enabled: true, has_binding: false, unused_recovery_codes: 0,
    });
    if (file.endsWith('/config/fetch')) return ok({});
    if (file.endsWith('/plan/fetch') || file.endsWith('/mail/template/list')) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = async el => {
    // Radix automatically selects tabs on focus, which may replace the tab node.
    if (!touch && await el.getAttribute('role') === 'tab') {
      await el.focus();
      await page.waitForFunction(node => node.getAttribute('aria-selected') === 'true', await el.elementHandle());
    } else if (touch) await el.tap();
    else await el.press('Enter');
  };
  const button = (name, root = page) => root.getByRole('button', { name, exact: true });
  const settle = () => page.evaluate(() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done))));
  return { page, errors, activate, button, settle,
    async close() { await page.close(); assert.deepEqual(errors, []); } };
}

async function configPending(browser, touch) {
  const loaded = deferred(), requested = deferred();
  let logins = 0;
  const f = await fixture(browser, touch, { handle: async ({ file, ok }) => {
    if (file.endsWith('/guest/comm/config')) { requested.resolve(); await loaded.promise; await ok(config); return true; }
    if (file.endsWith('/auth/login')) { logins++; await ok({}); return true; }
    return false;
  } });
  try {
    await f.page.goto(origin + '/admin/login');
    await requested.promise;
    await f.page.getByLabel('Admin email', { exact: true }).fill('admin@example.com');
    await f.page.getByLabel('Login password', { exact: true }).fill('fixture-password');
    assert.equal(await f.page.locator('form button[type=submit]').isDisabled(), true,
      'Password submission must wait for the required site configuration');
    assert.equal(logins, 0);
    loaded.resolve();
    await f.button('Enter Admin').waitFor();
    await f.page.waitForFunction(el => !el.disabled, await f.button('Enter Admin').elementHandle());
  } finally { loaded.resolve(); await f.close(); }
}

async function localeValidation(browser, touch) {
  const f = await fixture(browser, touch, { locale: 'zh' });
  try {
    await f.page.goto(origin + '/admin/login');
    await f.activate(f.button('Switch language / 切换语言'));
    await f.activate(f.button('English'));
    await f.page.getByLabel('Admin email', { exact: true }).fill('admin@example.com');
    await f.page.getByLabel('Login password', { exact: true }).fill('123');
    await f.activate(f.button('Enter Admin'));
    await f.page.getByText('Password must be at least 6 characters', { exact: true }).waitFor();
    await f.activate(f.button('Switch language / 切换语言'));
    await f.activate(f.button('中文'));
    await f.page.getByText('Password must be at least 6 characters', { exact: true }).waitFor({ state: 'hidden' });
  } finally { await f.close(); }
}

async function challenge(browser, touch, expired) {
  const arrived = deferred(), complete = deferred();
  let passwordLogins = 0, twoFactorLogins = 0;
  const f = await fixture(browser, touch, { handle: async ({ file, req, ok, fail }) => {
    if (file.endsWith('/auth/login')) {
      passwordLogins++;
      await ok({ is_admin: true, requires_two_factor: true, two_factor_token: 'fixture-challenge' });
      return true;
    }
    if (file.endsWith('/auth/loginTwoFactor')) {
      twoFactorLogins++;
      assert.equal(req.postDataJSON().two_factor_token, 'fixture-challenge');
      if (expired) await fail(400004, 'Fixture challenge expired');
      else {
        assert.equal(req.postDataJSON().code, 'ABCD-EFGH');
        arrived.resolve();
        await complete.promise;
        await ok({ is_admin: true, auth_data: 'signed-in-fixture' });
      }
      return true;
    }
    return false;
  } });
  try {
    await f.page.goto(origin + '/admin/login');
    await f.page.getByLabel('Admin email', { exact: true }).fill('admin@example.com');
    await f.page.getByLabel('Login password', { exact: true }).fill('fixture-password');
    await f.activate(f.button('Enter Admin'));
    const code = f.page.getByLabel('Two-factor verification code', { exact: true });
    await code.fill(expired ? '123456' : 'ABCD-EFGH');
    await f.activate(f.button('Verify and sign in'));
    if (expired) {
      await f.page.getByLabel('Login password', { exact: true }).waitFor();
      assert.equal(await f.page.getByLabel('Admin email', { exact: true }).inputValue(), 'admin@example.com');
      assert.equal(await code.count(), 0);
    } else {
      await arrived.promise;
      await f.settle();
      assert.equal(await f.button('Back').isDisabled(), true, 'Pending verification cannot leave its step');
      assert.equal(await code.isDisabled(), true, 'Pending verification must not edit a submitted code');
      complete.resolve();
      await f.page.waitForURL('**/admin/dashboard');
      assert.equal(await f.page.evaluate(() => JSON.parse(localStorage.getItem('xboard_admin_auth')).authData), 'signed-in-fixture');
    }
    assert.equal(passwordLogins, 1);
    assert.equal(twoFactorLogins, 1);
  } finally { complete.resolve(); await f.close(); }
}

async function setupRecovery(browser, touch) {
  const arrived = deferred(), complete = deferred();
  let setups = 0;
  const f = await fixture(browser, touch, { authenticated: true,
    handle: async ({ file, ok, fail }) => {
      if (file.endsWith('/twoFactor/setup')) {
        setups++; arrived.resolve(); await complete.promise; await ok(qr); return true;
      }
      if (file.endsWith('/twoFactor/confirm')) { await fail(400000, 'Fixture setup expired; start again'); return true; }
      return false;
    } });
  try {
    await f.page.goto(origin + '/admin/settings');
    await f.activate(f.page.getByRole('tab', { name: 'Security & Captcha', exact: true }));
    const section = f.page.getByRole('heading', { name: 'Admin two-factor authentication', exact: true }).locator('..').locator('..');
    await section.locator('input[type=password]').fill('fixture-password');
    const start = f.button('Start setup', section);
    await start.evaluate(el => { el.click(); el.click(); });
    await arrived.promise;
    await f.settle();
    assert.equal(setups, 1, 'Two synchronous setup events must issue one request');
    assert.equal(await section.getByRole('switch').isDisabled(), true, 'Different two-factor operations share one pending lock');
    complete.resolve();
    await section.getByLabel('Manual entry secret', { exact: true }).waitFor();
    await section.getByLabel('Verification code', { exact: true }).fill('123456');
    await section.getByLabel('Login password', { exact: true }).fill('fixture-password');
    await f.activate(f.button('Confirm and enable', section));
    await f.page.getByText('Fixture setup expired; start again', { exact: true }).waitFor();
    assert.equal(await section.getByLabel('Login password', { exact: true }).inputValue(), 'fixture-password');
    await f.activate(f.button('Start over', section));
    await f.button('Start setup', section).waitFor();
    assert.equal(await section.getByLabel('Login password', { exact: true }).inputValue(), '');
    assert.equal(await section.getByLabel('Manual entry secret', { exact: true }).count(), 0);
    assert.equal(await section.getByRole('switch', { name: 'Two-factor master switch (site-wide)', exact: true }).count(), 1);
    assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, 'Narrow layout must not overflow');
  } finally { complete.resolve(); await f.close(); }
}

async function viewAndRefresh(browser, touch) {
  let statusFailed = false;
  const f = await fixture(browser, touch, { authenticated: true,
    status: { enabled: true, globally_enabled: true, has_binding: true, unused_recovery_codes: 7 },
    handle: async ({ file, ok, fail }) => {
      if (file.endsWith('/twoFactor/status') && statusFailed) { await fail(400000, 'Fixture status unavailable'); return true; }
      if (file.endsWith('/twoFactor/setup')) { await ok(qr); return true; }
      return false;
    } });
  try {
    await f.page.goto(origin + '/admin/settings');
    const safeTab = f.page.getByRole('tab', { name: 'Security & Captcha', exact: true });
    await f.activate(safeTab);
    const section = f.page.getByRole('heading', { name: 'Admin two-factor authentication', exact: true }).locator('..').locator('..');
    await f.activate(f.button('View QR code', section));
    await section.locator('input[type=password]').fill('fixture-password');
    await section.locator('input[autocomplete=one-time-code]').fill('123456');
    await f.activate(f.button('Start setup', section));
    await section.locator('input[readonly]').waitFor();
    assert.equal(await f.button('Confirm and enable', section).count(), 0, 'Viewing an enabled binding must not ask to enable it');
    assert.equal(await section.getByLabel('Manual entry secret', { exact: true }).count(), 1);
    assert.equal(await f.button('Copy manual entry secret', section).count(), 1);
    await f.activate(f.button('Close', section));
    await f.activate(f.button('Disable two-factor authentication', section));
    await section.getByLabel('Login password', { exact: true }).fill('cancelled-password');
    await section.getByLabel('Verification code', { exact: true }).fill('123456');
    await f.activate(f.button('Cancel', section));
    await f.activate(f.button('Disable two-factor authentication', section));
    assert.equal(await section.getByLabel('Login password', { exact: true }).inputValue(), '');
    assert.equal(await section.getByLabel('Verification code', { exact: true }).inputValue(), '');
    await f.activate(f.button('Cancel', section));
    statusFailed = true;
    await f.activate(f.page.getByRole('tab').first());
    await f.activate(safeTab);
    await section.getByRole('alert').waitFor();
    assert.equal(await f.button('Disable two-factor authentication', section).isDisabled(), true, 'Cached status needs a successful refresh before writes');
    statusFailed = false;
    await f.activate(f.button('Refresh', section));
    await section.getByRole('alert').waitFor({ state: 'hidden' });
    assert.equal(await f.button('Disable two-factor authentication', section).isEnabled(), true);
    assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, 'Narrow layout must not overflow');
  } finally { await f.close(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) {
      for (const [name, run] of [
        ['config pending', configPending], ['locale validation', localeValidation],
        ['expired challenge', (b, t) => challenge(b, t, true)],
        ['pending challenge with recovery code', (b, t) => challenge(b, t, false)],
        ['setup recovery and write lock', setupRecovery], ['view QR and cached refresh', viewAndRefresh],
      ]) {
        if (process.env.XBOARD_AUTH_CASE && !name.includes(process.env.XBOARD_AUTH_CASE)) continue;
        const label = name + (touch ? ' touch 320px' : ' keyboard 1440px');
        try { await run(browser, touch); console.log('PASS ' + label); }
        catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
      }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
