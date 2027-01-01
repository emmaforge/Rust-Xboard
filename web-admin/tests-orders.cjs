// Local, simulated responses against the web-admin production build.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function test(browser, touch) {
  const page = await browser.newPage({
    serviceWorkers: 'block',
    hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(9000);
  const origin = 'https://xboard.invalid';
  const dist = path.resolve('web-admin/dist');
  await page.addInitScript(() => {
    if (!localStorage.getItem('xboard_admin_locale')) localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const failures = [], writes = [];
  const check = (v, msg) => { if (!v) failures.push(msg); };
  page.on('pageerror', e => failures.push(e.message));
  const base = {
    id: 7, trade_no: 'TEST-7', status: 0, type: 1, plan_id: 7, period: 'month_price',
    user_id: 3, total_amount: 2010, handling_amount: 111, commission_status: 0,
    commission_balance: 0, user_email: 'ui@example.invalid', created_at: '2026-01-01T00:00:00Z',
  };
  const done = { ...base, id: 8, trade_no: 'TEST-8', status: 3, commission_balance: 100 };
  let detail = done, fail = true, ok = false, assigned = '', query;
  let total = 17, shrinkOnCancel = false;
  await page.route('**/*', route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    if (file === '/orders') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (file.endsWith('/plan/fetch')) return json([{ id: 7, name: 'Basic' }]);
    if (file.endsWith('/order/fetch')) {
      query = req.postDataJSON();
      const credited = query.filter.some(({ id, value }) => id === 'status' && value === 4);
      return json(fail ? null : credited
        ? { total: 1, data: [{ ...done, status: 4 }] }
        : { total, data: query.current <= Math.ceil(total / 15) ? (total === 1 ? [done] : [base, done]) : [] });
    }
    if (file.endsWith('/order/detail')) return json(detail);
    if (/\/order\/(paid|update|cancel|assign)$/.test(file)) {
      writes.push({ op: file.split('/').at(-1), ...req.postDataJSON() });
      if (file.endsWith('/cancel') && shrinkOnCancel) total = 1;
      return json(file.endsWith('/assign') ? assigned : ok);
    }
    return file.startsWith('/api/') ? json({}) : route.abort();
  });
  const button = name => page.getByRole('button', { name, exact: true });
  const title = name => page.getByTitle(name, { exact: true });
  const dialog = page.getByRole('dialog');
  const doubleClick = el => el.evaluate(b => { b.click(); b.click(); });
  const row = page.getByText('TEST-7', { exact: true }).first();
  const cancel = title('Cancel Order'), paid = title('Manually Confirm Paid');
  const approve = button('Approve & Issue');
  const close = async () => {
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
  };
  const activate = locator => touch ? locator.tap() : locator.press('Enter');
  try {
    await page.goto(origin + '/admin/orders');
    await page.getByText(/Failed to load, please retry|No records yet/).first().waitFor();
    fail = false;
    const retry = button('Retry');
    check(await retry.isVisible(), 'list failure reported as empty');
    if (await retry.isVisible()) await retry.click();
    else await page.reload();
    await row.waitFor();
    check(await page.getByText('Order Amount', { exact: true }).first().isVisible(), 'unpaid order labeled paid');
    await activate(title('View Details').first());
    await dialog.getByText(/TEST-8|Failed to load, please retry/).first().waitFor();
    check(!await dialog.getByText('TEST-8').isVisible(), 'wrong order detail');
    if (await retry.isVisible()) {
      detail = { ...base, trade_no: 'WRONG-TRADE' };
      const mismatch = page.waitForResponse('**/order/detail');
      await retry.click();
      await mismatch;
      await page.waitForFunction(() => [...document.querySelectorAll('button')].some(b => b.innerText === 'Retry' && !b.disabled));
      assert.equal(await dialog.getByText('WRONG-TRADE').count(), 0);
      detail = base;
      await retry.click();
      await dialog.getByText('¥20.10').waitFor();
      check(await dialog.getByText('¥21.21').isVisible(), 'missing fee in total');
      check(await dialog.getByText('¥1.11').isVisible(), 'missing separate fee');
    }
    await close();
    await page.waitForFunction(() => document.activeElement?.getAttribute('title') === 'View Details', { }, { timeout: 500 })
      .catch(() => {});
    check(await title('View Details').first().evaluate(el => el === document.activeElement), 'detail did not return focus');
    const confirmed = page.getByText('Click again to confirm');
    await cancel.click();
    await confirmed.waitFor();
    await confirmed.waitFor({ state: 'hidden' });
    await cancel.click();
    await confirmed.waitFor();
    assert.equal(writes.length, 0);
    const next = page.waitForResponse('**/order/fetch');
    await button('Next page').click();
    await next;
    await row.waitFor();
    assert.equal(query.current, 2);
    assert.equal(await confirmed.isVisible(), false);
    await paid.click();
    const fetched = page.waitForResponse('**/order/fetch');
    await page.getByPlaceholder(/Search by order no/).fill(' TEST-7 ');
    await fetched;
    await row.waitFor();
    assert.deepEqual(query.filter, [{ id: 'trade_no', value: 'TEST-7' }]);
    assert.equal(query.current, 1);
    check(!await page.getByText('Click again to confirm').isVisible(), 'confirmation survived a filter change');
    await cancel.click();
    assert.equal(writes.length, 0);
    const rejection = page.waitForResponse('**/order/cancel');
    await doubleClick(cancel);
    await rejection;
    await page.getByText(/Order cancelled|Operation failed/).first().waitFor();
    check(!await page.getByText('Order cancelled').first().isVisible(), 'cancel false shown as success');
    check(writes.length === 1, 'cancel submitted twice');
    await page.waitForFunction(() => !document.querySelector('tbody button:disabled'));
    const commission = page.waitForResponse('**/order/update');
    await doubleClick(approve);
    await commission;
    await page.waitForFunction(() => !document.querySelector('tbody button:disabled'));
    check(writes.filter(w => w.op === 'update').length === 1, 'commission submitted twice');
    check(!await page.getByText('Commission review status updated').first().isVisible(), 'commission false shown as success');
    assert.deepEqual(writes.at(-1), { op: 'update', trade_no: 'TEST-8', commission_status: 1 });
    ok = 'false';
    await paid.click();
    const invalid = page.waitForResponse('**/order/fetch');
    await paid.click();
    await invalid;
    await page.waitForFunction(() => !document.querySelector('tbody button:disabled'));
    assert.equal(await page.getByText(/Order manually confirmed as paid/).count(), 0);
    ok = true;
    await approve.click();
    await page.getByText('Commission review status updated').first().waitFor();
    await cancel.click();
    await cancel.click();
    await page.getByText('Order cancelled').first().waitFor();
    assert.deepEqual(writes.at(-1), { op: 'cancel', trade_no: 'TEST-7' });
    await paid.click();
    const accepted = page.waitForResponse('**/order/paid');
    await doubleClick(paid);
    await accepted;
    await page.getByText(/Order manually confirmed as paid/).first().waitFor();
    check(writes.filter(w => w.op === 'paid').length === 2, 'paid submitted twice');
    assert.deepEqual(writes.at(-1), { op: 'paid', trade_no: 'TEST-7' });
    const changedFilter = page.waitForResponse('**/order/fetch');
    await page.getByPlaceholder(/Search by order no/).fill(' TEST- ');
    await changedFilter;
    await row.waitFor();
    const lastPage = page.waitForResponse(response =>
      response.url().endsWith('/order/fetch') && response.request().postDataJSON().current === 2);
    await button('Next page').click();
    await lastPage;
    await row.waitFor();
    shrinkOnCancel = true;
    const refreshLastPage = page.waitForResponse(response =>
      response.url().endsWith('/order/fetch') && response.request().postDataJSON().current === 2);
    await cancel.click();
    await doubleClick(cancel);
    await refreshLastPage;
    await page.waitForFunction(() =>
      [...document.querySelectorAll('button')].some(b => b.textContent?.trim() === 'Previous page' && b.disabled),
      null, { timeout: 2000 },
    ).catch(() => failures.push('order listing remained on an unavailable last page'));
    await page.getByText('TEST-8', { exact: true }).waitFor({ timeout: 1500 })
      .catch(() => failures.push('orders did not reload on the last available page'));
    check(query.current === 1, 'order listing did not request page 1 after the total dropped');
    assert.deepEqual(query.filter, [{ id: 'trade_no', value: 'TEST-' }]);
    assert.deepEqual(writes.at(-1), { op: 'cancel', trade_no: 'TEST-7' });
    await activate(button('Manually Dispatch Order'));
    check(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1), 'dispatch dialog overflows horizontally');
    check(await dialog.getByLabel('Target User Email', { exact: true }).count() === 1, 'dispatch email label not associated');
    check(await dialog.getByLabel('Assigned Plan', { exact: true }).count() === 1, 'dispatch plan label not associated');
    check(await dialog.getByLabel('Billing Cycle', { exact: true }).count() === 1, 'dispatch period label not associated');
    check(await dialog.getByLabel('Custom Order Amount (¥)', { exact: true }).count() === 1, 'dispatch amount label not associated');
    await dialog.locator('input[type=email]').fill(base.user_email);
    await dialog.locator('select').first().selectOption('7');
    const amount = dialog.locator('input[inputmode=decimal]');
    await amount.fill('10.01');
    const assign = page.waitForResponse('**/order/assign');
    await doubleClick(button('Create Order'));
    await assign;
    await page.getByText(/Manual order created|Failed to dispatch order/).first().waitFor();
    check(await dialog.isVisible(), 'empty order number accepted');
    check(writes.filter(w => w.op === 'assign').length === 1, 'dispatch submitted twice');
    if (await dialog.isVisible()) {
      assert.equal(await amount.inputValue(), '10.01');
      assigned = 'ASSIGNED-9';
      await button('Create Order').click();
      await dialog.waitFor({ state: 'hidden' });
      assert.deepEqual(writes.at(-1), { op: 'assign', email: base.user_email, plan_id: 7,
        period: 'month_price', total_amount: 1001 });
      await button('Manually Dispatch Order').click();
      await amount.fill('-1');
      await button('Create Order').click();
      await page.waitForFunction(() => !document.querySelector('fieldset:disabled'));
      assert.equal(writes.filter(w => w.op === 'assign').length, 2);
      assigned = 'ASSIGNED-10';
      await amount.fill('0');
      await button('Create Order').click();
      await dialog.waitFor({ state: 'hidden' });
      assert.equal(writes.at(-1).total_amount, 0);
      await page.waitForFunction(() => document.activeElement?.textContent?.includes('Manually Dispatch Order'), { }, { timeout: 500 })
        .catch(() => {});
      check(await button('Manually Dispatch Order').evaluate(el => el === document.activeElement), 'dispatch did not return focus');
    }
    const status = page.getByRole('combobox', { name: 'All Statuses', exact: true });
    const credited = status.getByRole('option', { name: 'Credited', exact: true });
    check(await credited.count() === 1, 'credited orders cannot be filtered');
    if (await credited.count()) {
      const filtered = page.waitForResponse('**/order/fetch');
      await status.selectOption('4');
      await filtered;
      await page.getByText('Credited', { exact: true }).last().waitFor();
      assert.deepEqual(query.filter, [{ id: 'trade_no', value: 'TEST-' }, { id: 'status', value: 4 }]);
    }
    total = 17;
    await page.evaluate(() => localStorage.setItem('xboard_admin_locale', 'zh'));
    await page.reload();
    await row.waitFor();
    await page.getByText('订单金额', { exact: true }).first().waitFor();
    await title('查看详情').first().click();
    await dialog.getByText('手续费', { exact: true }).waitFor();
    await dialog.getByText('应付总额', { exact: true }).waitFor();
    await dialog.getByText('¥21.21').waitFor();
    assert.deepEqual(failures, []);
    console.log(`PASS admin orders ${touch ? '320px touch' : '1440px keyboard'} identity, totals, dispatch, paid, cancel, commissions and retry`);
  } catch (error) {
    console.error(failures, writes, (await page.locator('body').innerText()).slice(-450));
    throw error;
  } finally { await page.close(); }
}
(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await test(browser, false); await test(browser, true); } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
