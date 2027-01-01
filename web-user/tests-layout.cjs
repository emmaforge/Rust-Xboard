// Run after both production builds. No external network or real accounts.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');
const origin = 'https://layout.invalid';
const pc = origin + '/pc.png';
const mobile = origin + '/mobile.png';
const failures = [];

async function exercise(browser, admin, config, cache, action, options = {}) {
  const page = await browser.newPage({ serviceWorkers: 'block', viewport: options.viewport || desktop });
  const dist = path.resolve(admin ? 'web-admin' : 'web-user', 'dist');
  const view = options.view || (admin || options.signedIn ? '/tickets' : '/login');
  const errors = [];
  page.on('pageerror', err => errors.push(err.message));
  page.setDefaultTimeout(8000);
  if (options.setup) await options.setup(page);
  await page.addInitScript(({ admin, cache, view, blockStorage, securePath }) => {
    localStorage.setItem('xb-branding', JSON.stringify(cache));
    if (view === '/tickets' || securePath) localStorage.setItem(admin ? 'xboard_admin_auth' : 'xboard_user_auth', JSON.stringify({ authData: 'test-only' }));
    if (securePath) window.__XBOARD_SECURE_PATH__ = securePath;
    if (blockStorage) {
      for (const name of ['setItem', 'getItem', 'removeItem']) {
        const original = Storage.prototype[name];
        Storage.prototype[name] = function (key, ...rest) {
          if (key === 'xb-branding' || key.startsWith('xboard.loginBackground')) throw Error('storage unavailable');
          return original.call(this, key, ...rest);
        };
      }
    }
    window.preloads = [];
    window.Image = class {
      set src(url) { this.url = url; if (url) window.preloads.push(this); }
    };
  }, { admin, cache, view, blockStorage: options.blockStorage, securePath: options.securePath });
  await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    const key = url.pathname;
    if (route.request().isNavigationRequest()) return route.fulfill({ path: path.join(dist, 'index.html') });
    const asset = key.match(/\/assets\/[\w.-]+$/)?.[0];
    if (asset) return route.fulfill({ path: path.join(dist, asset) });
    if (key.endsWith('.css')) return route.fulfill({ contentType: 'text/css', body: '' });
    if (key.startsWith('/api/')) {
      if (options.theme && key.includes('/theme/')) return options.theme(route, key.split('/').pop());
      if (key.endsWith('/comm/config') && typeof config === 'function') return config(route);
      const data = options.api?.(key) ?? (key.endsWith('/comm/config') ? config : key.endsWith('/ticket/fetch') ? (admin ? { data: [], total: 0 } : []) : {});
      return route.fulfill({ json: { status: 'success', data } });
    }
    return route.abort();
  });
  try {
    await page.goto(origin + (options.securePath ? '/' + options.securePath : '') + view);
    await action(page);
    assert.deepEqual(errors, []);
  } catch (e) { failures.push([admin ? 'admin' : 'user', view, e.stack, errors]); }
  finally { await page.close(); }
}

const settle = page => page.evaluate(() =>
  new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r()))));
const finish = (page, i, ok) => page.evaluate(({ i, ok }) => {
  window.preloads[i][ok ? 'onload' : 'onerror']?.();
}, { i, ok });
const desktop = { width: 1250, height: 800 };
const phone = { width: 420, height: 800 };

