import assert from 'node:assert/strict';
import { test } from 'node:test';
import { toggleIds, withoutIds } from '../../web-admin/src/lib/selection.ts';
import {
  ASSIGN_PERIODS, assignAmount, preparePrices, priceFields, unknownPrices,
} from '../../web-admin/src/lib/plan-prices.ts';
import { formatByteCount, formatCents, parseSignedCents } from '../../web-shared/format.ts';
import { estimateFee, formatBytes, parseYuanToCents } from '../src/lib/format.ts';
import {
  formatDate, formatDateTime, unixToDateInput, daysUntilExpiry,
  dateInputStartToUnix, dateInputToUnix,
} from '../../web-admin/src/lib/dates.ts';

test('amounts keep distinct admin and payment validation rules', () => {
  for (const raw of ['-1.20', '0', '-0']) assert.equal(parseYuanToCents(raw), null);
  assert.equal(parseSignedCents('-1.20'), -120);
  assert.equal(parseSignedCents('0'), 0);
  assert.equal(parseYuanToCents(' 0.01 '), 1);
  assert.equal(parseSignedCents('90071992547409.91'), Number.MAX_SAFE_INTEGER);
  for (const raw of ['90071992547409.92', '', '.', '1e2', '0.001', '1.', '2x']) {
    assert.equal(parseSignedCents(raw), null);
  }
  assert.equal(formatCents(-120), '-¥1.20');
  assert.equal(formatCents(Infinity), '¥0.00');
});

test('payment estimates round half cents up in basis points', () => {
  const fee = (amount, pct, fixed = 0) =>
    estimateFee(amount, { handling_fee_percent: pct, handling_fee_fixed: fixed });
  assert.equal(fee(5000, 0.57), 29);
  assert.equal(fee(25000, '0.29'), 73);
  assert.equal(fee(11000, 0.35, 2), 41);
  assert.equal(fee(4999, 0.57), 28);
  for (let bps = 0; bps <= 10000; bps++) {
    assert.equal(fee(5000, bps / 100), Math.ceil(bps / 2));
  }
  assert.equal(fee(0, 100, 30), 0);
  assert.equal(fee(null, 100, 30), 0);
  assert.equal(estimateFee(100, null), 0);
  assert.equal(fee(100, -1, -10), 0);
  assert.equal(fee(100, 'invalid', 1), 1);
  assert.equal(fee(100, 101, 20000000), 10000100);
  assert.equal(fee(Number.MAX_SAFE_INTEGER, 100), Number.MAX_SAFE_INTEGER);
});

test('traffic units preserve each app’s display limit', () => {
  assert.equal(formatBytes(1024 ** 5), '1024.0 TB');
  assert.equal(formatByteCount(1024 ** 5, 'PB'), '1.00 PB');
  assert.equal(formatBytes(1023), '1023 B');
  assert.equal(formatBytes(NaN), '0 B');
});

test('assigning a plan reads all eight legacy periods and prefers canonical zero', () => {
  const legacy = ['month_price', 'quarter_price', 'half_year_price', 'year_price',
    'two_year_price', 'three_year_price', 'onetime_price', 'reset_price'];
  assert.deepEqual(ASSIGN_PERIODS, ['monthly', 'quarterly', 'half_yearly', 'yearly',
    'two_yearly', 'three_yearly', 'onetime', 'reset_traffic']);
  for (const [i, period] of ASSIGN_PERIODS.entries()) {
    const stored = { [legacy[i]]: 1100 };
    assert.equal(assignAmount(stored, period), '11.00');
    assert.equal(assignAmount({ ...stored, [period]: 0 }, period), '0.00');
    assert.equal(assignAmount(undefined, period), '');
    assert.equal(assignAmount({}, period), '');
  }
});

