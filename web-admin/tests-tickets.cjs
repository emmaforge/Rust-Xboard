const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const image = '/uploads/ticket/' + 'a'.repeat(32) + '.png';
const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jhXQAAAAASUVORK5CYII=', 'base64');
const item = id => ({ id, user_id: id, subject: `Ticket ${id}`, level: 1, status: 0,
  reply_status: 0, user: { email: `user${id}@example.invalid` }, created_at: 1700000000, updated_at: 1700000000 + id });

async function fixture(browser, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 480 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(4000);
  const state = { failList: false, failDetail: false, holdList: false, holdWrites: false,
    failWrites: false, mailSent: false, total: 51, longText: false, detailMode: 'flat',
    requests: [], writes: [], release: null, errors: [] };
  const entry = id => state.longText ? { ...item(id), subject: 'LongTitle'.repeat(30),
    user: { email: 'longemail'.repeat(25) + '@example.invalid' } } : item(id);
  page.on('pageerror', e => state.errors.push(e.message));
  await page.clock.install();
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  await page.route('**/*', async route => {
    const req = route.request(), url = new URL(req.url()), name = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (name === '/admin/tickets') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(name)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(name)) });
    if (name === image) return route.fulfill({ body: png, contentType: 'image/png' });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = () => route.fulfill({ status: 503, json: { status: 'fail', message: 'Fixture refresh unavailable' } });
    if (name.endsWith('/config/fetch')) return ok({ site: { ticket_image_upload_enable: false } });
    if (name.endsWith('/ticket/fetch')) {
      if (url.searchParams.has('id')) {
        if (state.failDetail) return fail();
        const id = Number(url.searchParams.get('id'));
        const messages = [{ id: 1, ticket_id: id, user_id: id, message: 'Original message',
          is_me: false, images: [image], created_at: 1700000000, updated_at: 1700000000 }];
        return ok(state.detailMode === 'nested' ? { ticket: entry(id), messages }
          : state.detailMode === 'legacy' ? { ...entry(id), message: messages } : { ...entry(id), messages });
      }
      if (state.holdList) await new Promise(resolve => { state.release = resolve; });
      if (state.failList) return fail();
      const current = Number(url.searchParams.get('current') || 1);
      state.requests.push(Object.fromEntries(url.searchParams));
      const total = url.searchParams.has('email') ? 1 : state.total;
      const data = current === 1 ? Array.from({ length: Math.min(50, total) }, (_, i) => entry(i + 1))
        : total > 50 ? [entry(51)] : [];
      return ok({ data, total });
    }
    if (/\/ticket\/(reply|close)$/.test(name)) {
      state.writes.push({ action: name.split('/').pop(), body: req.postDataJSON() });
      if (state.holdWrites) await new Promise(resolve => { state.release = resolve; });
      if (state.failWrites) return fail();
      return ok(name.endsWith('/reply') ? { mail_sent: state.mailSent } : true);
    }
    return name.startsWith('/api/') ? ok({}) : route.abort();
  });
  return { page, state, open: () => page.goto(origin + '/admin/tickets'),
    async close() { state.release?.(); await page.close(); assert.deepEqual(state.errors, []); } };
}

async function pagination(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  try {
    await f.open();
    const next = page.getByRole('button', { name: 'Next page', exact: true });
    await next.click();
    await page.getByRole('heading', { name: 'Ticket 51', exact: true }).waitFor();
    assert(state.requests.some(q => q.current === '2'));
    await page.getByRole('textbox', { name: 'Filter by user email...', exact: true }).fill('user51');
    await page.getByRole('heading', { name: 'Ticket 1', exact: true }).waitFor();
    assert.equal(state.requests.at(-1).current, '1');
    assert(await next.isDisabled());
  } finally { await f.close(); }
}

async function loading(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  state.holdList = true;
  try {
    await f.open();
    await page.getByRole('status').filter({ hasText: 'Loading' }).first().waitFor();
    assert.equal(await page.getByText('No tickets in the current queue', { exact: true }).count(), 0);
    state.holdList = false; state.release?.();
    await page.getByRole('heading', { name: 'Ticket 1', exact: true }).waitFor();
  } finally { await f.close(); }
}

async function cachedErrors(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  try {
    await f.open();
    await page.getByRole('heading', { name: 'Ticket 1', exact: true }).waitFor();
    await page.locator('#ticket-conversation textarea').fill('Keep my draft');
    state.failList = true; state.failDetail = true;
    await page.clock.fastForward(16000);
    await page.clock.runFor(100);
    await page.waitForFunction(() => document.querySelectorAll('[role=alert]').length >= 2);
    assert.equal(await page.locator('#ticket-conversation textarea').inputValue(), 'Keep my draft');
    assert(await page.getByRole('heading', { name: 'Ticket 1', exact: true }).isVisible());
    state.failList = false; state.failDetail = false;
    for (const button of await page.getByRole('button', { name: 'Refresh', exact: true }).elementHandles()) await button.click();
    await page.waitForFunction(() => document.querySelectorAll('[role=alert]').length === 0);
  } finally { await f.close(); }
}

