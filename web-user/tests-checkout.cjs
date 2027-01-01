// Build web-user first, then run with Playwright and Chrome. No gateway or server required.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function run(browser) {
  const page = await browser.newPage({ serviceWorkers: 'block' });
  page.setDefaultTimeout(8000);
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  const origin = 'https://xboard.invalid';
  const dist = path.join(__dirname, 'dist');
  await page.addInitScript(() => {
    localStorage.setItem('xboard_locale', 'en-US');
    localStorage.setItem('xboard_user_auth', JSON.stringify({ authData: 'test-only' }));
    window.open = url => { window.opened = url; };
  });
  const method = { id: 8, name: 'Method A', handling_fee_percent: 0.57, handling_fee_fixed: 0 };
  const order = { trade_no: 'demo', type: 1, total_amount: 5000, status: 0, handling_amount: 72 };
  const qr = { type: 0, data: 'example-qr' };
  let checkout = qr;
  let cancel = true;
  let created = 0;
  let nodes = [{ id: 1, type: 'alpha', name: 'One', is_online: 1, rate: 1 }, { id: 2, type: 'beta', name: 'Two', is_online: 0, rate: 2, tags: ['Example'] }];
  const requests = [];
  await page.route('**/*', async route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file.startsWith('/api/')) {
      if (file.endsWith('/order/checkout')) {
        requests.push(route.request().postDataJSON());
        return route.fulfill({ json: await checkout });
      }
      if (file.endsWith('/order/cancel') && cancel) order.status = 2;
      if (file.endsWith('/order/topup')) created++;
      const data = {
        'order/cancel': cancel, 'order/fetch': [order],
        'order/detail': order, 'order/check': order.status, 'order/topup': 'demo',
        'order/getPaymentMethod': [method, { id: 9, name: 'Method B', handling_fee_fixed: 100 }],
        'comm/config': { currency_symbol: '¥' }, 'server/fetch': nodes,
        'info': { email: 'test@example.invalid', balance: 0 },
      }[file.replace('/api/v1/user/', '')] ?? {};
      return route.fulfill({ json: { status: 'success', data } });
    }
    if (['/topup', '/orders/demo', '/orders', '/nodes'].includes(file)) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    return route.abort();
  });
  const button = name => page.getByRole('button', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const failures = [];
  const check = (ok, name) => { if (!ok) failures.push(name); };
  try {
    await page.goto(origin + '/orders/demo');
    const pay = button('Pay now');
    await button('Method A').waitFor();
    await pay.click();
    await dialog.waitFor();
    check((await dialog.innerText()).includes('¥50.29'), 'order QR rounding');
    await page.keyboard.press('Escape');
    checkout = { ...qr, payable_cents: 5057 };
    await pay.click();
    await dialog.waitFor();
    check((await dialog.innerText()).includes('¥50.57'), 'order gateway snapshot');
    assert.ok(requests[0].idempotency_key);
    assert.equal(requests[1].idempotency_key, requests[0].idempotency_key);
    await page.keyboard.press('Escape');
    await button('Method B').click();
    let release;
    checkout = new Promise(resolve => { release = resolve; });
    const sent = page.waitForRequest('**/order/checkout');
    await pay.click();
    await sent;
    await page.locator('button:disabled').filter({ hasText: 'Cancel order' }).waitFor();
    order.status = 3;
    await page.getByText('Completed', { exact: true }).waitFor();
    assert.notEqual(requests[2].idempotency_key, requests[0].idempotency_key);
    assert.equal(requests[2].method, 9);
    assert.match(await page.locator('body').innerText(), /¥50\.72/);
    const received = page.waitForResponse('**/order/checkout');
    release(qr);
    await (await received).finished();
    await page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r()))));
    check(!await dialog.isVisible(), 'late QR after completion');
    order.status = 0;
    checkout = qr;
    await page.goto(origin + '/topup');
    const create = button('Confirm top-up and pay');
    await create.click();
    await button('Cancel top-up').waitFor();
    check((await page.locator('body').innerText()).includes('¥50.29'), 'top-up QR rounding');
    order.status = 1;
    await page.getByText('Activating', { exact: true }).waitFor();
    check(!await button('Cancel top-up').isVisible() && !await page.locator('svg[width="192"]').isVisible(),
      'top-up while activating');
    order.status = 3;
    await page.getByRole('heading', { name: /successful|success|complete/i }).waitFor();
    checkout = { type: 1, data: 'https://example.invalid/pay', payable_cents: 5059 };
    order.status = 0;
    await page.goto(origin + '/topup');
    await create.click();
    await page.locator('a[href="https://example.invalid/pay"]').waitFor();
    assert.equal(await page.evaluate(() => window.opened), checkout.data);
    check((await page.locator('body').innerText()).includes('¥50.59'), 'top-up gateway snapshot');
    cancel = false;
    await button('Cancel top-up').click();
    await page.getByRole('alert').first().waitFor();
    assert.ok(await page.locator('a[href="https://example.invalid/pay"]').isVisible());
    cancel = true;
    await button('Cancel top-up').click();
    await page.getByText('Top-up order cancelled', { exact: true }).waitFor();
    assert.equal(await page.locator('a[href="https://example.invalid/pay"]').count(), 0);
    await button('Top up again').click();
    await page.locator('#topup-amount').fill('0.99');
    assert.equal(await create.isDisabled(), true);
    await page.locator('#topup-amount').fill('10000.01');
    assert.equal(await create.isDisabled(), true);
    order.status = 0;
    checkout = { type: 1, data: 'http://example.invalid/pay' };
    await page.goto(origin + '/topup');
    const beforeRetry = created;
    await create.click();
    await page.getByRole('alert').first().waitFor();
    assert.equal(await page.evaluate(() => window.opened), undefined);
    checkout = qr;
    await create.click();
    await page.locator('svg[width="192"]').waitFor();
    assert.equal(created, beforeRetry + 1);
    assert.deepEqual(requests.at(-1), requests.at(-2));
    await page.goto(origin + '/orders/demo');
    checkout = { type: 1, data: 'https://example.invalid/order', payable_cents: 5058 };
    await pay.click();
    await page.locator('a[href="https://example.invalid/order"]').waitFor();
    check((await page.locator('body').innerText()).includes('¥50.58'), 'order redirect snapshot');
    await button('Method B').click();
    assert.equal(await page.locator('a[href="https://example.invalid/order"]').count(), 0);
    assert.match(await page.locator('body').innerText(), /¥51\.00/);
    await button('Cancel order').click();
    await page.getByText('This order has been cancelled.').waitFor();
    assert.equal(await pay.count(), 0);
    order.status = 0;
    await page.goto(origin + '/orders');
    page.once('dialog', dialog => dialog.accept());
    await button('Cancel order').click();
    await page.locator('tbody').getByText('Cancelled').waitFor();
    order.status = 0;
    order.total_amount = 0;
    checkout = { type: -1, data: true, payable_cents: 0 };
    await page.goto(origin + '/orders/demo');
    const free = button('Confirm & activate');
    await free.waitFor();
    assert.match(await page.locator('body').innerText(), /¥0\.00/);
    order.status = 3;
    await free.click();
    await page.getByText('Completed', { exact: true }).waitFor();
    assert.equal(await dialog.count(), 0);
    await page.goto(origin + '/nodes');
    await page.getByRole('radio', { name: 'ALPHA' }).click();
    assert.match(await page.locator('body').innerText(), /Online: 1 \/ 2/);
    const rows = page.locator('tbody tr');
    assert.equal(await rows.count(), 1);
    assert.match(await rows.innerText(), /One/);
    nodes = nodes.slice(1);
    await button('Refresh').click();
    await rows.getByText('Two').waitFor();
    assert.match(await page.locator('body').innerText(), /Online: 0 \/ 1/);
    await page.getByRole('textbox').fill(' EXAMPLE ');
    assert.equal(await rows.count(), 1);
    assert.deepEqual(errors, []);
    assert.deepEqual(failures, []);
    console.log('PASS fees, QR, checkout retry, method switch, late response, activation, cancel, free order, top-up retry, node filters');
  } catch (error) {
    console.error(failures, errors, (await page.locator('body').innerText()).slice(-700));
    throw error;
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await run(browser); } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
