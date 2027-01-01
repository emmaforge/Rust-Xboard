// Production bundle tested in headless Chrome. The fixture intercepts every request.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve('web-admin/dist');
const payment = (id, name) => ({
  id, name, payment: 'Stripe', enable: true, sort: id, config: { key: 'fixture-key', retained: 2 },
  notify_url: 'https://xboard.invalid/callback', handling_fee_fixed: 123,
  handling_fee_percent: 2.25, handling_fee_percent_bps: 225,
});
const deferred = () => Promise.withResolvers();

async function fixture(page) {
  page.setDefaultTimeout(6500);
  const state = { rows: [payment(7, 'First channel'), payment(8, 'Second channel')], writes: [], errors: [] };
  page.on('pageerror', err => state.errors.push(err.message));
  page.on('dialog', dialog => dialog.accept());
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'test-only', email: 'operator@example.invalid' }));
  });
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file === '/payments') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    const op = file.split('/').at(-1);
    if (!file.includes('/payment/')) return file.startsWith('/api/') ? json({}) : route.abort();
    if (op === 'fetch') return state.failFetch
      ? route.fulfill({ status: 503, json: { message: 'Fixture list unavailable' } })
      : json(state.rows);
    if (op === 'getPaymentMethods') return json(['Stripe']);
    if (op === 'getPaymentForm') return json({ key: { label: 'API key', options: [], placeholder: 'Fixture key', type: 'text' } });
    const body = req.postDataJSON();
    state.writes.push({ op, body });
    if (state.gate) await state.gate.promise;
    const reply = state.replies?.[op] ?? (op === 'sort' ? body.ids.length : true);
    if (reply === true && op === 'save') state.rows = state.rows.map(row => row.id === body.id ? { ...row, ...body } : row);
    if (reply === true && op === 'show') state.rows = state.rows.map(row => row.id === body.id ? { ...row, enable: !row.enable } : row);
    if (reply === true && op === 'drop') state.rows = state.rows.filter(row => row.id !== body.id);
    if (op === 'sort' && reply === body.ids.length) state.rows = body.ids.map(id => state.rows.find(row => row.id === id));
    return json(reply);
  });
  await page.goto(origin + '/payments');
  return state;
}

const rows = page => page.locator('tbody tr');
const handle = (page, index) => rows(page).nth(index).locator('button[aria-roledescription=sortable]');
const toast = (page, text) => page.locator('[aria-live=polite]').getByText(text, { exact: true });
const currentOrder = async page => (await rows(page).locator('td:nth-child(3)').allTextContents()).map(text => text.trim().split('\n')[0].trim());
const action = (page, index, name) => rows(page).nth(index).getByRole('button', { name, exact: true });
const request = (page, operation) => page.waitForRequest('**/payment/' + operation);

async function saveAndFocus(page, state) {
  state.replies = { save: false };
  const editor = page.getByRole('dialog');
  const edit = action(page, 0, 'Edit');
  await edit.focus();
  await page.keyboard.press('Enter');
  const field = editor.getByPlaceholder('Alipay QR / USDT Crypto');
  const key = editor.getByPlaceholder('Fixture key');
  const save = editor.getByRole('button', { name: 'Save Payment Gateway' });
  await field.fill('Renamed channel');
  await key.fill('updated-fixture-key');
  const gate = state.gate = deferred();
  try {
    const sent = request(page, 'save');
    await save.evaluate(button => { button.click(); button.click(); });
    assert.deepEqual((await sent).postDataJSON(), {
      id: 7, name: 'Renamed channel', payment: 'Stripe', icon: null, notify_domain: null,
      handling_fee_fixed: 123, handling_fee_percent: '2.25', config: { key: 'updated-fixture-key', retained: 2 },
    });
    await editor.locator('fieldset:disabled').waitFor();
    await page.keyboard.press('Escape');
    assert.ok(await editor.isVisible());
  } finally { gate.resolve(); state.gate = undefined; }
  await toast(page, 'The server did not confirm the payment channel change.').waitFor();
  assert.equal(state.writes.filter(w => w.op === 'save').length, 1);
  assert.equal(await field.inputValue(), 'Renamed channel');
  assert.equal(await key.inputValue(), 'updated-fixture-key');
  await page.keyboard.press('Escape');
  await editor.waitFor({ state: 'hidden' });
  await page.waitForFunction(() => document.activeElement?.getAttribute('title') === 'Edit');
  assert.ok(await edit.evaluate(el => el === document.activeElement));
  assert.deepEqual(await currentOrder(page), ['First channel', 'Second channel']);
  state.replies = {};
  await page.keyboard.press('Enter');
  await field.fill('Saved channel');
  await save.click();
  await editor.waitFor({ state: 'hidden' });
  await rows(page).first().getByRole('heading', { name: 'Saved channel' }).waitFor();
  await page.waitForFunction(() => document.activeElement?.getAttribute('title') === 'Edit');
  assert.ok(await edit.evaluate(el => el === document.activeElement));
}

