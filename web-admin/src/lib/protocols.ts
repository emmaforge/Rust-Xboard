/**
 * Protocol colours: one fixed colour per protocol, shared by the node
 * list and the node form. Muted categorical set tuned to the admin
 * palette (pine / ochre / slate / brick family) instead of the original
 * saturated material rainbow, so badges sit quietly on paper and ink.
 */
export const PROTOCOL_COLORS: Record<string, string> = {
  shadowsocks: '#3d7a5c',
  vmess: '#8a5a44',
  trojan: '#b98a2f',
  hysteria: '#5b7a99',
  vless: '#3a3a38',
  tuic: '#4a8a99',
  socks: '#6b7a8d',
  naive: '#5f7263',
  http: '#b4654a',
  mieru: '#6a8a4f',
  anytls: '#74665a',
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
  return Object.hasOwn(PROTOCOL_COLORS, type) ? PROTOCOL_COLORS[type] : '#8a877e';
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
