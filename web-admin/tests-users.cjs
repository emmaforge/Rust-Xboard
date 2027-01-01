// Local browser regression. Run from the repository root after building web-admin.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function test(browser, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 980 } });
  page.setDefaultTimeout(9000);
  const origin = 'https://xboard.invalid', dist = path.resolve(process.env.ADMIN_DIST || 'web-admin/dist');
  const failures = [], assignments = [], resets = [], batches = [];
  const check = (v, message) => { if (!v) failures.push(message); };
  page.on('pageerror', e => failures.push(e.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.copies = [];
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: async s => window.copies.push(s) } });
  });
  const user = { id: 9, email: 'member@example.invalid', balance_cents: 0, commission_balance_cents: 0,
    total_used: 0, online_count: 0, transfer_enable: 1024, u: 2, d: 3, banned: false, is_admin: false,
    is_staff: false, uuid: 'fixture', expired_at: null, subscribe_url: '' };
  let orderNo = ' ', failList = true, failDetail = true, gate;
  const edits = [];
  let failEdit = true;
  const oldUrl = origin + '/before', newUrl = origin + '/after';
  const rows = { total: 1, data: [user] };
  const order = { id: 4, trade_no: 'ADMIN-4', type: 5, status: 5, user_id: user.id, total_amount: 2500 };
  let details;
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file === '/users') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (file.endsWith('/plan/fetch')) return json([{ id: 7, name: 'Basic', prices: { monthly: 1245 } }]);
    if (file.endsWith('/user/fetch')) {
      if (req.postDataJSON().page_size === 10) return json(details);
      if (gate) { gate.started.resolve(); await gate.release.promise; }
      return json(failList ? null : rows);
    }
    if (file.endsWith('/user/batchResetSecret')) {
      resets.push(req.postDataJSON());
      user.subscribe_url = newUrl;
      return json({ succeeded: 1, failed: 0, items: [{ id: user.id, success: true }] });
    }
    if (/\/user\/batch(SetBanned|Destroy|ResetTraffic)$/.test(file)) {
      const body = req.postDataJSON();
      batches.push({ op: file.split('/').at(-1), ...body });
      const items = body.ids.map(id => ({ id, success: body.ids.length === 1 || id === 9 }));
      const succeeded = items.filter(i => i.success).length;
      return json({ items, succeeded, failed: items.length - succeeded });
    }
    if (file.endsWith('/order/assign')) {
      assignments.push(req.postDataJSON());
      return json(orderNo);
    }
    if (file.endsWith('/user/update')) {
      edits.push(req.postDataJSON());
      return failEdit ? route.fulfill({ status: 422, json: { message: 'Fixture save declined' } }) : json(true);
    }
    if (file.endsWith('/order/fetch')) return json(failDetail ? null : details);
    if (file.endsWith('/stat/getStatUser')) return json(details);
    return file.startsWith('/api/') ? json({}) : route.abort();
  });
  const button = name => page.getByRole('button', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const row = page.getByText(user.email, { exact: true }).first();
  const confirm = dialog.getByRole('button', { name: 'Confirm', exact: true });
  const copy = button('Copy subscribe URL');
  const twice = el => el.evaluate(b => { b.click(); b.click(); });
  const actions = page.getByTitle('Actions', { exact: true }).first();
  const activate = el => touch ? el.tap() : el.click();
  const menu = () => activate(actions);
  const open = async name => { await menu(); await activate(button(name)); };
  const close = async () => { await page.keyboard.press('Escape'); await dialog.waitFor({ state: 'hidden' }); };
  try {
    await page.goto(origin + '/users');
    await page.getByText(/No records yet|Failed to load, please retry/).first().waitFor();
    failList = false;
    const retry = button('Retry');
    check(await retry.isVisible(), 'user list failure reported as empty');
    if (await retry.isVisible()) await retry.click();
    else await page.reload();
    await row.waitFor();
    const filters = button('Advanced Filter');
    await activate(filters);
    await activate(button('Add Filter Condition'));
    const secondValue = dialog.getByPlaceholder('Enter a match value...').nth(1);
    check((await secondValue.boundingBox()).width >= (touch ? 160 : 120), 'advanced filter input too narrow');
    check((await dialog.getByRole('combobox', { name: 'Filter field 2' }).count()) === 1, 'advanced filter field has no label');
    await close();
    await page.waitForTimeout(250);
    check(await filters.evaluate(el => el === document.activeElement), 'filter did not restore focus');
    if (!touch) {
      await actions.press('Enter');
      check(await button('Edit').evaluate(el => el === document.activeElement), 'row menu did not take keyboard focus');
      await page.keyboard.press('Escape');
      check(await actions.evaluate(el => el === document.activeElement), 'row menu did not restore keyboard focus');
    }
    await open('Edit');
    const remarks = dialog.getByLabel('Internal Admin Remarks', { exact: true });
    check(await remarks.count() === 1, 'remarks label not associated');
    const input = (await remarks.count()) ? remarks : dialog.locator('textarea');
    await input.fill('Fixture note');
    await twice(button('Save User Changes'));
    await page.getByText('Fixture save declined', { exact: true }).waitFor();
    assert.equal(await input.inputValue(), 'Fixture note');
    assert.deepEqual(edits, [{ id: 9, remarks: 'Fixture note' }]);
    failEdit = false;
    await activate(button('Save User Changes'));
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForTimeout(250);
    check(await actions.evaluate(el => el === document.activeElement), 'edit did not restore focus');
    assert.deepEqual(edits, [{ id: 9, remarks: 'Fixture note' }, { id: 9, remarks: 'Fixture note' }]);
    await row.waitFor();
    await open('Copy subscribe URL');
    await page.getByText('Subscription link unavailable. The clipboard was not changed.', { exact: true }).waitFor();
    check(await page.evaluate(() => window.copies.length === 0), 'blank link overwrote clipboard');
    user.subscribe_url = oldUrl;
    await page.reload();
    await row.waitFor();
    await open('Copy subscribe URL');
    assert.deepEqual(await page.evaluate(() => window.copies), [oldUrl]);
    await open('Reset UUID & subscribe URL');
    gate = { started: Promise.withResolvers(), release: Promise.withResolvers() };
    const refresh = page.waitForResponse('**/user/fetch');
    await twice(confirm);
    await Promise.race([gate.started.promise, page.waitForTimeout(4000).then(() => { throw Error('no refresh'); })]);
    await menu();
    check(await copy.isDisabled(), 'old link copy available while refreshing');
    gate.release.resolve();
    gate = undefined;
    await refresh;
    await page.waitForFunction(() => ![...document.querySelectorAll('button')].some(b => b.innerText === 'Copy subscribe URL' && b.disabled));
    if (await copy.isVisible()) await copy.click();
    else await open('Copy subscribe URL');
    check(await page.evaluate(url => window.copies.at(-1) === url, newUrl), 'stale link copied from open menu');
    check(resets.length === 1, 'repeat reset');
    assert.deepEqual(resets[0], { ids: [9] });
    await open('Reset UUID & subscribe URL');
    failList = true;
    await confirm.click();
    await retry.waitFor();
    assert.equal(await row.count(), 0);
    assert.equal(await copy.count(), 0);
    assert.deepEqual(await page.evaluate(() => window.copies), [oldUrl, newUrl]);
    failList = false;
    rows.data.push({ ...user, id: 10, email: 'second@example.invalid' });
    rows.total = 2;
    await retry.click();
    await row.waitFor();
    const select = id => page.getByTitle('Select User #' + id, { exact: true });
    const runBatch = async (label, expected) => {
      const count = batches.length;
      await button(label).click();
      const updated = page.waitForResponse('**/user/fetch');
      await twice(confirm);
      await updated;
      await dialog.waitFor({ state: 'hidden' });
      assert.equal(batches.length, count + 1);
      assert.deepEqual(batches.at(-1), expected);
    };
    await page.getByTitle('Select All on Page').check();
    await runBatch('Batch Ban', { op: 'batchSetBanned', ids: [9, 10], banned: true });
    assert.equal(await select(9).isChecked(), false);
    assert.equal(await select(10).isChecked(), true);
    await runBatch('Batch Unban', { op: 'batchSetBanned', ids: [10], banned: false });
    for (const [label, body] of [['Batch Reset Traffic', { op: 'batchResetTraffic' }],
      ['Batch Delete', { op: 'batchDestroy', confirm_destroy: true }]]) {
      await select(10).check();
      await button(label).click();
      await close();
      assert.equal(await select(10).isChecked(), true);
      await runBatch(label, { ...body, ids: [10] });
      assert.equal(await select(10).isChecked(), false);
    }
    await open('Assign order');
    for (const name of ['Select plan', 'Billing period', 'Amount (¥)']) {
      check(await dialog.getByLabel(name, { exact: true }).count() === 1, `unassociated assignment label ${name}`);
    }
    await dialog.locator('select').first().selectOption('7');
    const amount = dialog.locator('input[inputmode=decimal]');
    await amount.fill('12.01');
    await twice(confirm);
    await page.getByText(/Order assigned|Failed to assign order/).first().waitFor();
    check(assignments.length === 1, 'repeat assignment');
    check(await dialog.isVisible(), 'blank order number closed draft');
    if (await dialog.isVisible()) {
      assert.equal(await amount.inputValue(), '12.01');
      orderNo = 'MANUAL-01';
      await confirm.click();
      await dialog.waitFor({ state: 'hidden' });
      assert.deepEqual(assignments.at(-1), { email: user.email, plan_id: 7, period: 'monthly', total_amount: 1201 });
    }
    await open('Their orders');
    await dialog.getByText(/No orders yet|Failed to load, please retry/).waitFor();
    check(await retry.isVisible(), 'order read failure reported as empty');
    failDetail = false;
    details = { data: [order], total: 1 };
    if (await retry.isVisible()) await retry.click();
    else { await close(); await open('Their orders'); }
    await dialog.getByText('ADMIN-4').waitFor();
    check(await dialog.getByText('Refunded').isVisible(), 'refund status not labeled');
    await close();
    for (const [name, fixture] of [['Their orders', order], ['Their invites', user],
      ['Their traffic records', { u: 10, d: 20, record_at: 1700000000 }]]) {
      details = { total: 10, data: Array.from({ length: 10 }, (_, i) => ({ ...fixture, id: i + 1 })) };
      await open(name);
      await dialog.locator('tbody tr').nth(9).waitFor();
      check(await dialog.getByRole('button', { name: 'Next page' }).isDisabled(), name + ' extra last page');
      await close();
    }
    assert.deepEqual(failures, []);
    console.log(`PASS users ${touch ? '320px touch' : '1440px desktop'} filters, edit, subscription copy, dispatch and history`);
  } catch (err) {
    console.error(failures, (await page.locator('body').innerText()).slice(-420));
    throw err;
  } finally { gate?.release.resolve(); await page.close(); }
}

