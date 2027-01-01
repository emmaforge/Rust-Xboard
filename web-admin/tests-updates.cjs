// Run from the repository root against the production admin build.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const build = 'web-admin/dist';
const index = fs.readFileSync(path.join(build, 'index.html'), 'utf8')
  .replace('<head>', '<head><base href="/admin/" /><script>window.__XBOARD_SECURE_PATH__="admin";</script>');

async function run(browser, touch) {
  const page = await browser.newPage({
    serviceWorkers: 'block',
    hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(12000);
  const checks = [], writes = [], errors = [], failures = [];
  let navigations = 0;
  let status = { state: 'applied', backup_path: 'fixture/old-backup' };
  let statusUnavailable = true;
  let requestedVersion = 'v1.2.0';
  let nextActionFails = false;
  let releaseRequest;
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', '{"authData":"fixture"}');
  });
  await page.clock.install();
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    if (file === '/updates') {
      navigations++;
      return route.fulfill({ contentType: 'text/html', body: index });
    }
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(build, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    const endpoint = file.replace(/^\/api\/v2\/admin/, '');
    if (endpoint === '/update/check') {
      checks.push(url.searchParams.get('force'));
      if (url.searchParams.get('force') === 'true') requestedVersion = 'v1.3.0';
      return json({ configured: true, update_available: true, signing_configured: true,
        current_version: 'v1.1.0', latest_version: requestedVersion,
        channel: 'fixture/local', from_cache: url.searchParams.get('force') !== 'true' });
    }
    if (endpoint === '/update/status') {
      if (statusUnavailable) return route.fulfill({ status: 503, json: { status: 'error' } });
      return json({ current_version: 'v1.1.0', ...status });
    }
    if (endpoint === '/update/execute' || endpoint === '/update/rollback') {
      writes.push({ endpoint, method: request.method(), body: request.postDataJSON() });
      if (nextActionFails) {
        nextActionFails = false;
        return route.fulfill({ status: 409, json: { status: 'error' } });
      }
      await new Promise(resolve => { releaseRequest = resolve; });
      releaseRequest = undefined;
      return json({ tag: 'fixture' });
    }
    if (file.startsWith('/api/')) return json({});
    return route.abort();
  });

  const button = name => page.getByRole('button', { name, exact: true });
  const update = version => button('Update to ' + version);
  const rollback = button('Roll Back');
  const confirm = button('Confirm Update (backs up the database and current binary first)');
  const password = page.getByPlaceholder('Admin password', { exact: true });
  const code = page.getByPlaceholder('Two-factor code (required when 2FA is enabled)', { exact: true });
  const op = async target => {
    if (touch) await target.tap();
    else { await target.focus(); await page.keyboard.press('Enter'); }
  };
  const waitFor = async (check, label) => {
    for (let i = 0; i < 100; i++) {
      if (await check()) return;
      await new Promise(resolve => setTimeout(resolve, 50));
    }
    assert.fail(label);
  };
  const check = (condition, reason) => { if (!condition) failures.push(reason); };

  try {
    await page.goto(origin + '/admin/updates');
    await update('v1.2.0').waitFor();
    const loadError = page.getByText(/^Failed to load status:/);
    await loadError.waitFor();
    check(!(await update('v1.2.0').isEnabled()), 'allowed update without a verified status');
    check(!(await rollback.isEnabled()), 'allowed rollback without a verified status');
    assert.deepEqual(writes, []);
    statusUnavailable = false;
    const retry = button('Retry');
    await op(retry);
    await waitFor(() => rollback.isEnabled(), 'rollback did not become available');
    assert.equal(checks[0], null);
    await op(update('v1.2.0'));
    await password.fill('update-fixture');
    await code.fill('123456');
    await op(rollback);
    check((await password.inputValue()) === '', 'rollback retained update password');
    check((await code.inputValue()) === '', 'rollback retained update code');
    await password.fill('rollback-fixture');
    await code.fill('654321');
    await op(update('v1.2.0'));
    check((await password.inputValue()) === '', 'update retained rollback password');
    check((await code.inputValue()) === '', 'update retained rollback code');
    await op(button('Cancel'));
    await password.waitFor({ state: 'hidden' });

    await op(button('Check for Updates'));
    await update('v1.3.0').waitFor();
    assert(checks.includes('true'), 'manual check did not bypass the cache');
    await op(update('v1.3.0'));
    await password.fill('fixture-denied');
    nextActionFails = true;
    await op(confirm);
    await password.waitFor({ state: 'hidden' });
    await op(update('v1.3.0'));
    assert.equal(await password.inputValue(), '');
    await password.fill('fixture-update');
    await code.fill(' 123456 ');
    await op(confirm);
    await waitFor(() => releaseRequest, 'mock update not submitted');
    await button('Starting...').waitFor();
    check(!(await rollback.isEnabled()), 'rollback was available during update submission');
    assert(await password.isDisabled());
    assert.equal(await password.inputValue(), '');
    status = { state: 'staged', target_version: 'v1.3.0', backup_path: 'fixture/old-backup' };
    releaseRequest();
    await page.getByText(/^\(Target version v1\.3\.0\)$/).waitFor();
    status = { ...status, state: 'applying', progress: 'migrating' };
    await page.clock.fastForward(2500);
    await page.getByText('Running database migrations', { exact: true }).nth(1).waitFor();
    assert(!(await update('v1.3.0').isEnabled()));
    status = { ...status, state: 'applied', progress: null };
    await page.clock.fastForward(2500);
    await page.getByText('Update complete, page will refresh shortly', { exact: true }).first().waitFor();
    await page.clock.fastForward(3000);
    await waitFor(() => navigations === 2, 'update completion did not refresh the page');
    await waitFor(() => rollback.isEnabled(), 'no rollback after a completed update');

    await op(rollback);
    await password.fill('fixture-rollback');
    await op(button('Confirm Rollback to the Previous Version'));
    await waitFor(() => releaseRequest, 'mock rollback not submitted');
    await button('Starting...').waitFor();
    assert(await update('v1.3.0').isDisabled());
    status = { ...status, state: 'applying', progress: 'rolling_back' };
    releaseRequest();
    await page.getByText('Rolling back', { exact: true }).waitFor();
    status = { ...status, state: 'rolled_back', progress: null };
    await page.clock.fastForward(2500);
    await page.getByText('Rolled Back', { exact: true }).first().waitFor();
    check(!(await rollback.isEnabled()), 'offered rollback after backup was consumed');
    assert.deepEqual(writes, [
      { endpoint: '/update/execute', method: 'POST', body: { tag: 'v1.3.0', password: 'fixture-denied' } },
      { endpoint: '/update/execute', method: 'POST', body: { tag: 'v1.3.0', password: 'fixture-update', code: '123456' } },
      { endpoint: '/update/rollback', method: 'POST', body: { password: 'fixture-rollback' } },
    ]);
    const [width, viewport] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
    assert(width <= viewport, `${width} > ${viewport}`);
    assert.deepEqual(errors, []);
    return failures.map(reason => `${touch ? 'Touch' : 'Desktop'}: ${reason}`);
  } finally {
    releaseRequest?.();
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    const failures = [...await run(browser, false), ...await run(browser, true)];
    assert.deepEqual(failures, []);
    console.log('PASS update and rollback on desktop and touch, including status recovery, fresh credentials, polling and completion reload');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
