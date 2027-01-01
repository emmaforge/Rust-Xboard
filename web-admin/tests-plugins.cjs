const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const record = { code: 'sample', type: 'payment', name: 'Fixture driver', version: '1',
  is_installed: true, is_protected: true, is_enabled: true, config: { stale: 'snapshot' } };
const config = { count: 10, enabled: false, title: 'Short', notes: 'first\nsecond', preserved: [1, 2] };

async function exercise(browser, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const errors = [], saves = [], filters = [], actions = [];
  const plugin = { ...record };
  page.on('pageerror', error => errors.push(error.message));
  const check = (ok, msg) => { if (!ok) errors.push(msg); };
  const busy = Promise.withResolvers();
  let list = 'fail', typesFail = false, read = 'fail', rejectSave = true;
  await page.route('**/*', async route => {
    const request = route.request(), url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file === '/admin/plugins') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = () => route.fulfill({ status: 422, json: { status: 'fail', message: 'Fixture unavailable' } });
    if (file.endsWith('/plugin/types')) return typesFail ? fail() : ok([{ value: 'payment', label: 'Payment' }]);
    if (file.endsWith('/plugin/getPlugins')) {
      filters.push(url.searchParams.get('type'));
      return list === 'fail' ? fail() : ok(list === 'empty' ? [] : [plugin]);
    }
    if (file.endsWith('/plugin/config')) {
      if (request.method() === 'GET') return read === 'fail' ? fail() : ok(read === 'array' ? [1, 2] : config);
      saves.push(request.postDataJSON());
      if (rejectSave) return fail();
      await busy.promise;
      return ok(true);
    }
    if (file.includes('/plugin/') && request.method() === 'POST') {
      const action = path.basename(file);
      actions.push([action, request.postDataJSON()]);
      if (action === 'upgrade') plugin.need_upgrade = false;
      if (action === 'install' || action === 'uninstall') plugin.is_installed = action === 'install';
      if (action === 'enable' || action === 'disable') plugin.is_enabled = action === 'enable';
      return ok(action === 'upgrade' ? { upgraded: true } : true);
    }
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const goto = () => page.goto(origin + '/admin/plugins');
  const retry = page.getByRole('button', { name: 'Retry', exact: true });
  const empty = page.getByText('No plugins yet', { exact: true });
  const settings = page.getByRole('button', { name: 'Settings', exact: true });
  const dialog = page.getByRole('dialog');
  const save = dialog.getByRole('button', { name: 'Save Settings' });
  try {
    await goto();
    await retry.waitFor();
    check(await retry.isVisible() && !await empty.isVisible(), 'List failure shown as empty');
    check(!await page.getByText('Installed 0 / 0').isVisible(), 'Invented count on failure');
    list = 'empty';
    await activate(retry);
    await empty.waitFor();
    await page.getByText('Installed 0 / 0').waitFor();
    list = 'ready';
    typesFail = true;
    await goto();
    await settings.waitFor();
    check(await page.getByRole('button', { name: 'Uninstall' }).count() === 0, 'Protected plugin can be removed');
    await retry.waitFor();
    typesFail = false;
    await activate(retry);
    await page.getByLabel('Type', { exact: true }).selectOption('payment');
    await settings.waitFor();
    assert.equal(filters.at(-1), 'payment');
    const failed = page.waitForResponse(r => r.url().includes('/plugin/config') && r.status() === 422);
    await activate(settings);
    await failed;
    await dialog.waitFor();
    await dialog.getByRole('alert').waitFor();
    check(await save.isDisabled(), 'Config can save after read failure');
    check(await dialog.getByRole('alert').isVisible(), 'Config error shown as eternal loading');
    read = 'ready';
    await activate(retry);
    const inputs = dialog.getByRole('textbox');
    await inputs.first().waitFor();
    for (const name of ['count', 'title', 'notes']) {
      check(await dialog.getByRole('textbox', { name, exact: true }).count() === 1, 'Missing label: ' + name);
    }
    const enabled = dialog.getByRole('switch');
    check(await dialog.getByRole('switch', { name: 'enabled' }).count() === 1, 'Missing switch label');
    const count = inputs.first();
    await count.fill('');
    await count.pressSequentially('12.50');
    await enabled.click();
    const title = 'a'.repeat(82);
    await inputs.nth(1).fill(title);
    check(await inputs.nth(1).evaluate(el => el === document.activeElement), 'Focus lost when length crosses 80');
    await activate(save);
    await page.getByText('Fixture unavailable').first().waitFor();
    check(await inputs.nth(1).inputValue() === title, 'Edit discarded after rejected save');
    check(saves[0].config.count === 12.5, 'Number became a string after clearing field');
    rejectSave = false;
    const submitted = page.waitForRequest(r => r.method() === 'POST' && r.url().endsWith('/plugin/config'));
    await dialog.locator('form').evaluate(form => { form.requestSubmit(); form.requestSubmit(); });
    await submitted;
    await page.keyboard.press('Escape');
    check(await count.isDisabled(), 'Editor unlocked while saving');
    busy.resolve();
    await dialog.waitFor({ state: 'hidden' });
    check(saves.length === 2, 'Duplicate write');
    check(!await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), 'Layout overflow');
    if (!touch) {
      const focused = await page.waitForFunction(() => document.activeElement?.title === 'Settings',
        undefined, { timeout: 1000 }).then(() => true, () => false);
      check(focused, 'Focus did not return to opener');
    }
    assert.deepEqual(errors, []);
    for (const body of saves) assert.deepEqual(body, { code: record.code,
      config: { ...config, count: 12.5, title, enabled: true } });
    read = 'array';
    await activate(settings);
    await dialog.getByText(/Stored plugin config/).waitFor();
    await activate(save);
    await dialog.waitFor({ state: 'hidden' });
    assert.deepEqual(saves.at(-1), { code: record.code, config: [1, 2] });

    Object.assign(plugin, { is_protected: false, is_enabled: false, is_installed: false, need_upgrade: true });
    await goto();
    const action = name => page.getByRole('button', { name, exact: true });
    const toggle = page.getByRole('switch', { name: /Fixture driver/ });
    await action('Install').waitFor();
    assert.ok(await toggle.isDisabled());
    await activate(action('Install'));
    await settings.waitFor();
    await activate(action('Upgrade'));
    await action('Upgrade').waitFor({ state: 'hidden' });
    await activate(toggle);
    await page.locator('article [role=switch][aria-checked=true]').waitFor();
    assert.ok(await action('Uninstall').isDisabled());
    await activate(toggle);
    await page.locator('article [role=switch][aria-checked=false]').waitFor();
    page.once('dialog', prompt => prompt.dismiss());
    await activate(action('Uninstall'));
    page.once('dialog', prompt => prompt.accept());
    await activate(action('Uninstall'));
    await action('Install').waitFor();
    assert.deepEqual(actions, ['install', 'upgrade', 'enable', 'disable', 'uninstall']
      .map(name => [name, { code: record.code }]));
    assert.deepEqual(errors, []);
  } finally {
    busy.resolve();
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) {
      const label = touch ? 'plugins 320×500 touch' : 'plugins 1440px keyboard';
      try { await exercise(browser, touch); console.log('PASS ' + label); }
      catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
