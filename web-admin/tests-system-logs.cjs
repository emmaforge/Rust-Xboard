// Run from the repository root against the production admin build.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const build = 'web-admin/dist';
const index = fs.readFileSync(path.join(build, 'index.html'), 'utf8')
  .replace('<head>', '<head><base href="/admin/" /><script>window.__XBOARD_SECURE_PATH__="admin";</script>');
const time = 1700000000;
const fixtures = {
  Audit: {
    admin_id: 4, admin: { email: 'audit@example.invalid' }, action: 'Fixture audit',
    ip: null, uri: '/fixture', method: 'POST', request_data: { fixture: true }, created_at: time,
  },
  JobRun: {
    queue: 'default', job_name: 'Fixture job', success: false, error: 'Fixture error',
    duration_ms: 1200, attempts: 2, started_at: time, finished_at: time + 1,
  },
};

async function run(browser, mobile) {
  const page = await browser.newPage({
    serviceWorkers: 'block', hasTouch: mobile,
    viewport: mobile ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(12000);
  const status = { Audit: 'fail', JobRun: 'fail' };
  const queries = [], cleanup = [], errors = [];
  const group = page.getByRole('group', { name: 'System Logs' });
  const dialog = page.getByRole('dialog');
  const empty = page.getByText(/^(No records yet|No failed jobs)$/);
  const alert = page.getByRole('alert').filter({ hasText: 'Failed to load, please retry' });
  const retry = alert.getByRole('button', { name: 'Retry', exact: true });
  const button = name => page.getByRole('button', { name, exact: true });
  const tab = kind => group.getByRole('button', { name: kind === 'Audit' ? /Audit Logs/ : /Job Run Records/ });
  const detail = (kind, p) => button((kind === 'Audit' ? 'Audit Details #' : 'Fixture job #') + p);
  const op = async target => {
    if (mobile) await target.tap();
    else { await target.focus(); await page.keyboard.press('Enter'); }
  };
  const counts = kind => queries.filter(query => query.kind === kind).length;
  let release;
  page.on('pageerror', e => errors.push(e.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', '{"authData":"fixture"}');
  });
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    if (file === '/system/logs') return route.fulfill({ contentType: 'text/html', body: index });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(build, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    const read = /\/system\/get(Audit|JobRun)Log$/.exec(file);
    if (read) {
      const [, kind] = read;
      const query = Object.fromEntries(url.searchParams);
      queries.push({ kind, ...query });
      if (status[kind] === 'fail') {
        return route.fulfill({ status: 503, json: { status: 'error', message: 'Fixture unavailable' } });
      }
      if (status[kind] === 'hold') await new Promise(resolve => { release = resolve; });
      if (query.keyword === 'empty') return json({ total: 0, data: [] });
      return json({ total: 18, data: [{ ...fixtures[kind], id: Number(query.current) }] });
    }
    const write = /\/system\/cleanup(Audit|JobRun)Logs$/.exec(file);
    if (write) {
      const [, kind] = write;
      const body = request.postDataJSON();
      cleanup.push({ kind, ...body });
      return json({ matched: 2, deleted: body.dry_run ? 0 : 2 });
    }
    if (file.startsWith('/api/')) return json({});
    return route.abort();
  });

  const readResponse = kind =>
    page.waitForResponse(response => new URL(response.url()).pathname.endsWith('/system/get' + kind + 'Log'));
  const refresh = async (kind, act) => {
    const response = readResponse(kind);
    await act();
    assert((await response).ok());
  };

  try {
    await page.goto(origin + '/admin/system/logs');
    for (const kind of ['Audit', 'JobRun']) {
      if (kind === 'JobRun') await op(tab(kind));
      await alert.waitFor();
      assert(!await empty.isVisible(), kind + ' failed request appeared empty');
      assert.equal(await tab(kind).locator('.n').textContent(), '—');
      const other = kind === 'Audit' ? 'JobRun' : 'Audit';
      const before = counts(kind);
      status[kind] = 'hold';
      const pending = page.waitForRequest(request => new URL(request.url()).pathname.endsWith('/system/get' + kind + 'Log'));
      await op(retry);
      await pending;
      await retry.waitFor({ state: 'hidden' });
      assert(!await empty.isVisible());
      const unrelated = counts(other);
      assert(release);
      status[kind] = 'ok';
      release();
      release = undefined;
      await detail(kind, 1).waitFor();
      assert.equal(counts(kind), before + 1, kind + ' duplicate retry');
      // The other tab may finish its initial automatic retry while this request is pending.
      assert(counts(other) - unrelated <= (other === 'JobRun' ? 1 : 0));
      assert(!await alert.isVisible());
      assert.equal(await tab(kind).locator('.n').textContent(), '18');
      if (kind === 'JobRun') {
        await refresh(kind, () => page.getByRole('combobox', { name: 'Result' }).selectOption('failure'));
      }
      const search = page.getByRole('textbox', { name: /Search by audit action|Search by job name/ });
      await refresh(kind, () => search.fill('  sample  '));
      await detail(kind, 1).waitFor();
      const query = queries.filter(item => item.kind === kind).at(-1);
      assert.equal(query.keyword, 'sample');
      assert.equal(query.page_size, '15');
      if (kind === 'JobRun') assert.equal(query.success, 'false');

      // Return to a cached query after a failed refresh, then recover in place.
      await refresh(kind, () => op(button('Next page')));
      await detail(kind, 2).waitFor();
      status[kind] = 'fail';
      await op(button('Previous page'));
      await alert.waitFor();
      assert(await detail(kind, 1).isVisible());
      assert.equal(await search.inputValue(), '  sample  ');
      status[kind] = 'ok';
      await refresh(kind, () => op(retry));
      await alert.waitFor({ state: 'hidden' });
      await refresh(kind, () => op(button('Next page')));
      const entry = detail(kind, 2);
      await op(entry);
      await dialog.getByText(kind === 'Audit' ? '/fixture' : 'Fixture error', { exact: true }).waitFor();
      if (mobile) await dialog.getByRole('button', { name: 'Close drawer', exact: true }).tap();
      else await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      await page.waitForFunction(() => document.activeElement?.getAttribute('aria-label')?.endsWith('#2'));

      await op(button('Clean up logs'));
      await dialog.getByText('This will delete 2 records').waitFor();
      assert.deepEqual(cleanup.at(-1), { kind, range: '30d', dry_run: true });
      const firstNewRead = queries.length;
      await refresh(kind, () => op(button('Confirm delete')));
      await dialog.waitFor({ state: 'hidden' });
      await detail(kind, 1).waitFor();
      assert.deepEqual(cleanup.at(-1), { kind, range: '30d', dry_run: false });
      assert(queries.slice(firstNewRead).filter(query => query.kind === kind).every(query => query.current === '1'));

      await refresh(kind, () => search.fill('empty'));
      await empty.waitFor();
      assert(!await alert.isVisible());
      assert.equal(await tab(kind).locator('.n').textContent(), '0');
      if (mobile) {
        const [scrollWidth, innerWidth] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
        assert(scrollWidth <= innerWidth, scrollWidth + ' > ' + innerWidth);
      }
    }
    assert.equal(cleanup.filter(item => !item.dry_run).length, 2);
    assert.deepEqual(errors, []);
  } finally {
    release?.();
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    await run(browser, false);
    await run(browser, true);
    console.log('PASS audit and job-run logs, errors and retry, cache, filters, pagination, detail focus and cleanup on desktop and touch');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