async function toggleAndDrop(page, state) {
  state.replies = { show: false, drop: false };
  const status = rows(page).first().getByRole('switch');
  const deleteButton = action(page, 0, 'Delete');
  const error = toast(page, 'The server did not confirm the payment channel change.');
  for (const [op, button] of [['show', status], ['drop', deleteButton]]) {
    const sent = request(page, op);
    await button.evaluate(el => { el.click(); el.click(); });
    assert.deepEqual((await sent).postDataJSON(), { id: 7 });
    await error.first().waitFor();
    assert.equal(state.writes.filter(w => w.op === op).length, 1);
    assert.equal(await status.getAttribute('aria-checked'), 'true');
    await error.first().waitFor({ state: 'hidden' });
  }
  assert.equal(await toast(page, 'Payment channel deleted').count(), 0);
  state.replies = {};
  state.failFetch = true;
  await status.click();
  const retry = page.getByRole('button', { name: 'Retry' });
  await retry.waitFor();
  assert.ok(await status.isDisabled());
  assert.equal(state.writes.filter(w => w.op === 'show').length, 2);
  state.failFetch = false;
  await retry.click();
  await retry.waitFor({ state: 'hidden' });
  await status.and(page.locator('[aria-checked=false]')).waitFor();
  assert.equal(state.writes.filter(w => w.op === 'show').length, 2);
  await deleteButton.click();
  await toast(page, 'Payment channel deleted').waitFor();
  await rows(page).first().getByRole('heading', { name: 'Second channel' }).waitFor();
}

async function keyboardSort(page, state) {
  const announcement = text => page.locator('[role=status][aria-live=assertive]').filter({ hasText: text });
  const pickUpAndMove = async () => {
    await handle(page, 0).focus();
    await page.keyboard.press('Space');
    await handle(page, 0).and(page.locator('[aria-pressed=true]')).waitFor();
    await announcement('Draggable item 7 was moved over droppable area 7.').waitFor();
    // dnd-kit attaches the document keyboard listener on the next task.
    await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    await page.keyboard.press('ArrowDown');
    await announcement('Draggable item 7 was moved over droppable area 8.').waitFor();
  };
  const drag = async () => {
    await pickUpAndMove();
    await page.keyboard.press('Space');
  };
  await pickUpAndMove();
  await page.keyboard.press('Escape');
  await announcement('Dragging was cancelled. Draggable item 7 was dropped.').waitFor();
  assert.ok(await handle(page, 0).evaluate(el => el === document.activeElement));
  assert.deepEqual(await currentOrder(page), ['First channel', 'Second channel']);
  assert.equal(state.writes.length, 0);
  state.replies = { sort: 1 };
  const [partial] = await Promise.all([request(page, 'sort'), drag()]);
  assert.deepEqual(partial.postDataJSON(), { ids: [8, 7] });
  await toast(page, 'The server updated only part of the payment order. Check the current order before retrying.').waitFor();
  await handle(page, 0).and(page.locator('[aria-disabled=false]')).waitFor();
  assert.ok(await handle(page, 0).evaluate(el => el === document.activeElement), 'Focus stays on the original channel after a partial save');
  assert.deepEqual(await currentOrder(page), ['First channel', 'Second channel']);
  state.replies = { sort: 2 };
  const [saved] = await Promise.all([request(page, 'sort'), drag()]);
  assert.deepEqual(saved.postDataJSON(), { ids: [8, 7] });
  await toast(page, 'Saved order for 2 payment methods').waitFor();
  assert.deepEqual(await currentOrder(page), ['Second channel', 'First channel']);
  await handle(page, 1).and(page.locator('[aria-disabled=false]')).waitFor();
  assert.ok(await handle(page, 1).evaluate(el => el === document.activeElement), 'Focus stays on the moved channel after saving');
  assert.equal(state.writes.length, 2);
}

async function touchSort(page, state) {
  const cdp = await page.context().newCDPSession(page);
  await handle(page, 1).waitFor();
  const [a, b] = await Promise.all([handle(page, 0).boundingBox(), handle(page, 1).boundingBox()]);
  assert.ok(a && b);
  const x = a.x + a.width / 2, y = a.y + a.height / 2;
  const target = b.y + b.height / 2;
  const touch = (type, y) => cdp.send('Input.dispatchTouchEvent', { type, touchPoints: y === undefined ? [] : [{ x, y }] });
  const sent = request(page, 'sort');
  await touch('touchStart', y);
  for (let i = 1; i <= 14; i++) await touch('touchMove', y + (target - y) * i / 14);
  await touch('touchEnd');
  assert.deepEqual((await sent).postDataJSON(), { ids: [8, 7] });
  await toast(page, 'Saved order for 2 payment methods').waitFor();
  assert.deepEqual(await currentOrder(page), ['Second channel', 'First channel']);
  assert.equal(state.writes.length, 1);
}

(async () => {
  const cases = [['save and focus', saveAndFocus], ['toggle and delete', toggleAndDrop], ['keyboard sort', keyboardSort], ['touch sort', touchSort]];
  const selected = process.argv[2] ? cases.filter(([name]) => name === process.argv[2]) : cases;
  assert.ok(selected.length > 0, `Unknown test case: ${process.argv[2]}`);
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try {
    for (const [name, run] of selected) {
      const mobile = name === 'touch sort';
      const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: mobile, isMobile: mobile,
        viewport: mobile ? { width: 393, height: 740 } : { width: 1440, height: 960 } });
      try {
        const state = await fixture(page);
        await run(page, state);
        assert.deepEqual(state.errors, []);
        console.log('PASS', name);
      } catch (err) {
        console.error('FAIL', name, err);
        if (name === 'keyboard sort') {
          console.error(await page.evaluate(() => ({
            focused: document.activeElement?.getAttribute('aria-label'),
            dragState: document.querySelector('[role=status][aria-live=assertive]')?.textContent,
          })));
        }
        process.exitCode = 1;
      } finally { await page.close(); }
    }
  } finally { await browser.close(); }
})().catch(err => { console.error(err); process.exitCode = 1; });
