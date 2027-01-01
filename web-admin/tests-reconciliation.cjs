// Run from the repository root after building web-admin. All data stays local.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function run(browser, mobile = false) {
  const origin = 'https://xboard.invalid';
  const index = require('node:fs').readFileSync('web-admin/dist/index.html', 'utf8')
    .replace('<head>', '<head><base href="/admin/" /><script>window.__XBOARD_SECURE_PATH__="admin";</script>');
  const page = await browser.newPage({
    serviceWorkers: 'block',
    ...(mobile && { viewport: { width: 320, height: 500 }, isMobile: true, hasTouch: true }),
  });
  page.setDefaultTimeout(8000);
  await page.addInitScript(() => {
    if (!localStorage.getItem('xboard_admin_locale')) localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
  });
  const failures = [], updates = [], clawbacks = [];
  const check = (ok, msg) => { if (!ok) failures.push(msg); };
  page.on('pageerror', e => failures.push(e.message));
  const row = (id, reason, paid_amount) => ({
    id, reason, paid_amount, trade_no: 'Order-' + id, order_id: id, payment_id: 2,
    status: 'pending_refund', created_at: 1700000000, callback_no: 'CB-' + id, user_id: 7,
  });
  const coin = { ...row(1, 'coin_amount_mismatch', 0), notes: 'Received 1.5, expected 2, quote 1000 cents' };
  const known = row(2, 'amount_mismatch', 2560);
  let rows = [coin, known], success = false, loadFailed = false;
  const updateAllowed = Promise.withResolvers();
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (file === '/reconciliation') return route.fulfill({ body: index, contentType: 'text/html' });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join('web-admin/dist', file) });
    if (file.endsWith('/reconciliation/fetch')) {
      const { current, page_size, status } = request.postDataJSON();
      const filtered = rows.filter(row => !status || row.status === status);
      const start = (current - 1) * page_size;
      return json(loadFailed ? null : { total: filtered.length, data: filtered.slice(start, start + page_size) });
    }
    if (file.endsWith('/reconciliation/update')) {
      updates.push(request.postDataJSON());
      if (success) await updateAllowed.promise;
      return json(success);
    }
    if (file.endsWith('/reconciliation/clawback')) {
      clawbacks.push(request.postDataJSON());
      return json({ already_done: true, entitlement_action: 'unchanged', commission_clawed: 0,
        commission_debt: 0, balance_clawed: 0, balance_debt: 0, balance_restored: 0 });
    }
    if (file.startsWith('/api/')) return json({});
    return route.abort();
  });

  const button = (name, scope = page) => scope.getByRole('button', { name, exact: true });
  const panel = page.getByRole('form');
  const item = id => page.locator('tbody tr').filter({ hasText: 'Order-' + id });
  const ledger = page.locator('div.rounded-xl.border.border-border.bg-surface.p-4').filter({ hasText: 'Pending refund' });
  const subtotal = (scope, amount) => scope.getByText(`¥${amount}`, { exact: true });
  const amount = page.getByLabel('Refund amount (cents, optional)');
  const gateway = page.getByLabel('Gateway refund No. (required)');
  const refund = button('Confirm refund record');
  const trigger = button('Mark refunded', item(1));
  await page.goto(origin + '/admin/reconciliation');
  await item(1).waitFor();
  if (mobile) {
    const documentFits = () => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth);
    assert.ok(await documentFits(), 'mobile page overflows');
    const scroller = page.locator('table').locator('..');
    assert.ok(await scroller.evaluate(el => el.scrollWidth > el.clientWidth && getComputedStyle(el).overflowX === 'auto'),
      'narrow table must scroll within the page');
    await scroller.evaluate(el => { el.scrollLeft = el.scrollWidth; });
    await trigger.scrollIntoViewIfNeeded();
    assert.ok(await trigger.evaluate(el => {
      const box = el.getBoundingClientRect();
      return box.left >= 0 && box.right <= innerWidth;
    }), 'refund action must be reachable by scrolling');
    await trigger.tap();
    await gateway.fill('MOBILE-REF');
    assert.ok(await documentFits(), 'inline form overflows the phone');
    const rect = await panel.boundingBox();
    assert.ok(rect.x >= 0 && rect.x + rect.width <= 320, 'form exceeds the viewport width');
    await panel.locator('h3').tap();
    assert.equal(await gateway.inputValue(), 'MOBILE-REF', 'tap outside input discarded mobile draft');
    await button('Confirm refund record', panel).scrollIntoViewIfNeeded();
    assert.ok(await refund.evaluate(el => {
      const b = el.getBoundingClientRect();
      return b.y >= 0 && b.bottom <= innerHeight && b.x >= 0 && b.right <= innerWidth;
    }), 'submit must fit the short screen');
    await button('Cancel', panel).tap();
    await panel.waitFor({ state: 'hidden' });
    assert.ok(await documentFits(), 'mobile page overflows after closing');
    assert.deepEqual(updates, [], 'cancel changed the refund record');
    assert.deepEqual(failures, []);
    await page.close();
    return;
  }
  check((await item(1).innerText()).includes('Fiat amount pending verification'), 'unknown shown as zero');
  assert.match(await item(2).innerText(), /25\.60/);
  assert.match(await ledger.innerText(), /25\.60/);
  check((await ledger.innerText()).includes('Pending verification: 1'), 'incomplete subtotal unmarked');
  await trigger.focus();
  await page.keyboard.press('Enter');
  await panel.waitFor();
  await page.waitForFunction(() => document.activeElement === document.querySelector('form input'));
  await page.keyboard.press('Escape');
  await panel.waitFor({ state: 'hidden' });
  const triggerId = await trigger.getAttribute('id');
  assert.ok(triggerId);
  await page.waitForFunction(id => document.activeElement?.id === id, triggerId);
  await page.keyboard.press('Enter');
  check(await amount.inputValue() === '', 'refund amount prefilled');
  await gateway.fill('  REF-7  ');
  assert.ok(await button('Mark refunded', item(2)).isDisabled(), 'opening another record can overwrite a draft');
  for (const value of ['-125', '12.50', '1e2', '0', '9007199254740992']) {
    await amount.fill(value);
    await refund.click();
    await page.waitForFunction(() => !document.querySelector('fieldset:disabled'));
    check(updates.length === 0, 'invalid cents submitted: ' + value);
  }
  await amount.fill('');
  const rejected = page.waitForResponse(/reconciliation\/update$/);
  await refund.click();
  await rejected;
  await page.getByText('Processing failed', { exact: true }).first().waitFor();
  check(await refund.isVisible(), 'false response closed draft');
  check(await gateway.inputValue() === '  REF-7  ', 'false response discarded the refund number');
  updates.length = 0;
  success = true;
  const started = page.waitForRequest(/reconciliation\/update$/);
  await refund.evaluate(el => { el.click(); el.click(); });
  await started;
  await page.locator('fieldset:disabled').waitFor();
  assert.ok(await amount.isDisabled());
  assert.ok(await item(2).getByRole('button', { name: 'Mark refunded', exact: true, includeHidden: true }).isDisabled());
  await page.keyboard.press('Escape');
  assert.equal(await panel.isVisible(), true);
  updateAllowed.resolve();
  await refund.waitFor({ state: 'hidden' });
  check(updates.length === 1, 'rapid submission sent multiple updates');
  assert.deepEqual(updates.at(-1), { id: 1, status: 'refunded', gateway_refund_no: 'REF-7', refund_amount: null });
  await button('Mark refunded', item(2)).click();
  assert.equal(await amount.inputValue(), '2560');
  success = false;
  await gateway.fill('EXCESS');
  await amount.fill('2561');
  await refund.click();
  await page.getByText(/Enter whole cents above zero/).first().waitFor();
  check(!updates.some(update => update.gateway_refund_no === 'EXCESS'), 'excess refund submitted');
  await button('Cancel').click();
  await button('Claw back entitlements & commission', item(1)).click();
  check(await amount.inputValue() === '', 'clawback amount prefilled');
  await gateway.fill('REF-8');
  const submit = button('Confirm clawback');
  await submit.click();
  assert.equal(clawbacks.length, 0);
  await page.locator('fieldset input[type=checkbox]').check();
  await amount.fill('389');
  await submit.evaluate(el => { el.click(); el.click(); });
  await page.getByText(/This order was already clawed back/).waitFor();
  await page.locator('fieldset:enabled').waitFor();
  check(await submit.isDisabled(), 'completed clawback can be submitted again');
  assert.deepEqual(clawbacks, [{ reconciliation_id: 1, trade_no: 'Order-1', gateway_refund_no: 'REF-8',
    refund_amount: 389, confirm_refund_returned: true }]);
  await button('Cancel').click();
  success = true;
  await button('Confirm payment', item(2)).click();
  assert.equal(updates.length, 1);
  const refreshed = page.waitForResponse(/reconciliation\/fetch$/);
  await button('Click again to confirm', item(2)).evaluate(el => { el.click(); el.click(); });
  await refreshed;
  assert.equal(updates.length, 2);
  assert.deepEqual(updates.at(-1), { id: 2, status: 'confirmed' });
  rows = [coin];
  await page.reload();
  await item(1).waitFor();
  check(!(await ledger.innerText()).includes('0.00'), 'unknown-only total shown as zero');
  rows = [row(3, 'gateway_refund:a', 570), { ...row(4, 'gateway_refund:b', 205), order_id: 3 }, row(5, 'amount_mismatch', 0)];
  await page.reload();
  await item(3).waitFor();
  assert.match(await ledger.innerText(), /5\.70/);
  assert.match(await item(5).innerText(), /0\.00/);
  const stripe = (id, paid, callback_no, extra) => ({
    ...row(id, 'gateway_refund', paid), order_id: 7, callback_no, ...extra,
  });
  const part1 = stripe(71, 200, 'pi_test:refund:re_one:gateway_refund');
  const part2 = stripe(72, 200, 'pi_test:refund:re_two:gateway_refund');
  const cumulative = stripe(73, 400, 'pi_test:gateway_refund');
  for (const [fixture, total] of [
    [[part1, part2], '4.00'],
    [[part1, part2, cumulative], '4.00'],
    [[part1, { ...cumulative, paid_amount: 450 }], '4.50'],
    [[part1, part2, stripe(74, 250, 'pi_test:refund:re_one:gateway_refund:more250')], '4.50'],
    [[part1, part2, stripe(74, 150, 'pi_other:gateway_refund')], '5.50'],
    [[part1, part2, stripe(74, 150, 'pi_test:gateway_refund', { payment_id: 3 })], '5.50'],
  ]) {
    rows = fixture;
    await page.reload();
    await item(71).waitFor();
    await subtotal(ledger, total).waitFor();
  }
  rows = [part1, { ...part2, status: 'refunded' }, cumulative];
  await page.reload();
  await item(71).waitFor();
  await subtotal(ledger, '4.00').waitFor();
  assert.equal(await item(72).count(), 0);
  await page.getByRole('combobox', { name: 'Status' }).selectOption('ALL');
  await item(72).waitFor();
  await subtotal(ledger, '4.00').waitFor();
  const refunded = ledger.locator('..').locator(':scope > div').nth(1);
  await subtotal(refunded, '2.00').waitFor();
  assert.match(await refunded.innerText(), /Refunded.*This page/);

  rows = [part1, ...Array.from({ length: 14 }, (_, i) => row(100 + i, 'amount_mismatch', 0)), part2];
  await page.reload();
  await item(71).waitFor();
  await subtotal(ledger, '2.00').waitFor();
  assert.match(await ledger.innerText(), /This page/);
  await button('Next page').click();
  await item(72).waitFor();
  await subtotal(ledger, '2.00').waitFor();
  assert.equal(await item(71).count(), 0);
  await button('Previous page').click();
  await item(71).waitFor();
  await subtotal(ledger, '2.00').waitFor();

  loadFailed = true;
  await page.reload();
  await page.getByText(/Failed to load, please retry|No records yet/).first().waitFor();
  check(await button('Retry').isVisible(), 'list failure shown as empty');
  rows = [coin];
  loadFailed = false;
  if (await button('Retry').isVisible()) {
    await button('Retry').click();
    await item(1).waitFor();
  }
  await page.evaluate(() => localStorage.setItem('xboard_admin_locale', 'zh'));
  await page.reload();
  await item(1).waitFor();
  check((await item(1).innerText()).includes('法币实付待核'), 'missing Chinese label');
  assert.deepEqual(failures, []);
  await page.close();
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await run(browser); await run(browser, true); } finally { await browser.close(); }
  console.log('PASS reconciliation totals, refund and clawback, retry, keyboard, mobile touch, English and Chinese');
})().catch(e => { console.error(e); process.exitCode = 1; });
