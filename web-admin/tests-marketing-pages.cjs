const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function fixture(browser, touch, failedList, rejectRowWrites = false) {
  const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  const writes = [], rowWrites = [], errors = [];
  const totals = { templates: 51, coupons: 16, codes: 16 };
  let templateOffset = 0;
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const template = id => ({ id, name: `Template ${id}`, type: 1, type_name: 'Balance',
    status: true, sort: 0, used_count: 0, codes_count: id === 1 ? totals.codes : 0, rewards: { balance: 1000 } });
  const coupon = id => ({ id, name: `Coupon ${id}`, code: `COUPON-${id}`, type: 1,
    value: 1000, started_at: 1800000000, ended_at: 1900000000, show: true });
  const code = id => ({ id, code: `GIFT-${id}`, template_name: 'Template 1',
    status_name: 'Unused', usage_count: 0, max_usage: 1, created_at: 1800000000 });
  await page.route('**/*', route => {
    const request = route.request(), url = new URL(request.url()), file = url.pathname;
    if (url.origin !== 'https://xboard.invalid') return route.abort();
    if (file === '/admin/marketing') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const list = (key, current, size, row) => {
      if (key === failedList && current === 2) {
        return route.fulfill({ status: 400, json: { status: 'fail', message: 'Page unavailable' } });
      }
      const total = totals[key], start = (current - 1) * size;
      return ok({ data: Array.from({ length: Math.max(0, Math.min(size, total - start)) }, (_, i) => row(start + i + 1)), total });
    };
    if (file.endsWith('/gift-card/templates')) {
      return list('templates', Number(url.searchParams.get('page') || 1), Number(url.searchParams.get('per_page') || 50),
        id => template(id + templateOffset));
    }
    if (file.endsWith('/coupon/fetch')) {
      const { current, page_size: size } = request.postDataJSON();
      return list('coupons', current, size, coupon);
    }
    if (file.endsWith('/gift-card/codes')) {
      return list('codes', Number(url.searchParams.get('page') || 1), Number(url.searchParams.get('per_page') || 15), code);
    }
    if (file.endsWith('/gift-card/update-template') || file.endsWith('/gift-card/generate-codes')) {
      writes.push(request.postDataJSON());
      return ok(true);
    }
    const rowAction = /\/(coupon\/(show|drop)|gift-card\/(delete-template|delete-code))$/.exec(file)?.[1];
    if (rowAction) {
      rowWrites.push([rowAction, request.postDataJSON()]);
      if (rejectRowWrites) {
        return route.fulfill({ status: 400, json: { status: 'fail', message: `Rejected ${rowAction}` } });
      }
      if (rowAction === 'gift-card/delete-template') totals.templates--;
      if (rowAction === 'coupon/drop') totals.coupons--;
      if (rowAction === 'gift-card/delete-code') totals.codes--;
      return ok(true);
    }
    if (file.endsWith('/gift-card/statistics')) return ok({ total_stats: {
      templates_count: totals.templates, active_templates_count: totals.templates,
      codes_count: totals.codes, usages_count: 0,
    } });
    if (file.endsWith('/plan/fetch') || file.endsWith('/server/group/fetch')) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  await page.goto('https://xboard.invalid/admin/marketing');
  return { page, writes, rowWrites, errors, close: () => page.close(),
    setTemplateOffset: value => { templateOffset = value; } };
}

async function pagination(browser, touch) {
  const f = await fixture(browser, touch);
  try {
    await selectGiftCards(f.page, touch);
    await f.page.locator('[data-template-pagination]').getByRole('button', { name: 'Next page', exact: true }).click();
    await f.page.getByText('Template 51', { exact: true }).waitFor();
    const card = f.page.locator('article').filter({ hasText: 'Template 51' });
    await card.getByRole('button', { name: 'Edit', exact: true }).click();
    await f.page.getByRole('button', { name: 'Save Template', exact: true }).click();
    await f.page.getByRole('dialog').waitFor({ state: 'hidden' });
    assert.equal(f.writes[0].id, 51);
    await f.page.getByRole('button', { name: 'Bulk Card Generation', exact: true }).click();
    assert.equal(await f.page.getByLabel('Select Template', { exact: true }).inputValue(), '51');
    await f.page.getByRole('button', { name: 'Cancel', exact: true }).click();
    f.page.once('dialog', dialog => dialog.accept());
    await card.getByRole('button', { name: 'Delete', exact: true }).click();
    await templateCard(f.page, 1).waitFor();
    assert.equal(await f.page.locator('[data-template-pagination]').getByRole('button', { name: 'Next page', exact: true }).isDisabled(), true);
    assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    assert.deepEqual(f.errors, []);
  } finally { await f.close(); }
}

async function sortBoundary(browser, touch) {
  const f = await fixture(browser, touch);
  try {
    await selectGiftCards(f.page, touch);
    await f.page.getByRole('button', { name: 'Edit', exact: true }).first().click();
    const dialog = f.page.getByRole('dialog');
    await dialog.getByLabel('Sort order', { exact: true }).fill('9007199254740992');
    await dialog.getByRole('button', { name: 'Save Template', exact: true }).click();
    await f.page.getByText('Check the reward, condition and limit values. Counts must be whole numbers.', { exact: true }).waitFor();
    assert.equal(f.writes.length, 0, 'Unsafe sort was serialized and sent');
    assert.equal(await dialog.isVisible(), true);
    await dialog.getByLabel('Sort order', { exact: true }).fill('2');
    await dialog.getByRole('button', { name: 'Save Template', exact: true }).click();
    await dialog.waitFor({ state: 'hidden' });
    assert.equal(f.writes[0].sort, 2);
    assert.deepEqual(f.errors, []);
  } finally { await f.close(); }
}

const button = (scope, name) => scope.getByRole('button', { name, exact: true });
const activate = (target, touch) => touch ? target.tap() : target.press('Enter');
const selectGiftCards = (page, touch) => activate(page.getByRole('tab', { name: /Gift cards/i }), touch);

const counter = (page, name, count) => page.getByText(name, { exact: true }).locator('..')
  .getByText(String(count), { exact: true });
const templateCard = (page, id) => page.locator('article').filter({
  has: page.getByText(`Template ${id}`, { exact: true }),
});
const listRow = (page, text) => page.getByRole('row').filter({
  has: page.getByText(text, { exact: true }),
});

async function rejectedRowWrites(browser, touch) {
  const { page, rowWrites, errors, close } = await fixture(browser, touch, undefined, true);
  const alerts = page.locator('[aria-live="polite"]');
  const run = async (action, id, control, confirm) => {
    if (confirm) page.once('dialog', dialog => dialog.accept());
    await activate(control, touch);
    const message = alerts.getByText(`Rejected ${action}`, { exact: true });
    await message.waitFor();
    assert.equal(await message.count(), 1);
    await activate(button(message.locator('..'), 'Dismiss notification'), touch);
    assert.deepEqual(rowWrites.at(-1), [action, { id }]);
  };
  try {
    const toggle = page.getByRole('switch', { name: 'Enable Coupon 1', exact: true });
    await run('coupon/show', 1, toggle, false);
    assert.equal(await toggle.getAttribute('aria-checked'), 'true');
    const coupon = listRow(page, 'COUPON-1');
    await run('coupon/drop', 1, button(coupon, 'Delete'), true);
    assert.equal(await coupon.isVisible(), true);
    await selectGiftCards(page, touch);
    const template = templateCard(page, 1);
    await run('gift-card/delete-template', 1, button(template, 'Delete'), true);
    assert.equal(await template.isVisible(), true);
    const code = listRow(page, 'GIFT-1');
    await run('gift-card/delete-code', 1, button(code, 'Delete'), true);
    assert.equal(await code.isVisible(), true);
    assert.equal(rowWrites.length, 4);
    assert.deepEqual(errors, []);
  } finally { await close(); }
}

async function deletionCounters(browser, touch, key) {
  const { page, rowWrites, errors, close } = await fixture(browser, touch);
  try {
    await selectGiftCards(page, touch);
    const templates = key === 'templates';
    const pagination = templates
      ? page.locator('[data-template-pagination]')
      : page.getByRole('tabpanel').locator('table').locator('../..');
    const name = templates ? 'Total Gift Card Templates' : 'Total Cards Issued';
    await counter(page, name, templates ? 51 : 16).waitFor();
    if (templates) await counter(page, 'Active Templates', 51).waitFor();
    else await templateCard(page, 1).getByText('Balance · Used 0 / 16 total', { exact: true }).waitFor();
    await activate(button(pagination, 'Next page'), touch);
    const removed = templates ? templateCard(page, 51) : listRow(page, 'GIFT-16');
    page.once('dialog', dialog => dialog.accept());
    await activate(button(removed, 'Delete'), touch);
    await removed.waitFor({ state: 'hidden' });
    assert.deepEqual(rowWrites, [[templates ? 'gift-card/delete-template' : 'gift-card/delete-code',
      { id: templates ? 51 : 16 }]]);
    // Check both affected counters, even when the first one is stale.
    const expected = [counter(page, name, templates ? 50 : 15),
      templates ? counter(page, 'Active Templates', 50)
        : templateCard(page, 1).getByText('Balance · Used 0 / 15 total', { exact: true })];
    const result = await Promise.allSettled(expected.map(locator => locator.waitFor()));
    assert.deepEqual(result.map(item => item.status), ['fulfilled', 'fulfilled'],
      templates ? 'Total and active template counts must both refresh' : 'Global and template code counts must both refresh');
    assert.deepEqual(errors, []);
  } finally { await close(); }
}

async function generationTemplateRefresh(browser, touch) {
  const f = await fixture(browser, touch);
  const { page } = f;
  try {
    await selectGiftCards(page, touch);
    await activate(button(page, 'Bulk Card Generation'), touch);
    const dialog = page.getByRole('dialog');
    const selector = dialog.getByLabel('Select Template', { exact: true });
    const submit = dialog.locator('button[type=submit]');
    assert.equal(await selector.inputValue(), '1');
    await dialog.getByLabel('Quantity', { exact: true }).fill('12');
    const refreshTemplates = async offset => {
      f.setTemplateOffset(offset);
      const replaced = page.waitForResponse(response => response.url().includes('/gift-card/templates'));
      await page.evaluate(() => window.dispatchEvent(new Event('visibilitychange')));
      await replaced;
    };
    await refreshTemplates(1);
    await selector.locator('option[value="1"]').waitFor({ state: 'detached' });

    // Submit the form directly to exercise the handler guard as well as the button.
    const request = page.waitForRequest(r => r.url().endsWith('/gift-card/generate-codes'), { timeout: 500 })
      .then(r => r.postDataJSON(), () => null);
    await submit.evaluate(el => el.form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true })));
    const stale = await request;
    assert.equal(stale, null, `An unavailable selection was submitted as template ${stale?.template_id}`);
    assert.equal(await selector.inputValue(), '');
    assert.equal(await submit.isDisabled(), true);
    assert.equal(await dialog.getByLabel('Quantity', { exact: true }).inputValue(), '12');

    await refreshTemplates(0);
    await selector.locator('option[value="1"]').waitFor({ state: 'attached' });
    assert.equal(await selector.inputValue(), '', 'Reappearing options still require an explicit selection');
    await selector.selectOption('3');
    await activate(submit, touch);
    await dialog.waitFor({ state: 'hidden' });
    assert.deepEqual(f.writes.map(body => [body.template_id, body.count]), [[3, 12]]);
    assert.deepEqual(f.errors, []);
  } finally { await f.close(); }
}

