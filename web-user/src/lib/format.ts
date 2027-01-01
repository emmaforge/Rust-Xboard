import type { Schemas } from '@/api/client';
import { formatByteCount, parseSignedCents } from '../../../web-shared/format.ts';
export { formatCents } from '../../../web-shared/format.ts';

export function parseYuanToCents(raw: string): number | null {
  const cents = parseSignedCents(raw);
  return cents !== null && cents > 0 ? cents : null;
}

// Match payment.rs compute_handling_amount, including exact half-cent rounding.
export function estimateFee(cents: number | null, method: Schemas['PaymentMethodItemDto'] | null): number {
  if (!method || cents === null || !Number.isSafeInteger(cents) || cents <= 0) return 0;
  const fixed = Math.max(0, Math.min(10_000_000, method.handling_fee_fixed ?? 0));
  const pct = Number(method.handling_fee_percent);
  if (!Number.isFinite(pct) || pct <= 0) return fixed;
  const bps = BigInt(Math.min(10_000, Math.round(pct * 100)));
  return fixed + Number((BigInt(cents) * bps + 5000n) / 10000n);
}

export function formatBytes(bytes: number | null | undefined): string {
  return formatByteCount(bytes, 'TB');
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

export { PLAN_PERIOD_KEYS, type PlanPeriodKey } from '../../../web-shared/format.ts';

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
