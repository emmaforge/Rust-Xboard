const assert = require('node:assert/strict');
const path = require('node:path');
const { chromium } = require('playwright');

const origin = 'https://xboard.invalid';
const dist = path.resolve(process.env.XBOARD_ADMIN_DIST || 'web-admin/dist');
const urlPath = '/admin/content';
const cases = [
  {
    resource: 'notice', tab: 'Site Announcement Management', empty: 'No announcements yet',
    fields: ['Announcement Title', 'Cover Image URL (optional)', 'Tags (comma-separated)', 'Markdown Source'],
    record: { id: 12, title: 'Fixture notice', show: true, img_url: null,
      tags: ['legacy, tag', ' tag ', ''], content: '**Notice body**', updated_at: 1767225600 },
    button: 'Save Announcement',
    edited: { id: 12, title: 'Updated fixture', show: true, img_url: null,
      tags: ['legacy, tag', ' tag ', ''], content: '**Notice body**' },
  },
  {
    resource: 'knowledge', tab: 'Knowledge Base', empty: 'No knowledge base articles yet',
    fields: ['Language', 'Tutorial Category', 'Article Title', 'Markdown Body'],
    record: { id: 12, language: 'en-US', title: 'Fixture article', category: 'Help', show: true,
      body: 'List excerpt', updated_at: 1767225600 },
    button: 'Save Article',
    edited: { id: 12, title: 'Updated fixture', language: 'en-US', show: true, category: 'Help', body: '**Full article**' },
  },
];

function deferred() {
  let resolve;
  const promise = new Promise(finish => { resolve = finish; });
  return { promise, resolve };
}

