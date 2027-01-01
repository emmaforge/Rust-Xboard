// Run against a locally built admin bundle; all requests are intercepted.
const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const baseNode = {
  id: 7, name: 'Fixture node', type: 'vless', host: 'node.example.invalid', port: '443',
  server_port: 443, groups: [], rate: 1, rate_bps: 10000, group_ids: [], route_ids: [], tags: [],
  show: true, enabled: true, parent_id: null, machine_id: null, code: null,
  rate_time_enable: false, rate_time_ranges: null, transfer_enable: null,
  protocol_settings: {}, custom_outbounds: null, custom_routes: null, cert_config: null,
  u: 0, d: 0, available_status: 1,
};

async function exercise(browser, fixture, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 1000 } });
  page.setDefaultTimeout(5000);
  const errors = [], writes = [], generations = [];
  let releaseSave;
  const saveGate = new Promise(resolve => { releaseSave = resolve; });
  let releaseGeneration;
  const generationGate = new Promise(resolve => { releaseGeneration = resolve; });
  page.on('pageerror', error => errors.push(error.message));
  const node = { ...baseNode, ...fixture.node };
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  await page.route('**/*', async route => {
    const request = route.request(), url = new URL(request.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === '/admin/nodes' || file === '/admin/users') return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    if (/\/server\/manage\/generate(EchKey|Vlessenc)$/.test(file)) {
      generations.push(file.endsWith('generateEchKey') ? 'ech' : 'vlessenc');
      await generationGate;
      return ok(file.endsWith('generateEchKey') ? { config: 'fixture-ech-config', key: 'fixture-ech-key' }
        : { encryption: 'fixture-encryption', decryption: 'fixture-decryption' });
    }
    if (file.endsWith('/user/fetch')) return ok({ data: [], total: 0 });
    if (file.endsWith('/plan/fetch')) return ok([]);
    if (file.endsWith('/server/manage/getNodes')) return ok([node, ...(fixture.otherNodes || [])]);
    if (file.endsWith('/server/manage/save')) {
      writes.push(request.postDataJSON());
      if (fixture.doubleSubmit) await saveGate;
      return ok(true);
    }
    if (/\/server\/(group|route|machine)\/fetch$/.test(file)) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  try {
    if (fixture.lifecycle) {
      await page.goto(origin + '/admin/users');
      if (touch) await page.getByRole('button', { name: 'Menu', exact: true }).tap();
      await page.locator('a[href$="/nodes"]:visible').first().click();
    } else await page.goto(origin + '/admin/nodes');
    const row = page.locator('tbody tr').filter({ hasText: node.name });
    await activate(row.locator('button[aria-haspopup=menu]'));
    await activate(page.getByRole('menuitem', { name: 'Edit Node', exact: true }));
    const drawer = page.getByRole('dialog').first();
    await drawer.waitFor();
    if (fixture.inspect) await fixture.inspect(page, drawer, activate,
      { writes, generations, releaseGeneration });
    if (fixture.noSave) { assert.deepEqual(errors, []); return; }
    if (fixture.advanced) {
      await activate(drawer.getByRole('button', { name: 'Advanced Settings', exact: true }));
      const advanced = page.getByRole('dialog', { name: 'Advanced Protocol Settings', exact: true });
      await advanced.getByRole('tab', { name: 'Multiplex', exact: true }).click();
      if (fixture.enableMux) await activate(advanced.getByRole('switch').first());
      for (const [field, value] of Object.entries(fixture.fields || {})) {
        await advanced.locator('[name="' + field + '"]').fill(String(value));
      }
      await activate(advanced.getByRole('button', { name: 'Done', exact: true }));
      await advanced.waitFor({ state: 'hidden' });
    } else {
      for (const [field, value] of Object.entries(fixture.fields || {})) {
        const input = drawer.locator('[name="' + field + '"]');
        if (await input.evaluate(element => element.tagName === 'SELECT')) await input.selectOption(String(value));
        else await input.fill(String(value));
      }
    }
    if (fixture.invalid) {
      await activate(drawer.locator('button[type=submit]'));
      if (fixture.validationError) await drawer.getByRole('alert').filter({ hasText: fixture.validationError }).waitFor();
      else await page.getByText('Traffic limit must be a number', { exact: true }).waitFor();
      assert.equal(writes.length, 0);
      if (!fixture.validationError) assert.equal(await drawer.locator('[name=transferLimitGb]').inputValue(), fixture.fields.transferLimitGb);
    } else {
      const saved = page.waitForRequest(request => new URL(request.url()).pathname.endsWith('/server/manage/save'));
      if (fixture.doubleSubmit) {
        await drawer.locator('button[type=submit]').evaluate(button => { button.click(); button.click(); });
      } else await activate(drawer.locator('button[type=submit]'));
      await saved;
      if (fixture.doubleSubmit) {
        await drawer.locator('fieldset:disabled').waitFor();
        await page.evaluate(() => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve))));
        assert.equal(writes.length, 1, 'Same-event duplicate submission sent more than one request');
        releaseSave();
      }
      await drawer.waitFor({ state: 'hidden' });
      assert.equal(writes.length, 1, 'One interaction must save once');
      fixture.check(writes[0]);
    }
    assert.deepEqual(errors, []);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), true);
  } catch (error) {
    if (process.env.NODE_FORM_DIAG) console.error('PAGE', await page.locator('body').innerText(), 'ERRORS', errors);
    throw error;
  } finally { releaseSave(); releaseGeneration(); await page.close(); }
}

