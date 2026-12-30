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
  if (!Number.isSafeInteger(total)) return null;
  return negative ? -total : total;
}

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
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes <= 0) {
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

/** L21: admin display/input timezone is fixed Asia/Shanghai (UTC+8, no
 * DST), regardless of the operator's browser timezone. */
const BJ_OFFSET_MS = 8 * 3600 * 1000;
function beijingParts(d: Date) {
  const b = new Date(d.getTime() + BJ_OFFSET_MS);
  return {
    y: b.getUTCFullYear(), mo: b.getUTCMonth() + 1, da: b.getUTCDate(),
    h: b.getUTCHours(), mi: b.getUTCMinutes(), s: b.getUTCSeconds(),
  };
}
const p2 = (n: number) => String(n).padStart(2, '0');

export function formatDate(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '—';
  const b = beijingParts(d);
  return `${b.y}-${p2(b.mo)}-${p2(b.da)}`;
}

export function formatDateTime(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '—';
  const b = beijingParts(d);
  return `${b.y}-${p2(b.mo)}-${p2(b.da)} ${p2(b.h)}:${p2(b.mi)}`;
}

/** Whole Beijing calendar days from today until `raw`. */
export function daysUntilExpiry(raw: number | string | null | undefined): number | null {
  const d = resolveDateObj(raw);
  if (!d) return null;
  const dayMs = 86400000;
  const bjDay = (ms: number) => Math.floor((ms + BJ_OFFSET_MS) / dayMs);
  return bjDay(d.getTime()) - bjDay(Date.now());
}

export function unixToDateInput(unixOrIso: number | string | null | undefined): string {
  const d = resolveDateObj(unixOrIso);
  if (!d) return '';
  const b = beijingParts(d);
  return `${b.y}-${p2(b.mo)}-${p2(b.da)}`;
}

/** Date input = that Beijing day's 00:00:00 (start of day, Beijing).
 * R3 C-M9: window STARTS must use this — dateInputToUnix is
 * end-of-day, so using it for a start shifted windows ~1 day. */
function parseDateInput(value: string): [number, number, number] | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(value.trim());
  if (!m) return null;
  const y = Number(m[1]);
  const mo = Number(m[2]);
  const d = Number(m[3]);
  // R3 C-L11: reject calendar-invalid dates (2026-02-31) instead
  // of letting Date.UTC roll them into the next month.
  const probe = new Date(Date.UTC(y, mo - 1, d));
  if (
    probe.getUTCFullYear() !== y ||
    probe.getUTCMonth() !== mo - 1 ||
    probe.getUTCDate() !== d
  ) {
    return null;
  }
  return [y, mo, d];
}

export function dateInputStartToUnix(value: string): number | null {
  const parts = parseDateInput(value);
  if (!parts) return null;
  const ms = Date.UTC(parts[0], parts[1] - 1, parts[2], 0, 0, 0) - BJ_OFFSET_MS;
  return Math.floor(ms / 1000);
}

/** Date input = that Beijing day's 23:59:59 (end of day, Beijing). */
export function dateInputToUnix(value: string): number | null {
  const parts = parseDateInput(value);
  if (!parts) return null;
  const ms = Date.UTC(parts[0], parts[1] - 1, parts[2], 23, 59, 59) - BJ_OFFSET_MS;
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
  const key = Object.hasOwn(PLAN_PERIOD_LABELS, period) ? PLAN_PERIOD_LABELS[period] : undefined;
  return key ? t(key) : period;
}