async function listPage(browser, touch, key, fail) {
  const { page, errors, close } = await fixture(browser, touch, fail ? key : undefined);
  try {
    if (key !== 'coupons') await selectGiftCards(page, touch);
    const panel = page.getByRole('tabpanel');
    const pagination = key === 'templates'
      ? panel.locator('[data-template-pagination]')
      : panel.locator('table').locator('../..');
    const marker = key === 'templates' ? 'Template ' : key === 'coupons' ? 'COUPON-' : 'GIFT-';
    const content = key === 'templates' ? panel.locator('article') : panel.getByRole('table');
    const firstRow = content.getByText(`${marker}1`, { exact: true });
    await firstRow.waitFor();
    await activate(button(pagination, 'Next page'), touch);
    if (fail) {
      const error = panel.getByRole('alert');
      await error.waitFor();
      assert.equal(await button(error, 'Retry').isEnabled(), true);
      await activate(button(error.locator('..'), 'Previous page'), touch);
      await error.waitFor({ state: 'hidden' });
    } else {
      const lastRow = panel.getByRole('row').filter({ hasText: `${marker}16` });
      await lastRow.waitFor();
      page.once('dialog', dialog => dialog.accept());
      await activate(button(lastRow, 'Delete'), touch);
    }
    await firstRow.waitFor();
    if (!fail) await pagination.locator('button:disabled').filter({ hasText: 'Next page' }).waitFor();
    assert.deepEqual(errors, []);
  } finally { await close(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    const cases = [['template pagination', pagination], ['sort boundary', sortBoundary],
      ['row write errors', rejectedRowWrites], ['generation template refresh', generationTemplateRefresh],
      ...['templates', 'codes'].map(key => [`${key} refresh counters after deletion`, (browser, touch) => deletionCounters(browser, touch, key)]),
      ...['coupons', 'templates', 'codes'].map(key => [`${key} recover failed page`, (browser, touch) => listPage(browser, touch, key, true)]),
      ...['coupons', 'codes'].map(key => [`${key} clamp empty last page`, (browser, touch) => listPage(browser, touch, key, false)])];
    for (const touch of [false, true]) for (const [name, run] of cases) {
      if (process.env.TEST_FILTER && !name.includes(process.env.TEST_FILTER)) continue;
      try { await run(browser, touch); console.log(`PASS ${name} ${touch ? '320 touch' : '1440 keyboard'}`); }
      catch (error) { process.exitCode = 1; console.error(`FAIL ${name} ${touch ? '320 touch' : '1440 keyboard'}`, error); }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
