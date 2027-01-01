const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const fullEmail = 'a.long.fixture.address+ranking@example.invalid';
const stats = {
  todayIncome: 12345, dayIncomeGrowth: 1, currentMonthIncome: 12345,
  monthIncomeGrowth: 2, lastMonthIncome: 10000, commissionPendingTotal: 100,
  currentMonthNewUsers: 4, userGrowth: 3, totalUsers: 20, activeUsers: 18,
  onlineUsers: 3, onlineNodes: 2, onlineDevices: 4, ticketPendingTotal: 1,
  todayTraffic: { upload: 1024, download: 2048, total: 3072 },
  monthTraffic: { upload: 1024, download: 2048, total: 3072 },
  totalTraffic: { upload: 1024, download: 2048, total: 3072 },
  currentMonthCommissionPayout: 100,
};

async function fixture(browser, touch, runningClock = false) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    timezoneId: touch ? 'Pacific/Kiritimati' : 'America/Los_Angeles',
    viewport: touch ? { width: 320, height: 568 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  if (runningClock) await page.clock.install({ time: new Date('2028-01-31T15:59:00Z') });
  else await page.clock.setFixedTime(new Date('2028-01-31T15:59:00Z'));
  const errors = [], requests = [];
  const state = { failStats: false, failSystem: false };
  page.on('pageerror', error => errors.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  await page.route('**/*', route => {
    const req = route.request(), url = new URL(req.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/dashboard') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = message => route.fulfill({ status: 400, json: { status: 'fail', message, code: 400000 } });
    requests.push({ file, query: Object.fromEntries(url.searchParams) });
    if (file.endsWith('/stat/getStats')) return state.failStats ? fail('Fixture statistics unavailable') : ok(stats);
    if (file.endsWith('/system/getSystemStatus')) return state.failSystem ? fail('Fixture status unavailable') : ok({ schedule: true });
    if (file.endsWith('/stat/getOrder')) return ok({ list: [
      { date: '2028-01-31', paid_total: 12345, commission_total: 100, paid_count: 2 },
    ], summary: { paid_total: 12345, commission_total: 100, paid_count: 2 } });
    if (file.endsWith('/stat/getRanking')) return ok([url.searchParams.get('type') === 'server_traffic_rank'
      ? { server_name: 'Fixture node', server_type: 'vmess', u: 1024 ** 3, d: 2 * 1024 ** 3, total: 3 * 1024 ** 3 }
      : { user_id: 1, email: fullEmail, u: 1024 ** 3, d: 2 * 1024 ** 3, total: 3 * 1024 ** 3 }]);
    if (file.endsWith('/system/getQueueStats')) return ok({ status: true, processes: 3, jobsPerMinute: 1, recentJobs: 2, failedJobs: 0 });
    if (file.endsWith('/system/getHorizonFailedJobs')) return ok({ data: [], total: 0 });
    if (file.endsWith('/guest/comm/config')) return ok({ app_name: 'Fixture' });
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = el => touch ? el.tap() : el.press('Enter');
  const button = (name, root = page) => root.getByRole('button', { name, exact: true });
  const response = (suffix, values = {}) => page.waitForResponse(res => {
    const url = new URL(res.url());
    return url.pathname.endsWith(suffix) && Object.entries(values).every(([key, value]) => url.searchParams.get(key) === String(value));
  });
  const settle = () => page.evaluate(() => new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done))));
  return { page, state, requests, activate, button, response, settle,
    async ready() {
      await page.goto(origin + '/admin/dashboard');
      await page.getByText('Scheduler: Running', { exact: true }).waitFor();
      await page.locator('section[aria-labelledby=user-ranking-title] .recharts-surface').waitFor();
    },
    async close() { await page.close(); assert.deepEqual(errors, []); },
  };
}

const midnight = Date.parse('2028-02-01T00:00:00+08:00') / 1000;

async function refreshMidnight(browser, touch) {
  const f = await fixture(browser, touch);
  const income = f.page.locator('section[aria-labelledby=revenue-trend-title]');
  const node = f.page.locator('section[aria-labelledby=node-ranking-title]');
  const user = f.page.locator('section[aria-labelledby=user-ranking-title]');
  try {
    await f.ready();
    await Promise.all([
      f.response('/stat/getOrder', { start_date: '2028-01-01', end_date: '2028-01-31' }),
      f.activate(f.button('This month', income)),
    ]);
    await f.activate(f.button('Custom', user));
    await user.getByLabel('Start date', { exact: true }).fill('2028-01-05');
    await Promise.all([
      f.response('/stat/getRanking', { type: 'user_consumption_rank', start_at: Date.parse('2028-01-05T00:00:00+08:00') / 1000 }),
      user.getByLabel('End date', { exact: true }).fill('2028-01-07'),
    ]);
    assert.equal(await f.button('Today', node).getAttribute('aria-pressed'), 'true');
    const beforeRefresh = f.requests.length;
    await f.page.clock.setFixedTime(new Date('2028-01-31T16:00:10Z'));
    await Promise.all([
      f.response('/stat/getOrder', { start_date: '2028-02-01', end_date: '2028-02-01' }),
      f.response('/stat/getRanking', { type: 'server_traffic_rank', start_at: midnight, end_at: midnight + 86400 }),
      f.response('/stat/getRanking', { type: 'user_consumption_rank',
        start_at: Date.parse('2028-01-05T00:00:00+08:00') / 1000,
        end_at: Date.parse('2028-01-08T00:00:00+08:00') / 1000 }),
      f.activate(f.button('Refresh data')),
    ]);
    assert.equal(await user.getByLabel('Start date', { exact: true }).inputValue(), '2028-01-05');
    assert.equal(await user.getByLabel('End date', { exact: true }).inputValue(), '2028-01-07');
    assert.equal(await f.button('Custom', user).getAttribute('aria-pressed'), 'true');
    const after = f.requests.slice(beforeRefresh).filter(req => req.file.endsWith('/stat/getOrder'));
    assert.ok(after.length > 0);
    assert.ok(after.every(req => req.query.start_date === '2028-02-01'), 'Refresh must not issue stale relative-date requests');
  } finally { await f.close(); }
}

async function automaticMidnight(browser, touch) {
  const f = await fixture(browser, touch, true);
  try {
    await f.ready();
    assert.ok(f.requests.some(req => req.file.endsWith('/stat/getRanking') && Number(req.query.start_at) === midnight - 86400));
    const updated = f.response('/stat/getRanking', { type: 'server_traffic_rank', start_at: midnight, end_at: midnight + 86400 });
    await f.page.clock.fastForward(70000);
    await updated;
  } finally { await f.close(); }
}

async function cachedRefresh(browser, touch) {
  const f = await fixture(browser, touch);
  try {
    await f.ready();
    const revenue = f.page.getByText('¥123.45', { exact: true }).first();
    await revenue.waitFor();
    f.state.failStats = f.state.failSystem = true;
    await Promise.all([f.response('/stat/getStats'), f.response('/system/getSystemStatus'), f.activate(f.button('Refresh data'))]);
    const statsFailure = f.page.getByRole('alert').filter({ hasText: 'Statistics refresh failed. Previously loaded data is shown.' });
    const systemFailure = f.page.getByRole('alert').filter({ hasText: 'System status refresh failed. The last successfully loaded status is shown.' });
    await statsFailure.waitFor();
    await systemFailure.waitFor();
    assert.equal(await revenue.isVisible(), true, 'Refresh failure must preserve cached metrics');
    assert.equal(await f.page.getByText('Scheduler: Running', { exact: true }).isVisible(), true);
    assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, 'Refresh messages must fit the narrow page');
    f.state.failStats = false;
    await f.activate(f.button('Retry', statsFailure));
    await statsFailure.waitFor({ state: 'hidden' });
    assert.equal(await systemFailure.isVisible(), true, 'Each failure keeps its own retry');
    f.state.failSystem = false;
    await f.activate(f.button('Retry', systemFailure));
    await systemFailure.waitFor({ state: 'hidden' });
  } finally { await f.close(); }
}

