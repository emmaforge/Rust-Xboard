import { formatCents, parseSignedCents, PLAN_PERIOD_KEYS, type PlanPeriodKey } from '../../../web-shared/format.ts';

// Same precedence as PlanPeriod in crates/core/src/models/plan.rs.
const canonical = {
  month_price: 'monthly',
  quarter_price: 'quarterly',
  half_year_price: 'half_yearly',
  year_price: 'yearly',
  two_year_price: 'two_yearly',
  three_year_price: 'three_yearly',
  onetime_price: 'onetime',
  reset_price: 'reset_traffic',
} as const satisfies Record<PlanPeriodKey, string>;

export const ASSIGN_PERIODS = PLAN_PERIOD_KEYS.map((key) => canonical[key]);
const known = new Set<string>([...PLAN_PERIOD_KEYS, ...ASSIGN_PERIODS]);
type Prices = Readonly<Record<string, number>>;
type Fields = Record<PlanPeriodKey, string>;

export function centsToYuanString(cents?: number | null): string {
  return Number.isFinite(cents) ? formatCents(cents, '').replace(/\.00$/, '') : '';
}

export function priceFields(stored: Prices = {}): Fields {
  const fields = {} as Fields;
  for (const key of PLAN_PERIOD_KEYS) {
    fields[key] = centsToYuanString(stored[canonical[key]] ?? stored[key]);
  }
  return fields;
}

export function assignAmount(stored: Prices | undefined, period: string): string {
  const key = PLAN_PERIOD_KEYS.find((k) => canonical[k] === period);
  const cents = key && (stored?.[period] ?? stored?.[key]);
  return typeof cents === 'number' ? formatCents(cents, '') : '';
}

export function unknownPrices(stored: Prices = {}) {
  return Object.entries(stored).filter(([key]) => !known.has(key));
}

// Only rewritten periods pass through the yuan parser. Carry every untouched
// stored entry in cents, including both aliases when they coexist.
export function preparePrices(fields: Fields, stored: Prices | undefined, deleted: ReadonlySet<string>) {
  const prices: Partial<Record<PlanPeriodKey, string | null>> = {};
  const verbatim = Object.fromEntries(unknownPrices(stored).filter(([key]) => !deleted.has(key)));
  const original = priceFields(stored);
  for (const key of PLAN_PERIOD_KEYS) {
    const raw = fields[key].trim();
    if (stored && raw === original[key]) {
      for (const alias of [canonical[key], key]) {
        if (Object.hasOwn(stored, alias)) verbatim[alias] = stored[alias];
      }
      continue;
    }
    if (raw && (parseSignedCents(raw) ?? -1) < 0) return { invalid: key } as const;
    prices[key] = raw || null;
  }
  return { prices, verbatim } as const;
}