const fixtures = [];
for (const [type, field, from, to] of [
  ['hysteria', 'hyVersion', 2, 1], ['hysteria', 'hyVersion', 1, 2],
  ['tuic', 'tuicVersion', 5, 4], ['tuic', 'tuicVersion', 4, 5], ['socks', 'socksVersion', 4, 5],
]) fixtures.push({ label: type + ' version ' + from + '→' + to,
  node: { type, protocol_settings: { version: from } }, fields: { [field]: to },
  check: body => assert.equal(body.protocol_settings.version, to) });
fixtures.push(
  { label: 'stored version preserved on rename', node: { type: 'hysteria', protocol_settings: { version: '2' } },
    fields: { name: 'Renamed node' }, check: body => assert.equal(body.protocol_settings.version, '2') },
  { label: 'mux connections→streams', advanced: true,
    node: { protocol_settings: { multiplex: { enabled: true, protocol: 'yamux', max_connections: 4, extra: 'keep' } } },
    fields: { muxMaxStreams: 16 }, check: body => {
      assert.equal(body.protocol_settings.multiplex.max_streams, 16);
      assert.equal('max_connections' in body.protocol_settings.multiplex, false);
      assert.equal(body.protocol_settings.multiplex.extra, 'keep');
    } },
  { label: 'mux streams→connections', advanced: true,
    node: { protocol_settings: { multiplex: { enabled: true, protocol: 'yamux', max_streams: 16, max_connections: 4 } } },
    fields: { muxMaxStreams: 0, muxMaxConnections: 8 }, check: body => {
      assert.equal(body.protocol_settings.multiplex.max_connections, 8);
      assert.equal('max_streams' in body.protocol_settings.multiplex, false);
    } },
  { label: 'disabled mux edited into stream mode', advanced: true, enableMux: true,
    node: { protocol_settings: { multiplex: { enabled: false, protocol: 'yamux', max_connections: 4, extra: 'keep' } } },
    fields: { muxMaxStreams: 16 }, check: body => {
      assert.equal(body.protocol_settings.multiplex.enabled, true);
      assert.equal(body.protocol_settings.multiplex.max_streams, 16);
      assert.equal('max_connections' in body.protocol_settings.multiplex, false);
      assert.equal(body.protocol_settings.multiplex.extra, 'keep');
    } },
  { label: 'untouched stored mux shape', node: { protocol_settings: { multiplex: { enabled: true, protocol: 'yamux', max_connections: 4, max_streams: 16, extra: 'keep' } } },
    fields: { name: 'Renamed node' }, check: body => assert.deepEqual(body.protocol_settings.multiplex,
      { enabled: true, protocol: 'yamux', max_connections: 4, max_streams: 16, extra: 'keep' }) },
  { label: 'AnyTLS max_streams→0', advanced: true,
    node: { type: 'anytls', protocol_settings: { multiplex: { enabled: true, max_streams: 32, extra: 'keep' } } },
    fields: { muxMaxStreams: 0 }, check: body => assert.deepEqual(body.protocol_settings.multiplex, { enabled: true, extra: 'keep' }) },
  { label: 'AnyTLS max_streams 0→32', advanced: true,
    node: { type: 'anytls', protocol_settings: { multiplex: { enabled: true, max_streams: 0 } } },
    fields: { muxMaxStreams: 32 }, check: body => assert.equal(body.protocol_settings.multiplex.max_streams, 32) },
  { label: 'large stored traffic rename', node: { transfer_enable: 2000000 * 1073741824 },
    fields: { name: 'Renamed node' }, check: body => assert.equal(body.transfer_enable, 2000000 * 1073741824) },
  { label: 'traffic explicit edit', node: { transfer_enable: 2000000 * 1073741824 },
    fields: { transferLimitGb: 64 }, check: body => assert.equal(body.transfer_enable, 64 * 1073741824) },
  { label: 'stored parent outside offered protocol', node: { parent_id: 8 }, otherNodes: [{ ...baseNode, id: 8, name: 'Other protocol node', type: 'hysteria' }],
    inspect: async (_page, drawer) => assert.equal(await drawer.locator('[name=parentId]').inputValue(), '8'),
    fields: { name: 'Renamed node' }, check: body => assert.equal(body.parent_id, 8) },
  { label: 'same event submit', doubleSubmit: true, fields: { name: 'Renamed node' }, check: body => assert.equal(body.name, 'Renamed node') },
  { label: 'field labels', fields: { name: 'Renamed node' },
    inspect: async (_page, drawer) => {
      for (const name of ['Node Name*', 'Client Connection Address (Host)*', 'Connection Port (port ranges supported)*', 'Traffic Limit (GB)']) assert.equal(await drawer.getByLabel(name, { exact: true }).count(), 1, name);
    }, check: body => assert.equal(body.name, 'Renamed node') },
  { label: 'credential reveal resets after closing node',
    node: { cert_config: { cert_mode: 'dns', domain: 'node.example.invalid', dns_provider: 'cloudflare', dns_env: { CF_API_TOKEN: 'fixture-token' } } },
    inspect: async (page, drawer, activate) => {
      const advanced = page.getByRole('dialog', { name: 'Advanced Protocol Settings', exact: true });
      const openAdvanced = () => activate(drawer.getByRole('button', { name: 'Advanced Settings', exact: true }));
      await openAdvanced();
      const secret = advanced.locator('[name=certDnsEnv]');
      assert.equal(await secret.evaluate(element => element.style.webkitTextSecurity), 'disc');
      await activate(advanced.getByRole('button', { name: 'Show secrets', exact: true }));
      assert.equal(await secret.evaluate(element => element.style.webkitTextSecurity), '');
      await activate(advanced.getByRole('button', { name: 'Done', exact: true }));
      await advanced.waitFor({ state: 'hidden' });
      await activate(drawer.getByRole('button', { name: 'Cancel', exact: true }));
      await drawer.waitFor({ state: 'hidden' });
      await activate(page.locator('tbody tr').filter({ hasText: 'Fixture node' }).locator('button[aria-haspopup=menu]'));
      await activate(page.getByRole('menuitem', { name: 'Edit Node', exact: true }));
      await drawer.waitFor();
      await openAdvanced();
      assert.equal(await secret.evaluate(element => element.style.webkitTextSecurity), 'disc');
      await activate(advanced.getByRole('button', { name: 'Done', exact: true }));
      await advanced.waitFor({ state: 'hidden' });
    }, fields: { name: 'Renamed node' }, check: body => assert.equal(body.cert_config.dns_env.CF_API_TOKEN, 'fixture-token') },
  { label: 'hidden stored numeric values preserve on rename',
    node: { type: 'shadowsocks', protocol_settings: { cipher: 'aes-128-gcm', version: 2.5, bandwidth: { up: -1, down: 2 }, reality_settings: { server_port: 0 } }, cert_config: { cert_mode: 'dns', http_port: 0 } },
    fields: { name: 'Renamed node' }, check: body => {
      assert.deepEqual(body.protocol_settings, { cipher: 'aes-128-gcm', version: 2.5, bandwidth: { up: -1, down: 2 }, reality_settings: { server_port: 0 } });
      assert.deepEqual(body.cert_config, { cert_mode: 'dns', http_port: 0 });
    } },
  { label: 'active numeric field remains validated', invalid: true, validationError: 'hyUpMbps',
    node: { type: 'hysteria', protocol_settings: { bandwidth: { up: -1, down: 2 } } }, fields: { name: 'Renamed node' } },
  { label: 'edited then hidden numeric field remains validated', invalid: true, validationError: 'hyUpMbps',
    node: { type: 'hysteria', protocol_settings: { bandwidth: { up: 1, down: 2 } } },
    inspect: async (_page, drawer, activate) => {
      await drawer.locator('[name=hyUpMbps]').fill('-2');
      await activate(drawer.locator('[role=combobox]').first());
      await activate(_page.getByRole('option', { name: /Shadowsocks/ }));
    }, fields: { name: 'Renamed node' } },
  { label: 'switching makes stored numeric field active', invalid: true, validationError: 'hyUpMbps',
    node: { type: 'shadowsocks', protocol_settings: { cipher: 'aes-128-gcm', bandwidth: { up: -1, down: 2 } } },
    inspect: async (page, drawer, activate) => {
      await activate(drawer.locator('[role=combobox]').first());
      await activate(page.getByRole('option', { name: 'Hysteria2 / Hysteria', exact: true }));
    }, fields: { name: 'Renamed node' } },
);
for (const value of ['1e3', '1000001', '-1']) fixtures.push({ label: 'invalid traffic ' + value,
  invalid: true, fields: { transferLimitGb: value } });

