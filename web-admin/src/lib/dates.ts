type Timestamp = number | string | null | undefined;

// Admin inputs and calendar days use Beijing time, independently of browser locale.
const BJ_OFFSET_MS = 8 * 3600 * 1000;
const DAY_MS = 86400000;

function beijingDate(raw: Timestamp): Date | null {
  if (raw == null || (typeof raw === 'string' && !raw.trim())) return null;
  const seconds = Number(raw);
  // Never pass numeric sentinels to Date.parse, which treats "0" as January 2000.
  const ms = typeof raw === 'string' && Number.isNaN(seconds)
    ? Date.parse(raw)
    : seconds > 0 ? seconds * 1000 : NaN;
  const date = new Date(ms + BJ_OFFSET_MS);
  return Number.isFinite(date.getTime()) ? date : null;
}

const p2 = (n: number) => String(n).padStart(2, '0');
function calendarDate(d: Date): string {
  return `${d.getUTCFullYear()}-${p2(d.getUTCMonth() + 1)}-${p2(d.getUTCDate())}`;
}

export function unixToDateInput(raw: Timestamp): string {
  const d = beijingDate(raw);
  return d ? calendarDate(d) : '';
}

export function formatDate(raw: Timestamp): string {
  return unixToDateInput(raw) || '—';
}

export function formatDateTime(raw: Timestamp): string {
  const d = beijingDate(raw);
  return d ? `${calendarDate(d)} ${p2(d.getUTCHours())}:${p2(d.getUTCMinutes())}` : '—';
}

export function daysUntilExpiry(raw: Timestamp): number | null {
  const d = beijingDate(raw);
  return d ? Math.floor(d.getTime() / DAY_MS) - Math.floor((Date.now() + BJ_OFFSET_MS) / DAY_MS) : null;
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
  const start = dateInputStartToUnix(value);
  return start === null ? null : start + 86399;
}
