/**
 * Protocol colours: one fixed colour per protocol, shared by the node
 * list and the node form. Saturated, hue-separated set so dots stay
 * distinguishable at small sizes; every colour clears 3:1 contrast
 * against both the light surface (#ffffff) and dark surface (#1c1c1e).
 */
export const PROTOCOL_COLORS: Record<string, string> = {
  shadowsocks: '#059669',
  vmess: '#9333ea',
  trojan: '#d97706',
  hysteria: '#0891b2',
  vless: '#2563eb',
  tuic: '#db2777',
  socks: '#6366f1',
  naive: '#0d9488',
  http: '#ea580c',
  mieru: '#65a30d',
  anytls: '#dc2626',
};

export const PROTOCOL_ORDER = [
  'shadowsocks',
  'vmess',
  'trojan',
  'hysteria',
  'vless',
  'tuic',
  'socks',
  'naive',
  'http',
  'mieru',
  'anytls',
] as const;

export function protocolColor(type: string): string {
  return Object.hasOwn(PROTOCOL_COLORS, type) ? PROTOCOL_COLORS[type] : '#6b7280';
}

/** Display labels in the original's order (rqt list in the admin bundle). */
export const PROTOCOL_LABELS: Record<string, string> = {
  shadowsocks: 'Shadowsocks',
  vmess: 'VMess',
  trojan: 'Trojan',
  hysteria: 'Hysteria',
  vless: 'VLess',
  tuic: 'TUIC',
  socks: 'SOCKS',
  naive: 'Naive',
  http: 'HTTP',
  mieru: 'Mieru',
  anytls: 'AnyTLS',
};