async function writeLock(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  try {
    await f.open();
    const reply = page.locator('#ticket-conversation textarea');
    await reply.fill('Send exactly once');
    state.holdWrites = true;
    await reply.evaluate(el => {
      const form = el.closest('form');
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
      form.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));
      [...document.querySelectorAll('button')].find(b => b.textContent.includes('Close Ticket')).click();
    });
    await page.waitForFunction(() => document.querySelector('button[type=submit]')?.disabled);
    await page.clock.runFor(80);
    assert.equal(state.writes.length, 1);
    assert.deepEqual(state.writes[0], { action: 'reply', body: { id: 1, message: 'Send exactly once', images: [] } });
    state.release?.();
    await page.getByText('Reply saved, but the notification email failed to send — check the mail log', { exact: true }).waitFor();
  } finally { await f.close(); }
}

async function imageKeyboard(browser, touch) {
  const f = await fixture(browser, touch), { page } = f;
  try {
    await f.open();
    const trigger = page.locator('#ticket-conversation button').filter({ has: page.locator('img') }).first();
    await trigger.focus(); await trigger.press('Enter');
    const dialog = page.getByRole('dialog', { name: /^View image/ });
    await dialog.waitFor();
    assert.equal(await trigger.getAttribute('aria-label'), 'View image 1');
    assert(await dialog.evaluate(el => el.contains(document.activeElement)));
    for (let i = 0; i < 5; i++) {
      await page.keyboard.press('Tab');
      assert(await dialog.evaluate(el => el.contains(document.activeElement)));
    }
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForFunction(el => document.activeElement === el, await trigger.elementHandle());
    assert(await trigger.evaluate(el => document.activeElement === el));
  } finally { await f.close(); }
}

async function pageShrinks(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  try {
    await f.open();
    await page.getByRole('button', { name: 'Next page', exact: true }).click();
    await page.getByRole('heading', { name: 'Ticket 51', exact: true }).waitFor();
    state.total = 1;
    await page.clock.fastForward(11000);
    await page.getByRole('heading', { name: 'Ticket 1', exact: true }).waitFor();
    assert.equal(state.requests.at(-1).current, '1');
    assert(await page.getByRole('button', { name: 'Next page', exact: true }).isDisabled());
  } finally { await f.close(); }
}

async function replyFailureAndMail(browser, touch) {
  const f = await fixture(browser, touch), { page, state } = f;
  try {
    await f.open();
    const reply = page.getByRole('textbox', { name: 'Reply', exact: true });
    const submit = page.getByRole('button', { name: /^Send Reply/ });
    await reply.fill('Retain after failure'); state.failWrites = true;
    await submit.click();
    await page.getByText('Fixture refresh unavailable', { exact: true }).waitFor();
    assert.equal(await reply.inputValue(), 'Retain after failure');
    state.failWrites = false; state.mailSent = true;
    await submit.click();
    await page.getByText('Ticket reply sent', { exact: true }).waitFor();
    assert.equal(await reply.inputValue(), '');
    state.mailSent = null;
    await reply.fill('No attempted mail'); await submit.click();
    await page.getByText('Reply saved, but no notification email was sent for this reply (throttled or recipient unavailable) — check the mail log', { exact: true }).waitFor();
    assert.equal(state.writes.length, 3);
  } finally { await f.close(); }
}

async function compatibleDetailsAndLayout(browser, touch) {
  for (const detailMode of ['nested', 'legacy']) {
    const f = await fixture(browser, touch), { page, state } = f;
    state.detailMode = detailMode; state.longText = true;
    try {
      await f.open();
      await page.getByRole('heading', { name: 'LongTitle'.repeat(30), exact: true }).waitFor();
      await page.getByRole('textbox', { name: 'Reply', exact: true }).waitFor();
      assert.equal(await page.getByRole('combobox', { name: 'Ticket status', exact: true }).count(), 1);
      assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
      assert(await page.locator('#ticket-conversation').evaluate(el => el.scrollWidth <= el.clientWidth));
    } finally { await f.close(); }
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) for (const test of [pagination, loading, cachedErrors, writeLock, imageKeyboard,
      pageShrinks, replyFailureAndMail, compatibleDetailsAndLayout]) {
      const label = `${test.name} ${touch ? '320x480 touch' : '1440 keyboard'}`;
      try { await test(browser, touch); console.log('PASS ' + label); }
      catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
