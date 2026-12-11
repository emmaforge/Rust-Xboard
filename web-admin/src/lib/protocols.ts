/**
 * Protocol colours copied verbatim from the original xboard-admin-dist
 * (`sqt` map in the built admin bundle): one fixed colour per protocol,
 * shared by the node list and the node form so both stay consistent.
 */
export const PROTOCOL_COLORS: Record<string, string> = {
  shadowsocks: '#489851',
  vmess: '#CB3180',
  trojan: '#EBB749',
  hysteria: '#5684e6',
  vless: '#1a1a1a',
  tuic: '#00C853',
  socks: '#2196F3',
  naive: '#9C27B0',
  http: '#FF5722',
  mieru: '#4CAF50',
  anytls: '#7E57C2',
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
  return PROTOCOL_COLORS[type] ?? '#64748b';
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
