const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const tick = page => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));

async function exercise(browser, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(6000);
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const errors = [], saves = [], requests = [];
  const check = (condition, message) => { if (!condition) errors.push(message); };
  page.on('pageerror', error => errors.push(error.message));
  let redisFails = true, mailListFails = true, suiteFails = true, suiteMissing = false, configEmpty = false;
  let delayTemplate = false, rejectSave = true;
  const templateRead = Promise.withResolvers();
  const templateRequested = Promise.withResolvers();
  const delivery = { id: 11, dedupe_key: 'fixture-delivery', channel: 'telegram', kind: 'notice',
    status: 'sent', attempts: 1, recipient: 'fixture-recipient', reason: 'fixture-reason',
    created_at: '2026-12-31T12:00:00Z', updated_at: '2026-12-31T12:00:00Z' };
  const report = { id: 12, period_type: 'day', period_key: '2026-12-31', content: 'fixture report body', created_at: '2026-12-31T12:00:00Z' };
  await page.route('**/*', async route => {
    const request = route.request(), url = new URL(request.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/settings' || file === '/admin/system/telegram-suite') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = () => route.fulfill({ status: 422, json: { status: 'fail', message: 'Fixture unavailable' } });
    requests.push(file);
    if (file.endsWith('/config/fetch')) return ok({ site: { app_name: 'Fixture site' }, email: {}, safe: {}, server: {} });
    if (file.endsWith('/plan/fetch')) return ok([]);
    if (file.endsWith('/system/redisCache')) return redisFails ? fail() : ok({ enabled: true, cluster: false, cluster_configured: true, state: 'active', message: 'Fixture active' });
    if (file.endsWith('/mail/template/list')) return mailListFails ? fail() : ok([{ name: 'verify', label: 'Verification' }, { name: 'reset', label: 'Reset' }]);
    if (file.endsWith('/mail/template/get')) {
      if (delayTemplate && url.searchParams.get('name') === 'reset') {
        templateRequested.resolve();
        await templateRead.promise;
      }
      return ok({ name: url.searchParams.get('name'), subject: 'Stored subject', content: '<p>Stored body</p>' });
    }
    if (file.endsWith('/mail/template/save')) {
      saves.push(request.postDataJSON());
      return rejectSave ? fail() : ok(true);
    }
    if (file.includes('/system/telegram-suite/')) {
      if (suiteMissing) return route.fulfill({ status: 503, json: { status: 'fail', code: 503, message: 'Fixture not installed' } });
      if (suiteFails) return fail();
      const kind = path.basename(file);
      if (kind === 'dashboard') return ok({ bound_users: 27, checkins_today: 3, delivery_by_status: [], latest_report: null, latest_broadcast: null });
      if (kind === 'config') return ok({ items: configEmpty ? [] : [{ key: 'admin_enabled', label: 'Fixture enabled', description: 'Fixture config', kind: 'boolean', value: true, default: false }], values: {} });
      return ok({ list: kind === 'delivery' ? [delivery] : kind === 'reports' ? [report] : [], total: kind === 'delivery' || kind === 'reports' ? 1 : 0 });
    }
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const email = () => page.getByRole('tab', { name: 'Mail Service & Templates', exact: true });
  const editor = () => page.locator('div').filter({ has: page.getByRole('heading', { name: 'Custom Email HTML Templates', exact: true }) }).filter({ has: page.getByRole('button', { name: 'Save Email Template', exact: true }) }).last();
  const selectMail = () => editor().locator('select');
  const subject = () => editor().locator('input');
  const content = () => editor().locator('textarea');
  try {
    await page.goto(origin + '/admin/settings');
    await email().waitFor();
    await tick(page);
    const redis = page.locator('section').filter({ hasText: 'Enable Redis Cache' });
    check(await redis.getByRole('alert').count() > 0, 'Redis failure lacks error/retry');
    check(!await redis.getByText('Standalone Mode', { exact: true }).isVisible(), 'Unknown Redis shown as standalone');
    check(!await redis.getByText(/REDIS_NODES is not configured/).isVisible(), 'Unknown Redis shown as unconfigured');
    await activate(email());
    check(await editor().getByRole('alert').count() > 0, 'Template-list failure lacks error/retry');
    redisFails = false; mailListFails = false;
    const redisRetry = redis.getByRole('button', { name: 'Retry', exact: true });
    const listRetry = editor().getByRole('button', { name: 'Retry', exact: true });
    if (await redisRetry.count() && await listRetry.count()) {
      await activate(redisRetry);
      await redis.getByText('Fixture active', { exact: true }).waitFor();
      await activate(listRetry);
      await selectMail().locator('option[value=reset]').waitFor({ state: 'attached' });
    } else {
      await page.reload();
      await activate(email());
    }
    delayTemplate = true;
    await selectMail().selectOption('reset');
    await templateRequested.promise;
    await tick(page);
    check(await subject().isDisabled() && await content().isDisabled(), 'Template fields editable while detail is loading');
    if (!await subject().isDisabled()) await subject().fill('Premature subject');
    const readFinished = page.waitForResponse(r => r.url().includes('/mail/template/get?') && r.url().includes('name=reset'));
    templateRead.resolve();
    await readFinished;
    await tick(page);
    check(await content().inputValue() === '<p>Stored body</p>', 'Template response lost the unedited stored body');
    await subject().fill('Edited subject');
    const save = editor().getByRole('button', { name: 'Save Email Template', exact: true });
    const rejected = page.waitForResponse(r => r.url().endsWith('/mail/template/save'));
    await activate(save); await rejected;
    await page.getByText('Fixture unavailable', { exact: true }).last().waitFor();
    check(await subject().inputValue() === 'Edited subject', 'Rejected template save discarded the draft');
    check(saves.at(-1)?.content === '<p>Stored body</p>', 'Template save submitted an empty unedited body');
    rejectSave = false;
    const saved = page.waitForResponse(r => r.url().endsWith('/mail/template/save'));
    await activate(save); await saved;
    await tick(page);
    check(saves.length === 2, 'Template save did not allow correction/retry');
    check(!await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), 'Settings layout overflow');

    await page.goto(origin + '/admin/system/telegram-suite');
    await page.getByRole('tab', { name: 'Overview', exact: true }).waitFor();
    await tick(page);
    const panel = () => page.getByRole('tabpanel');
    check(await panel().getByRole('alert').count() > 0, 'Suite overview failure lacks error/retry');
    check(!await panel().getByText(/not installed yet/).isVisible(), 'Ordinary suite failure shown as uninstalled');
    await activate(page.getByRole('tab', { name: 'Config', exact: true }));
    check(await panel().getByRole('alert').count() > 0, 'Suite config failure lacks error/retry');
    check(!await panel().getByText(/not installed yet/).isVisible(), 'Ordinary config failure shown as uninstalled');
    for (const name of ['Delivery', 'Audit', 'Check-ins', 'Jackpots', 'Broadcasts', 'Reports']) {
      await activate(page.getByRole('tab', { name, exact: true }));
      check(await panel().getByRole('alert').count() > 0, name + ' failure lacks error/retry');
      check(await panel().getByRole('table').count() === 0, name + ' initial failure shown as empty/zero');
    }
    suiteFails = false; configEmpty = true;
    await activate(page.getByRole('button', { name: 'Refresh', exact: true }).first());
    await activate(page.getByRole('tab', { name: 'Config', exact: true }));
    await tick(page);
    check(await panel().getByText('No records yet', { exact: true }).isVisible(), 'Successful empty config shown as loading');
    configEmpty = false;
    await activate(page.getByRole('button', { name: 'Refresh', exact: true }).first());
    await page.getByLabel('Fixture enabled', { exact: true }).waitFor();
    suiteFails = true;
    await activate(page.getByRole('button', { name: 'Refresh', exact: true }).first());
    await tick(page);
    check(await panel().getByLabel('Fixture enabled', { exact: true }).isVisible(), 'Config cache hidden after refresh failure');
    check(await panel().getByRole('alert').count() > 0, 'Cached config failure lacks notice');
    for (const [tab, name] of [['Delivery', 'fixture-delivery'], ['Reports', '2026-12-31']]) {
      await activate(page.getByRole('tab', { name: tab, exact: true }));
      check(await panel().getByRole('alert').count() > 0, tab + ' cached failure lacks notice');
      check(await panel().getByRole('table').count() === 1, tab + ' cached rows disappeared');
      const trigger = panel().getByRole('button', { name, exact: true });
      check(await trigger.count() === 1, tab + ' detail has no keyboard button');
      if (await trigger.count()) {
        await activate(trigger);
        await page.getByRole('dialog').waitFor();
        if (tab === 'Reports') await page.getByText('fixture report body', { exact: true }).waitFor();
        await page.keyboard.press('Escape');
        await page.getByRole('dialog').waitFor({ state: 'hidden' });
        await tick(page);
        check(await trigger.evaluate(el => el === document.activeElement), tab + ' detail close lost focus');
      }
    }
    check(!await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), 'Suite layout overflow');
    suiteMissing = true;
    await page.reload();
    await page.getByText(/not installed yet/).waitFor();
    check(await page.getByText(/not installed yet/).isVisible(), 'Explicit suite-not-installed response lost its instruction');
    assert.deepEqual(errors, []);
  } finally {
    templateRead.resolve();
    console.log(JSON.stringify({ touch, assertions: errors, templateSaves: saves, routedRequests: requests.length }));
    await page.close();
  }
}

async function exerciseConcurrency(browser, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(6000);
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  let gate = Promise.withResolvers(), started = Promise.withResolvers();
  const writes = [], errors = [];
  const check = (condition, message) => { if (!condition) errors.push(message); };
  page.on('pageerror', error => errors.push(error.message));
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/settings' || file === '/admin/system/telegram-suite') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    if (req.method() === 'POST') {
      writes.push(file);
      started.resolve();
      await gate.promise;
      if (file.endsWith('/system/redisCache')) return ok({ enabled: true, cluster: true, cluster_configured: true, state: 'active', message: 'Fixture active' });
      if (file.endsWith('/telegram-suite/config')) return ok({ saved: ['admin_enabled'], values: {} });
      if (file.endsWith('/telegram-suite/restore')) return ok({ applied: false, changes: ['fixture'] });
      return ok(true);
    }
    if (file.endsWith('/config/fetch')) return ok({ site: { app_name: 'Fixture site' }, email: {}, safe: {}, server: {}, telegram: {} });
    if (file.endsWith('/plan/fetch')) return ok([]);
    if (file.endsWith('/system/redisCache')) return ok({ enabled: false, cluster: false, cluster_configured: true, state: 'disabled', message: 'Fixture disabled' });
    if (file.endsWith('/mail/template/list')) return ok([{ name: 'verify', label: 'Verification' }]);
    if (file.endsWith('/mail/template/get')) return ok({ name: 'verify', subject: 'Stored subject', content: '<p>Stored body</p>' });
    if (file.endsWith('/telegram-suite/dashboard')) return ok({ bound_users: 27, checkins_today: 3, delivery_by_status: [], latest_report: null, latest_broadcast: null });
    if (file.endsWith('/telegram-suite/config')) return ok({ items: [{ key: 'admin_enabled', label: 'Fixture enabled', description: 'Fixture config', kind: 'boolean', value: false, default: false }], values: {} });
    if (file.includes('/telegram-suite/')) return ok({ list: [], total: 0 });
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const concurrent = async (target, otherText, expected, label) => {
    gate = Promise.withResolvers(); started = Promise.withResolvers();
    const before = writes.length;
    await target.evaluate((el, siblingText) => {
      el.click(); el.click();
      if (siblingText) [...document.querySelectorAll('button')].find(button => button.textContent.trim() === siblingText)?.click();
    }, otherText);
    await started.promise;
    await tick(page);
    check(writes.length - before === expected, label + ' accepted overlapping writes: ' + (writes.length - before));
    gate.resolve();
    await tick(page);
  };
  try {
    await page.goto(origin + '/admin/settings');
    await page.getByRole('button', { name: 'Save Site Settings', exact: true }).waitFor();
    await tick(page);
    await concurrent(page.getByRole('button', { name: 'Save Site Settings', exact: true }), null, 1, 'Site save');
    await page.getByRole('tab', { name: 'Mail Service & Templates', exact: true }).click();
    const subject = page.locator('div').filter({ has: page.getByRole('heading', { name: 'Custom Email HTML Templates', exact: true }) }).filter({ has: page.getByRole('button', { name: 'Save Email Template', exact: true }) }).last().locator('input');
    await subject.waitFor(); await tick(page);
    await concurrent(page.getByRole('button', { name: 'Save Email Template', exact: true }), 'Reset to Default Template', 1, 'Template save/reset');
    const switches = page.locator('section').filter({ hasText: 'Enable Redis Cache' }).getByRole('switch');
    gate = Promise.withResolvers(); started = Promise.withResolvers();
    const redisBefore = writes.length;
    await switches.first().evaluate(el => { el.click(); el.click(); el.closest('section').querySelectorAll('[role=switch]')[1].click(); });
    await started.promise; await tick(page);
    check(writes.length - redisBefore === 1, 'Redis mode/cache accepted overlapping writes: ' + (writes.length - redisBefore));
    gate.resolve(); await tick(page);
    await activate(page.getByRole('tab', { name: 'Telegram Notifications', exact: true }));
    await activate(page.getByRole('button', { name: 'Register Webhook in One Click', exact: true }));
    const dialog = page.getByRole('dialog');
    await dialog.locator('input[type=password]').fill('fixture-password');
    gate = Promise.withResolvers(); started = Promise.withResolvers();
    const stepBefore = writes.length;
    await dialog.locator('input[type=password]').evaluate(el => {
      el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
      el.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
    });
    await started.promise; await tick(page);
    check(writes.length - stepBefore === 1, 'Step-up accepted duplicate verification');
    gate.resolve();
    await dialog.waitFor({ state: 'hidden' });
    check(writes.slice(stepBefore).filter(file => file.endsWith('/config/setTelegramWebhook')).length === 1, 'Step-up submitted duplicate webhook actions');
    for (const name of ['Site Basics', 'Security & Captcha', 'Mail Service & Templates', 'Subscription & Rule Templates', 'Node Communication', 'Referral Commission', 'Telegram Notifications']) {
      await activate(page.getByRole('tab', { name, exact: true }));
      const unnamed = await page.getByRole('tabpanel').evaluate(root => [...root.querySelectorAll('input:not([type=hidden]),select,textarea,[role=switch]')]
        .filter(el => el.getClientRects().length && !el.closest('[hidden]'))
        .filter(el => !el.getAttribute('aria-label')?.trim() &&
          !el.getAttribute('aria-labelledby')?.split(/\s+/).some(id => document.getElementById(id)?.textContent.trim()) &&
          ![...(el.labels || [])].some(label => label.textContent.trim()) && !el.closest('label')?.textContent.trim())
        .map(el => el.outerHTML.slice(0, 180)));
      check(unnamed.length === 0, name + ' has unnamed fields: ' + unnamed.join('; '));
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1);
      if (overflow) console.log(JSON.stringify({ overflowTab: name, touch, elements: await page.getByRole('tabpanel').evaluate(root => [...root.querySelectorAll('*')].map(el => {
        const rect = el.getBoundingClientRect();
        return { tag: el.tagName, class: el.className, text: el.textContent.slice(0, 90), left: rect.left, right: rect.right, width: rect.width };
      }).filter(el => el.right > innerWidth + 1 || el.left < -1).slice(-24)) }));
      check(!overflow, name + ' layout overflow');
    }
    await page.goto(origin + '/admin/system/telegram-suite');
    await activate(page.getByRole('tab', { name: 'Config', exact: true }));
    await page.getByLabel('Fixture enabled', { exact: true }).click();
    await concurrent(page.getByRole('button', { name: 'Save config (1 changed)', exact: true }), 'Sync Bot Commands', 1, 'Suite save/sync');
    await page.getByRole('button', { name: 'Sync Bot Commands', exact: true }).waitFor();
    await page.getByRole('button', { name: 'Save config (0 changed)', exact: true }).waitFor();
    await page.getByRole('textbox', { name: 'Restore backup', exact: true }).fill('{"format":"telegram_suite_config_v1","values":{"admin_enabled":true}}');
    await concurrent(page.getByRole('button', { name: 'Preview changes', exact: true }), 'Sync Bot Commands', 1, 'Suite preview/sync');
    await page.getByRole('button', { name: 'Confirm restore (1 items)', exact: true }).waitFor();
    await concurrent(page.getByRole('button', { name: 'Confirm restore (1 items)', exact: true }), 'Sync Bot Commands', 1, 'Suite confirm/sync');
    assert.deepEqual(errors, []);
  } finally {
    gate.resolve();
    console.log(JSON.stringify({ touch, concurrencyAssertions: errors, writes }));
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) {
      const label = touch ? 'settings/suite 320×500 touch' : 'settings/suite 1440px keyboard';
      if (!process.env.XBOARD_SETTINGS_ONLY_WRITES) {
        try { await exercise(browser, touch); console.log('PASS ' + label); }
        catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
      }
      try { await exerciseConcurrency(browser, touch); console.log('PASS concurrency ' + label); }
      catch (error) { process.exitCode = 1; console.error('FAIL concurrency ' + label, error); }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
