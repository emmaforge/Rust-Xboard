// Local browser regression against the production bundle. All requests are intercepted.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function test(browser) {
  const page = await browser.newPage({ serviceWorkers: 'block', viewport: { width: 1440, height: 980 } });
  page.setDefaultTimeout(8000);
  const origin = 'https://xboard.invalid', dist = path.resolve('web-admin/dist');
  const failures = [], writes = [], reads = [];
  const check = (v, message) => { if (!v) failures.push(message); };
  page.on('pageerror', e => failures.push(e.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
  });
  const member = { user_id: 7, email: 'member@example.invalid', user_banned: false, unique_ips: 3,
    id: 1, ip: '192.0.2.1', client: 'Test', success: true, total_pulls: 6, created_at: 1700000000,
    last_pull: 1700000000, action_taken: 'alert_only', unique_ip_count: 3, ip_list: [] };
  const orphan = { ...member, user_id: null, id: 2, email: null };
  let config = { max_unique_ips: 1001, time_window_hours: 24, rate_limit_seconds: 60,
    log_retention_days: 30, action_mode: 'alert_only', ban_reason: '', ip_whitelist: '',
    enable_subnet_grouping: false, enable_telegram_notify: false, exclude_admin: true };
  const failed = new Set(['logs', 'dashboard', 'user-stats', 'abuse', 'user-ip-detail']);
  let accept = false, gate, detailId = member.user_id;
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/system\/assets\//, '/assets/');
    if (file === '/system/subscribe-guard') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (!file.includes('/system/subscribe-guard/')) return file.startsWith('/api/') ? json({}) : route.abort();
    const op = file.split('/').at(-1);
    if (req.method() === 'POST') {
      const body = req.postDataJSON();
      writes.push({ op, body });
      if (gate) { gate.started.resolve(); await gate.release.promise; }
      if (op === 'clean-logs') return json(accept ? { deleted: 0 } : {});
      if (accept && op === 'config') config = body;
      if (accept && op !== 'config') member.user_banned = op === 'ban';
      return json(accept);
    }
    reads.push({ op, ...Object.fromEntries(url.searchParams) });
    if (failed.has(op)) return json(null);
    if (op === 'config') return json(config);
    if (op === 'dashboard') return json({ today_pulls: 123, today_users: 8, suspicious_users: 2, total_abuse: 9, total_logs: 150 });
    if (op === 'user-ip-detail') return json({ ...member, user_id: detailId, ips: [] });
    const { ip, ...stat } = member;
    const data = op === 'logs' ? [member, orphan, { ...orphan, user_id: 8, id: 3 }] : [stat];
    return json({ data, total: data.length });
  });
  const button = name => page.getByRole('button', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const retry = button('Retry');
  const tab = name => page.getByRole('tab', { name, exact: true }).click();
  const close = async () => { await page.keyboard.press('Escape'); await dialog.waitFor({ state: 'hidden' }); };
  const twice = el => el.evaluate(b => { b.click(); b.click(); });
  const row = page.getByText(member.email, { exact: true });
  const open = () => page.goto(origin + '/system/subscribe-guard');
  const result = pattern => page.getByText(pattern).first().waitFor();
  try {
    await open();
    await result(/No records yet|Failed to load, please retry/);
    check(await retry.count() === 2, 'dashboard or logs failed silently');
    for (const name of ['Suspicious Users', 'Ban Records']) {
      await tab(name);
      check(await page.getByRole('tabpanel').getByRole('button', { name: 'Retry' }).isVisible(), name + ' failed silently');
    }
    for (const key of [...failed]) if (key !== 'user-ip-detail') failed.delete(key);
    await tab('Pull Logs');
    if (await retry.count() === 2) { await retry.first().click(); await retry.last().click(); }
    else await page.reload();
    await row.waitFor();
    await page.getByText('123', { exact: true }).waitFor();
    check(await button('Ban User').count() === 1, 'orphan action');
    await button('Details').first().click();
    await result(/No data\.|Failed to load, please retry/);
    check(await retry.isVisible(), 'details failed silently');
    failed.clear();
    if (await retry.isVisible()) { await retry.click(); await result(/3 unique IPs/); }
    await close();
    const days = page.getByPlaceholder('Retention (days)');
    for (const raw of ['-3', '1.5', '0', '36501', '']) {
      await days.fill(raw);
      check(await days.inputValue() === raw, 'retention rewritten ' + raw);
      const clean = button('Clean Up Expired Logs');
      if (await clean.isEnabled()) {
        await clean.click();
        check(await button('Confirm Cleanup').isDisabled(), 'cleanup enabled ' + raw);
        await close();
      }
    }
    await days.fill('1');
    await button('Clean Up Expired Logs').click();
    await twice(button('Confirm Cleanup'));
    await result(/Cleanup failed|Cleaned up/);
    check(await dialog.isVisible(), 'accepted missing cleanup count');
    check(writes.length === 1, 'duplicate cleanup');
    if (await dialog.isVisible()) await close();
    for (const op of ['ban', 'unban']) {
      member.user_banned = op === 'unban';
      await page.reload();
      await row.waitFor();
      if (op === 'unban') await tab('Ban Records');
      await button(op === 'ban' ? 'Ban User' : 'Unban').click();
      await twice(button(op === 'ban' ? 'Confirm Ban' : 'Confirm Unban'));
      await result(/Failed to (un)?ban|User (un)?banned/);
      check(await dialog.isVisible(), 'accepted false ' + op);
      check(writes.filter(w => w.op === op).length === 1, 'duplicate ' + op);
      if (await dialog.isVisible()) await close();
    }
    await tab('Settings');
    const inputs = page.getByRole('spinbutton'), save = button('Save Settings');
    await inputs.last().fill('0');
    await twice(save);
    await result(/Failed to save settings|Anti-sharing settings saved/);
    check(await button('Discard Changes').isVisible(), 'lost draft after false save');
    check(writes.filter(w => w.op === 'config').length === 1, 'duplicate save');
    assert.deepEqual(failures, []);
    assert.deepEqual(writes.at(-1).body, { ...config, log_retention_days: 0 });
    accept = true;
    gate = { started: Promise.withResolvers(), release: Promise.withResolvers() };
    await twice(save);
    await Promise.race([gate.started.promise, page.waitForTimeout(4000).then(() => { throw Error('no save'); })]);
    await inputs.first().fill('5');
    gate.release.resolve();
    await result(/Anti-sharing settings saved/);
    gate = undefined;
    await page.waitForFunction(() => !document.querySelector('button[disabled]') ||
      [...document.querySelectorAll('button')].some(b => b.innerText === 'Save Settings' && !b.disabled));
    assert.equal(await inputs.first().inputValue(), '5');
    assert.equal(writes.filter(w => w.op === 'config').length, 2);
    await inputs.first().fill('1002');
    await save.click();
    await result(/Failed to save settings/);
    await inputs.first().fill('5');
    await save.click();
    await button('Discard Changes').waitFor({ state: 'hidden' });
    assert.equal(writes.filter(w => w.op === 'config').length, 3);
    assert.equal(config.max_unique_ips, 5);
    assert.equal(config.log_retention_days, 0);
    await tab('Pull Logs');
    await days.fill('36500');
    await button('Clean Up Expired Logs').click();
    await close();
    assert.equal(writes.filter(w => w.op === 'clean-logs').length, 1);
    await button('Clean Up Expired Logs').click();
    await twice(button('Confirm Cleanup'));
    await result(/Cleaned up 0 expired log entries/);
    await dialog.waitFor({ state: 'hidden' });
    assert.deepEqual(writes.at(-1), { op: 'clean-logs', body: { days: 36500 } });
    const dates = page.locator('input[type=date]');
    await dates.first().fill('2026-12-31');
    await dates.last().fill('2026-12-31');
    await row.waitFor();
    const filter = reads.filter(r => r.op === 'logs').at(-1);
    assert.equal(Number(filter.start_ts), Date.parse('2026-12-30T16:00:00Z') / 1000);
    assert.equal(Number(filter.end_ts) - Number(filter.start_ts), 86399);
    await button('Details').nth(1).click();
    await dialog.waitFor();
    assert.equal(await dialog.getByRole('button', { name: 'Ban User' }).count(), 0);
    await close();
    await tab('Suspicious Users');
    detailId = 9;
    await button('Details').click();
    await retry.waitFor();
    detailId = member.user_id;
    await retry.click();
    await result(/3 unique IPs/);
    await dialog.getByRole('button', { name: 'Unban', exact: true }).click();
    await twice(button('Confirm Unban'));
    await dialog.waitFor({ state: 'hidden' });
    await button('Ban User').click();
    await twice(button('Confirm Ban'));
    await dialog.waitFor({ state: 'hidden' });
    await button('Unban').waitFor();
    assert.deepEqual(writes.slice(-2), ['unban', 'ban'].map(op => ({ op, body: { user_id: 7 } })));
    assert.equal(writes.length, 9);
    assert.deepEqual(failures, []);

    await tab('Settings');
    await inputs.first().fill('6');
    failed.add('config');
    await twice(save);
    await page.getByRole('alert').filter({ hasText: /Failed to load settings|Saved, but the settings could not be reloaded/ }).waitFor();
    check(await inputs.first().isVisible() && await inputs.first().inputValue() === '6',
      'read-back failure hid the saved value');
    check(await save.isVisible() && await save.isDisabled(), 'read-back failure allowed another write or hid the save action');
    check(await page.getByRole('alert').getByText(/Saved, but the settings could not be reloaded/).isVisible(),
      'no persistent distinction between confirmed write and failed read-back');
    check(!await button('Discard Changes').isVisible(), 'confirmed draft still appeared unsaved');
    assert.equal(writes.length, 10);
    failed.delete('config');
    await button('Retry').click();
    await button('Retry').waitFor({ state: 'hidden' });
    await inputs.first().waitFor();
    assert.equal(await inputs.first().inputValue(), '6');
    assert.equal(writes.length, 10, 'read-only retry repeated the write');

    gate = { started: Promise.withResolvers(), release: Promise.withResolvers() };
    await inputs.first().fill('7');
    await save.click();
    await Promise.race([gate.started.promise, page.waitForTimeout(4000).then(() => { throw Error('no save'); })]);
    await inputs.first().fill('8');
    failed.add('config');
    gate.release.resolve();
    gate = undefined;
    await page.getByRole('alert').filter({ hasText: /Failed to load settings|Saved, but the settings could not be reloaded/ }).waitFor();
    check(await inputs.first().isVisible() && await inputs.first().inputValue() === '8',
      'read-back failure hid an edit made during save');
    failed.delete('config');
    await button('Retry').click();
    await button('Retry').waitFor({ state: 'hidden' });
    await inputs.first().waitFor();
    assert.equal(await inputs.first().inputValue(), '8');
    assert.equal(config.max_unique_ips, 7, 'an unsaved draft was sent');
    assert.equal(writes.length, 11, 'retry repeated the write');
    await button('Discard Changes').click();
    assert.equal(await inputs.first().inputValue(), '7');
    assert.deepEqual(failures, []);
    console.log('PASS subscription guard receipts, retries, dates, saved drafts, cleanup and ban state');
  } catch (err) {
    console.error(failures, (await page.locator('body').innerText()).slice(-550));
    throw err;
  } finally { gate?.release.resolve(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await test(browser); } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
