/**
 * Date+time range helpers for the coupon validity picker.
 *
 * The original Xboard admin edits coupon validity with a single datetime
 * range field ("YYYY-MM-DD HH:mm:ss – YYYY-MM-DD HH:mm:ss") backed by
 * unix-second `started_at` / `ended_at`. These helpers keep that precision
 * end to end: every value that reaches the backend is an integer unix
 * second, so a saved value reads back exactly (no date-only truncation).
 *
 * L21: all conversions use Asia/Shanghai (UTC+8 fixed), matching the
 * panel's Beijing display rule regardless of browser timezone.
 */

export interface DateTimeRangePreset {
  key: string;
  /** i18n key for the preset label, e.g. `marketing.k147` ("1周"). */
  labelKey: string;
  days?: number;
  months?: number;
}

/**
 * Quick presets, copied from the original admin's coupon validity picker
 * ("快捷设置"): 1周 / 2周 / 1个月 / 3个月 / 6个月 / 1年.
 * A preset is a validity *duration*: picking one keeps the current start
 * time and computes the end as start + duration, so 1周 is a 7-day
 * validity from the chosen start.
 */
export const DATETIME_RANGE_PRESETS: readonly DateTimeRangePreset[] = [
  { key: '1w', labelKey: 'marketing.k147', days: 7 },
  { key: '2w', labelKey: 'marketing.k148', days: 14 },
  { key: '1m', labelKey: 'marketing.k149', months: 1 },
  { key: '3m', labelKey: 'marketing.k150', months: 3 },
  { key: '6m', labelKey: 'marketing.k151', months: 6 },
  { key: '1y', labelKey: 'marketing.k152', months: 12 },
];

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

const BJ = 8 * 3600;
function bj(sec: number) {
  const d = new Date((sec + BJ) * 1000);
  return { y: d.getUTCFullYear(), mo: d.getUTCMonth() + 1, da: d.getUTCDate(),
           h: d.getUTCHours(), mi: d.getUTCMinutes(), s: d.getUTCSeconds() };
}

/** Unix seconds -> "YYYY-MM-DD HH:mm:ss" (Beijing), '' when empty. */
export function formatDateTimeSec(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const b = bj(sec);
  return `${b.y}-${pad2(b.mo)}-${pad2(b.da)} ${pad2(b.h)}:${pad2(b.mi)}:${pad2(b.s)}`;
}

export function formatDatePart(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const b = bj(sec);
  return `${b.y}-${pad2(b.mo)}-${pad2(b.da)}`;
}

export function formatTimeSec(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const b = bj(sec);
  return `${pad2(b.h)}:${pad2(b.mi)}:${pad2(b.s)}`;
}

const DATE_RE = /^(\d{4})-(\d{2})-(\d{2})$/;
const TIME_RE = /^(\d{2}):(\d{2})(?::(\d{2}))?$/;

/**
 * Combine a native `<input type="date">` value ("YYYY-MM-DD") with a native
 * `<input type="time" step="1">` value ("HH:mm" or "HH:mm:ss") into unix
 * seconds (local time). Returns null when either part is missing/invalid.
 */
export function combineDateTime(dateStr: string, timeStr: string): number | null {
  const d = DATE_RE.exec(dateStr.trim());
  const tm = TIME_RE.exec(timeStr.trim());
  if (!d || !tm) return null;
  const year = Number(d[1]);
  const month = Number(d[2]);
  const day = Number(d[3]);
  const hh = Number(tm[1]);
  const mm = Number(tm[2]);
  const ss = tm[3] === undefined ? 0 : Number(tm[3]);
  if (month < 1 || month > 12 || day < 1 || day > 31 || hh > 23 || mm > 59 || ss > 59) {
    return null;
  }
  const ms = Date.UTC(year, month - 1, day, hh, mm, ss);
  const check = new Date(ms);
  if (check.getUTCFullYear() !== year || check.getUTCMonth() !== month - 1 || check.getUTCDate() !== day) {
    return null;
  }
  return Math.floor(ms / 1000) - BJ;
}

/** Unix seconds -> seconds since local midnight (time-of-day component). */
export function timeOfDaySec(sec: number): number {
  const b = bj(sec);
  return b.h * 3600 + b.mi * 60 + b.s;
}

/** Unix seconds -> unix seconds of local midnight on the same day. */
export function startOfDaySec(sec: number): number {
  return Math.floor((sec + BJ) / 86400) * 86400 - BJ;
}

/** Add whole calendar days, preserving time-of-day. */
export function addDaysSec(sec: number, days: number): number {
  return sec + days * 86400;
}

/**
 * Add whole calendar months, preserving time-of-day. The day is clamped to
 * the last day of the target month (e.g. Jan 31 + 1 month -> Feb 28/29).
 */
export function addMonthsSec(sec: number, months: number): number {
  const b = bj(sec);
  const lastDay = new Date(Date.UTC(b.y, b.mo - 1 + months + 1, 0)).getUTCDate();
  const ms = Date.UTC(b.y, b.mo - 1 + months, Math.min(b.da, lastDay), b.h, b.mi, b.s);
  return Math.floor(ms / 1000) - BJ;
}

/**
 * Apply a duration preset: keep `startSec` (or now when unset) and compute
 * the end as start + duration. The start's exact time-of-day (to the
 * second) is preserved.
 */
export function applyPresetRange(
  startSec: number | null,
  preset: DateTimeRangePreset,
): { start: number; end: number } {
  const start = startSec ?? Math.floor(Date.now() / 1000);
  const end =
    preset.months !== undefined
      ? addMonthsSec(start, preset.months)
      : addDaysSec(start, preset.days ?? 0);
  return { start, end };
}

/** Order a pair so the first value is never later than the second. */
export function normalizeRange(
  start: number | null,
  end: number | null,
): { start: number | null; end: number | null } {
  if (start !== null && end !== null && end < start) {
    return { start: end, end: start };
  }
  return { start, end };
}