test('rename preserves both price aliases, unknown keys and negative stored cents', () => {
  const stored = Object.freeze({ monthly: 1000, month_price: 1100, quarterly: -1, other: 33 });
  const fields = priceFields(stored);
  assert.equal(fields.month_price, '10');
  assert.equal(fields.quarter_price, '-0.01');
  assert.deepEqual(unknownPrices(stored), [['other', 33]]);
  assert.deepEqual(preparePrices(fields, stored, new Set()), { prices: {}, verbatim: { ...stored } });
  fields.month_price = ' 1.23 ';
  assert.deepEqual(preparePrices(fields, stored, new Set(['other'])), {
    prices: { month_price: '1.23' }, verbatim: { quarterly: -1 },
  });
});

test('editing prices distinguishes clear, free, invalid and absent', () => {
  const stored = { month_price: 100, monthly: 200 };
  const fields = priceFields(stored);
  for (const value of ['-0.01', '1.234', '1e5', 'NaN', '9999999999999999999']) {
    fields.month_price = value;
    assert.deepEqual(preparePrices(fields, stored, new Set()), { invalid: 'month_price' });
  }
  for (const raw of ['', '0']) {
    fields.month_price = raw;
    assert.deepEqual(preparePrices(fields, stored, new Set()), {
      prices: { month_price: raw || null }, verbatim: {},
    });
  }
  const created = preparePrices(fields, undefined, new Set());
  assert.equal(Object.keys(created.prices).length, 8);
  assert.equal(created.prices.month_price, '0');
  assert.equal(created.prices.reset_price, null);
});

test('admin dates reject sentinel values and out-of-range instants', () => {
  for (const raw of [0, '0', '  ', '-1', -1, null, undefined, NaN, Infinity, 1e16, '8640000000000']) {
    assert.equal(formatDate(raw), '—');
    assert.equal(formatDateTime(raw), '—');
    assert.equal(unixToDateInput(raw), '');
    assert.equal(daysUntilExpiry(raw), null);
  }
});

test('Beijing day boundaries and leap years round trip', () => {
  const start = Date.parse('2024-02-28T16:00:00Z') / 1000;
  assert.equal(dateInputStartToUnix('2024-02-29'), start);
  assert.equal(dateInputToUnix('2024-02-29'), start + 86399);
  assert.equal(formatDateTime(String(start)), '2024-02-29 00:00');
  assert.equal(formatDateTime('2024-02-28T15:59:59Z'), '2024-02-28 23:59');
  assert.equal(dateInputStartToUnix('2023-02-29'), null);
  assert.equal(dateInputToUnix('2024-13-01'), null);
});

test('selections retain other pages and failed items without duplicates', () => {
  const selected = Object.freeze([4, 2, 9]);
  assert.deepEqual(toggleIds(selected, [2, 6, 6]), [4, 2, 9, 6]);
  assert.deepEqual(toggleIds(selected, [2, 4]), [9]);
  assert.deepEqual(toggleIds(selected, []), selected);
  assert.deepEqual(withoutIds(selected, [2, 88, 2]), [4, 9]);
});

for (const app of ['web-admin', 'web-user']) {
  test(app + ' polling recovers on success and caps error backoff', async () => {
    const { pollingInterval } = await import('../../' + app + '/src/lib/polling.ts');
    const interval = pollingInterval(5000);
    const delay = (status, fetchFailureCount) => interval({ state: { status, fetchFailureCount } });
    assert.equal(delay('error', 1), 10000);
    assert.equal(delay('error', 4), 80000);
    assert.equal(delay('error', 99), 120000);
    assert.equal(delay('success', 0), 5000);
  });

  test(app + ' payment links and image paths retain their distinct policies', async () => {
    const { isSafeHttpsUrl, isSafeImageUrl } = await import('../../' + app + '/src/lib/safeUrl.ts');
    assert.equal(isSafeHttpsUrl('https://example.org/pay'), true);
    assert.equal(isSafeHttpsUrl('/pay'), false);
    assert.equal(isSafeImageUrl('/logo.png'), true);
    assert.equal(isSafeImageUrl(null), false);
    assert.equal(isSafeImageUrl('http://example.org/logo.png'), false);
  });
}