for (const reverse of [false, true]) fixtures.push({
  label: 'generation and save same event ' + (reverse ? 'save-first' : 'generation-first'),
  node: { protocol_settings: { tls: 1, tls_settings: { server_name: 'node.example.invalid' } } },
  inspect: async (page, drawer, _activate, { writes, generations, releaseGeneration }) => {
    const generate = drawer.getByRole('button', { name: 'Generate ECH Keys', exact: true });
    const save = drawer.locator('button[type=submit]');
    await generate.evaluate((button, saveFirst) => {
      const submit = button.closest('form').querySelector('button[type=submit]');
      if (saveFirst) { submit.click(); button.click(); }
      else { button.click(); submit.click(); }
    }, reverse);
    await page.waitForTimeout(150);
    assert.equal(generations.length + writes.length, 1, 'generation and save raced');
    await page.keyboard.press('Escape');
    await drawer.waitFor();
    await drawer.getByRole('button', { name: 'Cancel', exact: true }).evaluate(button => button.click());
    assert.equal(await drawer.isVisible(), true, 'drawer closed before pending generation completed');
    releaseGeneration();
    // Form validation is async: generation currently acquires first in either order.
    if (generations.length) {
      await page.waitForFunction(() => document.querySelector('[name=echConfig]')?.value === 'fixture-ech-config');
    }
  }, fields: { name: 'After generation' },
  check: body => assert.equal(body.protocol_settings.tls_settings.ech.config, 'fixture-ech-config'),
});

