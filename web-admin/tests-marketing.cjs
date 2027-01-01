const assert = require('node:assert/strict');
const path = require('node:path');
const { isDeepStrictEqual } = require('node:util');
const { chromium } = require('playwright');

async function coupon(browser, touch) {
  const origin = 'https://xboard.invalid';
  const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    timezoneId: touch ? 'Pacific/Kiritimati' : 'America/Los_Angeles',
    viewport: touch ? { width: 320, height: 480 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  const failures = [], writes = [];
  const check = (ok, label) => { if (!ok) failures.push(label); };
  page.on('pageerror', e => failures.push(e.message));
  await page.clock.setFixedTime(new Date('2028-01-31T04:34:56Z'));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  await page.route('**/*', route => {
    const req = route.request(), url = new URL(req.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/marketing') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    if (file.endsWith('/coupon/generate')) {
      writes.push(req.postDataJSON());
      return ok(true);
    }
    if (/\/(coupon\/fetch|gift-card\/(templates|codes))$/.test(file)) return ok({ data: [], total: 0 });
    if (file.endsWith('/gift-card/statistics')) return ok({ total_stats: {} });
    if (file.endsWith('/plan/fetch') || file.endsWith('/group/fetch')) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = el => touch ? el.tap() : el.press('Enter');
  const settle = () => page.evaluate(() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done))));
  const button = name => page.getByRole('button', { name, exact: true });
  const form = page.locator('form').filter({ has: page.locator('.lucide-calendar-days') });
  const trigger = form.locator('button:has(.lucide-calendar-days)');
  const popup = page.locator('[role=dialog][aria-label="Coupon validity"]');
  const dates = popup.locator('input[type=date]'), times = popup.locator('input[type=time]');
  try {
    await page.goto(origin + '/admin/marketing');
    await activate(button('Create / Bulk-Generate Coupons'));
    await form.locator('input').first().fill('Leap day');
    await activate(trigger);
    await popup.waitFor();
    const bounds = await popup.boundingBox();
    check(bounds.y >= 0 && bounds.y + bounds.height <= page.viewportSize().height, 'Cannot reach footer on short screen');
    check(await dates.first().evaluate(el => el.clientWidth >= 120), 'Date too narrow');
    check(await popup.getByLabel('Start date').count() === 1, 'Missing field name');
    check(await dates.first().inputValue() === '2028-01-31', 'Wrong Beijing date');
    await activate(button('1 month'));
    await settle();
    check(await dates.last().inputValue() === '2028-02-29', 'Leap-day preset');
    await dates.last().fill('2028-01-12');
    await settle();
    check(await dates.first().inputValue() === '2028-01-12' && await dates.last().inputValue() === '2028-01-12',
      'Earlier end date lost');
    await times.last().fill('18:05:17');
    await times.last().press('Enter');
    assert.equal(writes.length, 0);
    await page.keyboard.press('Escape');
    await popup.waitFor({ state: 'hidden' });
    check(await form.isVisible(), 'Escape closed the entire editor');
    if (await form.isVisible()) {
      await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
      check(await trigger.evaluate(el => document.activeElement === el), 'Focus left the trigger');
      await activate(trigger);
      await popup.waitFor();
      check(await times.last().inputValue() === '18:05:17', 'Lost seconds after reopen');
      await page.keyboard.press('Escape');
      await popup.waitFor({ state: 'hidden' });
      await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
      await activate(button('Confirm & Save'));
      await form.waitFor({ state: 'hidden' });
      assert.equal(writes.length, 1);
      assert.equal(writes[0].started_at, Date.parse('2028-01-12T12:34:56+08:00') / 1000);
      assert.equal(writes[0].ended_at, Date.parse('2028-01-12T18:05:17+08:00') / 1000);
      assert.equal(writes[0].value, 1000);
    }
    assert.deepEqual(failures, []);
  } finally { if (failures.length) console.error(failures); await page.close(); }
}

