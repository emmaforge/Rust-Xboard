const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const cases = [
  {
    page: 'groups', endpoint: 'group', heading: 'Permission Group Management',
    record: { id: 19, name: 'Fixture group', users_count: 3, server_count: 2, updated_at: 1767225600 },
    fields: [['Permission Group Name', 'textbox']],
    save: 'Save', edited: { id: 19, name: 'Updated fixture' },
  },
  {
    page: 'routes', endpoint: 'route', heading: 'Node Routing Rules',
    record: { id: 19, remarks: ' Fixture rule ', match: [' domain:example.invalid ', '', 'one\ntwo'],
      action: 'old-action', action_value: ' legacy-value ', updated_at: 1767225600 },
    fields: [['Rule Description', 'textbox'], ['Action', 'combobox'],
      ['Action Value (e.g. DNS IP or outbound tag)', 'textbox'], ['Match Rule List (one per line)', 'textbox']],
    save: 'Save Rule', edited: { id: 19, remarks: 'Updated fixture', match: [' domain:example.invalid ', '', 'one\ntwo'],
      action: 'old-action', action_value: ' legacy-value ' },
  },
];

function deferred() {
  let resolve;
  const promise = new Promise(finish => { resolve = finish; });
  return { promise, resolve };
}

async function exercise(browser, fixture, touch) {
  const page = await browser.newPage({
    serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 },
  });
  page.setDefaultTimeout(5000);
  const failures = [];
  const check = (ok, message) => { if (!ok) failures.push(message); };
  page.on('pageerror', error => failures.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });

  const initial = deferred(), busy = deferred();
  let list = 'fail', save = 'fail';
  const writes = [];
  const inputPath = '/admin/nodes/' + fixture.page;
  const endpoint = '/server/' + fixture.endpoint;
  const hasEndpoint = (response, action) => new URL(response.url()).pathname.endsWith(endpoint + '/' + action);
  await page.route('**/*', async route => {
    const request = route.request(), url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    const file = url.pathname;
    if (file === inputPath) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = name => route.fulfill({ status: 422, json: { status: 'fail', message: name } });
    if (file.endsWith(endpoint + '/fetch')) {
      await initial.promise;
      if (list === 'fail') return fail('List unavailable in fixture');
      return ok(list === 'empty' ? [] : [{ ...fixture.record, ...(save === 'ok' ? fixture.edited : {}) }]);
    }
    if (request.method() === 'POST' && file.endsWith(endpoint + '/save')) {
      writes.push(request.postDataJSON());
      if (save === 'fail') return fail('Save declined in fixture');
      await busy.promise;
      return ok(true);
    }
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const empty = page.getByText('No records yet', { exact: true }).first();
  const retry = page.getByRole('alert').filter({ hasText: 'Failed to load, please retry' });
  const goto = () => page.goto(origin + inputPath);
  try {
    await goto();
    await page.getByRole('heading', { name: fixture.heading }).waitFor();
    check(!await empty.isVisible(), 'Pending list displayed as empty');
    check(await page.getByRole('status').filter({ hasText: 'Loading…' }).isVisible(), 'Loading state is not announced');
    const failed = page.waitForResponse(response => hasEndpoint(response, 'fetch') && response.status() === 422);
    initial.resolve();
    await failed;
    await retry.or(empty).first().waitFor();
    check(await retry.isVisible(), 'List failure has no retry action');
    check(!await empty.isVisible(), 'List failure displayed as empty');

    list = 'empty';
    if (await retry.isVisible()) await activate(retry.getByRole('button', { name: 'Retry' }));
    else await goto();
    await empty.waitFor();
    check(!await retry.isVisible(), 'Successful empty response still showed an error');

    list = 'record';
    await goto();
    const edit = page.getByRole('button', { name: 'Edit', exact: true });
    await edit.waitFor();
    await activate(edit);
    const dialog = page.getByRole('dialog');
    await dialog.waitFor();
    for (const [name, role] of fixture.fields) {
      check(await dialog.getByRole(role, { name, exact: true }).count() === 1, 'Missing accessible label: ' + name);
    }
    const field = dialog.getByRole('textbox').first();
    const submit = dialog.getByRole('button', { name: fixture.save, exact: true });
    await field.fill('  Updated fixture  ');
    await activate(submit);
    await page.getByText('Save declined in fixture', { exact: true }).waitFor();
    assert.equal(await field.inputValue(), '  Updated fixture  ');

    save = 'ok';
    const submitted = page.waitForRequest(request => request.method() === 'POST' &&
      new URL(request.url()).pathname.endsWith(endpoint + '/save'));
    await submit.evaluate(button => { button.click(); button.click(); });
    await submitted;
    await page.waitForFunction(() => document.querySelector('[role=dialog] fieldset:disabled'));
    check(await field.isDisabled(), 'Fields editable during save');
    busy.resolve();
    await dialog.waitFor({ state: 'hidden' });
    await page.getByText('Updated fixture', { exact: true }).first().waitFor();
    check(writes.length === 2, 'Repeated submit sent multiple saves');
    for (const body of writes) assert.deepEqual(body, fixture.edited);
    check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), 'Page overflowed horizontally');

    await activate(edit);
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).waitFor();
    await activate(dialog.getByRole('button', { name: 'Cancel', exact: true }));
    await dialog.waitFor({ state: 'hidden' });
    if (!touch) {
      // Radix restores focus when its focus scope finishes unmounting.
      const focused = await page.waitForFunction(() => document.activeElement?.getAttribute('aria-label') === 'Edit',
        undefined, { timeout: 1000 }).then(() => true, () => false);
      check(focused, 'Cancel did not restore keyboard focus');
    }
  } finally {
    initial.resolve();
    busy.resolve();
    await page.close();
  }
  assert.deepEqual(failures, []);
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const fixture of cases) {
      for (const touch of [false, true]) {
        const label = fixture.page + (touch ? ' 320×500 touch' : ' 1440px keyboard');
        try { await exercise(browser, fixture, touch); console.log('PASS ' + label); }
        catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
      }
    }
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
