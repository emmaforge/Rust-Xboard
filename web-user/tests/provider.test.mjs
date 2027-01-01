import { test } from 'node:test';
import assert from 'node:assert/strict';
import { getEventListeners } from 'node:events';
import { forgetScript, loadScript } from '../../web-shared/script-loader.ts';
import { startChallenge } from '../../web-shared/challenge.ts';
import { fetchWithTimeout } from '../../web-shared/fetch.ts';

function setup(t) {
  const timers = new Set();
  const tags = new Set();
  const src = encodeURIComponent(t.name);
  const win = globalThis.window;
  const doc = globalThis.document;
  globalThis.window = {
    setTimeout(fn, ms) {
      assert.equal(ms, 15000);
      timers.add(fn);
      return fn;
    },
    clearTimeout(fn) { timers.delete(fn); },
  };
  globalThis.document = {
    createElement() {
      const tag = new EventTarget();
      tag.dataset = {};
      tag.remove = () => tags.delete(tag);
      return tag;
    },
    head: { appendChild(tag) { tags.add(tag); } },
    querySelector() { return [...tags][0]; },
  };
  t.after(() => {
    forgetScript(src);
    if (doc === undefined) delete globalThis.document;
    else globalThis.document = doc;
    if (win === undefined) delete globalThis.window;
    else globalThis.window = win;
    assert.equal(timers.size, 0);
  });
  return { src, tags, expire: () => [...timers][0]() };
}

function detached(tag) {
  for (const event of ['error', 'load']) assert.deepEqual(getEventListeners(tag, event), []);
}

test('concurrent loads share one request and release listeners on success', async (t) => {
  const { src, tags } = setup(t);
  const request = loadScript(src, () => false);
  assert.equal(loadScript(src, () => false), request);
  assert.equal(tags.size, 1);
  const [tag] = tags;
  tag.dispatchEvent(new Event('load'));
  await request;
  detached(tag);
  assert.equal(tag.dataset.xboardLoaded, '1');
  forgetScript(src);
  assert.equal(tags.size, 0);
});

for (const event of ['error', 'timeout']) {
  test(event + ' evicts the failed load, stale events cannot affect retry', async (t) => {
    const { src, tags, expire } = setup(t);
    const request = loadScript(src, () => false);
    const [tag] = tags;
    if (event === 'error') tag.dispatchEvent(new Event('error'));
    else expire();
    await assert.rejects(request, /Failed|timed out/);
    detached(tag);
    assert.equal(tags.size, 0);
    const retry = loadScript(src, () => false);
    tag.dispatchEvent(new Event('error'));
    assert.equal(loadScript(src, () => false), retry);
    const [replacement] = tags;
    replacement.dispatchEvent(new Event('load'));
    await retry;
    detached(replacement);
  });
}

test('provider executes once and retains the requested action', async (t) => {
  setup(t);
  const calls = [];
  const request = startChallenge({
    ready(cb) { cb(); cb(); },
    async execute(...args) { calls.push(args); return 'ok'; },
  }, 'key', 'register');
  assert.equal(await request.result, 'ok');
  assert.deepEqual(calls, [['key', { action: 'register' }]]);
});

test('reset before ready or while executing invalidates late results', async (t) => {
  const { expire } = setup(t);
  let ready, complete, calls = 0;
  const provider = {
    ready(cb) { ready = cb; },
    execute() { calls++; return new Promise(resolve => { complete = resolve; }); },
  };
  const first = startChallenge(provider, 'key', 'login');
  first.cancel();
  await ready();
  assert.equal(calls, 0);
  assert.equal(await first.result, null);
  const next = startChallenge(provider, 'key', 'login');
  const pending = ready();
  next.cancel();
  assert.equal(await next.result, null);
  complete('stale');
  await pending;
  const last = startChallenge(provider, 'key', 'login');
  expire();
  await ready();
  assert.equal(await last.result, null);
  assert.equal(calls, 1);
});

test('synchronous and asynchronous provider failures settle without a token', async (t) => {
  setup(t);
  const fail = () => { throw new Error('unavailable'); };
  for (const provider of [
    { ready: fail },
    { ready: cb => cb(), execute: fail },
    { ready: cb => cb(), execute: async () => fail() },
  ]) assert.equal(await startChallenge(provider, 'key', 'login').result, null);
});

for (const mode of ['success', 'throw', 'reject', 'timeout', 'cancel', 'already cancelled']) {
  test('fetch releases timeout and abort listener on ' + mode, async (t) => {
    const { expire } = setup(t);
    const caller = new AbortController();
    // Keep Request's own one-shot listener off the init signal under test.
    const input = new Request('https://example.invalid', mode === 'cancel' ? {} : { signal: caller.signal });
    const init = mode === 'cancel' ? { signal: caller.signal } : {};
    const signal = init.signal ?? input.signal;
    const baseline = getEventListeners(signal, 'abort').length;
    if (mode === 'already cancelled') caller.abort();
    t.mock.method(globalThis, 'fetch', (req, options) => {
      assert.equal(req, input);
      if (mode === 'success') return Promise.resolve(new Response('ok'));
      if (mode === 'throw') throw new Error('sync');
      if (mode === 'reject') return Promise.reject(new Error('async'));
      return new Promise((_, reject) => {
        const fail = () => reject(new Error('aborted'));
        if (options.signal.aborted) fail();
        else options.signal.addEventListener('abort', fail, { once: true });
      });
    });
    const response = fetchWithTimeout(input, init, 15_000);
    if (mode === 'timeout') expire();
    if (mode === 'cancel') caller.abort();
    if (mode === 'success') assert.equal(await (await response).text(), 'ok');
    else await assert.rejects(response, /sync|aborted/);
    assert.equal(getEventListeners(signal, 'abort').length, baseline);
  });
}