async function boundaries(browser, touch) {
  const origin = 'https://xboard.invalid';
  const dist = path.resolve(process.env.ADMIN_DIST || 'web-admin/dist');
  const failures = [];
  async function scenario(name, action) {
    if (process.env.USERS_SCENARIOS && !process.env.USERS_SCENARIOS.split(',').includes(name)) return;
    const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
      viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 980 } });
    page.setDefaultTimeout(5000);
    const state = { updates: [], pages: [], total: 16, failPlan: name === 'plans', failHistory: true };
    const user = { id: 9, email: 'boundary@example.invalid', balance_cents: 0, commission_balance_cents: 0,
      total_used: 0, online_count: 0, transfer_enable: name === 'valid-edits' ? 2_000_000 * 1_073_741_824 : 1024, u: 2, d: 3, banned: false,
      is_admin: false, is_staff: false, uuid: 'boundary', expired_at: Date.UTC(9999, 11, 31, 15, 59, 59) / 1000 };
    const errors = [];
    page.on('pageerror', error => errors.push(error.message));
    await page.addInitScript(() => {
      localStorage.setItem('xboard_admin_locale', 'en');
      localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    });
    await page.route('**/*', async route => {
      const request = route.request(), url = new URL(request.url()), file = url.pathname;
      if (url.origin !== origin) return route.abort();
      if (file === '/users') return route.fulfill({ path: path.join(dist, 'index.html') });
      if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
      const json = data => route.fulfill({ json: { status: 'success', data } });
      const error = () => route.fulfill({ status: 422, json: { message: 'Fixture read declined' } });
      if (file.endsWith('/plan/fetch')) return state.failPlan ? error() : json([{ id: 7, name: 'Basic', prices: { monthly: 1245 } }]);
      if (file.endsWith('/user/fetch')) {
        const body = request.postDataJSON();
        state.pages.push(body.current);
        const data = body.current === 1 ? Array.from({ length: 15 }, (_, i) => ({ ...user, id: 9 + i,
          email: i ? `member${i}@example.invalid` : user.email })) : state.total === 16 ? [{ ...user, id: 24, email: 'last@example.invalid' }] : [];
        return json({ total: state.total, data });
      }
      if (file.endsWith('/user/update')) { state.updates.push(request.postDataJSON()); return json(true); }
      if (file.endsWith('/user/batchDestroy')) {
        state.total = 15;
        return json({ succeeded: 1, failed: 0, items: [{ id: 24, success: true }] });
      }
      if (file.endsWith('/order/fetch')) {
        const body = request.postDataJSON();
        if (body.current === 2 && state.failHistory) return error();
        return json({ total: 11, data: Array.from({ length: 10 }, (_, i) => ({ id: i + 1,
          trade_no: `BOUNDARY-${i + 1}`, type: 5, status: 0, user_id: user.id, total_amount: 0 })) });
      }
      if (file.endsWith('/stat/getStatUser')) return json({ total: 0, data: [] });
      return file.startsWith('/api/') ? json({}) : route.abort();
    });
    const button = name => page.getByRole('button', { name, exact: true });
    const dialog = page.getByRole('dialog');
    const activate = locator => touch ? locator.tap() : locator.click();
    const open = async name => { await activate(page.getByTitle('Actions', { exact: true }).first()); await activate(button(name)); };
    try {
      await page.goto(origin + '/users');
      await page.getByText(user.email, { exact: true }).waitFor();
      await action({ page, state, user, button, dialog, open, activate });
      assert.deepEqual(errors, []);
      console.log(`PASS users boundary ${name} ${touch ? 'touch' : 'desktop'}`);
    } catch (error) {
      failures.push(`${name}: ${error.message}`);
      console.error(`FAIL users boundary ${name} ${touch ? 'touch' : 'desktop'}: ${error.message}`);
      console.error('Boundary state', JSON.stringify(state), (await page.locator('body').innerText()).slice(-1600));
    } finally { await page.close(); }
  }
  await scenario('expiry', async ({ page, state, button, dialog, open, activate }) => {
    await open('Edit');
    await activate(button('+7d'));
    const value = await dialog.locator('input[type=date]').inputValue();
    assert.match(value, /^10000-/);
    const response = page.waitForResponse('**/user/update');
    await activate(button('Save User Changes'));
    await Promise.race([response, page.getByText('Invalid expiry date; save cancelled. Clear the date only to remove expiry.', { exact: true }).waitFor()]);
    assert.deepEqual(state.updates, [], 'invalid expiry sent a destructive clear');
    assert.equal(await dialog.locator('input[type=date]').inputValue(), value);
  });
  await scenario('quota', async ({ page, state, button, dialog, open, activate }) => {
    await open('Edit');
    await dialog.getByLabel('Total Traffic Quota (GB)', { exact: true }).fill('1' + '0'.repeat(300));
    const response = page.waitForResponse('**/user/update');
    await activate(button('Save User Changes'));
    await Promise.race([response, page.getByText('Invalid numeric value; save cancelled (not treated as 0)', { exact: true }).waitFor()]);
    assert.deepEqual(state.updates, [], 'overflow quota reached the API');
    await dialog.getByLabel('Total Traffic Quota (GB)', { exact: true }).fill('8388608');
    await activate(button('Save User Changes'));
    await page.getByText('Invalid numeric value; save cancelled (not treated as 0)', { exact: true }).first().waitFor();
    assert.deepEqual(state.updates, [], 'unsafe integer byte count reached the API');
  });
  await scenario('last-page', async ({ page, button, dialog, activate }) => {
    await activate(button('Next page'));
    await page.getByText('last@example.invalid', { exact: true }).waitFor();
    await page.getByTitle('Select User #24', { exact: true }).check();
    await activate(button('Batch Delete'));
    await activate(dialog.getByRole('button', { name: 'Confirm', exact: true }));
    await page.getByText('boundary@example.invalid', { exact: true }).waitFor({ timeout: 1500 });
    assert.equal(await button('Previous page').isDisabled(), true);
  });
  await scenario('plans', async ({ page, state, button, dialog, open, activate }) => {
    await open('Edit');
    await dialog.getByRole('alert').filter({ hasText: 'Failed to load, please retry' }).waitFor({ timeout: 1500 });
    state.failPlan = false;
    await activate(dialog.getByRole('button', { name: 'Retry', exact: true }));
    await dialog.getByLabel('Current Subscription Plan', { exact: true }).locator('option[value="7"]').waitFor({ state: 'attached' });
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    state.failPlan = true;
    await page.reload();
    await page.getByText('boundary@example.invalid', { exact: true }).waitFor();
    await activate(button('Create User'));
    await dialog.getByRole('alert').filter({ hasText: 'Failed to load, please retry' }).waitFor({ timeout: 1500 });
  });
  await scenario('history-page', async ({ page, button, dialog, open, activate }) => {
    await open('Their orders');
    await dialog.getByText('BOUNDARY-1', { exact: true }).waitFor();
    await activate(dialog.getByRole('button', { name: 'Next page', exact: true }));
    await dialog.getByRole('alert').filter({ hasText: 'Failed to load, please retry' }).waitFor();
    const previous = dialog.getByRole('button', { name: 'Previous page', exact: true });
    await previous.waitFor({ timeout: 1500 });
    await activate(previous);
    await dialog.getByText('BOUNDARY-1', { exact: true }).waitFor();
  });
  await scenario('valid-edits', async ({ page, state, button, dialog, open, activate }) => {
    await open('Edit');
    await dialog.getByLabel('Internal Admin Remarks', { exact: true }).fill('Keep original byte fields');
    await activate(button('Save User Changes'));
    await dialog.waitFor({ state: 'hidden' });
    assert.deepEqual(state.updates, [{ id: 9, remarks: 'Keep original byte fields' }]);
    await open('Edit');
    await dialog.getByLabel('Total Traffic Quota (GB)', { exact: true }).fill('0.01');
    await dialog.locator('input[type=date]').fill('');
    await activate(button('Save User Changes'));
    await dialog.waitFor({ state: 'hidden' });
    assert.deepEqual(state.updates.at(-1), { id: 9, transfer_enable: 10_737_418, expired_at: null });
  });
  await scenario('history-focus', async ({ page, dialog, open }) => {
    for (const name of ['Their orders', 'Their invites', 'Their traffic records']) {
      await open(name);
      await dialog.waitFor();
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      await page.waitForTimeout(250);
      assert.equal(await page.getByTitle('Actions', { exact: true }).first()
        .evaluate(el => el === document.activeElement), true, name + ' did not restore row focus');
    }
  });
  await scenario('menu-tab', async ({ page, button, activate }) => {
    const trigger = page.getByTitle('Actions', { exact: true }).first();
    await activate(trigger);
    await button('Edit').waitFor();
    await page.keyboard.press('Shift+Tab');
    await button('Edit').waitFor({ state: 'hidden' });
    assert.equal(await trigger.evaluate(el => el === document.activeElement), true);
    await activate(trigger);
    await button('Edit').waitFor();
    await button('Delete').focus();
    await page.keyboard.press('Tab');
    await button('Edit').waitFor({ state: 'hidden' });
    assert.equal(await trigger.evaluate(el => el === document.activeElement), true);
  });
  return failures;
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try {
    if (process.env.USERS_BOUNDARIES !== '1') { await test(browser, false); await test(browser, true); }
    const failures = [...await boundaries(browser, false), ...await boundaries(browser, true)];
    assert.deepEqual(failures, []);
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
