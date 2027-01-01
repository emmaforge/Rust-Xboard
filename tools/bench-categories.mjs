import assert from 'node:assert/strict';

const before = docs => [...new Set(docs.map(d => d.category))]
  .map(category => [category, docs.filter(d => d.category === category).length]);
const after = process.argv.includes('--baseline') ? null :
  (await import('../web-admin/src/lib/category-counts.ts')).categoryCounts;

for (const [size, unique] of [[0,0], [50,5], [1000,10], [1000,500], [5000,1000], [10000,2000]]) {
  const docs = Array.from({ length: size }, (_, i) => ({ category: String((i * 31) % unique) }));
  const expected = before(docs);
  function run(fn) {
    const start = process.hrtime.bigint();
    const result = fn(docs);
    const elapsed = Number(process.hrtime.bigint() - start) / 1e6;
    assert.deepEqual(result, expected);
    return elapsed;
  }
  const samples = [[], []];
  for (let i = -3; i < 15; i++) {
    for (const j of i % 2 ? [1, 0] : [0, 1]) {
      const fn = j ? after : before;
      if (fn) {
        const ms = run(fn);
        if (i >= 0) samples[j].push(ms);
      }
    }
  }
  const [oldMs, newMs] = samples.map(times => times.sort((a,b) => a-b)[7]);
  console.log(JSON.stringify({ size, unique, oldMs, newMs, speedup: after ? oldMs / newMs : undefined }));
}
