// Run from the repository root against the production build. No real log store.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

async function run(browser) {
  const origin = 'https://xboard.invalid';
  const index = require('node:fs').readFileSync('web-admin/dist/index.html', 'utf8')
    .replace('<head>', '<head><base href="/admin/" /><script>window.__XBOARD_SECURE_PATH__="admin";</script>');
  const page = await browser.newPage({ serviceWorkers: 'block', timezoneId: 'America/Los_Angeles' });
  page.setDefaultTimeout(15000);
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
  });
  const failures = [];
  const check = (ok, name) => { if (!ok) failures.push(name); };
  page.on('pageerror', e => failures.push(e.message));
  const previews = [], deletes = [], queries = [];
  let fail, matched;
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    const json = data => route.fulfill({ json: { status: 'success', data } });
    if (/^\/system\/(mail|login)-logs$/.test(file)) return route.fulfill({ body: index, contentType: 'text/html' });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join('web-admin/dist', file) });
    if (file.includes('/system/cleanup')) {
      const body = request.postDataJSON();
      (body.dry_run ? previews : deletes).push(body);
      return json({ matched, deleted: body.dry_run ? 0 : matched });
    }
    if (/\/system\/get(UserLogin|Mail)Log$/.test(file)) {
      const query = Object.fromEntries(url.searchParams);
      queries.push(query);
      return json(fail ? null : { total: 18, data: [{
        id: 9, email: 'page' + query.current + '@example.invalid', created_at: 1700000000, user_id: null,
        success: false, subject: 'Subject line', template_name: 'verify', error: 'Send failed',
        failure_reason: 'Unrecognized', device: 'Mobile', ip: '127.0.0.1', user_agent: 'Example browser',
      }] });
    }
    if (file.startsWith('/api/')) return json({});
    return route.abort();
  });

  const dialog = page.getByRole('dialog');
  const button = name => page.getByRole('button', { name, exact: true });
  const close = async () => {
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
  };
  const waitForList = async act => {
    const response = page.waitForResponse(/\/system\/get(UserLogin|Mail)Log\?/);
    await act();
    await response;
    await page.locator('tbody').getByText('page1@example.invalid', { exact: false }).waitFor();
  };
  try {
    for (const kind of ['mail', 'login']) {
      fail = true;
      matched = 8;
      await page.goto(origin + '/admin/system/' + kind + '-logs');
      await page.getByText(/Failed to load, please retry|No records yet/).first().waitFor();
      fail = false;
      const retry = button('Retry');
      check(await retry.isVisible(), kind + ' failed list shown as empty');
      await waitForList(() => retry.isVisible().then(visible => visible ? retry.click() : page.reload()));
      const search = page.locator('input[placeholder^="Search by email"]');
      await waitForList(() => search.fill('  sample  '));
      await waitForList(() => page.locator('select').last().selectOption('failure'));
      assert.equal(queries.at(-1).keyword, 'sample');
      assert.equal(queries.at(-1).success, 'false');
      assert.equal(queries.at(-1).page_size, '15');
      if (kind === 'mail') {
        await waitForList(() => page.locator('select').first().selectOption('verify'));
        await waitForList(() => page.getByLabel('Start Date').fill('2024-02-29'));
        await waitForList(() => page.getByLabel('End Date').fill('2024-02-29'));
        assert.equal(queries.at(-1).start, '2024-02-28T16:00:00Z');
        assert.equal(queries.at(-1).end, '2024-02-29T16:00:00Z');
        assert.equal(queries.at(-1).template_name, 'verify');
      }
      await button('Next page').click();
      await page.locator('tbody').getByText('page2@example.invalid', { exact: false }).click();
      await dialog.getByText(kind === 'mail' ? 'Send failed' : 'Example browser').waitFor();
      await close();
      const cleanup = button('Clean up logs');
      const confirm = button('Confirm delete');
      await cleanup.click();
      await dialog.getByText('This will delete 8 records').waitFor();
      assert.equal(previews.at(-1).range, '30d');
      matched = -1;
      await button('Keep the last 7 days').click();
      await dialog.getByText(/This will delete -1 records|Failed to count/).waitFor();
      check(await confirm.isDisabled(), kind + ' negative preview');
      matched = 0;
      await button('Keep the last 90 days').click();
      await dialog.getByText('No records match this range').waitFor();
      assert.ok(await confirm.isDisabled());
      matched = 9;
      await button('Delete all').click();
      await dialog.getByText('This will delete 9 records').waitFor();
      if (kind === 'mail') {
        matched = 3;
        await dialog.locator('input[type=datetime-local]').fill('2024-02-29T20:30');
        await dialog.getByText('This will delete 3 records').waitFor();
        assert.equal(previews.at(-1).before, '2024-02-29T12:30:00.000Z');
      }
      await close();
      const start = previews.length;
      matched = 2;
      await cleanup.click();
      await dialog.getByText('This will delete 2 records').waitFor();
      check(previews.slice(start).every(p => p.range === '30d' && !p.before), kind + ' reused previous preview');
      const queryCount = queries.length;
      await confirm.click();
      await dialog.waitFor({ state: 'hidden' });
      await page.locator('tbody').getByText('page1@example.invalid', { exact: false }).waitFor();
      check(queries.slice(queryCount).every(q => q.current === '1'), kind + ' refetched old page');
      assert.deepEqual(deletes.at(-1), { ...previews.at(-1), dry_run: false });
      assert.equal(deletes.length, kind === 'mail' ? 1 : 2);
    }
  } catch (error) {
    console.error(failures, queries.at(-1), previews.at(-1), (await page.locator('body').innerText()).slice(-500));
    throw error;
  }
  assert.deepEqual(failures, []);
  console.log('PASS mail and login logs, filters, detail, pagination, preview and cleanup');
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try { await run(browser); } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