async function exercise(browser, fixture, touch) {
  const page = await browser.newPage({ serviceWorkers: 'block', hasTouch: touch,
    viewport: touch ? { width: 320, height: 500 } : { width: 1440, height: 900 } });
  page.setDefaultTimeout(5000);
  const problems = [];
  const check = (ok, message) => { if (!ok) problems.push(message); };
  page.on('pageerror', error => problems.push(error.message));
  await page.addInitScript(() => {
    localStorage.setItem('xboard_admin_locale', 'en');
    localStorage.setItem('xboard_admin_auth', JSON.stringify({ authData: 'fixture', email: 'ui@example.invalid' }));
    window.__XBOARD_SECURE_PATH__ = 'admin';
  });
  const firstFetch = deferred(), writing = deferred();
  let listing = 'fail', save = 'fail', detail = 'fail', saved = false, popupId = -1, sorted = false;
  const writes = [];
  const popupWrites = [], sortWrites = [];
  const endpoint = '/' + fixture.resource;
  await page.route('**/*', async route => {
    const request = route.request(), url = new URL(request.url()), file = url.pathname;
    if (url.origin !== origin) return route.abort();
    if (file === urlPath) return route.fulfill({ path: path.join(dist, 'index.html') });
    if (/\/assets\/[\w.-]+$/.test(file)) return route.fulfill({ path: path.join(dist, 'assets', path.basename(file)) });
    const ok = data => route.fulfill({ json: { status: 'success', data } });
    const fail = message => route.fulfill({ status: 422, json: { status: 'fail', message } });
    if (file.endsWith('/config/fetch')) return ok({ site: { login_popup_notice_id: popupId } });
    if (file.endsWith('/config/save') && request.method() === 'POST') {
      const body = request.postDataJSON();
      popupWrites.push(body);
      popupId = body.login_popup_notice_id;
      return ok(true);
    }
    if (file.endsWith(endpoint + '/fetch')) {
      if (url.searchParams.has('id')) return detail === 'fail' ? fail('Detail unavailable') :
        ok({ ...fixture.record, body: '**Full article**' });
      await firstFetch.promise;
      if (listing === 'fail') return fail('List unavailable');
      const row = { ...fixture.record, title: saved ? 'Updated fixture' : fixture.record.title };
      if (listing === 'empty') return ok([]);
      if (listing === 'pair') {
        const second = { ...fixture.record, id: 13, title: 'Second fixture' };
        return ok(sorted ? [second, row] : [row, second]);
      }
      return ok([row]);
    }
    if (file.endsWith(endpoint + '/save') && request.method() === 'POST') {
      writes.push(request.postDataJSON());
      if (save === 'fail') return fail('Save declined in fixture');
      await writing.promise;
      saved = true;
      return ok(true);
    }
    if (file.endsWith(endpoint + '/sort') && request.method() === 'POST') {
      sortWrites.push(request.postDataJSON());
      sorted = true;
      return ok(2);
    }
    if (/\/(notice|knowledge)\/fetch$/.test(file)) return ok([]);
    return file.startsWith('/api/') ? ok({}) : route.abort();
  });
  const activate = target => touch ? target.tap() : target.press('Enter');
  const setup = async () => {
    await page.goto(origin + urlPath);
    await page.getByRole('heading', { name: 'Announcements & Knowledge Base Editor' }).waitFor();
    if (fixture.resource === 'knowledge') await activate(page.getByRole('tab', { name: fixture.tab, exact: true }));
  };
  const panel = page.getByRole('tabpanel', { name: fixture.tab, exact: true });
  const empty = panel.getByText(fixture.empty, { exact: true });
  const listError = panel.getByRole('alert').filter({ hasText: 'Failed to load, please retry' });
  try {
    await setup();
    check(!await empty.isVisible(), 'Pending list displayed as empty');
    check(await panel.getByRole('status').filter({ hasText: 'Loading…' }).isVisible(), 'Loading state is missing');
    if (fixture.resource === 'notice') check(await panel.getByRole('combobox', { name: 'Login popup announcement' }).count() === 1,
      'Popup selection has no accessible label');
    firstFetch.resolve();
    await listError.or(empty).waitFor();
    check(await listError.isVisible(), 'List failure has no retry action');
    check(!await empty.isVisible(), 'List failure displayed as empty');

    listing = 'empty';
    if (await listError.isVisible()) await activate(listError.getByRole('button', { name: 'Retry' }));
    else await setup();
    await empty.waitFor();

    listing = 'record';
    await setup();
    const edit = panel.getByRole('button', { name: /^(Edit|Actions)$/ });
    await edit.waitFor();
    check(await edit.getAttribute('aria-label') === 'Edit', 'Edit button name does not describe its action');
    await activate(edit);
    const dialog = page.getByRole('dialog');
    await dialog.waitFor();
    for (const name of fixture.fields) check(await dialog.getByLabel(name, { exact: true }).count() === 1, 'Missing accessible label: ' + name);
    const submit = dialog.getByRole('button', { name: fixture.button, exact: true });
    if (fixture.resource === 'knowledge') {
      const retry = dialog.getByRole('button', { name: 'Refetch detail', exact: true });
      await retry.waitFor();
      assert.ok(await submit.isDisabled());
      detail = 'ok';
      await activate(retry);
      await dialog.getByText('Full article', { exact: true }).waitFor();
    }
    if (touch) {
      const layout = await dialog.evaluate(element => ({
        client: element.clientHeight, scroll: element.scrollHeight,
        width: element.clientWidth, contentWidth: element.scrollWidth,
      }));
      assert.ok(layout.scroll > layout.client, 'Short-screen editor must scroll');
      assert.ok(layout.contentWidth <= layout.width, 'Short-screen editor overflows horizontally');
      await submit.scrollIntoViewIfNeeded();
      const target = await submit.evaluate(button => {
        const { x, y, width, height } = button.getBoundingClientRect();
        const hit = document.elementFromPoint(x + width / 2, y + height / 2);
        return { width, height, x, y, hit: hit?.tagName, reachable: button.contains(hit) };
      });
      assert.ok(target.reachable && target.height >= 44, JSON.stringify(target));
    }
    const title = dialog.locator('input[required]').last();
    await title.fill(' Updated fixture ');
    await activate(submit);
    await page.getByText('Save declined in fixture', { exact: true }).waitFor();
    assert.equal(await title.inputValue(), ' Updated fixture ');
    save = 'ok';
    const submitted = page.waitForRequest(request => request.method() === 'POST' && new URL(request.url()).pathname.endsWith(endpoint + '/save'));
    await submit.evaluate(button => { button.click(); button.click(); });
    await submitted;
    await page.waitForFunction(() => document.querySelector('[role=dialog] fieldset:disabled'));
    writing.resolve();
    await dialog.waitFor({ state: 'hidden' });
    await panel.getByRole('heading', { name: 'Updated fixture', exact: true }).waitFor();
    check(writes.length === 2, 'Repeated submit sent multiple saves');
    for (const body of writes) assert.deepEqual(body, fixture.edited);

    await activate(edit);
    await activate(dialog.getByRole('button', { name: 'Cancel', exact: true }));
    await dialog.waitFor({ state: 'hidden' });
    if (!touch) check(await page.waitForFunction(() => document.activeElement?.getAttribute('title') === 'Edit',
      undefined, { timeout: 1000 }).then(() => true, () => false), 'Cancel did not restore keyboard focus');

    if (fixture.resource === 'notice') {
      const popup = panel.getByRole('combobox', { name: 'Login popup announcement' });
      await popup.selectOption('12');
      await page.waitForFunction(() => document.querySelector('select[aria-describedby]')?.value === '12');
      assert.deepEqual(popupWrites, [{ login_popup_notice_id: 12 }]);
    }

    if (!touch) {
      listing = 'pair';
      await setup();
      const handle = panel.getByRole('button', { name: 'Reorder Updated fixture', exact: true });
      await panel.getByRole('heading', { name: 'Second fixture', exact: true }).waitFor();
      await handle.focus();
      await page.keyboard.press('Space');
      // The drag style can appear before the keyboard sensor knows the first drop target.
      const over = id => page.locator('[role=status][aria-live]')
        .filter({ hasText: 'Draggable item 12 was moved over droppable area ' + id + '.' })
        .waitFor({ state: 'attached' });
      await over(12);
      // dnd-kit attaches its document keydown listener in the next timer task.
      await page.evaluate(() => new Promise(resolve => setTimeout(resolve, 0)));
      await page.keyboard.press('ArrowDown');
      await over(13);
      const sorting = page.waitForResponse(response => new URL(response.url()).pathname.endsWith(endpoint + '/sort'));
      await page.keyboard.press('Space');
      await sorting;
      assert.deepEqual(sortWrites, [{ ids: [13, 12] }]);
      const headings = panel.getByRole('heading', { level: 3 });
      await page.waitForFunction(() => document.querySelector('[role=tabpanel] article h3')?.textContent === 'Second fixture');
      assert.deepEqual(await headings.allTextContents(), ['Second fixture', 'Updated fixture']);
    }
  } finally {
    firstFetch.resolve();
    writing.resolve();
    await page.close();
  }
  assert.deepEqual(problems, []);
}

(async () => {
  const browser = await chromium.launch({ channel: process.env.BROWSER_CHANNEL || 'chrome' });
  try {
    for (const fixture of cases) for (const touch of [false, true]) {
      const label = `${fixture.resource} ${touch ? '320×500 touch' : '1440px keyboard'}`;
      try { await exercise(browser, fixture, touch); console.log('PASS ' + label); }
      catch (error) { process.exitCode = 1; console.error('FAIL ' + label, error); }
    }
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
