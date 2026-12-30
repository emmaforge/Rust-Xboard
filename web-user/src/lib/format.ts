/**
 * Formats integer cents (`i64` 分) into a display currency string using pure integer math.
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

/**
 * Parses a user-entered currency string (e.g. `"19.9"`, `"100"`) into exact integer cents (`i64` 分).
 */
export function parseYuanToCents(raw: string): number | null {
  const trimmed = raw.trim();
  if (!/^\d+(?:\.\d{1,2})?$/.test(trimmed)) {
    return null;
  }
  const [wholePart = '0', fracPart = ''] = trimmed.split('.');
  const whole = Number.parseInt(wholePart, 10);
  const frac = Number.parseInt(fracPart.padEnd(2, '0'), 10);
  if (!Number.isSafeInteger(whole) || !Number.isSafeInteger(frac)) {
    return null;
  }
  const total = whole * 100 + frac;
  if (!Number.isSafeInteger(total)) return null;
  return total > 0 ? total : null;
}

/**
 * Formats integer byte counters (`i64` Bytes) into human-readable B / KB / MB / GB / TB.
 */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes <= 0) {
    return '0 B';
  }
  const units = ['B', 'KB', 'MB', 'GB', 'TB'] as const;
  let value = bytes;
  let unitIdx = 0;
  while (value >= 1024 && unitIdx < units.length - 1) {
    value /= 1024;
    unitIdx += 1;
  }
  const decimals = unitIdx === 0 ? 0 : value >= 100 ? 1 : 2;
  return `${value.toFixed(decimals)} ${units[unitIdx]}`;
}

/**
 * Formats a Unix second timestamp (`i64`) into `YYYY-MM-DD`.
 */
export function formatDate(unixSeconds: number | null | undefined): string {
  if (!unixSeconds || !Number.isFinite(unixSeconds) || unixSeconds <= 0) {
    return '—';
  }
  const d = new Date(unixSeconds * 1000);
  if (Number.isNaN(d.getTime())) return '—';
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd}`;
}

/**
 * Formats a Unix second timestamp (`i64`) into `YYYY-MM-DD HH:mm`.
 */
export function formatDateTime(unixSeconds: number | null | undefined): string {
  if (!unixSeconds || !Number.isFinite(unixSeconds) || unixSeconds <= 0) {
    return '—';
  }
  const d = new Date(unixSeconds * 1000);
  if (Number.isNaN(d.getTime())) return '—';
  const yyyy = d.getFullYear();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  const hh = String(d.getHours()).padStart(2, '0');
  const min = String(d.getMinutes()).padStart(2, '0');
  return `${yyyy}-${mm}-${dd} ${hh}:${min}`;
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

export type ClientSchemeTarget =
  | 'clash'
  | 'mihomo'
  | 'singbox'
  | 'shadowrocket'
  | 'surge'
  | 'quantumultx';

function encodeBase64UrlSafe(input: string): string {
  const bytes = new TextEncoder().encode(input);
  let binary = '';
  for (const byte of bytes) {
    binary += String.fromCharCode(byte);
  }
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

function withFlagParam(subUrl: string, flag: string): string {
  const hashIdx = subUrl.indexOf('#');
  const base = hashIdx >= 0 ? subUrl.slice(0, hashIdx) : subUrl;
  const fragment = hashIdx >= 0 ? subUrl.slice(hashIdx) : '';
  const sep = base.includes('?') ? '&' : '?';
  return `${base}${sep}flag=${encodeURIComponent(flag)}${fragment}`;
}

/**
 * Builds one-click client import deep links (URL Schemes) for all 6 major proxy clients.
 */
export function buildClientSchemeUrl(
  target: ClientSchemeTarget,
  subscribeUrl: string,
  appName = 'Xboard',
): string {
  const encodedName = encodeURIComponent(appName);
  switch (target) {
    case 'clash': {
      const url = encodeURIComponent(withFlagParam(subscribeUrl, 'clash'));
      return `clash://install-config?url=${url}&name=${encodedName}`;
    }
    case 'mihomo': {
      const url = encodeURIComponent(withFlagParam(subscribeUrl, 'meta'));
      return `clash://install-config?url=${url}&name=${encodedName}`;
    }
    case 'singbox': {
      const url = encodeURIComponent(withFlagParam(subscribeUrl, 'sing-box'));
      return `sing-box://import-remote-profile?url=${url}#${encodedName}`;
    }
    case 'shadowrocket': {
      const sub = encodeBase64UrlSafe(withFlagParam(subscribeUrl, 'shadowrocket'));
      return `shadowrocket://add/sub://${sub}?remark=${encodedName}`;
    }
    case 'surge': {
      const url = encodeURIComponent(withFlagParam(subscribeUrl, 'surge'));
      return `surge:///install-config?url=${url}`;
    }
    case 'quantumultx': {
      const remotePayload = JSON.stringify({
        server_remote: [`${withFlagParam(subscribeUrl, 'quantumult-x')}, tag=${appName.replace(/[,\r\n]/g, ' ')}`],
      });
      return `quantumult-x:///update-configuration?remote-resource=${encodeURIComponent(remotePayload)}`;
    }
  }
}