async function themes(browser) {
  for (const admin of [false, true]) {
    const key = admin ? 'xboard_admin_theme' : 'xboard_theme';
    await exercise(browser, admin, {}, {}, async page => {
      const mode = () => page.evaluate(() => document.documentElement.style.colorScheme);
      const preference = () => page.evaluate(k => localStorage.getItem(k), key);
      const choose = async index => {
        await page.locator('header button:has(.lucide-monitor, .lucide-sun, .lucide-moon)').click();
        await page.getByRole('menuitem').nth(index).click();
        await settle(page);
      };
      await page.locator('header').first().waitFor();
      assert.equal(await preference(), 'system');
      await page.emulateMedia({ colorScheme: 'dark' });
      await page.waitForFunction(() => document.documentElement.style.colorScheme === 'dark');
      assert.equal(await preference(), 'system');
      await choose(1);
      assert.equal(await mode(), 'light');
      assert.equal(await preference(), 'light');
      await choose(2);
      await page.emulateMedia({ colorScheme: 'light' });
      await settle(page);
      assert.equal(await mode(), 'dark');
      await choose(0);
      assert.equal(await mode(), 'light');
      assert.equal(await preference(), 'system');
    }, { setup: page => page.addInitScript(k => localStorage.setItem(k, 'unknown'), key) });
  }
  let fetches = 0;
  let save;
  let initial;
  let refresh;
  const theme = async (route, method) => {
    const reply = data => route.fulfill({ json: { status: 'success', data } });
    if (method === 'saveThemeConfig') {
      save = route.request().postDataJSON();
      return reply(save.config);
    }
    assert.equal(method, 'getThemes');
    const original = { theme_color: 'blue', extra: 42, other: false, title: 'Old' };
    const list = config => reply({ active: 'A', themes: [{
      name: 'A', version: '1', integrity_ok: true, config,
      configs: ['theme_color', 'title', 'other'].map(field_name => ({ field_name })),
    }, { name: 'B', version: '1', integrity_ok: true, config: {}, configs: [], can_delete: true }] });
    if (++fetches === 1) initial = () => list(original);
    else if (fetches === 2) return list(original);
    else refresh = () => list(save.config);
  };
  await exercise(browser, true, {}, {}, async page => {
    await page.locator('aside nav a[href$="/themes"]').click();
    const cards = page.locator('article[role=button]');
    const remove = cards.last().locator('button:has(.lucide-trash-2)');
    const label = await remove.innerText();
    await remove.press('Enter');
    await settle(page);
    if ((await remove.innerText()) === label) failures.push('theme card swallowed delete confirmation key');
    await cards.first().press('Space');
    const field = page.locator('#theme-config-theme_color');
    await field.fill('black');
    await field.locator('xpath=../../button').click();
    await page.waitForFunction(() => localStorage.getItem('xboard_admin_theme_color') === 'black');
    await settle(page);
    assert.deepEqual(save.config, { theme_color: 'black', extra: 42, other: false, title: 'Old' });
    if (await field.inputValue() !== 'black') failures.push('saved editor reverted while refresh pending');
    await page.locator('#theme-config-title').fill('Unsaved');
    await settle(page);
    assert.ok(await remove.isDisabled());
    await initial();
    await settle(page);
    if (await page.evaluate(() => localStorage.getItem('xboard_admin_theme_color')) !== 'black')
      failures.push('initial palette load overwrote a newer save');
    await refresh();
    await settle(page);
    assert.equal(await field.inputValue(), 'black');
    assert.equal(await page.locator('#theme-config-title').inputValue(), 'Unsaved');
    assert.ok(await remove.isDisabled());
  }, { theme });
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    await themes(browser);
    const config = { app_name: 'Site', frontend_background_url: pc, frontend_background_url_mobile: mobile };
    for (const success of [true, false]) {
      await exercise(browser, false, config, {}, async page => {
        await page.waitForFunction(() => window.preloads.length === 1);
        await finish(page, 0, true);
        const bg = page.locator('.login-stage .login-background');
        await bg.waitFor();
        await page.setViewportSize(phone);
        await page.waitForFunction(() => window.preloads.length === 2);
        if (!success) {
          await finish(page, 1, false);
          await page.locator('.login-stage--gradient').waitFor();
        }
        await page.setViewportSize(desktop);
        await settle(page);
        if (success) await finish(page, 1, true);
        await settle(page);
        const actual = await bg.evaluateAll(els => els[0]?.style.backgroundImage);
        assert.ok(actual?.includes(pc), 'PC background after mobile ' + (success ? 'late success' : 'error') + ': ' + actual);
      });
    }
    for (const admin of [false, true]) {
      await exercise(browser, admin, config, {}, async page => {
        const menu = page.locator('header button:has(.lucide-menu)');
        const drawer = page.locator('aside.xb-drawer-pop');
        const overflow = () => page.evaluate(() => document.body.style.overflow);
        await page.evaluate(() => { document.body.style.overflow = 'auto'; });
        for (const close of ['escape', 'overlay', 'button', 'navigate', 'resize']) {
          await menu.click();
          await drawer.waitFor();
          await settle(page);
          assert.equal(await overflow(), 'hidden');
          assert.equal(await drawer.getAttribute('aria-modal'), 'true');
          assert.equal(await page.locator('header').first().evaluate(el => Boolean(el.closest('[inert]'))), true);
          assert.equal(await drawer.locator('nav a[aria-current=page]').getAttribute('href'), '/tickets');
          const closeButton = drawer.locator('button:has(.lucide-x)');
          const logout = drawer.locator('button:has(.lucide-log-out)');
          assert.equal(await closeButton.evaluate(el => document.activeElement === el), true);
          await page.keyboard.press('Shift+Tab');
          assert.equal(await logout.evaluate(el => document.activeElement === el), true);
          await page.keyboard.press('Tab');
          assert.equal(await closeButton.evaluate(el => document.activeElement === el), true);
          if (close === 'escape') await page.keyboard.press('Escape');
          if (close === 'overlay') await page.locator('.xb-overlay').click({ position: { x: 400, y: 300 } });
          if (close === 'button') await closeButton.click();
          if (close === 'navigate') await drawer.locator('nav a[href$="/tickets"]').click();
          if (close === 'resize') await page.setViewportSize({ width: 1024, height: 800 });
          await drawer.waitFor({ state: 'hidden' });
          await settle(page);
          assert.equal(await overflow(), 'auto', close);
          assert.equal(await drawer.count(), 0);
          if (close !== 'resize') assert.equal(await menu.evaluate(el => document.activeElement === el), true, close);
        }
        await page.setViewportSize(phone);
        await settle(page);
        assert.equal(await drawer.count(), 0);
      }, { signedIn: true, viewport: phone });
      await exercise(browser, admin, { app_name: '', logo: '' }, { app_name: 'Old', logo: '/old.png' }, async page => {
        await page.locator(admin ? 'aside nav' : '.login-brand').first().waitFor();
        await settle(page);
        assert.equal(await page.title(), admin ? 'Xboard Admin' : 'Xboard');
        assert.equal(await page.evaluate(() => localStorage.getItem('xb-branding')), null);
        assert.equal(await page.getByText('Old', { exact: true }).count(), 0);
      });
    }
    await exercise(browser, true, { app_name: 'Site' }, {}, async page => {
      const nav = page.locator('aside nav');
      const active = nav.locator('a[aria-current=page]');
      for (const target of ['/nodes/groups', '/nodes', '/system', '/system/subscribe-guard']) {
        if (target !== '/nodes/groups') await nav.locator(`a[href="/operator.panel${target}"]`).click();
        await page.waitForURL(url => url.pathname === '/operator.panel' + target);
        await nav.locator(`a[href="/operator.panel${target}"][aria-current=page]`).waitFor();
        assert.equal(await active.count(), 1, target);
        assert.equal(await active.getAttribute('href'), '/operator.panel' + target);
      }
      const group = active.locator('xpath=ancestor::section');
      const toggle = group.locator('button');
      await toggle.click();
      assert.equal(await toggle.getAttribute('aria-expanded'), 'false');
      assert.equal(await active.isVisible(), false);
      await toggle.click();
      assert.equal(await active.isVisible(), true);
    }, { view: '/nodes/groups', securePath: 'operator.panel', api: key => {
      if (/\/server\/(?:manage\/getNodes|(?:group|machine|route)\/fetch)$/.test(key) || /\/(?:plan\/fetch|mail\/template\/list)$/.test(key)) return [];
      if (/\/subscribe-guard\/(?:logs|user-stats|abuse)$/.test(key)) return { data: [], total: 0 };
      if (key.endsWith('/traffic-reset/logs')) return { data: [], pagination: { total: 0 } };
    } });
    await exercise(browser, true, { app_name: 'New' }, null, async page => {
      await page.waitForFunction(() => document.title === 'New Admin' || document.body.innerText.includes('New Admin'));
      assert.equal(await page.title(), 'New Admin');
    });
    for (const usePC of [false, true]) {
      const url = usePC ? pc : mobile;
      const name = usePC ? 'frontend_background_url' : 'frontend_background_url_mobile';
      await exercise(browser, false, { [name]: url }, {}, async page => {
        await page.waitForFunction(() => window.preloads.length === 1);
        assert.equal(await page.evaluate(() => window.preloads[0].url), url);
        await finish(page, 0, true);
        await page.locator('.login-background').waitFor();
        await page.setViewportSize(usePC ? desktop : phone);
        await settle(page);
        assert.equal(await page.evaluate(() => window.preloads.length), 1);
      }, { viewport: usePC ? phone : desktop });
    }
    const setup = page => page.addInitScript(() => {
      const schedule = window.setTimeout;
      const cancel = window.clearTimeout;
      window.timers = new Map();
      window.setTimeout = (fn, ms, ...args) => {
        if (ms !== 3000 && ms !== 4000) return schedule(fn, ms, ...args);
        const id = schedule(fn, 60000, ...args);
        window.timers.set(id, { ms, fn });
        return id;
      };
      window.clearTimeout = id => { window.timers.delete(id); cancel(id); };
    });
    for (const timeout of [3000, 4000]) {
      await exercise(browser, false, timeout === 3000 ? config : () => {}, {}, async page => {
        await page.locator('.login-stage').waitFor({ state: 'attached' });
        if (timeout === 3000) await page.waitForFunction(() => window.preloads.length === 1);
        await page.waitForFunction(ms => Array.from(window.timers.values()).some(t => t.ms === ms), timeout);
        assert.equal(await page.locator('.login-brand').count(), 0);
        await page.evaluate(ms => Array.from(window.timers.values()).find(t => t.ms === ms).fn(), timeout);
        await page.locator('.login-stage--gradient').waitFor();
        assert.equal(await page.locator('.login-brand').count(), 1);
        if (timeout === 3000) {
          assert.equal(await page.evaluate(() => window.preloads[0].onload), null);
          await finish(page, 0, true);
          assert.equal(await page.locator('.login-background').count(), 0);
        }
      }, { setup });
    }
    for (const view of ['/login', '/register', '/forgot-password']) {
      let attempts = 0;
      await exercise(browser, false, route => ++attempts === 1
        ? route.fulfill({ status: 400, json: { status: 'fail', message: 'offline' } })
        : route.fulfill({ json: { status: 'success', data: { app_name: 'Site', app_description: 'About site' } } }),
      { app_name: 'Cached' }, async page => {
        const retry = page.locator('.login-card .text-danger + button');
        await retry.waitFor();
        assert.equal(await page.locator('.login-brand').innerText(), 'Cached');
        const submit = page.locator('form button[type=submit]').first();
        assert.ok(await submit.isDisabled());
        await retry.click();
        await retry.waitFor({ state: 'detached' });
        await page.locator('form button[type=submit]:enabled').waitFor();
        await page.locator('.login-brand').getByText('Site', { exact: true }).or(page.locator('.login-brand:text-is("Site")')).waitFor();
        await page.locator('.login-footer:text-is("About site")').waitFor();
        assert.equal(attempts, 2);
      }, { view });
    }
    await exercise(browser, false, config, {}, async page => {
      await page.waitForFunction(() => window.preloads.length === 1);
      await finish(page, 0, true);
      await page.locator('.login-background').waitFor();
      assert.equal(await page.title(), 'Site');
      await page.setViewportSize(phone);
      await page.waitForFunction(() => window.preloads.length === 2);
      await page.locator('a[href$="/register"]').click();
      await page.waitForFunction(() => window.preloads.length === 3);
      assert.equal(await page.evaluate(() => window.preloads[1].onload), null);
      await finish(page, 2, true);
      await page.locator('#reg-email').waitFor();
    }, { blockStorage: true });
    let requests = 0;
    await exercise(browser, false, route => ++requests === 1
      ? route.fulfill({ json: { status: 'success', data: config } })
      : route.fulfill({ status: 400, json: { status: 'fail', message: 'offline' } }), {}, async page => {
      await page.waitForFunction(() => window.preloads.length === 1);
      await finish(page, 0, true);
      await page.locator('.login-background').waitFor();
      await page.clock.fastForward(31000);
      const response = page.waitForResponse(r => r.url().endsWith('/comm/config'));
      await page.evaluate(() => window.dispatchEvent(new Event('visibilitychange')));
      assert.equal((await response).status(), 400);
      await settle(page);
      assert.equal(await page.locator('.login-background').count(), 1, 'Keep last successful image on failed refresh');
      assert.equal(await page.evaluate(() => localStorage.getItem('xboard.loginBackgroundUrl')), pc);
    }, { setup: page => page.clock.install() });
    console.log(JSON.stringify(failures));
    assert.equal(failures.length, 0);
  } finally { await browser.close(); }
})().catch(e => { console.error(e); process.exitCode = 1; });
