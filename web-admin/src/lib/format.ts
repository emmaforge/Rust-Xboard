import { t } from '@/i18n';

export const GIB_BYTES = 1_073_741_824;

/**
 * Formats integer cents (`i64` 分) into a currency string using integer math.
 */
export function formatCents(cents: number | null | undefined, symbol = '¥'): string {
  if (cents === null || cents === undefined || Number.isNaN(cents)) {
    return `${symbol}0.00`;
  }
  const rounded = Math.trunc(cents);
  const sign = rounded < 0 ? '-' : '';
  const abs = Math.abs(rounded);
  const whole = Math.floor(abs / 100);
  const frac = String(abs % 100).padStart(2, '0');
  return `${sign}${symbol}${whole}.${frac}`;
}

export function centsToYuanString(cents: number | null | undefined): string {
  if (cents === null || cents === undefined || Number.isNaN(cents)) {
    return '';
  }
  const rounded = Math.trunc(cents);
  const sign = rounded < 0 ? '-' : '';
  const abs = Math.abs(rounded);
  const whole = Math.floor(abs / 100);
  const frac = abs % 100;
  return frac === 0 ? `${sign}${whole}` : `${sign}${whole}.${String(frac).padStart(2, '0')}`;
}

export function parseYuanToCents(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (!/^-?\d+(?:\.\d{1,2})?$/.test(trimmed)) {
    return null;
  }
  const negative = trimmed.startsWith('-');
  const unsigned = negative ? trimmed.slice(1) : trimmed;
  const [wholePart = '0', fracPart = ''] = unsigned.split('.');
  const whole = Number.parseInt(wholePart, 10);
  const frac = Number.parseInt(fracPart.padEnd(2, '0'), 10);
  if (!Number.isSafeInteger(whole) || !Number.isSafeInteger(frac)) {
    return null;
  }
  const total = whole * 100 + frac;
  return negative ? -total : total;
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || bytes <= 0) {
    return '0 B';
  }
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'] as const;
  let value = bytes;
  let unitIdx = 0;
  while (value >= 1024 && unitIdx < units.length - 1) {
    value /= 1024;
    unitIdx += 1;
  }
  const decimals = unitIdx === 0 ? 0 : value >= 100 ? 1 : 2;
  return `${value.toFixed(decimals)} ${units[unitIdx]}`;
}

export function bytesToGiBNumber(bytes: number | null | undefined): number {
  if (!bytes || bytes <= 0) return 0;
  return Math.round((bytes / GIB_BYTES) * 100) / 100;
}

export function giBToBytes(gib: number): number {
  return Math.round(gib * GIB_BYTES);
}

function resolveDateObj(raw: number | string | null | undefined): Date | null {
  if (raw === null || raw === undefined || raw === '') return null;
  if (typeof raw === 'number') {
    if (raw <= 0 || !Number.isFinite(raw)) return null;
    return new Date(raw * 1000);
  }
  const asNum = Number(raw);
  if (Number.isFinite(asNum) && asNum > 0) {
    return new Date(asNum * 1000);
  }
  const parsedMs = Date.parse(raw);
  if (Number.isNaN(parsedMs)) return null;
  return new Date(parsedMs);
}

export function formatDate(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '—';
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd}`;
}

export function formatDateTime(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '—';
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  const hh = String(d.getHours()).padStart(2, '0');
  const min = String(d.getMinutes()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd} ${hh}:${min}`;
}

/**
 * Whole calendar days from today until `raw` (Unix seconds or ISO string).
 * Positive = still valid, 0 = expires today, negative = expired, `null` =
 * no date (permanent). Computed on calendar days (midnight to midnight)
 * so 2027-06-06 from 2026-12-08 reads 180 days, not 179.
 *
 * NOTE: never feed a seconds timestamp straight into `new Date()` — it
 * reads it as milliseconds, lands in January 1970 and reports a future
 * date as "expired ~20775 days". That is the original Xboard admin bug
 * this helper exists to avoid; `resolveDateObj` (seconds-aware) is the
 * only conversion path.
 */
export function daysUntilExpiry(raw: number | string | null | undefined): number | null {
  const d = resolveDateObj(raw);
  if (!d) return null;
  const startOfToday = new Date();
  startOfToday.setHours(0, 0, 0, 0);
  const expiryDay = new Date(d);
  expiryDay.setHours(0, 0, 0, 0);
  return Math.round((expiryDay.getTime() - startOfToday.getTime()) / 86400000);
}

export function unixToDateInput(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '';
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd}`;
}

export function dateInputToUnix(value: string): number | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  const ms = Date.parse(`${trimmed}T23:59:59`);
  if (Number.isNaN(ms)) return null;
  return Math.floor(ms / 1000);
}

export type PlanPeriodKey =
  | 'month_price'
  | 'quarter_price'
  | 'half_year_price'
  | 'year_price'
  | 'two_year_price'
  | 'three_year_price'
  | 'onetime_price'
  | 'reset_price';

export const PLAN_PERIOD_KEYS: readonly PlanPeriodKey[] = [
  'month_price',
  'quarter_price',
  'half_year_price',
  'year_price',
  'two_year_price',
  'three_year_price',
  'onetime_price',
  'reset_price',
] as const;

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
  const key = PLAN_PERIOD_LABELS[period];
  return key ? t(key) : period;
}