async function contracts(browser, touch) {
  const origin = 'https://xboard.invalid';
  const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 480 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  const failures = [], coupons = [], templates = [];
  const check = (ok, label) => { if (!ok) failures.push(label); };
  page.on('pageerror', error => failures.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const storedCoupon = { id: 2, name: 'ISO fixture', code: 'SAMPLE', type: 1, value: 1000,
    started_at: '2027-03-18T01:02:03Z', ended_at: '2027-04-19T04:05:06Z',
    limit_use: null, limit_use_with_user: null, show: true };
  const storedTemplate = { id: 4, name: 'Balance fixture', type: 1, status: true, sort: 0,
    type_name: 'Balance', used_count: 0, codes_count: 0,
    rewards: { balance: 1000, unknown_reward: { marker: 'keep' } },
    conditions: { min_account_age_days: '2', future_rule: ['keep'] },
    limits: { max_use_per_user: '3' }, special_config: { future_rule: 'keep' } };
  await page.route('**/*', route => {
    const request = route.request(), url = new URL(request.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/marketing') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    if (file.endsWith('/coupon/fetch')) return ok({ data: [storedCoupon], total: 1 });
    if (file.endsWith('/coupon/generate')) { coupons.push(request.postDataJSON()); return ok(true); }
    if (file.endsWith('/gift-card/templates')) return ok({ data: [storedTemplate], total: 1 });
    if (file.endsWith('/gift-card/update-template')) { templates.push(request.postDataJSON()); return ok(true); }
    if (file.endsWith('/gift-card/codes')) return ok({ data: [], total: 0 });
    if (file.endsWith('/gift-card/statistics')) return ok({ total_stats: {} });
    if (file.endsWith('/plan/fetch')) return ok([{ id: 7, name: 'Fixture plan' }]);
    if (file.endsWith('/server/group/fetch')) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const button = (scope, name) => scope.getByRole('button', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const close = async () => {
    await activate(button(dialog, 'Cancel'));
    await dialog.waitFor({ state: 'hidden' });
  };
  try {
    await page.goto(origin + '/admin/marketing');
    await activate(button(page, 'Edit').first());
    check(await dialog.locator('button:has(.lucide-calendar-days)').innerText()
      .then(value => value.includes('2027-03-18 09:02:03') && value.includes('2027-04-19 12:05:06')),
    'Editing ISO coupon replaced its stored dates');
    check(await dialog.getByLabel('Campaign Name', { exact: true }).count() === 1, 'Coupon name lacks a field label');
    await dialog.locator('input').first().fill('ISO renamed');
    await activate(button(dialog, 'Confirm & Save'));
    await dialog.waitFor({ state: 'hidden' });
    check(coupons.length === 1 && coupons[0].started_at === Date.parse(storedCoupon.started_at) / 1000
      && coupons[0].ended_at === Date.parse(storedCoupon.ended_at) / 1000, 'Coupon rename changed validity');
    await activate(button(page, 'Edit').first());
    const valueInput = dialog.locator('label').filter({ hasText: 'Amount' }).locator('..').locator('input');
    await valueInput.fill('invalid');
    await activate(button(dialog, 'Confirm & Save'));
    await page.locator('[aria-live=polite]').getByText(/.+/).first().waitFor();
    check(await page.getByText('Enter a positive amount with at most two decimal places', { exact: true }).count() === 1,
      'Invalid coupon amount reports a time error');
    check(coupons.length === 1, 'Invalid amount was submitted');
    await close();
    await activate(page.getByRole('tab', { name: /Gift cards/i, exact: true }));
    for (const type of ['3', '2', '1']) {
      await activate(button(page, 'Edit').first());
      check(await dialog.getByLabel('Gift Card Type', { exact: true }).count() === 1, 'Template type lacks a field label');
      await dialog.locator('select').first().selectOption(type);
      if (type === '2') await dialog.locator('select').nth(1).selectOption('7');
      const count = templates.length;
      await activate(button(dialog, 'Save Template'));
      await dialog.waitFor({ state: 'hidden' });
      assert.equal(templates.length, count + 1);
      const saved = templates.at(-1);
      if (type === '3') check(saved.rewards.transfer_enable === 50 && !Object.hasOwn(saved.rewards, 'balance'),
        'Changing balance to traffic omitted the displayed 50 GB');
      if (type === '2') check(saved.rewards.plan_id === 7 && saved.rewards.expire_days === 30,
        'Changing balance to a plan omitted the displayed 30 days');
      if (type === '1') check(isDeepStrictEqual(saved.rewards, storedTemplate.rewards),
        'Untouched same-type rewards changed');
      check(isDeepStrictEqual(saved.conditions, storedTemplate.conditions), 'Stored conditions changed');
      check(isDeepStrictEqual(saved.limits, storedTemplate.limits), 'Stored limits changed');
      check(isDeepStrictEqual(saved.special_config, storedTemplate.special_config), 'Stored special fields changed');
      check(isDeepStrictEqual(saved.rewards.unknown_reward, storedTemplate.rewards.unknown_reward),
        'Unknown reward fields were removed');
    }
    assert.deepEqual(failures, []);
  } finally { if (failures.length) console.error(failures); await page.close(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) {
      const label = touch ? 'coupon 320×480 touch UTC+14' : 'coupon 1440px keyboard Pacific';
      try { await coupon(browser, touch); console.log('PASS ' + label); }
      catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
      try { await contracts(browser, touch); console.log('PASS marketing contracts ' + (touch ? 'touch' : 'keyboard')); }
      catch (error) { process.exitCode = 1; console.error('FAIL marketing contracts', error); }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
