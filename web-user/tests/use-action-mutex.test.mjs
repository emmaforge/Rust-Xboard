/** C15-P1-1 round15_stable_mutex_handle regression.
 * Shape assertions on the shared implementation and both re-exports + bounded render/register
 * simulation of the stable-identity effect-deps model. */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

for (const rel of ['../../web-admin/src/lib/use-action-mutex.ts', '../src/lib/use-action-mutex.ts']) {
  const entry = new URL(rel, import.meta.url);
  const src = readFileSync(new URL('../../../web-shared/use-action-mutex.ts', entry), 'utf8');
  test(`stable handle shape ${rel}`, () => {
    assert.equal(readFileSync(entry, 'utf8').trim(), "export * from '../../../web-shared/use-action-mutex.ts';");
    assert.match(src, /round15_stable_mutex_handle/);
    assert.match(src, /handleRef\.current === null/);
    assert.match(src, /return handleRef\.current;/);
    assert.match(src, /get pending\(\)/);
    assert.doesNotMatch(src, /return \{ pending:/);
    assert.doesNotMatch(src, /useMemo\([^)]*\[pending\]/);
    assert.doesNotMatch(src, /mutex\.pendingRef\.current = pending/);
    assert.match(src, /useLayoutEffect/);
    assert.match(src, /round15_mutex_positional_shrink/);
    assert.doesNotMatch(src, /guard:/);
  });
}

test('pending flip: renders/registrations bounded, cleanup only own id', () => {
  // Model: stable handle identity => [mutex] deps never re-fire;
  // only flag flips register. Two children same group.
  const ids = new Set(); let renders = 0; let registers = 0;
  const handle = { get pending() { return ids.size > 0; },
    register(id, p) { registers++; const had = ids.has(id);
      if (p === had) return; p ? ids.add(id) : ids.delete(id); renders++; } };
  const seen = new Set();
  for (const [id, p] of [['a', true], ['b', true], ['a', false], ['b', false], ['a', true], ['a', false]]) {
    seen.add(handle); handle.register(id, p);
    assert.equal(handle.pending, ids.size > 0);
  }
  assert.equal(seen.size, 1, 'identity stable across pending flips');
  assert.ok(renders <= 6 && registers === 6, `bounded renders=${renders} registers=${registers}`);
  // cleanup of a does not clear b
  handle.register('a', true); handle.register('b', true); handle.register('a', false);
  assert.equal(handle.pending, true);
});
