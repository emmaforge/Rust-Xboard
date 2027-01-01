import assert from 'node:assert/strict';
import { withoutIds } from '../web-admin/src/lib/selection.ts';
const before = (prev, succeededIds) => prev.filter((id) => !succeededIds.includes(id));
const after = withoutIds;
for (const size of [50,1000,5000,10000,20000]) {
  const selected = Array.from({length: size}, (_, i) => i+1);
  const removed = selected.filter(id => id%2 === 0);
  const expected = before(selected, removed);
  const run = (fn) => {
    const start = process.hrtime.bigint();
    const actual = fn(selected, removed);
    const end = process.hrtime.bigint();
    assert.deepEqual(actual, expected);
    return Number(end-start) / 1e6;
  };
  run(before); run(after);
  const a = [], b = [];
  for (let i=0;i<15;i++) {
    if (i%2) { a.push(run(before)); b.push(run(after)); }
    else { b.push(run(after)); a.push(run(before)); }
  }
  const median = xs => xs.sort((a,b)=>a-b)[7];
  console.log(size,median(a),median(b),median(a)/median(b));
}
