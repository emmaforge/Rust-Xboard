// Use only the local production build with intercepted API responses.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const clients = [
  ['Clash', 'clash:', 'clash'], ['Mihomo', 'clash:', 'meta'], ['Sing-box', 'sing-box:', 'sing-box'],
  ['Shadowrocket', 'shadowrocket:', 'shadowrocket'], ['Surge', 'surge:', 'surge'],
  ['Quantumult X', 'quantumult-x:', 'quantumult-x'],
];

async function verifyImports(page, address) {
  for (const [name, scheme, flag] of clients) {
    const link = page.getByRole('link', { name: new RegExp('^' + name + ' ') });
    assert.equal(await link.count(), address ? 1 : 0, name + ' import entry');
    if (!address) continue;
    const href = await link.getAttribute('href');
    assert.ok(href.startsWith(scheme + '//'), name + ' import protocol');
    const target = new URL(address);
    target.searchParams.append('flag', flag);
    const parsed = new URL(href);
    if (name === 'Shadowrocket') {
      assert.match(parsed.pathname, /^\/sub:\/\//);
      const data = parsed.pathname.slice('/sub://'.length);
      assert.equal(Buffer.from(data, 'base64url').toString('utf8'), target.href);
    } else if (name === 'Quantumult X') {
      assert.deepEqual(JSON.parse(parsed.searchParams.get('remote-resource')),
        { server_remote: [target.href + ', tag=Xboard'] });
    } else {
      assert.equal(parsed.searchParams.get('url'), target.href, name + ' subscription target');
    }
  }
}

async function run(browser, { mobile = false, payoutLocale } = {}) {
  const origin = 'https://xboard.invalid';
  const dist = path.join(__dirname, 'dist');
  const page = await browser.newPage({
    serviceWorkers: 'block',
    ...(mobile && { viewport: { width: 320, height: 500 }, isMobile: true, hasTouch: true }),
  });
  page.setDefaultTimeout(6000);
  await page.clock.install();
  const failures = [];
  const check = (ok, message) => { if (!ok) failures.push(message); };
  page.on('pageerror', error => failures.push(error.message));
  const confirmations = [];
  page.on('dialog', async d => { confirmations.push(d.message()); await d.accept(); });
  await page.addInitScript(() => {
    localStorage.setItem('xboard_locale', new URLSearchParams(location.search).get('lang') || 'en-US');
    localStorage.setItem('xboard_user_auth', JSON.stringify({ authData: 'test-only' }));
  });
  const requests = [];
  const config = { currency_symbol: '¥', withdraw_methods: ['A', 'B'], withdraw_close: 0 };
  const api = {
    'comm/config': config, info: { email: 'test@example.invalid' },
    'invite/fetch': { stat: [1, 0, 0, 10, 1267], codes: [] },
    'invite/details': [], 'invite/save': false, transfer: false, 'ticket/withdraw': false,
  };
  let payoutError;
  const calls = key => requests.filter(r => r.key === key);
  await page.route('**/*', async route => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file.startsWith('/api/')) {
      const key = file.replace('/api/v1/user/', '');
      requests.push({ key, query: url.searchParams, body: request.postDataJSON() });
      if (key === 'ticket/withdraw' && payoutError) {
        return route.fulfill({ status: 422, json: { status: 'fail', code: 422000, message: payoutError } });
      }
      const data = typeof api[key] === 'function' ? await api[key](url.searchParams) : api[key] ?? {};
      return route.fulfill({ json: { status: 'success', data } });
    }
    if (request.isNavigationRequest()) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/^\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, file) });
    return route.abort();
  });
  const button = name => page.getByRole('button', { name, exact: true });
  const radio = name => page.getByRole('radio', { name, exact: true });
  const dialog = page.getByRole('dialog');
  const settle = () => page.evaluate(() => new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r))));
  async function respond(key, action) {
    const reply = page.waitForResponse(r => new URL(r.url()).pathname.endsWith('/' + key));
    await action();
    await (await reply).finished();
    await settle();
  }
  const refresh = key => respond(key, () => page.evaluate(() => window.dispatchEvent(new Event('visibilitychange'))));
  try {
    if (payoutLocale) {
      const { lang, open, submit, minimum, retry, unsupported, generic } = payoutLocale;
      await page.goto(`${origin}/invites?lang=${lang}`);
      await button(open).click();
      const account = dialog.locator('#withdraw-account');
      await account.fill(' example ');
      const alerts = page.locator('[aria-live="polite"]');
      for (const [message, expected] of [
        ['The current required minimum withdrawal commission is 137', minimum],
        ['佣金净额已不足提现门槛，请刷新后重试', retry],
        ['Unsupported withdrawal method', unsupported],
        ['stripe private key', generic],
      ]) {
        payoutError = message;
        await respond('ticket/withdraw', () => button(submit).click());
        await alerts.getByText(expected, { exact: true }).waitFor();
        assert.equal(await dialog.isVisible(), true);
        assert.equal(await account.inputValue(), ' example ');
        assert.deepEqual(calls('ticket/withdraw').at(-1).body,
          { withdraw_method: 'A', withdraw_account: 'example' });
      }
      assert.equal(calls('ticket/withdraw').length, 4);
      assert.deepEqual(failures, []);
      console.log(`PASS ${lang} payout amount, concurrent balance change and filtered errors`);
      return;
    }
    const plan = { id: 12, name: 'Gold', show: true, sell: true, tags: ['Gold tag'],
      month_price: 0, year_price: 2500, transfer_enable: 10, capacity_remaining: 3 };
    const alt = { ...plan, id: 14, name: 'Basic', tags: ['__ALL__'] };
    api['plan/fetch'] = [plan, alt];
    api['coupon/check'] = { code: 'YEAR', name: 'Year deal', limit_period: ['year_price'], type: 1, value: 500 };
    api['order/save'] = 'demo';
    api['order/detail'] = { trade_no: 'demo', type: 1, status: 0, total_amount: 2200 };
    api['order/getPaymentMethod'] = [];
    api['order/check'] = 0;
    await page.goto(origin + '/plans');
    if (mobile) {
      await radio('Gold tag').tap();
      await button('Subscribe').tap();
      await dialog.getByRole('button', { name: /Annual/ }).tap();
      const couponInput = dialog.locator('#coupon-input');
      assert.ok(await couponInput.evaluate(el => Number.parseFloat(getComputedStyle(el).fontSize) >= 16));
      await couponInput.fill('YEAR');
      await button('Apply').tap();
      await dialog.getByText('Applied: Year deal').waitFor();
      assert.match(await dialog.innerText(), /¥20\.00/);
      await button('Continue to checkout').scrollIntoViewIfNeeded();
      const rect = await dialog.boundingBox();
      assert.ok(rect.x >= 0 && rect.width + rect.x <= 320 && rect.y >= 0 && rect.height + rect.y <= 500);
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      await dialog.getByRole('button', { name: 'Close', exact: true }).tap();
      await dialog.waitFor({ state: 'hidden' });
      assert.equal(calls('order/save').length, 0);
      assert.deepEqual(failures, []);
      console.log('PASS mobile plan touch, coupon, totals and close at 320 × 500');
      return;
    }
    await radio('__ALL__').click();
    check(await button('Subscribe').count() === 1, 'literal __ALL__ plan tag');
    await radio('Gold tag').click();
    const subscribe = button('Subscribe');
    await subscribe.focus();
    await page.keyboard.press('Enter');
    await dialog.waitFor();
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    await page.waitForFunction(() => document.activeElement?.getAttribute('aria-haspopup') === 'dialog');
    await page.keyboard.press('Enter');
    const create = button('Continue to checkout');
    await create.waitFor();
    assert.ok(await create.isEnabled());
    assert.match(await dialog.innerText(), /¥0\.00/);
    await dialog.getByText('Annual', { exact: true }).click();
    await page.locator('#coupon-input').fill('YEAR');
    await button('Apply').click();
    await dialog.getByText('Applied: Year deal').waitFor();
    assert.match(await dialog.innerText(), /¥20\.00/);
    api['plan/fetch'] = [{ ...plan, month_price: 2200, year_price: null, name: 'New Gold' }];
    await refresh('plan/fetch');
    const text = await dialog.innerText();
    check(!text.includes('Year deal') && !text.includes('¥17.00'), 'ineligible coupon after refresh');
    check(text.includes('New Gold'), 'current checkout name');
    check(await dialog.getByRole('button', { pressed: true, name: /Monthly/ }).count() === 1, 'fallback selected');
    await respond('order/save', () => create.click());
    const body = calls('order/save')[0].body;
    check(body.period === 'month_price' && body.plan_id === 12 && body.coupon_code === null, 'fallback order payload');
    await page.waitForURL('**/orders/demo');
    for (const override of [{ capacity_limit: 0 }, { capacity_limit: 'Sold out' }, { capacity_remaining: 0 },
      { sell: false }, { show: false }, { year_price: null, month_price: null }, null]) {
      api['plan/fetch'] = [plan];
      await page.goto(origin + '/plans');
      await button('Subscribe').click();
      await create.waitFor();
      api['plan/fetch'] = override ? [{ ...plan, ...override }] : [];
      await refresh('plan/fetch');
      check(!await create.isVisible() || await create.isDisabled(), 'unavailable plan ' + JSON.stringify(override));
    }
    api['plan/fetch'] = [plan, alt];
    await page.goto(origin + '/plans');
    await radio('Gold tag').click();
    api['plan/fetch'] = [{ ...alt, tags: [] }];
    await refresh('plan/fetch');
    check(await button('Subscribe').count() === 1, 'removed plan filter');

    // Changing period while an earlier coupon is in flight must never apply it.
    api['plan/fetch'] = [plan];
    await page.goto(origin + '/plans');
    await button('Subscribe').click();
    await dialog.getByText('Annual').click();
    const coupon = api['coupon/check'];
    let resolveCheck;
    const delayed = new Promise(resolve => { resolveCheck = resolve; });
    api['coupon/check'] = () => delayed;
    await page.locator('#coupon-input').fill('YEAR');
    const sent = page.waitForRequest('**/coupon/check');
    await button('Apply').click();
    await sent;
    await dialog.getByText('Monthly').click();
    assert.ok(await create.isDisabled());
    await respond('coupon/check', () => resolveCheck(coupon));
    assert.doesNotMatch(await dialog.innerText(), /Year deal/);
    api['coupon/check'] = { ...coupon, type: 2, value: 20, limit_period: [] };
    await button('Apply').click();
    await dialog.getByText('Applied: Year deal').waitFor();
    await dialog.getByText('Annual').click();
    assert.match(await dialog.innerText(), /¥20\.00/);
    await respond('order/save', () => create.click());
    assert.deepEqual(calls('order/save').at(-1).body, { plan_id: 12, period: 'year_price', coupon_code: 'YEAR' });
    await page.waitForURL('**/orders/demo');

    const doc = { id: 5, title: 'First', category: 'News', updated_at: 1700000000 };
    const other = { ...doc, id: 6, title: 'Second', category: '__ALL__' };
    let wrong = true;
    api['knowledge/getCategory'] = ['News', '__ALL__'];
    api['knowledge/fetch'] = q => q.has('id')
      ? { ...(!wrong && q.get('id') === '5' ? doc : other), body: '**Read me**' }
      : Object.fromEntries(api['knowledge/getCategory'].map(k => [k, [k === 'News' ? doc : other]]));
    await page.goto(origin + '/knowledge');
    await page.locator('article h2, article [role=alert]').waitFor();
    check(await button('Retry').isVisible() && !await page.locator('article h2').count(), 'article id mismatch');
    wrong = false;
    if (await button('Retry').isVisible()) await button('Retry').click();
    await page.locator('article strong').waitFor();
    await radio('__ALL__').click();
    check(!await page.getByRole('button', { name: /First/ }).count(), 'literal __ALL__ category');
    await radio('News').click();
    api['knowledge/getCategory'] = ['__ALL__'];
    await refresh('knowledge/getCategory');
    await settle();
    check(await page.getByRole('button', { name: /Second/ }).count() === 1, 'removed category');
    await respond('knowledge/fetch', () => page.getByPlaceholder('Search...').fill('  test  '));
    const query = calls('knowledge/fetch').findLast(r => r.query.has('keyword')).query;
    assert.equal(query.get('keyword'), 'test');
    assert.equal(query.get('language'), 'en-US');

    const code = 'GIFT-TEST-001';
    const record = { id: 7, code, template_name: 'Gift', created_at: 1700000000, multiplier_applied: 1 };
    api['gift-card/history'] = [record];
    api['gift-card/detail'] = { ...record, id: 9, template: { name: 'Other gift' } };
    const preview = { code_info: { code: 'OTHER', template: { name: 'Preview' }, usage_count: 0, max_usage: 1 },
      can_redeem: true, reward_preview: { balance: 105, transfer_enable: 5, extra: 'Extra', bonus: 7 } };
    api['gift-card/check'] = preview;
    api['gift-card/redeem'] = { message: '' };
    await page.goto(origin + '/gift-cards');
    const input = page.getByPlaceholder('Enter gift card code');
    await input.fill(' ' + code + ' ');
    await respond('gift-card/check', () => button('Check code').click());
    check(!await page.getByText('Preview', { exact: true }).isVisible(), 'gift preview code mismatch');
    await respond('gift-card/redeem', () => button('Redeem now').click());
    check(calls('gift-card/redeem')[0].body.code === code, 'redeem only entered code');
    await respond('gift-card/detail', () => page.locator('tbody button').click());
    check(await button('Retry').isVisible(), 'gift detail id mismatch');
    if (await button('Retry').isVisible()) {
      api['gift-card/detail'] = { ...record, template: { name: 'Right gift' } };
      await button('Retry').click();
      await dialog.getByText('Right gift').waitFor();
      assert.match(await dialog.innerText(), /GIFT••••-001/);
    }
    await page.keyboard.press('Escape');
    preview.code_info.code = code;
    await input.fill(code);
    await button('Check code').click();
    await page.getByText('Eligible', { exact: true }).waitFor();
    await respond('gift-card/redeem', () => button('Redeem now').click());
    assert.match(confirmations.at(-1), /¥1\.05[\s\S]*5 GB[\s\S]*Extra[\s\S]*7/);

    await page.goto(origin + '/invites');
    await respond('invite/save', () => button('Generate code').click());
    check(await page.getByRole('alert').count() > 0, 'false invite response');
    await button('Transfer to balance').click();
    const amount = page.locator('#transfer-amount');
    await amount.fill('12.68');
    await button('Confirm').click();
    assert.equal(calls('transfer').length, 0);
    await amount.fill('12.67');
    await respond('transfer', () => button('Confirm').click());
    assert.deepEqual(calls('transfer')[0].body, { transfer_amount: 1267 });
    check(await dialog.isVisible() && await amount.inputValue() === '12.67', 'false transfer response');
    if (await dialog.isVisible()) await page.keyboard.press('Escape');
    await button('Request payout').click();
    const account = page.locator('#withdraw-account');
    await account.fill(' example ');
    await respond('ticket/withdraw', () => button('Submit').click());
    check(await dialog.isVisible() && await account.inputValue() === ' example ', 'false payout response');
    if (!await dialog.isVisible()) {
      await button('Request payout').click();
      await account.fill(' example ');
    }
    config.withdraw_methods = ['B'];
    await page.clock.fastForward(121000);
    await refresh('comm/config');
    check(await button('Submit').isDisabled(), 'removed method needs fresh selection');
    await page.locator('#withdraw-method').selectOption('B');
    assert.equal(await button('Submit').isEnabled(), true);
    config.withdraw_close = 1;
    await page.clock.fastForward(121000);
    await refresh('comm/config');
    check(await button('Submit').isDisabled(), 'payout disabled while open');
    await dialog.locator('form').evaluate(form => form.requestSubmit());
    await settle();
    check(calls('ticket/withdraw').length === 1, 'closed payout sent');
    config.withdraw_close = 0;
    await page.clock.fastForward(121000);
    await refresh('comm/config');
    let resolvePayout;
    const pending = new Promise(resolve => { resolvePayout = resolve; });
    api['ticket/withdraw'] = () => pending;
    const submitting = page.waitForRequest('**/ticket/withdraw');
    await button('Submit').click();
    assert.deepEqual((await submitting).postDataJSON(), { withdraw_method: 'B', withdraw_account: 'example' });
    await account.fill('new account');
    assert.ok(await button('Submit').isDisabled());
    await respond('ticket/withdraw', () => resolvePayout(true));
    await page.getByText('Payout ticket created').waitFor();
    assert.equal(await account.inputValue(), 'new account');
    await page.keyboard.press('Escape');
    api.transfer = true;
    await button('Transfer to balance').click();
    await amount.fill('0.01');
    await button('Confirm').click();
    await page.getByText('Commission transferred to account balance').waitFor();
    assert.equal(calls('transfer').at(-1).body.transfer_amount, 1);
    await dialog.waitFor({ state: 'hidden' });
    api['invite/save'] = true;
    await respond('invite/fetch', () => button('Generate code').click());
    const sub = { email: api.info.email, plan_id: 6, plan: { name: 'Blue' },
      subscribe_url: origin + '/example', u: 10, d: 20, transfer_enable: 0 };
    await page.addInitScript(() => {
      Object.defineProperty(navigator, 'clipboard', { value: { writeText: async value => { window.lastCopy = value; } } });
    });
    api.getSubscribe = () => null;
    api.getActiveSession = [{ id: 99, device: 'Example device', name: 'Test' }];
    api.update = api.changePassword = api.removeActiveSession = false;
    await page.goto(origin + '/profile');
    await page.getByText('Example device').waitFor();
    await settle();
    check(await button('Retry').isVisible(), 'independent subscription error');
    api.getSubscribe = sub;
    if (await button('Retry').isVisible()) await button('Retry').click();
    else await refresh('getSubscribe');
    await button('Show command').click();
    const command = page.locator('code');
    assert.equal(await command.innerText(), '/bind ' + sub.subscribe_url);
    await page.clock.fastForward(181000);
    assert.doesNotMatch(await command.innerText(), /example/);
    const reminders = page.getByRole('switch');
    await respond('update', () => reminders.first().click());
    check(!await page.getByText('Notification preferences saved').count(), 'false preference response');
    assert.deepEqual(calls('update')[0].body, { remind_expire: true });
    api.update = true;
    api.info.remind_traffic = true;
    await respond('info', () => reminders.last().click());
    assert.deepEqual(calls('update')[1].body, { remind_traffic: true });
    assert.equal(await reminders.last().getAttribute('aria-checked'), 'true');
    await respond('removeActiveSession', () => button('Revoke').click());
    check(!await page.getByText('Device session revoked').count(), 'false revoke response');
    api.removeActiveSession = true;
    api.getActiveSession = [];
    await respond('getActiveSession', () => button('Revoke').click());
    assert.equal(await button('Revoke').count(), 0);
    const old = page.locator('#prof-old-pw');
    await old.fill('test-input-A');
    await page.locator('#prof-new-pw').fill('test-input-B');
    await page.locator('#prof-confirm-pw').fill('test-input-B');
    await respond('changePassword', () => button('Save changes').click());
    check(await old.inputValue() === 'test-input-A', 'false password response');
    if (await old.inputValue()) {
      api.changePassword = true;
      await respond('changePassword', () => button('Save changes').click());
      assert.equal(await old.inputValue(), '');
    }
    api.resetSecurity = () => null;
    await button('Rotate credentials').click();
    const before = calls('getSubscribe').length;
    await respond('resetSecurity', () => button('Confirm').click());
    check(calls('getSubscribe').length > before, 'reconcile uncertain rotation');
    await page.keyboard.press('Escape');
    api.resetSecurity = sub.subscribe_url = origin + '/updated';
    await button('Rotate credentials').click();
    await respond('resetSecurity', () => button('Confirm').click());
    assert.equal(await page.evaluate(() => window.lastCopy), sub.subscribe_url);
    await dialog.waitFor({ state: 'hidden' });

    api.resetSecurity = sub.subscribe_url = '';
    await button('Rotate credentials').click();
    await respond('resetSecurity', () => button('Confirm').click());
    check(await page.evaluate(() => window.lastCopy) === origin + '/updated', 'empty URL overwrote clipboard');
    check((await page.locator('body').innerText()).includes('Subscription link is temporarily unavailable'),
      'missing reset link feedback');
    sub.subscribe_url = origin + '/updated';

    config.currency_symbol = '€';
    const labels = { 'zh-CN': '充值金额', 'zh-TW': '儲值金額', 'ja-JP': 'チャージ金額', 'fr-FR': 'Montant de la recharge',
      'es-ES': 'Importe de recarga', 'ar-SA': 'مبلغ الشحن', 'ru-RU': 'Сумма пополнения', 'en-US': 'Top-up amount' };
    for (const [locale, label] of Object.entries(labels)) {
      await page.goto(origin + '/topup?lang=' + locale);
      const field = page.locator('#topup-amount');
      await page.getByLabel(label, { exact: true }).waitFor();
      await page.getByText('€', { exact: true }).first().waitFor();
      await page.waitForFunction(lang => document.documentElement.lang === lang, locale);
      const hint = field.locator('../..').locator('p').first();
      check((await hint.innerText()).includes('€10,000'), 'currency hint ' + locale);
      await field.fill('0.99');
      await field.blur();
      check((await hint.innerText()).includes('€10,000'), 'currency error ' + locale);
      assert.equal(await page.locator('html').getAttribute('dir'), locale === 'ar-SA' ? 'rtl' : 'ltr');
    }
    api.getStat = [2, 3, 4];
    api['stat/getTrafficLog'] = Array.from({ length: 12 }, (_, i) => ({ record_at: 1700000000 + i * 86400,
      u: 100 + i, d: 0, server_rate: 1 + i }));
    const notice = { id: 8, title: 'New bulletin', content: '**Update**', tags: [], created_at: 1700000000 };
    api['notice/fetch'] = [notice];
    await page.evaluate(() => localStorage.setItem('xboard_seen_notice_ids', '[]'));
    await page.goto(origin + '/dashboard');
    await dialog.getByText('Update').waitFor();
    await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    const seen = () => page.evaluate(() => JSON.parse(localStorage.getItem('xboard_seen_notice_ids')));
    check((await seen())?.[sub.email]?.[0] === 8, 'persist notice from array storage');
    await page.evaluate(() => localStorage.setItem('xboard_seen_notice_ids', '{'));
    await page.reload();
    await page.locator('tbody tr').first().waitFor();
    await settle();
    check(await dialog.isVisible(), 'recover malformed notice storage');
    if (await dialog.isVisible()) await page.keyboard.press('Escape');
    await dialog.waitFor({ state: 'hidden' });
    assert.equal(await page.locator('tbody tr').count(), 10);
    assert.match(await page.locator('tbody tr').first().innerText(), /12x/);
    for (const [to, value] of [['orders', 2], ['tickets', 3], ['invites', 4]]) {
      assert.equal(await page.locator('a[href="/' + to + '"] .font-display').innerText(), String(value));
    }
    assert.ok((await page.getByText('Unlimited traffic', { exact: true }).count()) > 0);
    await verifyImports(page, sub.subscribe_url);
    sub.subscribe_url = origin + '/renewed?source=fixture&lang=en#section';
    await refresh('getSubscribe');
    await verifyImports(page, sub.subscribe_url);
    const copy = button('Copy URL');
    await copy.click();
    assert.equal(await page.evaluate(() => window.lastCopy), sub.subscribe_url);
    await page.clock.fastForward(1500);
    await copy.click();
    await page.clock.fastForward(650);
    check(await copy.locator('.lucide-check').count() === 1, 'copy feedback restarted');
    await page.clock.fastForward(1500);
    assert.equal(await copy.locator('.lucide-check').count(), 0);
    await button('QR code').click();
    await dialog.locator('svg[width="208"]').waitFor();
    await dialog.getByText(sub.subscribe_url, { exact: true }).waitFor();
    sub.subscribe_url = '';
    await refresh('getSubscribe');
    check(!await dialog.isVisible(), 'stale QR dialog');
    if (await dialog.isVisible()) await page.keyboard.press('Escape');
    await verifyImports(page, '');
    assert.equal(await copy.count(), 0);
    assert.equal(await button('QR code').count(), 0);
    api.getStat = () => null;
    api['notice/fetch'] = [];
    await page.reload();
    await button('Retry').waitFor();
    check(await page.locator('a[href="/orders"] .font-display').innerText() !== '0', 'stats failed shows zero');
    api.getStat = [0, 0, 0];
    await respond('getStat', () => button('Retry').click());
    assert.equal(await page.locator('a[href="/orders"] .font-display').innerText(), '0');
    check((await page.locator('body').innerText()).includes('Subscription link is temporarily unavailable'), 'missing dashboard link feedback');
    assert.deepEqual(failures, []);
    console.log('PASS plans, articles, gifts, referrals, payouts, profile, dashboard and eight locales');
  } catch (error) {
    console.error(failures, (await page.locator('body').innerText()).slice(-450));
    throw error;
  } finally {
    await page.close();
  }
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome', headless: true });
  try {
    await run(browser, { payoutLocale: {
      lang: 'zh-TW', open: '申請佣金提現', submit: '提交',
      minimum: '當前系統要求的最少提現佣金為：137 元', retry: '佣金淨額已不足提現門檻，請重新整理後再試',
      unsupported: '不支持的提現方式', generic: '請求失敗，請稍後再試',
    } });
    await run(browser, { payoutLocale: {
      lang: 'fr-FR', open: 'Demander un retrait', submit: 'Envoyer',
      minimum: 'Le montant minimal requis pour un retrait est de 137',
      retry: 'La commission nette est inférieure au seuil de retrait. Actualisez la page, puis réessayez.',
      unsupported: 'Méthode de retrait non prise en charge', generic: 'Échec de la requête, veuillez réessayer plus tard',
    } });
    await run(browser);
    await run(browser, { mobile: true });
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