for (const first of ['ech', 'vlessenc']) fixtures.push({
  label: 'two generation types share lock ' + first, noSave: true,
  node: { protocol_settings: { tls: 1, tls_settings: { server_name: 'node.example.invalid' },
    encryption: { enabled: true, encryption: '', decryption: '' } } },
  inspect: async (page, drawer, _activate, { writes, generations, releaseGeneration }) => {
    await drawer.getByRole('button', { name: 'Generate ECH Keys', exact: true }).evaluate((ech, firstType) => {
      const vless = [...ech.closest('form').querySelectorAll('button')].find(b => b.textContent === 'Auto-generate');
      if (firstType === 'ech') { ech.click(); vless.click(); }
      else { vless.click(); ech.click(); }
    }, first);
    await page.waitForTimeout(100);
    assert.deepEqual(generations, [first]);
    assert.deepEqual(writes, []);
    releaseGeneration();
    await page.waitForFunction(kind => kind === 'ech'
      ? document.querySelector('[name=echConfig]')?.value === 'fixture-ech-config'
      : document.querySelector('[name=vlessEncryption]')?.value === 'fixture-encryption', first);
  },
});

for (const kind of ['advanced', 'overwrite', 'pending-generation']) fixtures.push({
  label: 'browser history lifecycle ' + kind, lifecycle: true, noSave: true,
  node: { protocol_settings: { tls: 1, tls_settings: { server_name: 'node.example.invalid' },
    encryption: { enabled: true, encryption: 'stored-encryption', decryption: 'stored-decryption' } } },
  inspect: async (page, drawer, activate, { generations, releaseGeneration }) => {
    if (kind === 'advanced') {
      await activate(drawer.getByRole('button', { name: 'Advanced Settings', exact: true }));
      await page.getByRole('dialog', { name: 'Advanced Protocol Settings', exact: true }).waitFor();
    } else if (kind === 'overwrite') {
      await activate(drawer.getByRole('button', { name: 'Auto-generate', exact: true }));
      await page.getByText('Keys already exist. Regenerating will overwrite the current encryption/decryption values. Continue?', { exact: true }).waitFor();
    } else {
      await activate(drawer.getByRole('button', { name: 'Generate ECH Keys', exact: true }));
      await page.waitForTimeout(100);
      assert.deepEqual(generations, ['ech']);
    }
    await page.goBack();
    await page.getByRole('button', { name: 'Create User', exact: true }).waitFor();
    assert.equal(await page.getByRole('dialog').count(), 0, 'node overlay survived route departure');
    await page.goForward();
    await activate(page.locator('tbody tr').filter({ hasText: 'Fixture node' }).locator('button[aria-haspopup=menu]'));
    await activate(page.getByRole('menuitem', { name: 'Edit Node', exact: true }));
    await drawer.waitFor();
    assert.equal(await page.getByRole('dialog').count(), 1, 'nested confirmation survived new route session');
    releaseGeneration();
    await page.waitForTimeout(100);
    const echSwitch = drawer.getByRole('switch', { name: 'Enable ECH (Encrypted Client Hello)', exact: true });
    assert.equal(await echSwitch.getAttribute('aria-checked'), 'false', 'old generation enabled ECH in the new form');
    await activate(echSwitch);
    assert.equal(await drawer.locator('[name=echConfig]').inputValue(), '', 'old generation entered the new form');
    assert.equal(await drawer.locator('[name=vlessEncryption]').inputValue(), 'stored-encryption');
  },
});

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const touch of process.env.TOUCH_ONLY === '1' ? [true] : process.env.TOUCH_ONLY === '0' ? [false] : [false, true]) for (const fixture of fixtures) {
      if (process.env.TEST_FILTER && !fixture.label.includes(process.env.TEST_FILTER)) continue;
      const label = fixture.label + (touch ? ' 320×500 touch' : ' 1440px keyboard');
      try { await exercise(browser, fixture, touch); console.log('PASS ' + label); }
      catch (error) { console.error('FAIL ' + label, error); process.exitCode = 1; }
    }
  } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
