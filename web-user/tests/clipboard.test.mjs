/**
 * Tests for web-user/src/lib/clipboard.ts — the shared copy helper with a
 * legacy textarea + execCommand fallback for non-secure (plain HTTP)
 * contexts where `navigator.clipboard` is unavailable or rejects.
 *
 * Runs dependency-free on Node 24 (native TS type-stripping + node:test).
 * The DOM is stubbed per test; no jsdom needed.
 *
 * Run: `npm test` (or `node --test tests/clipboard.test.mjs`).
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { copyTextToClipboard } from '../src/lib/clipboard.ts';

function makeDocument({ execCommandResult = true } = {}) {
  const attached = [];
  const textarea = {
    value: '',
    style: {},
    selected: false,
    select() {
      this.selected = true;
    },
  };
  const calls = { execCommand: [] };
  return {
    textarea,
    attached,
    calls,
    document: {
      createElement(tag) {
        assert.equal(tag, 'textarea');
        return textarea;
      },
      body: {
        appendChild(el) {
          attached.push(el);
        },
        removeChild(el) {
          const i = attached.indexOf(el);
          if (i >= 0) attached.splice(i, 1);
        },
      },
      execCommand(cmd) {
        calls.execCommand.push(cmd);
        return execCommandResult;
      },
    },
  };
}

function setGlobals({ navigatorStub, documentStub }) {
  // Node 24 ships a getter-only global `navigator`; override it via
  // defineProperty so each test can supply its own clipboard stub.
  Object.defineProperty(globalThis, 'navigator', {
    value: navigatorStub,
    configurable: true,
    writable: true,
  });
  Object.defineProperty(globalThis, 'document', {
    value: documentStub,
    configurable: true,
    writable: true,
  });
}

test('clipboard API unavailable: falls back to textarea + execCommand and succeeds', async () => {
  const stub = makeDocument();
  // Non-secure context: no clipboard object at all (plain HTTP host).
  setGlobals({ navigatorStub: {}, documentStub: stub.document });

  const ok = await copyTextToClipboard('https://example.com/s/token123');

  assert.equal(ok, true);
  assert.equal(stub.textarea.value, 'https://example.com/s/token123');
  assert.equal(stub.textarea.selected, true);
  assert.deepEqual(stub.calls.execCommand, ['copy']);
  // The temporary textarea is cleaned up afterwards.
  assert.deepEqual(stub.attached, []);
});

test('clipboard.writeText rejects: falls back to textarea + execCommand and succeeds', async () => {
  const stub = makeDocument();
  setGlobals({
    navigatorStub: {
      clipboard: { writeText: async () => {
        throw new Error('Clipboard API denied in non-secure context');
      } },
    },
    documentStub: stub.document,
  });

  const ok = await copyTextToClipboard('invite-code-xyz');

  assert.equal(ok, true);
  assert.equal(stub.textarea.value, 'invite-code-xyz');
  assert.deepEqual(stub.calls.execCommand, ['copy']);
  assert.deepEqual(stub.attached, []);
});

test('clipboard.writeText succeeds: legacy path is not used', async () => {
  const stub = makeDocument();
  const written = [];
  setGlobals({
    navigatorStub: {
      clipboard: { writeText: async (text) => {
        written.push(text);
      } },
    },
    documentStub: stub.document,
  });

  const ok = await copyTextToClipboard('https://example.com/s/token123');

  assert.equal(ok, true);
  assert.deepEqual(written, ['https://example.com/s/token123']);
  assert.deepEqual(stub.calls.execCommand, []);
});

test('both paths fail: returns false', async () => {
  const stub = makeDocument({ execCommandResult: false });
  setGlobals({
    navigatorStub: {
      clipboard: { writeText: async () => {
        throw new Error('denied');
      } },
    },
    documentStub: stub.document,
  });

  const ok = await copyTextToClipboard('https://example.com/s/token123');

  assert.equal(ok, false);
  assert.deepEqual(stub.calls.execCommand, ['copy']);
  assert.deepEqual(stub.attached, []);
});

for (const app of ['web-user', 'web-admin']) {
  for (const step of ['select', 'execCommand']) {
    test(app + ' removes the temporary field when ' + step + ' throws', async () => {
      const { copyTextToClipboard: copy } = await import('../../' + app + '/src/lib/clipboard.ts');
      const stub = makeDocument();
      const target = step === 'select' ? stub.textarea : stub.document;
      target[step] = () => { throw new Error('unavailable'); };
      setGlobals({ navigatorStub: {}, documentStub: stub.document });
      assert.equal(await copy('test text'), false);
      assert.deepEqual(stub.attached, []);
    });
  }
}