async function leapYearPresets(browser, touch) {
  const f = await fixture(browser, touch);
  try {
    await f.page.clock.setFixedTime(new Date('2028-03-01T04:00:00Z'));
    await f.ready();
    const income = f.page.locator('section[aria-labelledby=revenue-trend-title]');
    const node = f.page.locator('section[aria-labelledby=node-ranking-title]');
    const user = f.page.locator('section[aria-labelledby=user-ranking-title]');
    for (const [label, start, end] of [
      ['Today', '2028-03-01', '2028-03-01'],
      ['Yesterday', '2028-02-29', '2028-02-29'],
      ['Last 7 days', '2028-02-24', '2028-03-01'],
      ['Last 30 days', '2028-02-01', '2028-03-01'],
      ['This month', '2028-03-01', '2028-03-01'],
      ['Last month', '2028-02-01', '2028-02-29'],
    ]) {
      await Promise.all([
        f.response('/stat/getOrder', { start_date: start, end_date: end }),
        f.activate(f.button(label, income)),
      ]);
    }
    assert.equal(await f.button('Today', node).getAttribute('aria-pressed'), 'true');
    assert.equal(await f.button('Today', user).getAttribute('aria-pressed'), 'true');
    await Promise.all([
      f.response('/stat/getOrder'), f.activate(f.button('All', income)),
    ]);
    assert.deepEqual(f.requests.filter(req => req.file.endsWith('/stat/getOrder')).at(-1).query, {});
    await f.activate(f.button('Custom', income));
    const before = f.requests.filter(req => req.file.endsWith('/stat/getOrder')).length;
    await income.getByLabel('Start date', { exact: true }).fill('2028-03-05');
    await income.getByLabel('End date', { exact: true }).fill('2028-03-01');
    await f.settle();
    assert.equal(f.requests.filter(req => req.file.endsWith('/stat/getOrder')).length, before,
      'Incomplete or reversed custom ranges must not issue a request');
  } finally { await f.close(); }
}

