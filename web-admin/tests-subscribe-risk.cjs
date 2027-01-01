// Run against the production build. No request leaves this browser fixture.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const pathname = '/system/subscribe-risk';
const dist = path.resolve(process.env.ADMIN_TEST_DIST || 'web-admin/dist');
const now = 1798726200;
const email = 'member@example.invalid';
const member = { user_id: 7, email, created_at: now, id: 1, ip: null, ip_region: null,
  decision: 'failed', reason: 'subscription_failed', response_status: 500 };
const initial = { ip_limit_enabled: true, max_unique_ips: 101, ip_window_seconds: 60,
  ip_block_seconds: 0, ip_action: 'deny', rate_enabled: false, max_pulls: 12,
  rate_window_seconds: 60, rate_block_seconds: 0, rate_action: 'deny',
  ua_blacklist_enabled: true, ua_blacklist: 'Current', ua_action: 'deny',
  burn_enabled: true, burn_delay_seconds: 90, exclude_admin: true };

function deferred() {
  let resolve;
  const promise = new Promise(done => { resolve = done; });
  return { promise, resolve };
}

async function test(browser, mobile) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: mobile, isMobile: mobile,
    viewport: mobile ? { width: 320, height: 500 } : { width: 1440, height: 980 } });
  page.setDefaultTimeout(8000);
  const failures = [], writes = [], reads = [];
  const check = (ok, message) => { if (!ok) failures.push(message); };
  const button = name => page.getByRole('button', { name, exact: true });
  const tab = name => page.getByRole('tab', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const activate = element => mobile ? element.tap() : element.click();
  const twice = element => element.evaluate(el => { el.click(); el.click(); });
  const outcome = pattern => page.getByText(pattern).last().waitFor();
  // Radix restores focus asynchronously after the drawer unmounts.
  const restoredFocus = async (opener, message) => {
    try { await opener.and(page.locator(':focus')).waitFor({ timeout: 2000 }); }
    catch (error) {
      if (error.name !== 'TimeoutError') throw error;
      failures.push(message);
    }
  };
  const reload = () => page.goto(origin + pathname);
  let config = { ...initial }, status = 'pending', response, gate, readGate, date = now;
  const failed = new Set(['dashboard', 'events', 'burns']);
  const writesTo = op => writes.filter(write => write.op === op);
  page.on('pageerror', err => failures.push(err.message));
  await page.clock.setFixedTime(new Date(now * 1000));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
  });
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/system\/assets\//, '/assets/');
    if (file === pathname) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (!file.includes(pathname + '/')) return file.startsWith('/api/') ? json({}) : route.abort();
    const op = file.split('/').at(-1);
    if (req.method() === 'POST') {
      const body = req.postDataJSON();
      writes.push({ op, body });
      const captured = response;
      if (gate) { gate.started.resolve(); await gate.release.promise; }
      if (op === 'config' && captured === true) config = { ...body, ua_blacklist: body.ua_blacklist.trim() };
      if (op === 'cancel-burn' && typeof captured?.cancelled === 'boolean') {
        status = captured.cancelled ? 'cancelled' : 'rotated';
      }
      return json(captured);
    }
    reads.push({ op, ...Object.fromEntries(url.searchParams) });
    if (failed.has(op)) return json(null);
    if (op === 'config') {
      if (readGate) { readGate.started.resolve(); await readGate.release.promise; }
      return json(config);
    }
    if (op === 'dashboard') return json({ today_allowed: 5, today_blocked: 2, pending_burns: 1, total_events: 7 });
    const row = op === 'events' ? member : { ...member, first_success_at: now, expires_at: now + 90, status };
    return json({ data: [row], total: 1 });
  });
  try {
    await reload();
    await outcome(/No records yet|Failed to load, please retry/);
    const retry = button('Retry');
    check(await retry.count() === 2, 'dashboard and events failures must be visible');
    await activate(tab('Burn countdowns'));
    check(await page.getByRole('tabpanel').getByRole('button', { name: 'Retry' }).isVisible(), 'burn failure must be visible');
    failed.clear();
    await activate(tab('Risk events'));
    if (await retry.count() === 2) { await activate(retry.first()); await activate(retry.last()); }
    else await reload();
    await page.getByRole('cell', { name: `${email}#7` }).waitFor();
    const details = button('Details');
    if (mobile) await activate(details);
    else { await details.focus(); await page.keyboard.press('Enter'); }
    check(await dialog.getByText('500', { exact: true }).isVisible(), 'details preserve actual HTTP status');
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    if (!mobile) await restoredFocus(details, 'detail focus did not return to its opener');

    const days = page.getByPlaceholder('Retention days');
    const clean = button('Clean events older than N days');
    const confirm = button('Confirm clean');
    for (const raw of ['-3', '1.5', '36501', '', '  +3 ']) {
      await days.fill(raw);
      check(await days.inputValue() === raw, `retention rewritten ${JSON.stringify(raw)}`);
      check(await clean.isDisabled(), `cleanup enabled for ${JSON.stringify(raw)}`);
    }
    check(writes.length === 0, 'invalid retention sent a request');
    await days.fill('0');
    if (!mobile) {
      await clean.focus();
      await page.keyboard.press('Enter');
      await dialog.waitFor();
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      await restoredFocus(clean, 'cleanup focus did not return to its opener');
    }
    await activate(clean);
    check(await dialog.getByText(/older than 0 days/).isVisible(), 'zero retention confirmation');
    response = {};
    gate = { started: deferred(), release: deferred() };
    await twice(confirm);
    await gate.started.promise;
    await confirm.isDisabled();
    await page.keyboard.press('Escape');
    check(await dialog.isVisible(), 'cleanup closed while pending');
    gate.release.resolve();
    gate = undefined;
    await outcome(/Clean failed|Cleaned 0 events/);
    check(await dialog.isVisible(), 'malformed cleanup appeared successful');
    check(writesTo('clean-events').length === 1, 'duplicate cleanup');
    response = { deleted: 0 };
    date += 123;
    await page.clock.setFixedTime(new Date(date * 1000));
    if (!await dialog.isVisible()) await activate(clean);
    await activate(confirm);
    await dialog.waitFor({ state: 'hidden' });
    check(writesTo('clean-events').at(-1).body.end_at === now, 'retry changed the confirmed cutoff');
    check(writesTo('clean-events').every(({ body }) => body.start_at === 0), 'changed inclusive start');

    await activate(tab('Burn countdowns'));
    const cancel = button('Cancel countdown');
    await cancel.waitFor();
    response = {};
    await twice(cancel);
    await page.waitForFunction(() => ![...document.querySelectorAll('button')].some(b => b.textContent === 'Cancel countdown' && b.disabled));
    check(await page.getByText('Cancel failed', { exact: true }).isVisible(), 'malformed cancel response was silent');
    check(writesTo('cancel-burn').length === 1, 'duplicate countdown cancellation');
    response = { cancelled: false };
    await activate(cancel);
    await page.getByText('Rotated', { exact: true }).last().waitFor();
    check(await page.getByText(/no longer pending/i).isVisible(), 'no-op countdown outcome was silent');
    check(await cancel.count() === 0 && writesTo('cancel-burn').at(-1).body.user_id === 7, 'stale or wrong countdown');
    status = 'pending';
    await reload();
    await activate(tab('Burn countdowns'));
    response = { cancelled: true };
    await activate(cancel);
    await outcome(/^Countdown cancelled$/);
    await cancel.waitFor({ state: 'hidden' });

    await activate(tab('Configuration'));
    const textarea = page.locator('textarea');
    const save = button('Save Settings');
    const discard = button('Discard changes');
    await textarea.fill('  First draft  ');
    response = false;
    await twice(save);
    await outcome(/Failed to save|Risk control configuration saved/);
    check(await discard.isVisible(), 'failed save discarded draft');
    check(await textarea.inputValue() === '  First draft  ', 'failed save reverted field');
    check(writesTo('config').length === 1, 'duplicate save');
    check(writesTo('config')[0].body.max_unique_ips === 101, 'untouched legacy value was clamped');
    gate = { started: deferred(), release: deferred() };
    response = true;
    await activate(save);
    await gate.started.promise;
    readGate = { started: deferred(), release: deferred() };
    await textarea.fill('New edit while saving');
    gate.release.resolve();
    gate = undefined;
    await readGate.started.promise;
    check(await save.isDisabled(), 'save unlocked before configuration refreshed');
    readGate.release.resolve();
    readGate = undefined;
    await outcome(/Risk control configuration saved/);
    check(await textarea.inputValue() === 'New edit while saving', 'later edit lost during refresh');
    await activate(discard);
    check(await textarea.inputValue() === 'First draft', 'discard did not restore latest stored configuration');
    await textarea.fill('Next');
    await activate(save);
    await discard.waitFor({ state: 'hidden' });
    check(config.ua_blacklist === 'Next', 'valid settings not saved');
    await textarea.fill('  Saved, pending refresh  ');
    failed.add('config');
    await activate(save);
    const refresh = page.getByRole('tabpanel').getByRole('button', { name: 'Retry' });
    await refresh.waitFor();
    check(await page.getByText(/saved, but the settings could not be reloaded/i).isVisible(), 'confirmed save with failed refresh did not identify the partial outcome');
    check(await textarea.inputValue() === '  Saved, pending refresh  ', 'failed refresh discarded draft');
    check(await save.isDisabled(), 'save remained available against unrefreshed settings');
    const beforeRetry = writesTo('config').length;
    failed.delete('config');
    await activate(refresh);
    await refresh.waitFor({ state: 'hidden' });
    await activate(discard);
    check(await textarea.inputValue() === 'Saved, pending refresh', 'read retry did not restore the saved server value');
    check(writesTo('config').length === beforeRetry, 'retry reads must not resubmit settings');
    check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), 'document overflow');
    assert.deepEqual(failures, [], mobile ? '320×500 touch mode' : 'Desktop mode');
  } catch (error) {
    console.error({ mobile, failures, reads, writes, visible: (await page.locator('body').innerText()).slice(-2200) });
    throw error;
  } finally {
    gate?.release.resolve();
    readGate?.release.resolve();
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await test(browser, false); await test(browser, true); }
  finally { await browser.close(); }
  console.log('PASS subscription risk cleanup, countdowns, settings, desktop keyboard and mobile touch');
})().catch(err => { console.error(err); process.exitCode = 1; });
