// Run from the repository root after building both SPAs. Requests stay in Playwright.
const assert = require('node:assert/strict');
const { chromium } = require('playwright');
const path = require('node:path');
const failures = [];
const check = (ok, name) => { if (!ok) failures.push(name); };

async function test(browser, admin) {
  const app = admin ? 'web-admin' : 'web-user';
  const page = await browser.newPage({ serviceWorkers: 'block' });
  page.setDefaultTimeout(10000);
  const origin = 'https://xboard.invalid';
  const dist = path.resolve(app, 'dist');
  const errors = [];
  page.on('pageerror', e => errors.push(e.message));
  await page.addInitScript(isAdmin => {
    localStorage.setItem(isAdmin ? 'xboard_admin_locale' : 'xboard_locale', isAdmin ? 'en' : 'en-US');
    localStorage.setItem(isAdmin ? 'xboard_admin_auth' : 'xboard_user_auth', JSON.stringify({ authData: 'test-only' }));
    window.activeUrls = new Set();
    window.aborts = 0;
    const abort = XMLHttpRequest.prototype.abort;
    XMLHttpRequest.prototype.abort = function () {
      ++window.aborts;
      return abort.call(this);
    };
    const { createObjectURL, revokeObjectURL } = URL;
    URL.createObjectURL = file => {
      const url = createObjectURL(file);
      window.activeUrls.add(url);
      return url;
    };
    URL.revokeObjectURL = url => { window.activeUrls.delete(url); revokeObjectURL(url); };
  }, admin);
  const entry = { id: 7, user_id: 1, subject: 'Example ticket', status: 0, reply_status: 0,
    level: 0, message: [], messages: [], created_at: 1700000000, updated_at: 1700000100 };
  const other = { ...entry, id: 9, subject: 'Another ticket' };
  const replies = [];
  const created = [];
  const closed = [];
  let activeFetches = 0;
  let detail = entry;
  let bad = false;
  let uploadCount = 0;
  let gate;
  const image = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M/wHwAF/gL+X8XjkwAAAABJRU5ErkJggg==', 'base64');
  const file = { name: 'img.png', mimeType: 'image/png', buffer: image };
  const view = admin ? '/tickets' : '/tickets/7';
  await page.route('**/*', async route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    const pathname = url.pathname;
    if (pathname.startsWith('/api/')) {
      let data = {};
      if (pathname.endsWith('/ticket/fetch')) {
        const id = url.searchParams.get('id');
        if (id === '7') ++activeFetches;
        data = id === '9' ? { ticket: other, messages: [] } : id ? detail :
          admin ? { data: [entry, other], total: 2 } : [entry];
      }
      if (pathname.endsWith('/ticket/close')) {
        closed.push(route.request().postDataJSON());
        if (gate) await gate;
        data = true;
      }
      if (pathname.endsWith('/ticket/save')) {
        created.push(route.request().postDataJSON());
        data = true;
      }
      if (pathname.endsWith('/comm/config')) data = { ticket_image_upload_enable: true };
      if (pathname.endsWith('/ticket/upload')) {
        const id = ++uploadCount;
        if (gate) await gate;
        const uploaded = { url: '/uploads/ticket/' + String(id).padStart(32, '0') + '.png', size: image.length };
        return route.fulfill({ json: { status: bad ? 'fail' : 'success', data: uploaded } });
      }
      if (pathname.endsWith('/ticket/reply')) {
        replies.push(route.request().postDataJSON());
        data = admin ? { mail_sent: true } : true;
      }
      return route.fulfill({ json: { status: 'success', data } });
    }
    if (pathname.startsWith('/uploads/')) return route.fulfill({ contentType: 'image/png', body: image });
    if (pathname === view) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(pathname)) return route.fulfill({ path: path.join(dist, pathname) });
    return route.abort();
  });
  const input = page.locator('input[type=file]');
  const submit = page.locator('form button[type=submit]');
  const remove = page.getByRole('button', { name: 'Remove image' });
  const retry = page.getByRole('button', { name: 'Retry', exact: true });
  const settle = () => page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
  try {
    await page.goto(origin + view);
    await page.locator('textarea').fill('First reply');
    let release;
    gate = new Promise(r => { release = r; });
    await input.setInputFiles([file, file]);
    await page.locator('form button[type=submit]:disabled').waitFor();
    assert.equal(await remove.count(), 2);
    release();
    gate = null;
    await page.locator('form button[type=submit]:enabled').waitFor();
    await submit.click();
    await remove.first().waitFor({ state: 'detached' });
    await settle();
    assert.equal(replies.length, 1);
    assert.equal(replies[0].images.length, 2);
    assert.equal(new Set(replies[0].images).size, 2);
    check(await page.evaluate(() => window.activeUrls.size === 0), app + ' preview cleanup');
    bad = true;
    await input.setInputFiles(file);
    await page.locator('form img[src^="/uploads/"]').or(retry).first().waitFor();
    check(await retry.isVisible(), app + ' failure envelope');
    if (await retry.isVisible()) {
      bad = false;
      await retry.click();
      await page.locator('form img[src^="/uploads/"]').waitFor();
    }
    await remove.click();
    await remove.waitFor({ state: 'detached' });
    const count = uploadCount;
    await input.setInputFiles([
      { ...file, name: 'text.txt', mimeType: 'text/plain' },
      { ...file, buffer: Buffer.alloc(5 * 1024 * 1024 + 1) },
    ]);
    await settle();
    assert.equal(await remove.count(), 0);
    assert.equal(uploadCount, count);

    const pending = async files => {
      gate = new Promise(r => { release = r; });
      const started = page.waitForRequest(r => r.url().endsWith('/ticket/upload'));
      await input.setInputFiles(files);
      await started;
      await page.locator('form button[type=submit]:disabled').waitFor();
    };
    await page.locator('textarea').fill('Cancelled attachments');
    await pending(Array(6).fill(file));
    assert.equal(await remove.count(), 5);
    assert.equal(await page.evaluate(() => window.activeUrls.size), 5);
    for (let i = 0; i < 5; i++) await remove.first().click();
    release();
    gate = null;
    await settle();
    assert.equal(await page.evaluate(() => window.aborts), 5);
    assert.equal(await page.evaluate(() => window.activeUrls.size), 0);
    assert.equal(await remove.count(), 0);
    assert.equal(await submit.isEnabled(), true);

    await pending(file);
    if (admin) {
      await page.locator('textarea').press('Control+Enter');
      await page.getByRole('button', { name: /Another ticket/ }).click();
      await page.getByRole('heading', { name: 'Another ticket' }).waitFor();
      assert.equal(await page.locator('textarea').inputValue(), '');
    } else {
      await page.getByRole('link', { name: 'Back to list', exact: true }).click();
      await page.getByRole('button', { name: 'New ticket' }).waitFor();
    }
    release();
    gate = null;
    await settle();
    assert.equal(replies.length, 1);
    assert.equal(await page.evaluate(() => window.aborts), 6);
    assert.equal(await page.evaluate(() => window.activeUrls.size), 0);
    assert.equal(await remove.count(), 0);

    if (admin) {
      await page.locator('textarea').fill('Second');
      await page.locator('textarea').press('Control+Enter');
      await page.waitForFunction(() => document.querySelector('textarea')?.value === '');
      assert.deepEqual(replies[1], { id: 9, message: 'Second', images: [] });
      gate = new Promise(r => { release = r; });
      const closing = page.waitForRequest(r => r.url().endsWith('/ticket/close'));
      await page.getByRole('button', { name: 'Close Ticket' }).click();
      await closing;
      const fetching = page.waitForResponse(r => new URL(r.url()).searchParams.get('id') === '7');
      await page.getByRole('button', { name: /Example ticket/ }).click();
      await fetching;
      await page.locator('textarea').fill('Another draft');
      const before = activeFetches;
      const refreshed = page.waitForResponse(r => {
        const url = new URL(r.url());
        return url.pathname.endsWith('/ticket/fetch') && !url.searchParams.has('id');
      });
      release();
      gate = null;
      await refreshed;
      await settle();
      assert.deepEqual(closed, [{ id: 9 }]);
      assert.equal(activeFetches, before);
      assert.equal(await page.locator('textarea').inputValue(), 'Another draft');
    } else {
      await page.getByRole('button', { name: 'New ticket' }).click();
      await page.locator('#ticket-subject').fill('  Test subject  ');
      await page.locator('#ticket-msg').fill('  Test message  ');
      await pending({ ...file, buffer: Buffer.alloc(5 * 1024 * 1024) });
      await page.locator('form').evaluate(form => form.requestSubmit());
      await settle();
      assert.equal(created.length, 0);
      release();
      gate = null;
      await page.locator('form img[src^="/uploads/"]').waitFor();
      await submit.click();
      await page.locator('#ticket-msg').waitFor({ state: 'detached' });
      assert.equal(created.length, 1);
      assert.equal(created[0].images.length, 1);
      assert.equal(created[0].subject, 'Test subject');
      assert.equal(created[0].message, 'Test message');
      assert.equal(await page.evaluate(() => window.activeUrls.size), 0);
      detail = [other, entry];
      await page.goto(origin + view);
      await page.getByRole('heading', { name: entry.subject }).waitFor();
    }
    detail = [];
    await page.goto(origin + view);
    await page.getByRole('alert').first().waitFor();
    assert.equal(await page.locator('textarea').count(), 0);
    detail = { ...entry, id: 8, subject: 'Wrong ticket' };
    await page.goto(origin + view);
    await page.getByText('Wrong ticket', { exact: true }).or(page.getByRole('alert')).first().waitFor();
    check(await page.locator('textarea').count() === 0, app + ' wrong ticket id');
    assert.deepEqual(errors, []);
    console.log(app, 'done', failures);
  } catch (err) {
    console.error(app, errors, failures, (await page.locator('body').innerText()).slice(-600));
    throw err;
  } finally { await page.close(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try {
    await test(browser, false);
    await test(browser, true);
    assert.deepEqual(failures, []);
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