async function rankingLayout(browser, touch) {
  const f = await fixture(browser, touch);
  try {
    await f.ready();
    const user = f.page.locator('section[aria-labelledby=user-ranking-title]');
    const bar = user.locator('.recharts-bar-rectangle path').first();
    await bar.waitFor({ state: 'visible' });
    await f.page.waitForFunction(() => {
      const path = document.querySelector('section[aria-labelledby=user-ranking-title] .recharts-bar-rectangle path');
      return path && path.getBoundingClientRect().width > 20;
    });
    const box = await bar.boundingBox();
    assert.ok(box && box.width > 20, 'User ranking needs a positive, usable plot width');
    if (touch) await bar.tap();
    else await bar.hover();
    const tooltip = user.locator('.recharts-tooltip-label');
    await tooltip.waitFor({ state: 'visible' });
    assert.equal(await tooltip.textContent(), fullEmail, 'Truncated axis labels must retain full tooltip names');
    await f.page.waitForFunction(() => {
      const chart = document.querySelector('section[aria-labelledby=user-ranking-title]');
      const tooltip = chart?.querySelector('.recharts-default-tooltip')?.getBoundingClientRect();
      const plot = chart?.querySelector('.recharts-surface')?.getBoundingClientRect();
      return tooltip && plot && tooltip.x >= plot.x - 1 && tooltip.right <= plot.right + 1;
    });
    const tooltipBox = await user.locator('.recharts-default-tooltip').boundingBox();
    const plotBox = await user.locator('.recharts-surface').boundingBox();
    assert.ok(tooltipBox && plotBox && tooltipBox.x >= plotBox.x - 1 && tooltipBox.x + tooltipBox.width <= plotBox.x + plotBox.width + 1,
      'Full tooltip names must fit inside the clipped chart');
    assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    if (touch) {
      await f.page.setViewportSize({ width: 1440, height: 900 });
      await f.page.waitForFunction(() => {
        const tick = document.querySelector('section[aria-labelledby=user-ranking-title] .recharts-yAxis-tick-labels .recharts-cartesian-axis-tick-value');
        return tick && tick.textContent.length > 20;
      });
      await f.page.setViewportSize({ width: 320, height: 568 });
      await f.page.waitForFunction(() => {
        const tick = document.querySelector('section[aria-labelledby=user-ranking-title] .recharts-yAxis-tick-labels .recharts-cartesian-axis-tick-value');
        return tick && tick.textContent.length <= 13;
      });
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    }
  } finally { await f.close(); }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of [false, true]) {
      for (const [name, run] of [
        ['manual Beijing midnight and independent ranges', refreshMidnight],
        ['automatic Beijing midnight', automaticMidnight],
        ['cached refresh failures and retries', cachedRefresh],
        ['leap-year presets and invalid custom range', leapYearPresets],
        ['ranking plot and full tooltip', rankingLayout],
      ]) {
        if (process.env.XBOARD_DASHBOARD_CASE && !name.includes(process.env.XBOARD_DASHBOARD_CASE)) continue;
        const label = name + (touch ? ' touch 320px UTC+14' : ' keyboard 1440px Pacific');
        try { await run(browser, touch); console.log('PASS ' + label); }
        catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
      }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
