// Optional production-bundle regression. Build web-admin, then run from the
// repository root with Playwright available. All requests are served locally.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');
const plan = {
  id: 7, name: 'Example plan', group_id: null, transfer_enable: 2,
  transfer_enable_bytes: 2147483648, transfer_enable_raw: 2147483648,
  tags: [], show: true, sell: true, renew: true, users_count: 2, active_users_count: 1,
  prices: { monthly: 1000, month_price: 1100, quarter_price: 1301, yearly: 0, other: 33 },
};
const user = { id: 9, email: 'example@example.invalid', balance_cents: 0, commission_balance_cents: 0, transfer_enable: 1234, u: 0, d: 0, expired_at: null, banned: false, is_admin: false, is_staff: false };
async function test(browser) {
  const page = await browser.newPage({ viewport: { width: 1400, height: 1000 }, serviceWorkers: 'block' });
  const errors = [];
  page.on('pageerror', e => {errors.push(e.message); console.log(e.message)});
  page.setDefaultTimeout(12000);
  const origin = 'https://xboard.invalid';
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'test-only', email: 'ui@example.invalid' }));
  });
  const answers = {
    'plan/fetch': [plan], 'server/group/fetch': [], 'plan/save': true,
    'user/fetch': { data: [user], total: 1 }, 'order/assign': 'example-123',
  };
  const lists = [
    ['plans', 'plan', 'plan/fetch', plan],
    ['payments', 'payment', 'payment/fetch', { enable: true }],
    ['content', 'notice', 'notice/fetch', { tags: [] }],
    ['content', 'knowledge', 'knowledge/fetch', { language: 'en', category: 'User guide' }],
    ['nodes', 'server/manage', 'server/manage/getNodes', {
      groups: [], tags: [], type: 'vless', host: 'example.invalid', port: 443, u: 1, d: 2, rate: 1,
    }],
  ];
  for (const key of ['server/route/fetch', 'server/machine/fetch', 'payment/getPaymentMethods']) {
    answers[key] = [];
  }
  for (const [, resource, key, fields] of lists) {
    answers[key] = [7, 8].map(id => ({
      ...fields, id, name: resource + id, title: resource + id, updated_at: 1700000000,
    }));
  }
  let sortResponse;
  let docDetail = { id: 8, body: 'Other article' };
  const dist = path.resolve('web-admin/dist');
  await page.route('**/*', async route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file.startsWith('/api/')) {
      const key = file.replace('/api/v2/admin/', '');
      if (key === 'knowledge/fetch' && url.searchParams.has('id')) {
        return route.fulfill({ json: { status: 'success', data: await docDetail } });
      }
      if (key.endsWith('/sort')) return sortResponse(route);
      return route.fulfill({json:{status:'success', data: answers[key] ?? {}}});
    }
    if (file === '/users' || lists.some(([view]) => file === '/' + view)) return route.fulfill({path:path.join(dist,'index.html')});
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({path:path.join(dist,file)});
    return route.abort();
  });
  try {
    const nodeList = answers['server/manage/getNodes'];
    nodeList[0].load_status = { memory_percent: 61.8 };
    nodeList[1].load_status = { mem: { used: 256, total: 1024 } };
    nodeList[0].available_status = 1;
    nodeList[1].available_status = 0;
    await page.goto(origin + '/nodes');
    const drag = page.locator('tbody button[aria-roledescription="sortable"]').first();
    await drag.waitFor();
    assert.match(await page.getByRole('alert').innerText(), /2 node\(s\) are not bound/);
    const filters = page.getByRole('group', { name: 'Status' });
    await filters.getByText('Abnormal').click();
    assert.equal(await drag.isDisabled(), true);
    assert.match(await page.locator('tbody tr').first().innerText(), /server\/manage8/);
    await filters.getByText('All').click();
    assert.match(await page.locator('tbody tr').first().innerText(), /server\/manage7/);
    const failures = [];
    for (const [label, field, first, second] of [
      ['Node', 'name', 'asc', 'desc'], ['ID', 'id', 'desc', 'asc'],
    ]) {
      const header = page.locator('thead').getByRole('button', { name: label, exact: true });
      for (const direction of [first, second]) {
        const response = page.waitForResponse(r => {
          const url = new URL(r.url());
          return url.pathname.endsWith('/server/manage/getNodes')
            && url.searchParams.get('sort_by') === field
            && url.searchParams.get('sort_dir') === direction;
        });
        await header.click();
        assert.ok((await response).ok());
        assert.equal(await header.locator('..').getAttribute('aria-sort'), direction === 'asc' ? 'ascending' : 'descending');
        await drag.waitFor();
        assert.equal(await drag.isDisabled(), true);
      }
      await header.click();
      assert.equal(await header.locator('..').getAttribute('aria-sort'), null);
      await page.locator('tbody button[aria-roledescription="sortable"]:enabled').first().waitFor();
    }
    for (const [id, ratio] of [[7, '62%'], [8, '25%']]) {
      const row = page.locator('tbody tr').filter({ hasText: 'server/manage' + id });
      const load = row.getByRole('button', { name: 'Memory ' + ratio });
      if (!await load.count()) {
        failures.push({ id, missing: 'load summary' });
        continue;
      }
      await load.click();
      const details = page.getByRole('dialog');
      const value = await details.getByText('Memory Usage').locator('..').innerText();
      if (!value.includes(ratio)) failures.push({ id, ratio, value });
      if (id === 8) assert.ok(value.includes('256 B / 1.00 KB'));
      await page.keyboard.press('Escape');
      await details.waitFor({ state: 'hidden' });
    }
    assert.deepEqual(failures, []);
    console.log('PASS node column directions, manual order and memory details');
    await page.goto(origin + '/content');
    await page.getByRole('tab', { name: 'Knowledge Base' }).click();
    await page.getByText('User guide · 2', { exact: true }).waitFor();
    await page.locator('article').filter({ hasText: 'knowledge7' }).getByRole('button', { name: 'Edit', exact: true }).click();
    const editor = page.getByRole('dialog');
    const retry = editor.getByRole('button', { name: 'Refetch detail' });
    const body = editor.locator('textarea');
    const submit = editor.locator('button[type=submit]');
    await retry.waitFor();
    assert.equal(await submit.isDisabled(), true);
    assert.equal(await body.inputValue(), '');
    const delayed = Promise.withResolvers();
    docDetail = delayed.promise;
    await retry.click();
    await body.fill('Unsaved edit');
    delayed.resolve({ id: 7, body: 'Earlier revision' });
    await editor.locator('button:enabled').filter({ hasText: 'Refetch detail' }).waitFor();
    assert.equal(await body.inputValue(), 'Unsaved edit');
    assert.equal(await submit.isDisabled(), true);
    docDetail = { id: 7, body: null };
    const bad = page.waitForResponse('**/knowledge/fetch?*');
    await retry.click();
    await bad;
    await editor.locator('button:enabled').filter({ hasText: 'Refetch detail' }).waitFor();
    assert.equal(await submit.isDisabled(), true);
    assert.equal(await body.inputValue(), 'Unsaved edit');
    docDetail = { id: 7, body: 'Complete article' };
    await retry.click();
    await editor.locator('button[type=submit]:enabled').waitFor();
    assert.equal(await body.inputValue(), 'Complete article');
    console.log('PASS invalid detail, typing during retry, successful retry and category count');
    for (const [view, resource, fetchKey] of lists) {
      for (const outcome of ['failure', 'empty', 'saved']) {
        await page.goto(origin + '/' + view);
        if (resource === 'knowledge') await page.getByRole('tab', { name: 'Knowledge Base' }).click();
        const rows = page.locator(view === 'nodes' ? 'tbody tr' : 'article').filter({ hasText: resource + '7' })
          .or(page.locator(view === 'nodes' ? 'tbody tr' : 'article').filter({ hasText: resource + '8' }));
        const handle = i => rows.nth(i).locator('button[aria-roledescription="sortable"]');
        await handle(1).scrollIntoViewIfNeeded();
        const [a, b] = await Promise.all([handle(0).boundingBox(), handle(1).boundingBox()]);
        const gate = Promise.withResolvers();
        sortResponse = async route => {
          await gate.promise;
          if (outcome === 'failure') return route.fulfill({ status: 500, json: { message: 'Test sort failure' } });
          if (outcome === 'saved') answers[fetchKey].reverse();
          return route.fulfill({ json: { status: 'success', data: outcome === 'saved' ? 2 : 0 } });
        };
        const request = page.waitForRequest('**/' + resource + '/sort');
        const refresh = page.waitForResponse('**/' + fetchKey);
        await page.mouse.move(a.x + 15, a.y + 15);
        await page.mouse.down();
        await page.mouse.move(b.x + 15, b.y + 15, { steps: 22 });
        await page.mouse.up();
        try {
          assert.deepEqual((await request).postDataJSON(), { ids: [8, 7] });
          await rows.first().getByText(resource + '8', { exact: true }).waitFor();
        } finally {
          gate.resolve();
        }
        await refresh;
        const toast = page.locator('[aria-live=polite] > div').filter({
          has: page.locator(outcome === 'saved' ? '.text-success' : '.text-danger'),
        });
        await toast.first().waitFor();
        assert.equal(await toast.count(), 1);
        if (outcome === 'failure') assert.match(await toast.innerText(), /Test sort failure/);
        await rows.first().getByText(resource + (outcome === 'saved' ? '8' : '7'), { exact: true }).waitFor();
        console.log('PASS', resource, outcome);
      }
    }
    answers['plan/fetch'] = [plan];
    await page.goto(origin+'/plans');
    await page.locator('article').getByRole('button',{name:'Actions'}).click();
    const dialog = page.getByRole('dialog');
    await dialog.locator('input[name=name]').fill('New title');
    const saved = page.waitForRequest('**/plan/save');
    await dialog.locator('button[type=submit]').click();
    const data = (await saved).postDataJSON();
    assert.equal(data.name,'New title');
    assert.equal(data.transfer_enable_bytes,plan.transfer_enable_bytes);
    assert.deepEqual(data.prices_verbatim_cents,plan.prices);
    assert.deepEqual(data.prices,{});
    console.log('PASS rename preserves quota and both price keys');
    await page.goto(origin+'/users');
    await page.getByTitle('Actions',{exact:true}).first().click();
    await page.getByRole('button',{name:/assign/i}).first().click();
    const amount = dialog.locator('input');
    const [plans, periods] = await dialog.locator('select').all();
    await plans.selectOption('7');
    assert.equal(await amount.inputValue(),'10.00');
    for (const [value, expected] of [['quarterly','13.01'],['yearly','0.00'],['onetime','']]) {
      await amount.fill('88');
      await periods.selectOption(value);
      assert.equal(await amount.inputValue(),expected);
    }
    await amount.fill('6.52');
    const assigned = page.waitForRequest('**/order/assign');
    await dialog.getByRole('button',{name:'Confirm'}).click();
    assert.deepEqual((await assigned).postDataJSON(),{email:user.email,plan_id:7,period:'onetime',total_amount:652});
    assert.deepEqual(errors,[]);
    console.log('PASS canonical, legacy, zero, no price, manual amount in cents');
  } catch (err) {
    console.error((await page.locator('body').innerText()).slice(-900));
    throw err;
  }
}
(async()=>{
  const browser = await chromium.launch({channel:process.env.BROWSER_CHANNEL || 'chrome',headless:true});
  try { await test(browser); } finally { await browser.close(); }
})().catch(err=>{console.error(err);process.exitCode=1;});
