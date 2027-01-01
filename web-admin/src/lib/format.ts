import { t } from '@/i18n';
import { formatByteCount } from '../../../web-shared/format';
export { formatCents, parseSignedCents as parseYuanToCents } from '../../../web-shared/format';
export * from './dates';

export const GIB_BYTES = 1_073_741_824;

export { centsToYuanString } from './plan-prices';

/**
 * Round-10 C10-P1-2/P2-4: strict non-negative integer parse for
 * limit/count fields. Empty -> undefined (caller maps to null /
 * unlimited); anything that is not plain decimal digits ("abc",
 * "-5", "1.9", "10abc", "1e3", "0x10") -> null (invalid, caller
 * must error). parseInt/Number silently truncated or produced
 * NaN -> JSON null = unlimited.
 */
export function parseStrictNonNegativeInt(raw: string): number | null | undefined {
  const trimmed = raw.trim();
  if (!trimmed) return undefined;
  if (!/^\d+$/.test(trimmed)) return null;
  const n = Number.parseInt(trimmed, 10);
  return Number.isSafeInteger(n) ? n : null;
}

export function formatBytes(bytes: number | null | undefined): string {
  return formatByteCount(bytes, 'PB');
}

export function bytesToGiBNumber(bytes: number | null | undefined): number {
  if (!bytes || bytes <= 0) return 0;
  return Math.round((bytes / GIB_BYTES) * 100) / 100;
}

export function giBToBytes(gib: number): number {
  return Math.round(gib * GIB_BYTES);
}

export { PLAN_PERIOD_KEYS, type PlanPeriodKey } from '../../../web-shared/format';

/**
 * Billing-cycle labels are i18n keys (`format.k001`–`format.k008`); use
 * `planPeriodLabel()` at render sites so the current locale applies.
 */
export const PLAN_PERIOD_LABELS: Record<string, string> = {
  monthly: 'format.k001',
  quarterly: 'format.k002',
  half_yearly: 'format.k003',
  yearly: 'format.k004',
  two_yearly: 'format.k005',
  three_yearly: 'format.k006',
  onetime: 'format.k007',
  reset_traffic: 'format.k008',
  month_price: 'format.k001',
  quarter_price: 'format.k002',
  half_year_price: 'format.k003',
  year_price: 'format.k004',
  two_year_price: 'format.k005',
  three_year_price: 'format.k006',
  onetime_price: 'format.k007',
  reset_price: 'format.k008',
};

/** Localized billing-cycle label; unknown keys pass through unchanged. */
export function planPeriodLabel(period: string): string {
  const key = Object.hasOwn(PLAN_PERIOD_LABELS, period) ? PLAN_PERIOD_LABELS[period] : undefined;
  return key ? t(key) : period;
}
