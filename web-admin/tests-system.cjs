// Run from the repository root against the production admin build.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const build = 'web-admin/dist';
const index = fs.readFileSync(path.join(build, 'index.html'), 'utf8')
  .replace('<head>', '<head><base href="/admin/" /><script>window.__XBOARD_SECURE_PATH__="admin";</script>');
const endpoints = {
  '/system/getSystemStatus': 'scheduler',
  '/system/getQueueStats': 'queue',
  '/system/redisCache': 'redis',
  '/traffic-reset/logs': 'logs',
};

async function run(browser, mobile) {
  const page = await browser.newPage({
    serviceWorkers: 'block', hasTouch: mobile,
    viewport: mobile ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(12000);
  const broken = new Set(Object.values(endpoints));
  const reads = [], writes = [], errors = [];
  let cleaned = false;
  let redisState = 'active';
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', '{"authData":"fixture"}');
  });
  await page.clock.install();
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname.replace(/^\/admin\//, '/');
    if (file === '/system') return route.fulfill({ contentType: 'text/html', body: index });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(build, file) });
    const json = data => route.fulfill({ json: { status: 'success', data } });
    const endpoint = file.replace(/^\/api\/v2\/admin/, '');
    const key = endpoints[endpoint];
    if (key) {
      const current = Number(url.searchParams.get('page'));
      reads.push({ key, current, perPage: url.searchParams.get('per_page') });
      if (broken.has(key)) return route.fulfill({ status: 503, json: { status: 'error' } });
      if (key === 'scheduler') return json({ schedule: false, horizon: false });
      if (key === 'queue') return json({ status: false, recentJobs: 0, failedJobs: 2 });
      if (key === 'redis') return json({ state: redisState });
      return json({
        data: cleaned ? [] : [{ id: current, user_id: 4, user_email: 'sample@example.invalid',
          reset_type_name: 'Monthly', trigger_source_name: 'Scheduled', reset_time: 1700000000,
          old_traffic: { formatted: '120 MB' } }],
        pagination: { current_page: current, last_page: 2, per_page: 15, total: cleaned ? 0 : 16 },
      });
    }
    if (endpoint === '/traffic-reset/logs/cleanup') {
      const body = request.postDataJSON();
      writes.push({ method: request.method(), ...body });
      if (!body.dry_run) cleaned = true;
      return json({ matched: 16, deleted: body.dry_run ? 0 : 16 });
    }
    if (file.startsWith('/api/')) return json({});
    return route.abort();
  });

  const card = label => page.locator('dl > div').filter({ has: page.locator('dt').filter({ hasText: label }) });
  const heading = 'User Traffic Reset Records';
  const logs = page.locator('section').filter({ has: page.getByRole('heading', { name: heading, exact: true }) });
  const entry = number => logs.getByText('#' + number, { exact: true });
  const retry = scope => scope.getByRole('alert').getByRole('button', { name: 'Retry', exact: true });
  const empty = logs.getByText('No records yet', { exact: true });
  const op = async target => {
    if (mobile) await target.tap();
    else { await target.focus(); await page.keyboard.press('Enter'); }
  };
  const statusCards = [
    ['scheduler', 'Cron Scheduler Status', 'Not Ready'],
    ['queue', 'Async queue consumers', 'Standby'],
    ['redis', 'Redis Cache Status', 'Enabled'],
  ];

  try {
    await page.goto(origin + '/admin/system');
    await page.getByRole('heading', { name: 'System Monitoring', exact: true }).waitFor();
    for (const [, label] of statusCards) {
      assert.equal(await card(label).locator('dd').textContent(), '—', label);
    }
    assert.equal(await card('Recently processed jobs').locator('dd').textContent(), '—');
    assert.equal(await card('Failed jobs').locator('dd').textContent(), '—');
    for (const scope of [...statusCards.map(([, label]) => card(label)), logs]) await retry(scope).waitFor();
    assert(!await empty.isVisible(), 'failed query appeared empty');
    assert.equal(await logs.locator('h2 + p').textContent(), '—');

    for (const [key, label, expected] of statusCards) {
      const start = reads.length;
      broken.delete(key);
      const scope = card(label);
      await op(retry(scope));
      await scope.locator('dd').getByText(expected, { exact: true }).waitFor();
      assert(!await retry(scope).isVisible());
      assert.deepEqual(reads.slice(start).map(row => row.key), [key]);
    }
    assert.equal(await card('Recently processed jobs').locator('dd').textContent(), '0');
    assert.equal(await card('Failed jobs').locator('dd').textContent(), '2');

    broken.delete('logs');
    await op(retry(logs));
    await entry(1).waitFor();
    assert.equal(await logs.locator('h2 + p').textContent(), '16');
    assert.equal(reads.at(-1).perPage, '15');
    await op(logs.getByRole('button', { name: 'Next page', exact: true }));
    await entry(2).waitFor();
    broken.add('logs');
    await op(logs.getByRole('button', { name: 'Previous page', exact: true }));
    await retry(logs).waitFor();
    assert(await entry(1).isVisible());
    broken.delete('logs');
    await op(retry(logs));
    await retry(logs).waitFor({ state: 'hidden' });
    await op(logs.getByRole('button', { name: 'Next page', exact: true }));
    await entry(2).waitFor();

    await op(logs.getByRole('button', { name: 'Clean up logs', exact: true }));
    const dialog = page.getByRole('dialog');
    await dialog.getByText('This will delete 16 records').waitFor();
    const start = reads.length;
    await op(dialog.getByRole('button', { name: 'Confirm delete', exact: true }));
    await dialog.waitFor({ state: 'hidden' });
    await empty.waitFor();
    assert.equal(await logs.locator('h2 + p').textContent(), '0');
    assert.deepEqual(reads.slice(start).filter(row => row.key === 'logs').map(row => row.current), [1]);
    assert.deepEqual(writes, [true, false].map(dry_run => ({ method: 'POST', range: '30d', dry_run })));

    const cache = card('Redis Cache Status');
    broken.add('redis');
    await page.clock.fastForward(15000);
    await retry(cache).waitFor();
    assert(await cache.locator('dd').getByText('Enabled', { exact: true }).isVisible(), 'last successful observation lost');
    broken.delete('redis');
    redisState = 'fallback';
    await op(retry(cache));
    await cache.locator('dd').getByText('Fell Back to PG', { exact: true }).waitFor();
    redisState = 'disabled';
    await page.clock.fastForward(15000);
    await cache.locator('dd').getByText('Disabled (PG only)', { exact: true }).waitFor();
    const [width, viewport] = await page.evaluate(() => [document.documentElement.scrollWidth, window.innerWidth]);
    assert(width <= viewport, `${width} > ${viewport}`);
    assert.deepEqual(errors, []);
  } finally {
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    await run(browser, false);
    await run(browser, true);
    console.log('PASS system monitoring, targeted retries, cached data, Redis polling and cleanup on desktop and touch');
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
