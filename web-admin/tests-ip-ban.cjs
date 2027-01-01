// Exercise the admin form with simulated responses and documentation-only IP addresses.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve('web-admin/dist');
const ip = '203.0.113.10';
const banned = {
  ip, reason: 'manual', note: 'Review complete', count: 0, window_minutes: 0,
  banned_at: 1767225600, expires_at: 1767229200,
};

async function checkPage(browser, touch) {
  const page = await browser.newPage({
    serviceWorkers: 'block',
    hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(8000);
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const failures = [];
  const check = (value, message) => { if (!value) failures.push(message); };
  page.on('pageerror', error => failures.push(error.message));

  const writes = [];
  let safe = {
    ip_ban_enable: 'yes',
    ip_ban_whitelist: ['203.0.113.7'],
    ip_ban_probe_threshold: 30,
    ip_ban_login_threshold: 20,
  };
  let records = [banned], configFails = true, listFails = false, saveFails = false, banFails = true;
  let releaseList;
  const initialList = new Promise(resolve => { releaseList = resolve; });
  let releaseWrite;
  let writeGate;
  const pauseWrites = () => { writeGate = new Promise(resolve => { releaseWrite = resolve; }); };
  const writesOf = op => writes.filter(item => item.op === op).map(item => item.body);
  const response = op => page.waitForResponse(r => r.url().endsWith('/' + op));

  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file === '/admin/system/ip-ban') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/(?:admin\/(?:system\/)?)?assets\/[\w.-]+$/.test(file)) {
      return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    }
    const json = data => route.fulfill({ json: { status: 'success', data } });
    const reject = message => route.fulfill({ status: 422, json: { status: 'fail', message } });
    if (file.endsWith('/config/fetch')) return configFails ? reject('Configuration unavailable') : json({ safe });
    if (file.endsWith('/ip-ban/list')) {
      await initialList;
      return listFails ? reject('Blacklist unavailable') : json({ list: records });
    }
    if (req.method() === 'POST' && /\/(config\/save|ip-ban\/(ban|unban))$/.test(file)) {
      const op = file.split('/').at(-1), body = req.postDataJSON();
      writes.push({ op, body });
      await writeGate;
      if (op === 'save') {
        if (saveFails) return reject('Save rejected by fixture');
        safe = { ...safe, ...body };
      } else if (op === 'ban') {
        if (banFails) return reject('Ban rejected by fixture');
        records = [{ ...banned, ip: body.ip, note: body.note }];
      } else {
        records = records.filter(entry => entry.ip !== body.ip);
      }
      return json(true);
    }
    return file.startsWith('/api/') ? json({}) : route.abort();
  });

  const button = name => page.getByRole('button', { name, exact: true });
  const save = button('Save Security Settings');
  const ban = button('Ban'), unban = button('Unban');
  const error = page.getByRole('alert').filter({ hasText: 'Failed to load, please retry' });
  const active = name => page.getByRole('status').filter({ hasText: name });
  const empty = page.getByText('No banned IPs', { exact: true });
  const activate = locator => touch ? locator.tap() : locator.press('Enter');
  const doubleClick = locator => locator.evaluate(el => { el.click(); el.click(); });
  const feed = async (label, role, index) => {
    const named = page.getByRole(role, { name: label, exact: true });
    const fallback = page.getByRole(role).nth(index);
    const target = await named.count() === 1 ? named : fallback;
    check(await named.count() === 1, 'Missing accessible name: ' + label);
    return target;
  };
  try {
    const failedConfig = response('config/fetch');
    await page.goto(origin + '/admin/system/ip-ban');
    await page.getByRole('heading', { name: 'IP Brute-force Guard' }).waitFor();
    check(!await empty.isVisible(), 'Pending list displayed as empty');
    check(await active('Loading…').count() > 0, 'Pending state is not announced');
    await failedConfig;
    await page.waitForFunction(() => document.querySelector('[role=alert]') ||
      [...document.querySelectorAll('button')].some(el => el.innerText === 'Save Security Settings' && !el.disabled));
    check(await error.isVisible(), 'Configuration error has no inline recovery');
    check(!(await save.isVisible()) || await save.isDisabled(), 'Save remained available after configuration failed');
    assert.equal(writes.length, 0);

    configFails = false;
    if (await error.isVisible()) await activate(error.getByRole('button', { name: 'Refresh' }));
    else await page.reload();
    releaseList();
    await unban.waitFor();
    await page.getByText(/ip_ban_enable="yes"/).waitFor();
    check(!await empty.isVisible(), 'A loaded entry displayed as empty');
    await feed('IP brute-force ban', 'switch', 0);
    const probe = await feed('Probe threshold (hits)', 'spinbutton', 0);
    await feed('Login failure threshold (hits)', 'spinbutton', 1);
    await feed('Wrong node key threshold (hits)', 'spinbutton', 2);
    await feed('Counting window (minutes)', 'spinbutton', 3);
    check(await page.getByRole('spinbutton', { name: 'Ban duration (minutes)', exact: true }).count() === 2,
      'Two duration fields are not individually associated with their labels');
    await feed('IP whitelist', 'textbox', 0);
    const ipInput = await feed('IP address', 'textbox', 1);
    const note = await feed('Note', 'textbox', 2);
    const durationNamed = page.getByRole('spinbutton', { name: 'Ban duration (minutes)', exact: true }).last();
    const duration = await durationNamed.count() ? durationNamed : page.getByRole('spinbutton').last();
    check(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth + 1),
      'Page content overflows the viewport');

    await probe.fill('0');
    await activate(save);
    await page.getByText('ip_ban_probe_threshold: Failed to save settings', { exact: true }).waitFor();
    assert.deepEqual(writesOf('save'), []);
    await probe.fill('34');
    saveFails = true;
    const rejectedSave = response('config/save');
    await activate(save);
    await rejectedSave;
    await page.getByText('Save rejected by fixture', { exact: true }).waitFor();
    assert.equal(await probe.inputValue(), '34');
    assert.deepEqual(writesOf('save'), [{ ip_ban_probe_threshold: 34 }]);

    saveFails = false;
    pauseWrites();
    await doubleClick(save);
    await page.waitForFunction(() => [...document.querySelectorAll('button')]
      .some(el => el.disabled && el.innerText === 'Save Security Settings'));
    await probe.fill('35');
    const configRefresh = response('config/fetch');
    releaseWrite();
    await configRefresh;
    await page.getByText('System settings saved and hot-reloaded', { exact: true }).first().waitFor();
    assert.equal(await probe.inputValue(), '35');
    check(writesOf('save').length === 2, 'Two immediate clicks submitted the same settings twice');
    const correctedSave = response('config/save');
    await activate(save);
    await correctedSave;
    assert.deepEqual(writesOf('save').at(-1), { ip_ban_probe_threshold: 35 });

    await ipInput.fill('198.51.100.22');
    await note.fill('  Routine review  ');
    await duration.fill('0');
    await activate(ban);
    await page.getByText(/positive integer/i).first().waitFor();
    assert.deepEqual(writesOf('ban'), []);
    await duration.fill('75');
    pauseWrites();
    await ban.evaluate(buttonElement => {
      const unbanButton = [...document.querySelectorAll('button')].find(el => el.innerText === 'Unban');
      buttonElement.click();
      buttonElement.click();
      unbanButton.click();
    });
    const rejectedBan = response('ip-ban/ban');
    releaseWrite();
    await rejectedBan;
    await page.getByText('Ban rejected by fixture', { exact: true }).first().waitFor();
    assert.equal(await ipInput.inputValue(), '198.51.100.22');
    assert.equal(await note.inputValue(), '  Routine review  ');
    check(writesOf('ban').length === 1, 'Two immediate clicks submitted the same ban twice');
    check(writesOf('unban').length === 0, 'Ban and unban submitted together');

    banFails = false;
    const applied = response('ip-ban/ban');
    await activate(ban);
    await applied;
    assert.deepEqual(writesOf('ban').at(-1), { ip: '198.51.100.22', note: 'Routine review', minutes: 75 });
    await page.getByText('198.51.100.22', { exact: true }).waitFor();
    assert.equal(await ipInput.inputValue(), '');
    assert.equal(await note.inputValue(), '');
    const removed = response('ip-ban/unban');
    const previousCount = writesOf('unban').length;
    await doubleClick(unban.first());
    await removed;
    await empty.waitFor();
    check(writesOf('unban').length === previousCount + 1, 'Two immediate clicks submitted the same unban twice');
    assert.deepEqual(writesOf('unban').at(-1), { ip: '198.51.100.22' });

    listFails = true;
    await activate(button('Refresh').first());
    await error.waitFor();
    check(!await empty.isVisible(), 'Failed list refresh displayed as empty');
    check(await page.locator('.xb-section-rule').filter({ hasText: 'Blacklist log' }).count() === 0,
      'Failed list refresh displayed a count as current');
    listFails = false;
    await activate(error.getByRole('button', { name: 'Refresh' }));
    await empty.waitFor();
  } catch (error) {
    console.error(failures, writes, (await page.locator('body').innerText()).slice(-500));
    throw error;
  } finally {
    releaseList();
    releaseWrite?.();
    await page.close();
  }
  return failures;
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const [touch, label] of [[false, '1440px keyboard'], [true, '320×500 touch']]) {
      try {
        const failures = await checkPage(browser, touch);
        assert.deepEqual(failures, []);
        console.log('PASS admin IP ban ' + label);
      } catch (error) {
        process.exitCode = 1;
        console.error('FAIL admin IP ban ' + label, error);
      }
    }
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
