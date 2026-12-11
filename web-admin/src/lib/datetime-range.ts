/**
 * Date+time range helpers for the coupon validity picker.
 *
 * The original Xboard admin edits coupon validity with a single datetime
 * range field ("YYYY-MM-DD HH:mm:ss – YYYY-MM-DD HH:mm:ss") backed by
 * unix-second `started_at` / `ended_at`. These helpers keep that precision
 * end to end: every value that reaches the backend is an integer unix
 * second, so a saved value reads back exactly (no date-only truncation).
 *
 * All conversions use the browser's local timezone, matching the original
 * admin and the rest of this panel (which formats stored unix seconds in
 * local time).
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

/** Unix seconds -> "YYYY-MM-DD HH:mm:ss" (local time), '' when empty. */
export function formatDateTimeSec(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const d = new Date(sec * 1000);
  return (
    `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ` +
    `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`
  );
}

/** Unix seconds -> "YYYY-MM-DD" (local time), '' when empty. */
export function formatDatePart(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const d = new Date(sec * 1000);
  return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
}

/** Unix seconds -> "HH:mm:ss" (local time), '' when empty. */
export function formatTimeSec(sec: number | null | undefined): string {
  if (sec === null || sec === undefined || !Number.isFinite(sec) || sec <= 0) return '';
  const d = new Date(sec * 1000);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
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
  const date = new Date(year, month - 1, day, hh, mm, ss);
  // Reject overflow the Date constructor silently normalises (e.g. Feb 30).
  if (
    date.getFullYear() !== year ||
    date.getMonth() !== month - 1 ||
    date.getDate() !== day
  ) {
    return null;
  }
  return Math.floor(date.getTime() / 1000);
}

/** Unix seconds -> seconds since local midnight (time-of-day component). */
export function timeOfDaySec(sec: number): number {
  const d = new Date(sec * 1000);
  return d.getHours() * 3600 + d.getMinutes() * 60 + d.getSeconds();
}

/** Unix seconds -> unix seconds of local midnight on the same day. */
export function startOfDaySec(sec: number): number {
  const d = new Date(sec * 1000);
  d.setHours(0, 0, 0, 0);
  return Math.floor(d.getTime() / 1000);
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
  const d = new Date(sec * 1000);
  const day = d.getDate();
  const target = new Date(d.getFullYear(), d.getMonth() + months, 1);
  const lastDay = new Date(target.getFullYear(), target.getMonth() + 1, 0).getDate();
  target.setDate(Math.min(day, lastDay));
  target.setHours(d.getHours(), d.getMinutes(), d.getSeconds(), 0);
  return Math.floor(target.getTime() / 1000);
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
