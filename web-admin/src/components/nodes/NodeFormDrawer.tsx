import { zodResolver } from '@hookform/resolvers/zod';
import { useMutation, useQueryClient } from '@tanstack/react-query';
import { Dices, Eye, EyeOff, KeyRound, Plus, Sparkles, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { useForm, useFieldArray } from 'react-hook-form';
import { z } from 'zod';
import {
  ApiRequestError,
  adminPathParams,
  apiClient,
  type Schemas,
  unwrapEnvelope,
} from '@/api/client';
import { Button } from '@/components/ui/button';
import { Switch, Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/controls';
import {
  Dialog,
  DialogContent,
  DrawerContent,
  DialogDescription,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Input, Select, Textarea } from '@/components/ui/input';
import {
  Select as ProtocolSelect,
  SelectContent as ProtocolSelectContent,
  SelectItem as ProtocolSelectItem,
  SelectTrigger as ProtocolSelectTrigger,
} from '@/components/ui/select';
import { Label } from '@/components/ui/label';
import { generateRandomHex, generateRealityKeyPair } from '@/lib/x25519';
import { generateTransportPath } from '@/lib/transport-path';
import { protocolColor } from '@/lib/protocols';
import { useToast } from '@/providers/toast';
import { t } from '@/i18n';

const DEFAULT_ANYTLS_PADDING = [
  'stop=8',
  '0=30-30',
  '1=100-400',
  '2=400-500,c,500-1000,c,500-1000,c,500-1000,c,500-1000',
  '3=9-9,500-1000',
  '4=500-1000',
  '5=500-1000',
  '6=500-1000',
  '7=500-1000',
].join('\n');

export const SUPPORTED_NODE_PROTOCOLS = [
  { value: 'vless', label: t('nodeForm.k001') },
  { value: 'hysteria', label: 'Hysteria2 / Hysteria' },
  { value: 'shadowsocks', label: t('nodeForm.k002') },
  { value: 'trojan', label: t('nodeForm.k003') },
  { value: 'vmess', label: 'VMess' },
  { value: 'tuic', label: 'TUIC v5 / v4' },
  { value: 'anytls', label: 'AnyTLS' },
  { value: 'socks', label: 'SOCKS5' },
  { value: 'http', label: 'HTTP' },
  { value: 'mieru', label: 'Mieru' },
] as const;

/** One-click transport presets (recommended values per network). Applied
 * values stay editable afterwards; templates follow the selected network. */
type TransportTemplateField =
  | 'wsPath'
  | 'wsHost'
  | 'grpcServiceName'
  | 'xhttpMode'
  | 'xhttpExtraText'
  | 'tcpHeaderType'
  | 'tcpHttpHost'
  | 'tcpHttpPath'
  | 'tcpHttpMethod'
  | 'tcpHttpVersion'
  | 'tcpHttpExtraHeadersText';
interface TransportTemplate {
  id: string;
  labelKey: string;
  network: string;
  values: Partial<Record<TransportTemplateField, string>>;
}
const TRANSPORT_TEMPLATES: TransportTemplate[] = [
  {
    id: 'tcp-direct',
    labelKey: 'nodeForm.k211',
    network: 'tcp',
    values: { tcpHeaderType: 'none', wsPath: '', wsHost: '', xhttpExtraText: '' },
  },
  {
    id: 'tcp-http',
    labelKey: 'nodeForm.k223',
    network: 'tcp',
    values: {
      tcpHeaderType: 'http',
      tcpHttpHost: 'www.example.com',
      tcpHttpPath: '/',
      tcpHttpMethod: 'GET',
      tcpHttpVersion: '1.1',
    },
  },
  {
    id: 'ws-default',
    labelKey: 'nodeForm.k204',
    network: 'ws',
    values: { wsPath: '/ws', wsHost: '' },
  },
  {
    id: 'ws-camouflage',
    labelKey: 'nodeForm.k205',
    network: 'ws',
    values: { wsPath: '/ws', wsHost: 'www.bing.com' },
  },
  {
    id: 'grpc-default',
    labelKey: 'nodeForm.k206',
    network: 'grpc',
    values: { grpcServiceName: 'grpc' },
  },
  {
    id: 'h2-default',
    labelKey: 'nodeForm.k207',
    network: 'h2',
    values: { wsPath: '/h2', wsHost: '' },
  },
  {
    id: 'httpupgrade-default',
    labelKey: 'nodeForm.k208',
    network: 'httpupgrade',
    values: { wsPath: '/httpupgrade', wsHost: '' },
  },
  {
    id: 'xhttp-recommended',
    labelKey: 'nodeForm.k209',
    network: 'xhttp',
    values: {
      wsPath: '/xhttp',
      wsHost: '',
      xhttpMode: 'auto',
      xhttpExtraText:
        '{"noGRPCHeader":true,"xPaddingBytes":"100-1000","scMaxEachPostBytes":1000000}',
    },
  },
  {
    id: 'xhttp-stream-up',
    labelKey: 'nodeForm.k210',
    network: 'xhttp',
    values: { wsPath: '/xhttp', wsHost: '', xhttpMode: 'stream-up', xhttpExtraText: '' },
  },
];

/** Small "随机生成" action shown beside a path label; fills the field with a
 * website-looking random path (see lib/transport-path). Sits in the label
 * row so the input keeps its full width for the generated path. */
function RandomPathButton({ onGenerate }: { onGenerate: () => void }) {
  return (
    <button
      type="button"
      onClick={onGenerate}
      className="inline-flex shrink-0 cursor-pointer items-center gap-1 text-xs font-medium text-brand transition-colors hover:underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-brand/35 rounded-md px-1 py-0.5 -my-0.5"
    >
      <Dices className="h-3.5 w-3.5" aria-hidden="true" />
      {t('nodeForm.k108')}
    </button>
  );
}

const nodeFormSchema = z.object({
  serverType: z.enum([
    'shadowsocks',
    'vmess',
    'vless',
    'trojan',
    'hysteria',
    'tuic',
    'anytls',
    'socks',
    'http',
    'mieru',
  ]),
  name: z.string().trim().min(1, t('nodeForm.k004')),
  code: z.string().trim(),
  host: z.string().trim().min(1, t('nodeForm.k005')),
  port: z.string().trim().min(1, t('nodeForm.k006')),
  serverPort: z.coerce.number<number>().int().min(1, t('nodeForm.k007')).max(65535),
  rate: z.string().trim().min(1, t('nodeForm.k008')),
  tagsText: z.string(),
  parentId: z.string(),
  machineId: z.string(),
  groupIds: z.array(z.number()),
  routeIds: z.array(z.number()),
  show: z.boolean(),
  enabled: z.boolean(),

  // Transport (VMess / VLESS / Trojan)
  network: z.string(),
  wsPath: z.string(),
  wsHost: z.string(),
  grpcServiceName: z.string(),
  xhttpMode: z.string(),
  xhttpExtraText: z.string(),

  // TCP + HTTP camouflage header (Xray tcpSettings.header / sing-box http transport)
  tcpHeaderType: z.enum(['none', 'http']),
  tcpHttpHost: z.string(),
  tcpHttpPath: z.string(),
  tcpHttpMethod: z.enum(['GET', 'POST', 'HEAD']),
  tcpHttpVersion: z.enum(['1.1', '1.0']),
  tcpHttpExtraHeadersText: z.string(),

  // Shadowsocks specific
  ssCipher: z.string(),
  ssPlugin: z.string(),
  ssPluginOpts: z.string(),

  // VLESS specific (Flow & Xray v26 Post-Quantum VLESS Encryption)
  vlessFlow: z.string(),
  vlessEncryptionEnabled: z.boolean(),
  vlessEncryption: z.string(),
  vlessDecryption: z.string(),

  // TLS / Reality / ECH / uTLS
  tlsMode: z.coerce.number<number>().int(),
  tlsServerName: z.string(),
  tlsAllowInsecure: z.boolean(),
  tlsAlpnText: z.string(),
  utlsEnabled: z.boolean(),
  utlsFingerprint: z.string(),

  echEnabled: z.boolean(),
  echPublicName: z.string(),
  echConfig: z.string(),
  echKey: z.string(),

  realityServerName: z.string(),
  realityServerPort: z.coerce.number<number>().int(),
  realityPrivateKey: z.string(),
  realityPublicKey: z.string(),
  realityShortId: z.string(),
  realitySpiderX: z.string(),
  realityMldsa65Seed: z.string(),
  realityMldsa65Verify: z.string(),
  realitySupportX25519Mlkem768: z.boolean(),

  // Xray v26 Finalmask & Node Custom Outbounds / Routes (JSON)
  finalmaskText: z.string(),
  customOutboundsText: z.string(),
  customRoutesText: z.string(),

  // Hysteria2 specific
  hyVersion: z.coerce.number<number>().int(),
  hyUpMbps: z.coerce.number<number>().int().min(0),
  hyDownMbps: z.coerce.number<number>().int().min(0),
  hyHopInterval: z.coerce.number<number>().int().min(0),
  hyObfsOpen: z.boolean(),
  hyObfsPassword: z.string(),

  // TUIC specific
  tuicVersion: z.coerce.number<number>().int(),
  tuicCongestion: z.string(),
  tuicUdpRelayMode: z.string(),

  // AnyTLS specific
  anytlsPaddingText: z.string(),

  // SOCKS / HTTP
  socksVersion: z.coerce.number<number>().int(),

  // Mieru specific
  mieruTransport: z.string(),
  mieruTrafficPattern: z.string(),

  // Multiplex (VMess / VLESS / Trojan) — original `multiplex` block.
  // Mieru multiplexes natively and neither the node config nor the
  // subscription renderers carry sing-mux for it, so it is not offered.
  muxEnabled: z.boolean(),
  muxProtocol: z.string(),
  muxMaxConnections: z.coerce.number<number>().int().min(0),
  muxMinStreams: z.coerce.number<number>().int().min(0),
  muxMaxStreams: z.coerce.number<number>().int().min(0),
  muxPadding: z.boolean(),
  brutalEnabled: z.boolean(),
  brutalUpMbps: z.coerce.number<number>().int().min(0),
  brutalDownMbps: z.coerce.number<number>().int().min(0),

  // TLS certificate (top-level `cert_config`, original `cert_mode` values:
  // none / self / http / dns / file / content). Issuance + renewal live in
  // xbnode (certmagic); the panel only stores the config and forwards it.
  // `dns_env` is a MAP in xbnode (`map[string]string`), never a string.
  certMode: z.string(),
  certDomain: z.string(),
  certEmail: z.string(),
  certHttpPort: z.coerce.number<number>().int().min(0),
  certDnsProvider: z.string(),
  certDnsEnv: z.string(),
  certFilePath: z.string(),
  certKeyPath: z.string(),
  certContent: z.string(),
  certKeyContent: z.string(),

  // Dynamic rate + traffic limit (top-level node fields).
  rateTimeEnable: z.boolean(),
  rateTimeRules: z.array(
    z.object({
      start: z.string(),
      end: z.string(),
      rate: z.string(),
    }),
  ),
  transferLimitGb: z.string(),
});

type NodeFormValues = z.infer<typeof nodeFormSchema>;

function readObj(val: unknown): Record<string, unknown> {
  return typeof val === 'object' && val !== null && !Array.isArray(val)
    ? (val as Record<string, unknown>)
    : {};
}

function readStr(obj: Record<string, unknown>, key: string, fallback = ''): string {
  const v = obj[key];
  if (typeof v === 'string') return v;
  if (typeof v === 'number') return String(v);
  return fallback;
}

function readNum(obj: Record<string, unknown>, key: string, fallback: number): number {
  const v = obj[key];
  if (typeof v === 'number' && Number.isFinite(v)) return v;
  if (typeof v === 'string') {
    const parsed = Number.parseInt(v, 10);
    if (Number.isFinite(parsed)) return parsed;
  }
  return fallback;
}

function readBool(obj: Record<string, unknown>, key: string, fallback = false): boolean {
  const v = obj[key];
  if (typeof v === 'boolean') return v;
  if (v === 1 || v === '1' || v === 'true') return true;
  if (v === 0 || v === '0' || v === 'false') return false;
  return fallback;
}

/// Extracts the `public_name` embedded in a PEM-encoded ECH config list
/// (first `ECHConfig` only). Returns '' when the PEM is missing, malformed,
/// or truncated. TypeScript twin of `parse_ech_config_public_name` in
/// `crates/core/src/crypto/ech.rs`; keep the byte layout in sync.
function parseEchConfigPublicName(configPem: string): string {
  const b64 = configPem
    .split('\n')
    .map((l) => l.trim())
    .filter((l) => l.length > 0 && !l.startsWith('-----'))
    .join('');
  if (!b64) return '';
  let binary: string;
  try {
    binary = atob(b64);
  } catch {
    return '';
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  // ECHConfigList = total_length(2) + ECHConfig
  // ECHConfig = version(2, 0xfe0d) + length(2) + ECHConfigContents
  // Contents = config_id(1) + kem_id(2) + public_key_len(2) + public_key
  //   + cipher_suites_len(2) + cipher_suites + max_name_length(1)
  //   + public_name_len(1) + public_name + extensions(2)
  let off = 0;
  const take = (n: number): Uint8Array | null => {
    if (off + n > bytes.length) return null;
    const slice = bytes.slice(off, off + n);
    off += n;
    return slice;
  };
  if (!take(2)) return ''; // total_length
  const version = take(2);
  if (!version || version[0] !== 0xfe || version[1] !== 0x0d) return '';
  if (!take(2)) return ''; // contents_length
  if (!take(1)) return ''; // config_id
  if (!take(2)) return ''; // kem_id
  const pkLenBytes = take(2);
  if (!pkLenBytes) return '';
  const pkLen = (pkLenBytes[0] << 8) | pkLenBytes[1];
  if (!take(pkLen)) return ''; // public_key
  const suitesLenBytes = take(2);
  if (!suitesLenBytes) return '';
  const suitesLen = (suitesLenBytes[0] << 8) | suitesLenBytes[1];
  if (!take(suitesLen)) return ''; // cipher_suites
  if (!take(1)) return ''; // max_name_length
  const nameLenBytes = take(1);
  if (!nameLenBytes) return '';
  const nameBytes = take(nameLenBytes[0]);
  if (!nameBytes) return '';
  try {
    return new TextDecoder('utf-8', { fatal: true }).decode(nameBytes);
  } catch {
    return '';
  }
}

function formatOptionalJson(val: unknown): string {
  if (val === null || val === undefined) return '';
  if (typeof val === 'string') return val.trim();
  if (Array.isArray(val) && val.length === 0) return '';
  if (typeof val === 'object' && Object.keys(val as Record<string, unknown>).length === 0) return '';
  try {
    return JSON.stringify(val, null, 2);
  } catch {
    return '';
  }
}

function parseOptionalJson(
  raw: string,
  label: string,
  expectedType: 'object' | 'array',
): unknown | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    throw new Error(t('nodeForm.k099', { v0: label }));
  }
  if (expectedType === 'array') {
    if (!Array.isArray(parsed)) {
      throw new Error(t('nodeForm.k100', { v0: label }));
    }
    return parsed;
  }
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
    throw new Error(t('nodeForm.k101', { v0: label }));
  }
  return parsed;
}

const BYTES_PER_GB = 1024 * 1024 * 1024;

/// DNS providers xbnode supports for ACME DNS-01, in the order of
/// `docs-dns-providers.md`. Cloudflare is first / the default.
const DNS_PROVIDERS = [
  'cloudflare',
  'alidns',
  'tencentcloud',
  'route53',
  'godaddy',
  'namecheap',
  'namesilo',
  'digitalocean',
  'linode',
  'hetzner',
  'gandi',
  'porkbun',
  'netlify',
  'azure',
  'googleclouddns',
  'huaweicloud',
  'bunny',
  'duckdns',
  'ovh',
  'vultr',
  'desec',
] as const;

/// Expected env vars per DNS provider (xbnode `docs-dns-providers.md`),
/// shown as the `dns_env` textarea placeholder.
const DNS_PROVIDER_ENV_VARS: Record<string, string> = {
  cloudflare: 'CF_API_TOKEN=...',
  alidns: 'ALICLOUD_ACCESS_KEY_ID=...\nALICLOUD_ACCESS_KEY_SECRET=...',
  tencentcloud: 'TENCENTCLOUD_SECRET_ID=...\nTENCENTCLOUD_SECRET_KEY=...',
  route53: 'AWS_ACCESS_KEY_ID=...\nAWS_SECRET_ACCESS_KEY=...',
  godaddy: 'GODADDY_API_KEY=...\nGODADDY_API_SECRET=...',
  namecheap: 'NAMECHEAP_API_KEY=...\nNAMECHEAP_API_USER=...',
  namesilo: 'NAMESILO_API_TOKEN=...',
  digitalocean: 'DO_AUTH_TOKEN=...',
  linode: 'LINODE_TOKEN=...',
  hetzner: 'HETZNER_API_TOKEN=...',
  gandi: 'GANDI_BEARER_TOKEN=...',
  porkbun: 'PORKBUN_API_KEY=...\nPORKBUN_API_SECRET_KEY=...',
  netlify: 'NETLIFY_PERSONAL_ACCESS_TOKEN=...',
  azure: 'AZURE_SUBSCRIPTION_ID=...\nAZURE_RESOURCE_GROUP_NAME=...',
  googleclouddns: 'GCE_PROJECT=...',
  huaweicloud: 'HUAWEICLOUD_ACCESS_KEY_ID=...\nHUAWEICLOUD_SECRET_ACCESS_KEY=...',
  bunny: 'BUNNY_ACCESS_KEY=...',
  duckdns: 'DUCKDNS_TOKEN=...',
  ovh: 'OVH_APPLICATION_KEY=...\nOVH_APPLICATION_SECRET=...\nOVH_CONSUMER_KEY=...',
  vultr: 'VULTR_API_TOKEN=...',
  desec: 'DESEC_TOKEN=...',
};

/** Normalize a stored dns_provider (xbnode accepts aliases) to the canonical name. */
function normalizeDnsProvider(raw: string): string {
  const lower = raw.trim().toLowerCase();
  const aliases: Record<string, string> = {
    cf: 'cloudflare',
    aliyun: 'alidns',
    tencent: 'tencentcloud',
    aws: 'route53',
    do: 'digitalocean',
    gcp: 'googleclouddns',
    gcloud: 'googleclouddns',
    huawei: 'huaweicloud',
  };
  if ((DNS_PROVIDERS as readonly string[]).includes(lower)) return lower;
  return aliases[lower] ?? 'cloudflare';
}

/** Parse `KEY=VALUE` lines into an object (xbnode wants a map, not a string). */
function parseDnsEnvLines(text: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const rawLine of text.split('\n')) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq <= 0) continue;
    const key = line.slice(0, eq).trim();
    const value = line.slice(eq + 1).trim();
    if (key) out[key] = value;
  }
  return out;
}

/** Render a `dns_env` value (object map, or legacy string) as `KEY=VALUE` lines. */
function dnsEnvToLines(val: unknown): string {
  if (typeof val === 'string') return val;
  if (val && typeof val === 'object' && !Array.isArray(val)) {
    return Object.entries(val as Record<string, unknown>)
      .filter(([, v]) => typeof v === 'string')
      .map(([k, v]) => `${k}=${v as string}`)
      .join('\n');
  }
  return '';
}

/// Node traffic cap is stored in bytes (`transfer_enable`); the original
/// panel edits it in GB with 0 meaning unlimited.
function bytesToGbString(v: number | null | undefined): string {
  if (!v || v <= 0) return '';
  const gb = v / BYTES_PER_GB;
  return String(Math.round(gb * 100) / 100);
}

function gbStringToBytes(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number.parseFloat(trimmed);
  if (!Number.isFinite(n)) throw new Error(t('nodeForm.k177'));
  if (n < 0) throw new Error(t('nodeForm.k178'));
  if (n === 0) return null;
  return Math.round(n * BYTES_PER_GB);
}

interface RateTimeRule {
  start: string;
  end: string;
  rate: string;
}

function readRateRules(val: unknown): RateTimeRule[] {
  if (!Array.isArray(val)) return [];
  const out: RateTimeRule[] = [];
  for (const item of val) {
    const obj = readObj(item);
    const start = readStr(obj, 'start', '');
    const end = readStr(obj, 'end', '');
    const rateRaw = obj.rate;
    const rate =
      typeof rateRaw === 'string'
        ? rateRaw
        : typeof rateRaw === 'number'
          ? String(rateRaw)
          : '';
    if (!start && !end && !rate) continue;
    out.push({ start, end, rate });
  }
  return out;
}

function stripHostHeader(headersVal: unknown): Record<string, unknown> | undefined {
  const nextHeaders: Record<string, unknown> = {};
  for (const [k, val] of Object.entries(readObj(headersVal))) {
    if (k.toLowerCase() !== 'host') {
      nextHeaders[k] = val;
    }
  }
  return Object.keys(nextHeaders).length > 0 ? nextHeaders : undefined;
}

function splitRealityDestHostPort(raw: string): { host: string; port: number | null } {
  const s = raw.trim();
  if (!s) return { host: '', port: null };
  if (s.startsWith('[')) {
    const closeIdx = s.indexOf(']');
    if (closeIdx > 0) {
      const host = s.slice(0, closeIdx + 1);
      const after = s.slice(closeIdx + 1);
      if (after.startsWith(':')) {
        const parsed = Number.parseInt(after.slice(1), 10);
        if (Number.isFinite(parsed) && parsed >= 1 && parsed <= 65535) {
          return { host, port: parsed };
        }
      }
      return { host, port: null };
    }
  }
  const lastColon = s.lastIndexOf(':');
  if (lastColon > 0 && s.indexOf(':') === lastColon) {
    const parsed = Number.parseInt(s.slice(lastColon + 1), 10);
    if (Number.isFinite(parsed) && parsed >= 1 && parsed <= 65535) {
      return { host: s.slice(0, lastColon).trim(), port: parsed };
    }
  }
  return { host: s, port: null };
}

function readTransportHost(
  netSettings: Record<string, unknown>,
  netHeaders: Record<string, unknown>,
  network: string,
): string {
  const hostFromArray = Array.isArray(netSettings.host)
    ? netSettings.host.find((item): item is string => typeof item === 'string' && item.trim().length > 0)?.trim() ?? ''
    : '';
  const hostDirect = readStr(netSettings, 'host', '') || hostFromArray;
  const hostHeader = readStr(netHeaders, 'Host', readStr(netHeaders, 'host', ''));
  if (network === 'xhttp' || network === 'h2') {
    return hostDirect || hostHeader;
  }
  return hostHeader || hostDirect;
}

/** First non-empty string from a plain string or a string array (Xray
 * `header.request.path` / `headers.Host` are arrays). */
function firstHeaderValue(val: unknown, fallback = ''): string {
  if (typeof val === 'string') return val;
  if (Array.isArray(val)) {
    return (
      val.find(
        (item): item is string => typeof item === 'string' && item.trim().length > 0,
      )?.trim() ?? fallback
    );
  }
  return fallback;
}

/** Parse `Name: value` lines (one header per line) into pairs. */
function parseHttpHeaderLines(text: string): [string, string][] {
  const out: [string, string][] = [];
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (!line) continue;
    const idx = line.indexOf(':');
    if (idx <= 0) continue;
    const name = line.slice(0, idx).trim();
    const value = line.slice(idx + 1).trim();
    if (name && value) out.push([name, value]);
  }
  return out;
}

function resolveExistingRealitySettings(
  ps: Record<string, unknown>,
  defaultTlsMode: number,
): Record<string, unknown> {
  const rawRealitySettings = readObj(ps.reality_settings);
  if (Object.keys(rawRealitySettings).length > 0) {
    return rawRealitySettings;
  }
  const parsedTlsMode = readNum(ps, 'tls', defaultTlsMode);
  return parsedTlsMode === 2 ? readObj(ps.tls_settings) : {};
}

function buildDefaultValues(node: Schemas['AdminServerDto'] | null): NodeFormValues {
  if (!node) {
    return {
      serverType: 'vless',
      name: '',
      code: '',
      host: '',
      port: '443',
      serverPort: 443,
      rate: '1',
      tagsText: '',
      parentId: '',
      machineId: '',
      groupIds: [],
      routeIds: [],
      show: true,
      enabled: true,
      network: 'tcp',
      wsPath: '/',
      wsHost: '',
      grpcServiceName: 'grpc',
      xhttpMode: 'auto',
      xhttpExtraText: '',
      tcpHeaderType: 'none',
      tcpHttpHost: '',
      tcpHttpPath: '/',
      tcpHttpMethod: 'GET',
      tcpHttpVersion: '1.1',
      tcpHttpExtraHeadersText: '',
      ssCipher: '2022-blake3-aes-128-gcm',
      ssPlugin: '',
      ssPluginOpts: '',
      vlessFlow: '',
      vlessEncryptionEnabled: false,
      vlessEncryption: '',
      vlessDecryption: '',
      tlsMode: 0,
      tlsServerName: '',
      tlsAllowInsecure: false,
      tlsAlpnText: 'h2,http/1.1',
      utlsEnabled: true,
      utlsFingerprint: 'chrome',
      echEnabled: false,
      echPublicName: '',
      echConfig: '',
      echKey: '',
      realityServerName: 'www.microsoft.com',
      realityServerPort: 443,
      realityPrivateKey: '',
      realityPublicKey: '',
      realityShortId: '',
      realitySpiderX: '/',
      realityMldsa65Seed: '',
      realityMldsa65Verify: '',
      realitySupportX25519Mlkem768: false,
      finalmaskText: '',
      customOutboundsText: '',
      customRoutesText: '',
      hyVersion: 2,
      hyUpMbps: 200,
      hyDownMbps: 200,
      hyHopInterval: 30,
      hyObfsOpen: false,
      hyObfsPassword: '',
      tuicVersion: 5,
      tuicCongestion: 'bbr',
      tuicUdpRelayMode: 'native',
      anytlsPaddingText: DEFAULT_ANYTLS_PADDING,
      socksVersion: 5,
      mieruTransport: 'TCP',
      mieruTrafficPattern: '',
      muxEnabled: false,
      muxProtocol: 'yamux',
      muxMaxConnections: 4,
      muxMinStreams: 0,
      muxMaxStreams: 0,
      muxPadding: false,
      brutalEnabled: false,
      brutalUpMbps: 100,
      brutalDownMbps: 100,
      certMode: 'none',
      certDomain: '',
      certEmail: '',
      certHttpPort: 80,
      certDnsProvider: 'cloudflare',
      certDnsEnv: '',
      certFilePath: '',
      certKeyPath: '',
      certContent: '',
      certKeyContent: '',
      rateTimeEnable: false,
      rateTimeRules: [],
      transferLimitGb: '',
    };
  }

  const ps = readObj(node.protocol_settings);
  const netSettings = readObj(ps.network_settings);
  const netHeaders = readObj(netSettings.headers);
  const tlsSettings = readObj(ps.tls_settings);
  const tlsObj = readObj(ps.tls);
  // Fall back to `tls_settings` for legacy/external REALITY nodes that store REALITY keys there
  const realitySettings = resolveExistingRealitySettings(ps, node.type === 'trojan' ? 1 : 0);
  const encryptionObj = readObj(ps.encryption);
  const utlsObj = readObj(ps.utls);
  const echObj = readObj(tlsSettings.ech ?? tlsObj.ech);
  const bwObj = readObj(ps.bandwidth);
  const obfsObj = readObj(ps.obfs);
  const muxObj = readObj(ps.multiplex);
  const brutalObj = readObj(muxObj.brutal);
  const certObj = readObj(node.cert_config);

  const normalizedType = SUPPORTED_NODE_PROTOCOLS.some((p) => p.value === node.type)
    ? (node.type as NodeFormValues['serverType'])
    : 'vless';

  const parsedGroupIds = node.group_ids
    .map((g) => (typeof g === 'number' ? g : Number.parseInt(String(g), 10)))
    .filter((n) => Number.isFinite(n));

  const alpnArr = Array.isArray(tlsSettings.alpn)
    ? tlsSettings.alpn
    : Array.isArray(tlsObj.alpn)
      ? tlsObj.alpn
      : Array.isArray(ps.alpn)
        ? ps.alpn
        : [];

  const paddingArr = Array.isArray(ps.padding_scheme)
    ? ps.padding_scheme.map(String).join('\n')
    : DEFAULT_ANYTLS_PADDING;

  const networkVal = readStr(ps, 'network', 'tcp');

  // TCP + HTTP camouflage header (original `tcp-http` preset shape).
  const tcpHeaderObj = readObj(netSettings.header);
  const tcpHttpReq = readObj(tcpHeaderObj.request);
  const tcpHttpReqHeaders = readObj(tcpHttpReq.headers);
  const tcpHttpExtraHeadersText = Object.entries(tcpHttpReqHeaders)
    .filter(([k]) => k.toLowerCase() !== 'host')
    .map(([k, v]): [string, string] => [k, firstHeaderValue(v)])
    .filter(([, v]) => v !== '')
    .map(([k, v]) => `${k}: ${v}`)
    .join('\n');

  return {
    serverType: normalizedType,
    name: node.name,
    code: node.code ?? '',
    host: node.host,
    port: node.port,
    serverPort: node.server_port,
    rate: node.rate,
    tagsText: node.tags.join(', '),
    parentId: node.parent_id ? String(node.parent_id) : '',
    machineId: node.machine_id ? String(node.machine_id) : '',
    groupIds: parsedGroupIds,
    routeIds: node.route_ids,
    show: node.show,
    enabled: node.enabled,
    network: networkVal,
    wsPath: readStr(netSettings, 'path', '/'),
    wsHost: readTransportHost(netSettings, netHeaders, networkVal),
    grpcServiceName: readStr(netSettings, 'serviceName', 'grpc'),
    xhttpMode: readStr(netSettings, 'mode', 'auto'),
    xhttpExtraText: formatOptionalJson(netSettings.extra),
    tcpHeaderType: readStr(tcpHeaderObj, 'type', 'none') === 'http' ? 'http' : 'none',
    tcpHttpHost: firstHeaderValue(tcpHttpReqHeaders.Host),
    tcpHttpPath: firstHeaderValue(tcpHttpReq.path, '/'),
    tcpHttpMethod:
      readStr(tcpHttpReq, 'method', 'GET') === 'POST'
        ? 'POST'
        : readStr(tcpHttpReq, 'method', 'GET') === 'HEAD'
          ? 'HEAD'
          : 'GET',
    tcpHttpVersion: readStr(tcpHttpReq, 'version', '1.1') === '1.0' ? '1.0' : '1.1',
    tcpHttpExtraHeadersText,
    ssCipher: readStr(ps, 'cipher', '2022-blake3-aes-128-gcm'),
    ssPlugin: readStr(ps, 'plugin', ''),
    ssPluginOpts: readStr(ps, 'plugin_opts', ''),
    vlessFlow: readStr(ps, 'flow', ''),
    vlessEncryptionEnabled: readBool(encryptionObj, 'enabled', false),
    vlessEncryption: readStr(encryptionObj, 'encryption', ''),
    vlessDecryption: readStr(encryptionObj, 'decryption', ''),
    tlsMode: readNum(ps, 'tls', normalizedType === 'trojan' ? 1 : 0),
    tlsServerName: readStr(tlsSettings, 'server_name', readStr(tlsObj, 'server_name', '')),
    tlsAllowInsecure: readBool(
      tlsSettings,
      'allow_insecure',
      readBool(tlsObj, 'allow_insecure', false),
    ),
    tlsAlpnText: alpnArr.length > 0 ? alpnArr.map(String).join(',') : 'h2,http/1.1',
    utlsEnabled: readBool(utlsObj, 'enabled', false),
    utlsFingerprint: readStr(utlsObj, 'fingerprint', 'chrome'),
    echEnabled: readBool(echObj, 'enabled', false),
    echPublicName: parseEchConfigPublicName(readStr(echObj, 'config', '')),
    echConfig: readStr(echObj, 'config', ''),
    echKey: readStr(echObj, 'key', ''),
    realityServerName: readStr(realitySettings, 'server_name', 'www.microsoft.com'),
    realityServerPort: (() => {
      const destParsed = splitRealityDestHostPort(readStr(realitySettings, 'dest', ''));
      if (destParsed.port !== null) {
        return destParsed.port;
      }
      return readNum(realitySettings, 'server_port', 443);
    })(),
    realityPrivateKey: readStr(realitySettings, 'private_key', ''),
    realityPublicKey: readStr(realitySettings, 'public_key', ''),
    realityShortId: readStr(realitySettings, 'short_id', ''),
    realitySpiderX: readStr(realitySettings, 'spider_x', readStr(realitySettings, 'spiderX', '/')),
    realityMldsa65Seed: readStr(
      realitySettings,
      'mldsa65Seed',
      readStr(realitySettings, 'mldsa65_seed', ''),
    ),
    realityMldsa65Verify: readStr(
      realitySettings,
      'mldsa65Verify',
      readStr(realitySettings, 'mldsa65_verify', readStr(realitySettings, 'pqv', '')),
    ),
    realitySupportX25519Mlkem768: readBool(
      realitySettings,
      'support_x25519mlkem768',
      readBool(realitySettings, 'support-x25519mlkem768', false),
    ),
    finalmaskText: formatOptionalJson(ps.finalmask),
    customOutboundsText: formatOptionalJson(node.custom_outbounds),
    customRoutesText: formatOptionalJson(node.custom_routes),
    hyVersion: readNum(ps, 'version', 2),
    hyUpMbps: readNum(bwObj, 'up', 200),
    hyDownMbps: readNum(bwObj, 'down', 200),
    hyHopInterval: readNum(ps, 'hop_interval', 30),
    hyObfsOpen: readBool(obfsObj, 'open', false),
    hyObfsPassword: readStr(obfsObj, 'password', ''),
    tuicVersion: readNum(ps, 'version', 5),
    tuicCongestion: readStr(ps, 'congestion_control', 'bbr'),
    tuicUdpRelayMode: readStr(ps, 'udp_relay_mode', 'native'),
    anytlsPaddingText: paddingArr,
    socksVersion: readNum(ps, 'version', 5),
    mieruTransport: readStr(ps, 'transport', 'TCP'),
    mieruTrafficPattern: readStr(ps, 'traffic_pattern', ''),
    muxEnabled: readBool(muxObj, 'enabled', false),
    muxProtocol: readStr(muxObj, 'protocol', 'yamux'),
    muxMaxConnections: readNum(muxObj, 'max_connections', 4),
    muxMinStreams: readNum(muxObj, 'min_streams', 0),
    muxMaxStreams: readNum(muxObj, 'max_streams', 0),
    muxPadding: readBool(muxObj, 'padding', false),
    brutalEnabled: readBool(brutalObj, 'enabled', false),
    brutalUpMbps: readNum(brutalObj, 'up_mbps', 100),
    brutalDownMbps: readNum(brutalObj, 'down_mbps', 100),
    certMode: readStr(certObj, 'cert_mode', 'none') || 'none',
    certDomain: readStr(certObj, 'domain', '') || readStr(certObj, 'cert_domain', ''),
    certEmail: readStr(certObj, 'email', ''),
    certHttpPort: readNum(certObj, 'http_port', 80),
    certDnsProvider: normalizeDnsProvider(readStr(certObj, 'dns_provider', 'cloudflare')),
    // Plaintext, like the original panel: saved dns_env lines echo back
    // into the textarea for editing.
    certDnsEnv: dnsEnvToLines(certObj.dns_env),
    certFilePath: readStr(certObj, 'cert_file', ''),
    certKeyPath: readStr(certObj, 'key_file', ''),
    certContent: readStr(certObj, 'cert_content', ''),
    certKeyContent: readStr(certObj, 'key_content', ''),
    rateTimeEnable: node.rate_time_enable,
    rateTimeRules: readRateRules(node.rate_time_ranges),
    transferLimitGb: bytesToGbString(node.transfer_enable ?? undefined),
  };
}

function serializeProtocolSettings(
  v: NodeFormValues,
  existingProtocolSettings: unknown,
  preserveExisting: boolean,
): Record<string, unknown> {
  const base: Record<string, unknown> = preserveExisting
    ? { ...readObj(existingProtocolSettings) }
    : {};
  const existingNetSettings = preserveExisting ? readObj(base.network_settings) : {};
  const existingTlsSettings = preserveExisting ? readObj(base.tls_settings) : {};
  const existingTlsObj = preserveExisting ? readObj(base.tls) : {};
  const existingReality = preserveExisting
    ? resolveExistingRealitySettings(base, v.serverType === 'trojan' ? 1 : 0)
    : {};
  const existingEncryption = preserveExisting ? readObj(base.encryption) : {};
  const existingUtls = preserveExisting ? readObj(base.utls) : {};
  const existingBw = preserveExisting ? readObj(base.bandwidth) : {};
  const existingObfs = preserveExisting ? readObj(base.obfs) : {};

  const alpn = v.tlsAlpnText
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean);

  const parsedFinalmask = parseOptionalJson(v.finalmaskText, t('nodeForm.k009'), 'object');
  const preservedTlsSettings =
    preserveExisting && base.tls_settings !== undefined ? base.tls_settings : null;
  const preservedRealitySettings =
    preserveExisting && base.reality_settings !== undefined ? base.reality_settings : null;

  const buildTransportSettings = () => {
    const netBase =
      preserveExisting && readStr(base, 'network', '') === v.network
        ? { ...existingNetSettings }
        : {};
    if (v.network === 'xhttp') {
      const parsedExtra = parseOptionalJson(v.xhttpExtraText, t('nodeForm.k010'), 'object');
      if (parsedExtra !== null) {
        const extraHeaders = readObj((parsedExtra as Record<string, unknown>).headers);
        if (Object.keys(extraHeaders).some((k) => k.toLowerCase() === 'host')) {
          throw new Error(t('nodeForm.k011'));
        }
      }
      const next: Record<string, unknown> = {
        ...netBase,
        path: v.wsPath.trim() || '/',
        mode: v.xhttpMode.trim() || 'auto',
      };
      // Xray XHTTP uses top-level `host` and forbids `Host` inside `headers`; strip stale `headers.Host`
      const cleanedHeaders = stripHostHeader(netBase.headers);
      if (cleanedHeaders) {
        next.headers = cleanedHeaders;
      } else {
        delete next.headers;
      }
      if (v.wsHost.trim()) {
        next.host = v.wsHost.trim();
      } else {
        delete next.host;
      }
      if (parsedExtra !== null) {
        next.extra = parsedExtra;
      } else {
        delete next.extra;
      }
      return next;
    }
    if (v.network === 'ws' || v.network === 'httpupgrade') {
      const next: Record<string, unknown> = {
        ...netBase,
        path: v.wsPath.trim() || '/',
      };
      const cleanedHeaders = stripHostHeader(netBase.headers);
      if (v.wsHost.trim()) {
        next.headers = { ...(cleanedHeaders ?? {}), Host: v.wsHost.trim() };
        next.host = v.wsHost.trim();
      } else {
        delete next.host;
        if (cleanedHeaders) {
          next.headers = cleanedHeaders;
        } else {
          delete next.headers;
        }
      }
      return next;
    }
    if (v.network === 'grpc') {
      return {
        ...netBase,
        serviceName: v.grpcServiceName.trim() || 'grpc',
      };
    }
    if (v.network === 'h2') {
      const next: Record<string, unknown> = {
        ...netBase,
        path: v.wsPath.trim() || '/',
      };
      const cleanedHeaders = stripHostHeader(netBase.headers);
      if (cleanedHeaders) {
        next.headers = cleanedHeaders;
      } else {
        delete next.headers;
      }
      if (v.wsHost.trim()) {
        next.host = [v.wsHost.trim()];
      } else {
        delete next.host;
      }
      return next;
    }
    if (v.network === 'tcp') {
      // TCP + HTTP camouflage header (original `tcp-http` preset shape:
      // `header.request` carries version/method/path/headers, `response`
      // is the fixed 200 OK block). Built fresh so stale keys from a
      // previous transport (path/host/headers/serviceName/mode/extra)
      // never leak into the TCP settings. The same shape is what the
      // subscription renderers (General/Loon/ClashMeta/sing-box) and the
      // node config forwarding already consume — see F-01/F-02.
      if (v.tcpHeaderType === 'http') {
        const headers: Record<string, unknown> = {};
        const host = v.tcpHttpHost.trim();
        if (host) headers.Host = [host];
        for (const [k, val] of parseHttpHeaderLines(v.tcpHttpExtraHeadersText)) {
          if (k.toLowerCase() === 'host') continue;
          headers[k] = [val];
        }
        return {
          header: {
            type: 'http',
            request: {
              version: v.tcpHttpVersion,
              method: v.tcpHttpMethod,
              path: [v.tcpHttpPath.trim() || '/'],
              headers,
            },
            response: { version: '1.1', status: '200', reason: 'OK' },
          },
        };
      }
      return { header: { type: 'none' } };
    }
    return netBase;
  };

  const buildRealityBlock = () => {
    const next: Record<string, unknown> = {
      ...existingReality,
      server_name: v.realityServerName.trim(),
      server_port: v.realityServerPort,
      private_key: v.realityPrivateKey.trim(),
      public_key: v.realityPublicKey.trim(),
      short_id: v.realityShortId.trim(),
      allow_insecure: readBool(existingReality, 'allow_insecure', false),
    };
    // Keep any preserved legacy `dest` port in sync with `server_port` so editing an old node
    // neither loses its original target port nor ignores deliberate port changes.
    if (typeof next.dest === 'string' && next.dest.trim().length > 0) {
      const parsedDest = splitRealityDestHostPort(next.dest);
      if (parsedDest.host) {
        next.dest = parsedDest.port !== null ? `${parsedDest.host}:${v.realityServerPort}` : parsedDest.host;
      }
    }
    const spiderX = v.realitySpiderX.trim();
    if (spiderX) {
      next.spider_x = spiderX;
    } else {
      delete next.spider_x;
    }
    const seed = v.realityMldsa65Seed.trim();
    if (seed) {
      next.mldsa65Seed = seed;
    } else {
      delete next.mldsa65Seed;
      delete next.mldsa65_seed;
    }
    const verify = v.realityMldsa65Verify.trim();
    if (verify) {
      next.mldsa65Verify = verify;
    } else {
      delete next.mldsa65Verify;
      delete next.mldsa65_verify;
      delete next.pqv;
    }
    if (v.realitySupportX25519Mlkem768) {
      next.support_x25519mlkem768 = true;
      delete next['support-x25519mlkem768'];
    } else {
      delete next.support_x25519mlkem768;
      delete next['support-x25519mlkem768'];
    }
    return next;
  };

  const buildEchBlock = (prevEch: unknown) =>
    v.echEnabled
      ? {
          ...readObj(prevEch),
          enabled: true,
          config: v.echConfig.trim(),
          key: v.echKey.trim(),
        }
      : { ...readObj(prevEch), enabled: false };

  // Original `multiplex` block (VMess / VLESS / Trojan only). When
  // disabled the key is removed so a stale enabled block never survives an
  // edit; renderers + node config already consume it.
  const applyMultiplex = (target: Record<string, unknown>) => {
    if (!v.muxEnabled) {
      delete target.multiplex;
      return target;
    }
    const brutal: Record<string, unknown> = {
      enabled: v.brutalEnabled,
      up_mbps: v.brutalUpMbps > 0 ? v.brutalUpMbps : 100,
      down_mbps: v.brutalDownMbps > 0 ? v.brutalDownMbps : 100,
    };
    const next: Record<string, unknown> = {
      enabled: true,
      protocol: v.muxProtocol.trim() || 'yamux',
      max_connections: v.muxMaxConnections > 0 ? v.muxMaxConnections : 4,
      padding: v.muxPadding,
      brutal,
    };
    if (v.muxMinStreams > 0) next.min_streams = v.muxMinStreams;
    if (v.muxMaxStreams > 0) next.max_streams = v.muxMaxStreams;
    target.multiplex = next;
    return target;
  };

  const dropMultiplex = (target: Record<string, unknown>) => {
    delete target.multiplex;
    return target;
  };

  const applyFinalmask = (target: Record<string, unknown>) => {
    if (parsedFinalmask !== null) {
      target.finalmask = parsedFinalmask;
    } else {
      delete target.finalmask;
    }
    return target;
  };

  switch (v.serverType) {
    case 'shadowsocks':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          cipher: v.ssCipher,
          plugin: v.ssPlugin || null,
          plugin_opts: v.ssPlugin ? v.ssPluginOpts.trim() : null,
        }),
      );

    case 'vmess': {
      const tls = v.tlsMode === 1 ? 1 : 0;
      return applyFinalmask(
        applyMultiplex({
          ...base,
          network: v.network,
          network_settings: buildTransportSettings(),
          tls,
          tls_settings:
            tls === 1
              ? {
                  ...existingTlsSettings,
                  server_name: v.tlsServerName.trim(),
                  allow_insecure: v.tlsAllowInsecure,
                  alpn,
                  ech: buildEchBlock(existingTlsSettings.ech),
                }
              : preservedTlsSettings,
          utls: {
            ...existingUtls,
            enabled: v.utlsEnabled,
            fingerprint: v.utlsFingerprint,
          },
        }),
      );
    }

    case 'vless': {
      const encBlock: Record<string, unknown> = {
        ...existingEncryption,
        enabled: v.vlessEncryptionEnabled,
      };
      if (v.vlessEncryptionEnabled) {
        encBlock.encryption = v.vlessEncryption.trim() || 'none';
        encBlock.decryption = v.vlessDecryption.trim() || 'none';
      } else {
        encBlock.encryption = v.vlessEncryption.trim();
        encBlock.decryption = v.vlessDecryption.trim();
      }
      return applyFinalmask(
        applyMultiplex({
          ...base,
          network: v.network,
          network_settings: buildTransportSettings(),
          flow: v.vlessFlow || null,
          encryption: encBlock,
          tls: v.tlsMode,
          tls_settings:
            v.tlsMode === 1
              ? {
                  ...existingTlsSettings,
                  server_name: v.tlsServerName.trim(),
                  allow_insecure: v.tlsAllowInsecure,
                  alpn,
                  ech: buildEchBlock(existingTlsSettings.ech),
                }
              : preservedTlsSettings,
          reality_settings: v.tlsMode === 2 ? buildRealityBlock() : preservedRealitySettings,
          utls: {
            ...existingUtls,
            enabled: v.utlsEnabled,
            fingerprint: v.utlsFingerprint,
          },
        }),
      );
    }

    case 'trojan': {
      const tls = v.tlsMode === 2 ? 2 : 1;
      return applyFinalmask(
        applyMultiplex({
          ...base,
          network: v.network,
          network_settings: buildTransportSettings(),
          tls,
          tls_settings:
            tls === 1
              ? {
                  ...existingTlsSettings,
                  server_name: v.tlsServerName.trim(),
                  allow_insecure: v.tlsAllowInsecure,
                  alpn,
                  ech: buildEchBlock(existingTlsSettings.ech),
                }
              : preservedTlsSettings,
          reality_settings: tls === 2 ? buildRealityBlock() : preservedRealitySettings,
          utls: {
            ...existingUtls,
            enabled: v.utlsEnabled,
            fingerprint: v.utlsFingerprint,
          },
        }),
      );
    }

    case 'hysteria':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          version: v.hyVersion,
          bandwidth: {
            ...existingBw,
            up: v.hyUpMbps,
            down: v.hyDownMbps,
          },
          hop_interval: v.hyHopInterval,
          obfs: {
            ...existingObfs,
            open: v.hyObfsOpen,
            type: 'salamander',
            password: v.hyObfsPassword.trim(),
          },
          tls: {
            ...existingTlsObj,
            server_name: v.tlsServerName.trim(),
            allow_insecure: v.tlsAllowInsecure,
            alpn: alpn.length > 0 ? alpn : ['h3'],
            ech: buildEchBlock(existingTlsObj.ech),
          },
        }),
      );

    case 'tuic':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          version: v.tuicVersion,
          congestion_control: v.tuicCongestion,
          udp_relay_mode: v.tuicUdpRelayMode,
          alpn: alpn.length > 0 ? alpn : ['h3'],
          tls: {
            ...existingTlsObj,
            server_name: v.tlsServerName.trim(),
            allow_insecure: v.tlsAllowInsecure,
          },
        }),
      );

    case 'anytls':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          tls: {
            ...existingTlsObj,
            server_name: v.tlsServerName.trim(),
            allow_insecure: v.tlsAllowInsecure,
            alpn,
          },
          utls: {
            ...existingUtls,
            enabled: v.utlsEnabled,
            fingerprint: v.utlsFingerprint,
          },
          padding_scheme: v.anytlsPaddingText
            .split('\n')
            .map((l) => l.trim())
            .filter(Boolean),
        }),
      );

    case 'socks': {
      const tls = v.tlsMode === 1 ? 1 : 0;
      return applyFinalmask(
        dropMultiplex({
          ...base,
          version: v.socksVersion,
          network: v.network,
          tls,
          tls_settings:
            tls === 1
              ? {
                  ...existingTlsSettings,
                  server_name: v.tlsServerName.trim(),
                  allow_insecure: v.tlsAllowInsecure,
                }
              : preservedTlsSettings,
        }),
      );
    }

    case 'http': {
      const tls = v.tlsMode === 1 ? 1 : 0;
      return applyFinalmask(
        dropMultiplex({
          ...base,
          tls,
          tls_settings:
            tls === 1
              ? {
                  ...existingTlsSettings,
                  server_name: v.tlsServerName.trim(),
                  allow_insecure: v.tlsAllowInsecure,
                }
              : preservedTlsSettings,
        }),
      );
    }

    case 'mieru':
      return applyFinalmask(
        dropMultiplex({
          ...base,
          transport: v.mieruTransport.trim().toUpperCase() === 'UDP' ? 'UDP' : 'TCP',
          traffic_pattern: v.mieruTrafficPattern.trim(),
        }),
      );
  }
}

interface NodeFormDrawerProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  editingNode: Schemas['AdminServerDto'] | null;
  allNodes: Schemas['AdminServerDto'][];
  groups: Schemas['ServerGroupDto'][];
  routes: Schemas['ServerRouteDto'][];
  machines: Schemas['ServerMachineDto'][];
}

/** Collapsible form section: one logical group per card, so the long node
 * form reads as 基础 / 动态倍率 / 协议参数 instead of one endless column. */
/**
 * Flat section (original xboard-admin-dist node form): plain mono title,
 * optional hint, no card border, no collapse. Sections are separated by
 * vertical spacing only (`space-y-8` on the form).
 */
function FormSection({
  title,
  hint,
  children,
}: {
  title: string;
  hint?: string;
  children: React.ReactNode;
}) {
  return (
    <section className="space-y-4">
      <div className="space-y-1">
        <h3 className="font-mono text-[12px] font-semibold text-foreground/80">{title}</h3>
        {hint ? <p className="font-mono text-xs text-secondary/80">{hint}</p> : null}
      </div>
      {children}
    </section>
  );
}

/** Red asterisk for required fields (name / host / port / type). */
function RequiredMark() {
  return <span className="ml-0.5 text-danger">*</span>;
}

export function NodeFormDrawer({
  open,
  onOpenChange,
  editingNode,
  allNodes,
  groups,
  routes,
  machines,
}: NodeFormDrawerProps) {
  const toast = useToast();
  const queryClient = useQueryClient();

  const form = useForm<NodeFormValues>({
    resolver: zodResolver(nodeFormSchema),
    defaultValues: buildDefaultValues(editingNode),
  });

  // Only whether certDnsEnv is non-empty matters for masking. Tracking the
  // boolean (instead of form.watch('certDnsEnv')) avoids re-rendering this
  // whole 3000-line form on every keystroke in that textarea.
  const [certDnsEnvHasValue, setCertDnsEnvHasValue] = useState(false);
  const certDnsEnvHasValueRef = useRef(false);
  const updateCertDnsEnvHasValue = (hasValue: boolean) => {
    if (certDnsEnvHasValueRef.current !== hasValue) {
      certDnsEnvHasValueRef.current = hasValue;
      setCertDnsEnvHasValue(hasValue);
    }
  };

  useEffect(() => {
    if (open) {
      const defaults = buildDefaultValues(editingNode);
      form.reset(defaults);
      updateCertDnsEnvHasValue(Boolean(defaults.certDnsEnv));
    }
    // updateCertDnsEnvHasValue is stable in effect (ref-guarded setState)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [editingNode, form, open]);

  const serverType = form.watch('serverType');
  const network = form.watch('network');
  const tcpHeaderType = form.watch('tcpHeaderType');
  const tlsMode = Number(form.watch('tlsMode'));
  const echEnabled = form.watch('echEnabled');
  const vlessEncryptionEnabled = form.watch('vlessEncryptionEnabled');
  const hyObfsOpen = form.watch('hyObfsOpen');
  const selectedGroups = form.watch('groupIds');
  const selectedRoutes = form.watch('routeIds');

  // Advanced protocol settings dialog (original "高级协议配置": TLS /
  // Multiplex / Custom Outbounds / Custom Routes tabs).
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [advancedTab, setAdvancedTab] = useState('tls');
  const [templateConfirm, setTemplateConfirm] = useState<TransportTemplate | null>(null);
  const templatesForNetwork = TRANSPORT_TEMPLATES.filter((tpl) => tpl.network === network);
  const applyTransportTemplate = (tpl: TransportTemplate) => {
    (Object.entries(tpl.values) as [TransportTemplateField, string][]).forEach(
      ([field, value]) => {
        form.setValue(field, value);
      },
    );
    toast.success(t('nodeForm.k214'));
  };
  const requestApplyTemplate = (tpl: TransportTemplate) => {
    // Any manually entered value that differs from the template is confirmed
    // before being overwritten; empty or already-matching values apply directly.
    const hasManualValues = (
      Object.entries(tpl.values) as [TransportTemplateField, string][]
    ).some(([field, value]) => {
      const current = String(form.getValues(field) ?? '');
      return current !== '' && current !== value;
    });
    if (hasManualValues) {
      setTemplateConfirm(tpl);
    } else {
      applyTransportTemplate(tpl);
    }
  };
  const rateTimeRulesField = useFieldArray({
    control: form.control,
    name: 'rateTimeRules',
  });
  const rateTimeEnabled = form.watch('rateTimeEnable');
  const muxEnabled = form.watch('muxEnabled');
  const brutalEnabled = form.watch('brutalEnabled');
  const certMode = form.watch('certMode');
  const certDnsProvider = form.watch('certDnsProvider');
  // dns_env holds provider secrets: masked by default (CSS text-security),
  // eye toggle reveals the plaintext for editing. The form value itself
  // is untouched either way.
  const [certDnsEnvVisible, setCertDnsEnvVisible] = useState(false);

  const echMutation = useMutation({
    mutationFn: async (domain: string) => {
      return unwrapEnvelope(
        await apiClient.GET('/api/v2/{secure_path}/server/manage/generateEchKey', {
          params: {
            path: adminPathParams(),
            query: { public_name: domain },
          },
        }),
      );
    },
    onSuccess: (pair, domain) => {
      form.setValue('echEnabled', true);
      form.setValue('echPublicName', domain);
      form.setValue('echConfig', pair.config);
      form.setValue('echKey', pair.key);
      toast.success(t('nodeForm.k012'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeForm.k013'));
    },
  });

  // VLESS Encryption keypair generation (`xray vlessenc` equivalent).
  // The key strings carry no domain (verified against Xray-core source:
  // only method/mode/rtt-or-ticket/padding/key material); the camouflage
  // domain lives in the Reality SNI, a separate field, so generation
  // needs no domain input at all.
  const [vlessencAuth, setVlessencAuth] = useState<'mlkem768' | 'x25519'>('mlkem768');
  const [vlessencConfirmOpen, setVlessencConfirmOpen] = useState(false);
  const [vlessencPendingAuth, setVlessencPendingAuth] = useState<'mlkem768' | 'x25519'>('mlkem768');

  const vlessencMutation = useMutation({
    mutationFn: async (auth: 'mlkem768' | 'x25519') => {
      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/generateVlessenc', {
          params: { path: adminPathParams() },
          body: { auth },
        }),
      );
    },
    onSuccess: (pair) => {
      form.setValue('vlessEncryption', pair.encryption);
      form.setValue('vlessDecryption', pair.decryption);
      toast.success(t('nodeForm.k129'));
    },
    onError: (err) => {
      toast.error(err instanceof ApiRequestError ? err.message : t('nodeForm.k130'));
    },
  });

  const handleVlessencGenerate = () => {
    const hasExisting =
      form.getValues('vlessEncryption').trim() !== '' ||
      form.getValues('vlessDecryption').trim() !== '';
    if (hasExisting) {
      setVlessencPendingAuth(vlessencAuth);
      setVlessencConfirmOpen(true);
    } else {
      vlessencMutation.mutate(vlessencAuth);
    }
  };

  const saveMutation = useMutation({
    mutationFn: async (values: NodeFormValues) => {
      const tags = values.tagsText
        .split(',')
        .map((t) => t.trim())
        .filter(Boolean);
      const preserveExisting = editingNode?.type === values.serverType;
      const protocolSettings = serializeProtocolSettings(
        values,
        editingNode?.protocol_settings,
        preserveExisting,
      );
      const customOutbounds = parseOptionalJson(
        values.customOutboundsText,
        t('nodeForm.k014'),
        'array',
      );
      const customRoutes = parseOptionalJson(
        values.customRoutesText,
        t('nodeForm.k015'),
        'array',
      );
      const rateTimeRules = values.rateTimeEnable
        ? values.rateTimeRules.map((r) => {
            const start = r.start.trim();
            const end = r.end.trim();
            const rateRaw = r.rate.trim();
            if (!start) throw new Error(t('nodeForm.k182'));
            if (!end) throw new Error(t('nodeForm.k183'));
            if (!rateRaw) throw new Error(t('nodeForm.k184'));
            const rate = Number.parseFloat(rateRaw);
            if (!Number.isFinite(rate) || rate < 0) {
              throw new Error(t('nodeForm.k184'));
            }
            return { start, end, rate };
          })
        : [];
      const transferEnable = gbStringToBytes(values.transferLimitGb);
      // TLS certificate config: issuance + renewal live in xbnode; the panel
      // only stores `cert_config` and forwards it with the node config.
      // `dns_env` must be an OBJECT (`map[string]string` in xbnode).
      const buildCertConfig = (): Record<string, unknown> | null => {
        const mode = values.certMode;
        if (!mode || mode === 'none') return null;
        const domain = values.certDomain.trim();
        if (mode === 'self') {
          return { cert_mode: 'self', domain };
        }
        if (mode === 'http') {
          return {
            cert_mode: 'http',
            domain,
            email: values.certEmail.trim(),
            http_port: values.certHttpPort > 0 ? values.certHttpPort : 80,
          };
        }
        if (mode === 'dns') {
          const dnsEnv = parseDnsEnvLines(values.certDnsEnv);
          return {
            cert_mode: 'dns',
            domain,
            email: values.certEmail.trim(),
            dns_provider: values.certDnsProvider.trim() || 'cloudflare',
            dns_env: dnsEnv,
          };
        }
        if (mode === 'file') {
          return {
            cert_mode: 'file',
            domain,
            cert_file: values.certFilePath.trim(),
            key_file: values.certKeyPath.trim(),
          };
        }
        // content: PEM pasted in the panel, pushed to the node as-is.
        return {
          cert_mode: 'content',
          domain,
          cert_content: values.certContent.trim(),
          key_content: values.certKeyContent.trim(),
        };
      };
      const certConfig = buildCertConfig();

      return unwrapEnvelope(
        await apiClient.POST('/api/v2/{secure_path}/server/manage/save', {
          params: { path: adminPathParams() },
          body: {
            id: editingNode?.id ?? null,
            type: values.serverType,
            code: values.code.trim() || null,
            parent_id: values.parentId ? Number.parseInt(values.parentId, 10) : null,
            machine_id: values.machineId ? Number.parseInt(values.machineId, 10) : null,
            group_ids: values.groupIds,
            route_ids: values.routeIds,
            name: values.name.trim(),
            rate: values.rate.trim(),
            rate_time_enable: values.rateTimeEnable,
            rate_time_ranges: rateTimeRules.length > 0 ? rateTimeRules : null,
            transfer_enable: transferEnable,
            tags,
            host: values.host.trim(),
            port: values.port.trim(),
            server_port: values.serverPort,
            protocol_settings: protocolSettings,
            custom_outbounds: customOutbounds,
            custom_routes: customRoutes,
            cert_config: certConfig,
            show: values.show,
            enabled: values.enabled,
          },
        }),
      );
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ['admin', 'nodes'] });
      onOpenChange(false);
      toast.success(editingNode ? t('nodeForm.k016') : t('nodeForm.k017'));
    },
    onError: (err) => {
      toast.error(
        err instanceof ApiRequestError
          ? err.message
          : err instanceof Error
            ? err.message
            : t('nodeForm.k018'),
      );
    },
  });

  const handleGenerateReality = () => {
    const kp = generateRealityKeyPair();
    form.setValue('realityPrivateKey', kp.privateKey);
    form.setValue('realityPublicKey', kp.publicKey);
    form.setValue('realityShortId', kp.shortId);
    toast.success(t('nodeForm.k019'));
  };

  const toggleGroup = (id: number) => {
    const next = selectedGroups.includes(id)
      ? selectedGroups.filter((item) => item !== id)
      : [...selectedGroups, id];
    form.setValue('groupIds', next);
  };

  const toggleRoute = (id: number) => {
    const next = selectedRoutes.includes(id)
      ? selectedRoutes.filter((item) => item !== id)
      : [...selectedRoutes, id];
    form.setValue('routeIds', next);
  };

  const supportsTransport =
    serverType === 'vmess' || serverType === 'vless' || serverType === 'trojan';
  const supportsStandardTls =
    (serverType === 'vmess' && tlsMode === 1) ||
    (serverType === 'vless' && tlsMode === 1) ||
    (serverType === 'trojan' && tlsMode !== 2) ||
    serverType === 'hysteria' ||
    serverType === 'tuic' ||
    serverType === 'anytls' ||
    ((serverType === 'socks' || serverType === 'http') && tlsMode === 1);
  const supportsMultiplex =
    serverType === 'vmess' || serverType === 'vless' || serverType === 'trojan';
  const supportsReality =
    (serverType === 'vless' || serverType === 'trojan') && tlsMode === 2;

  // ECH public_name resolution for key generation: an explicitly entered
  // public_name wins, otherwise the SNI the client actually connects with
  // (Reality SNI when Reality is enabled, TLS SNI otherwise). Never falls
  // back to a placeholder domain: an empty result means "cannot generate".
  const resolveEchPublicName = () => {
    const manual = form.getValues('echPublicName').trim();
    if (manual) return manual;
    return supportsReality
      ? form.getValues('realityServerName').trim()
      : form.getValues('tlsServerName').trim();
  };

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DrawerContent className="max-w-3xl" disableOverlayDismiss>
        <DialogHeader className="-mx-6 -mt-6 rounded-t-2xl border-b border-border bg-muted/20 px-6 pr-12 pt-6 pb-4">
          <div className="flex flex-nowrap items-center gap-2">
            <DialogTitle className="min-w-0 truncate font-mono text-lg">
              {editingNode ? t('nodeForm.k120', { v0: editingNode.id }) : t('nodeForm.k020')}
            </DialogTitle>
            <span
              className="inline-flex shrink-0 items-center gap-1.5 rounded px-2 py-0.5 font-mono text-xs text-white"
              style={{ background: protocolColor(serverType) }}
            >
              {serverType.toUpperCase()}
            </span>
            <ProtocolSelect
              value={serverType}
              onValueChange={(next) => {
                const value = next as NodeFormValues['serverType'];
                form.setValue('serverType', value);
                if (value === 'trojan' && form.getValues('tlsMode') === 0) {
                  form.setValue('tlsMode', 1);
                }
              }}
            >
              <ProtocolSelectTrigger
                className="ml-auto h-8 w-auto max-w-[148px] shrink-0 border-2 font-mono text-xs"
                aria-label={t('nodeForm.k021')}
              >
                <span className="flex min-w-0 items-center gap-2">
                  <span
                    className="h-2.5 w-2.5 rounded-full shrink-0"
                    style={{ background: protocolColor(serverType) }}
                  />
                  <span className="truncate">{serverType.toUpperCase()}</span>
                </span>
              </ProtocolSelectTrigger>
              <ProtocolSelectContent>
                {SUPPORTED_NODE_PROTOCOLS.map((proto) => (
                  <ProtocolSelectItem key={proto.value} value={proto.value}>
                    <span className="flex items-center gap-2 font-mono text-xs">
                      <span
                        className="h-2.5 w-2.5 rounded-full shrink-0"
                        style={{ background: protocolColor(proto.value) }}
                      />
                      {proto.label}
                    </span>
                  </ProtocolSelectItem>
                ))}
              </ProtocolSelectContent>
            </ProtocolSelect>
          </div>
          <DialogDescription className="font-mono text-xs opacity-70">
            {t('nodeForm.k119')}
          </DialogDescription>
        </DialogHeader>

        <form
          onSubmit={form.handleSubmit((vals) => saveMutation.mutate(vals))}
          className="w-full min-w-0 space-y-8"
        >
          {/* Base Node Fields (original order: name + rate, dynamic rate,
              traffic limit, code, tags, groups, machine, host, port + sync,
              server port, parent, route). */}
          <FormSection title={t('nodeForm.k201')} hint={t('nodeForm.k202')}>
          <div className="space-y-4">
            {/* Name (flex 2) + rate (flex 1, "x" suffix). Rate stays editable
                per node: the original's own getCurrentRate() does not
                implement child-rate inheritance either. */}
            <div className="flex gap-3">
              <div className="min-w-0 flex-[2] space-y-1.5">
                <Label>{t('nodeForm.k022')}<RequiredMark /></Label>
                <Input placeholder={t('nodeForm.k023')} {...form.register('name')} />
              </div>
              <div className="min-w-0 flex-[1] space-y-1.5">
                <Label>{t('nodeForm.k028')}</Label>
                <div className="relative">
                  <Input placeholder="1.0" className="pr-6 tabular-nums" {...form.register('rate')} />
                  <span className="pointer-events-none absolute top-1/2 right-2.5 -translate-y-1/2 font-mono text-xs text-muted">x</span>
                </div>
              </div>
            </div>

            {/* Dynamic rate (original `rate_time_enable` / `rate_time_ranges`). */}
            <div className="space-y-2">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <p className="font-mono text-[12px] font-medium text-foreground">{t('nodeForm.k165')}</p>
                  <p className="font-mono text-xs text-secondary/80">{t('nodeForm.k167')}</p>
                </div>
                <label className="inline-flex shrink-0 items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                  <span>{t('nodeForm.k166')}</span>
                  <Switch
                    checked={rateTimeEnabled}
                    onCheckedChange={(checked) => form.setValue('rateTimeEnable', checked)}
                  />
                </label>
              </div>
              {rateTimeEnabled ? (
                <div className="space-y-2">
                  {rateTimeRulesField.fields.length === 0 ? (
                    <p className="text-xs text-secondary">{t('nodeForm.k173')}</p>
                  ) : null}
                  <p className="text-xs font-medium text-foreground">{t('nodeForm.k168')}</p>
                  {rateTimeRulesField.fields.map((field, index) => (
                    <div key={field.id} className="grid grid-cols-2 items-end gap-2 sm:grid-cols-[1fr_1fr_1fr_auto]">
                      <div className="min-w-0 space-y-1">
                        <Label>{t('nodeForm.k170')}</Label>
                        <Input
                          type="time"
                          className="tabular-nums"
                          {...form.register(`rateTimeRules.${index}.start`)}
                        />
                      </div>
                      <div className="min-w-0 space-y-1">
                        <Label>{t('nodeForm.k171')}</Label>
                        <Input
                          type="time"
                          className="tabular-nums"
                          {...form.register(`rateTimeRules.${index}.end`)}
                        />
                      </div>
                      <div className="min-w-0 space-y-1">
                        <Label>{t('nodeForm.k172')}</Label>
                        <Input
                          placeholder="2.0"
                          className="tabular-nums"
                          {...form.register(`rateTimeRules.${index}.rate`)}
                        />
                      </div>
                      <Button
                        type="button"
                        variant="ghost"
                        size="icon"
                        onClick={() => rateTimeRulesField.remove(index)}
                      >
                        <X className="h-4 w-4" />
                      </Button>
                    </div>
                  ))}
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() =>
                      rateTimeRulesField.append({ start: '00:00', end: '23:59', rate: '1.0' })
                    }
                  >
                    <Plus className="mr-1.5 h-3.5 w-3.5" />
                    {t('nodeForm.k169')}
                  </Button>
                </div>
              ) : null}
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k174')}</Label>
              <Input
                placeholder="0"
                className="tabular-nums"
                {...form.register('transferLimitGb')}
              />
              <p className="text-[11px] text-secondary">{t('nodeForm.k175')}</p>
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k029')}</Label>
              <Input placeholder="hk-01" {...form.register('code')} />
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k030')}</Label>
              <Input placeholder={t('nodeForm.k031')} {...form.register('tagsText')} />
            </div>

            <div className="space-y-2">
              <Label>{t('nodeForm.k036')}</Label>
              <div className="flex flex-wrap gap-1.5">
                {groups.length === 0 ? (
                  <span className="text-xs text-muted">{t('nodeForm.k037')}</span>
                ) : (
                  groups.map((g) => {
                    const active = selectedGroups.includes(g.id);
                    return (
                      <button
                        key={g.id}
                        type="button"
                        onClick={() => toggleGroup(g.id)}
                        className={`rounded-md px-2.5 py-1 text-xs font-medium transition-colors duration-150 cursor-pointer ${
                          active
                            ? 'bg-brand text-brand-fg'
                            : 'border border-border bg-surface text-secondary hover:text-foreground'
                        }`}
                      >
                        {g.name}
                      </button>
                    );
                  })
                )}
              </div>
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k034')}</Label>
              <Select {...form.register('machineId')}>
                <option value="">{t('nodeForm.k035')}</option>
                {machines.map((m) => (
                  <option key={m.id} value={String(m.id)}>
                    #{m.id} {m.name}
                  </option>
                ))}
              </Select>
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k024')}<RequiredMark /></Label>
              <Input placeholder="hk1.example.com" {...form.register('host')} />
            </div>

            <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
              <div className="space-y-1.5">
                <Label>{t('nodeForm.k025')}<RequiredMark /></Label>
                <Input
                  placeholder={t('nodeForm.k026')}
                  className="tabular-nums"
                  {...form.register('port')}
                />
                <button
                  type="button"
                  onClick={() => {
                    const p = Number.parseInt(form.getValues('port').trim(), 10);
                    if (Number.isFinite(p) && p >= 1 && p <= 65535) {
                      form.setValue('serverPort', p);
                    }
                  }}
                  className="text-[11px] font-medium text-brand hover:underline cursor-pointer"
                >
                  {t('nodeForm.k176')}
                </button>
              </div>
              <div className="space-y-1.5">
                <Label>{t('nodeForm.k027')}</Label>
                <Input
                  type="number"
                  className="tabular-nums"
                  {...form.register('serverPort')}
                />
              </div>
            </div>

            <div className="space-y-1.5">
              <Label>{t('nodeForm.k032')}</Label>
              <Select {...form.register('parentId')}>
                <option value="">{t('nodeForm.k033')}</option>
                {allNodes
                  .filter((n) => n.id !== editingNode?.id && n.type === serverType)
                  .map((n) => (
                    <option key={n.id} value={String(n.id)}>
                      #{n.id} {n.name}
                    </option>
                  ))}
              </Select>
            </div>

            <div className="space-y-2">
              <Label>{t('nodeForm.k038')}</Label>
              <div className="flex flex-wrap gap-1.5">
                {routes.length === 0 ? (
                  <span className="text-xs text-muted">{t('nodeForm.k039')}</span>
                ) : (
                  routes.map((r) => {
                    const active = selectedRoutes.includes(r.id);
                    return (
                      <button
                        key={r.id}
                        type="button"
                        onClick={() => toggleRoute(r.id)}
                        className={`rounded-md px-2.5 py-1 text-xs font-medium transition-colors duration-150 cursor-pointer ${
                          active
                            ? 'bg-brand text-brand-fg'
                            : 'border border-border bg-surface text-secondary hover:text-foreground'
                        }`}
                      >
                        {r.remarks}
                      </button>
                    );
                  })
                )}
              </div>
            </div>
          </div>
          </FormSection>

            {/* Dynamic Protocol Settings Section */}
          <FormSection title={t('nodeForm.k118', { v0: serverType.toUpperCase() })} hint={t('nodeForm.k119')}>

            {/* 1. Shadowsocks */}
            {serverType === 'shadowsocks' && (
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k040')}</Label>
                  <Select {...form.register('ssCipher')}>
                    <option value="2022-blake3-aes-128-gcm">2022-blake3-aes-128-gcm</option>
                    <option value="2022-blake3-aes-256-gcm">2022-blake3-aes-256-gcm</option>
                    <option value="2022-blake3-chacha20-poly1305">
                      2022-blake3-chacha20-poly1305
                    </option>
                    <option value="aes-128-gcm">aes-128-gcm</option>
                    <option value="aes-256-gcm">aes-256-gcm</option>
                    <option value="chacha20-ietf-poly1305">chacha20-ietf-poly1305</option>
                  </Select>
                </div>

                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k041')}</Label>
                  <Select {...form.register('ssPlugin')}>
                    <option value="">{t('nodeForm.k042')}</option>
                    <option value="obfs">simple-obfs</option>
                    <option value="v2ray-plugin">v2ray-plugin</option>
                    <option value="shadow-tls">shadow-tls</option>
                    <option value="restls">restls</option>
                  </Select>
                </div>

                {form.watch('ssPlugin') && (
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label>{t('nodeForm.k043')}</Label>
                    <Input
                      placeholder="obfs=http;obfs-host=www.bing.com"
                      className="font-mono"
                      {...form.register('ssPluginOpts')}
                    />
                  </div>
                )}
              </div>
            )}

            {/* 2. VLESS Flow & Post-Quantum VLESS Encryption (Xray v26 vlessenc) */}
            {serverType === 'vless' && (
              <div className="space-y-4">
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k044')}</Label>
                    <Select {...form.register('vlessFlow')}>
                      <option value="">{t('nodeForm.k045')}</option>
                      <option value="xtls-rprx-vision">xtls-rprx-vision (TCP + Reality/TLS)</option>
                      <option value="xtls-rprx-vision-udp443">
                        {t('nodeForm.k117')}
                      </option>
                    </Select>
                  </div>

                  <div className="flex items-end pb-1">
                    <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                      <Switch
                        checked={vlessEncryptionEnabled}
                        onCheckedChange={(v) => form.setValue('vlessEncryptionEnabled', v)}
                      />
                      <span>{t('nodeForm.k046')}</span>
                    </label>
                  </div>
                </div>

                {vlessEncryptionEnabled && (
                  <div className="space-y-3 rounded-xl border border-border bg-subtle/25 p-4">
                    <p className="text-xs text-secondary">
                      {t('nodeForm.k116')} <code className="font-mono">xray vlessenc</code> {t('nodeForm.k047')} <code className="font-mono">decryption</code> {t('nodeForm.k115')}
                    </p>
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-xs font-medium">{t('nodeForm.k125')}</span>
                      <Select
                        value={vlessencAuth}
                        onChange={(e) => setVlessencAuth(e.target.value as 'mlkem768' | 'x25519')}
                      >
                        <option value="mlkem768">{t('nodeForm.k126')}</option>
                        <option value="x25519">{t('nodeForm.k127')}</option>
                      </Select>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={vlessencMutation.isPending}
                        onClick={handleVlessencGenerate}
                      >
                        <Sparkles className="h-3.5 w-3.5 text-brand" />
                        <span>{t('nodeForm.k124')}</span>
                      </Button>
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('nodeForm.k049')}</Label>
                      <Input
                        className="font-mono text-xs"
                        placeholder="mlkem768x25519plus.native.0rtt...."
                        {...form.register('vlessEncryption')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('nodeForm.k050')}</Label>
                      <Input
                        className="font-mono text-xs"
                        placeholder="mlkem768x25519plus.native.600s...."
                        {...form.register('vlessDecryption')}
                      />
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* 3. Transport Layer (VMess / VLESS / Trojan) */}
            {supportsTransport && (
              <div className="space-y-3">
                <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k051')}</Label>
                    <Select {...form.register('network')}>
                      <option value="tcp">TCP</option>
                      <option value="ws">WebSocket (WS)</option>
                      <option value="grpc">gRPC</option>
                      <option value="h2">HTTP/2</option>
                      <option value="httpupgrade">HTTPUpgrade</option>
                      {(serverType === 'vless' || serverType === 'trojan') && (
                        <option value="xhttp">XHTTP (SplitHTTP / Xray v26)</option>
                      )}
                    </Select>
                  </div>

                  {(network === 'ws' ||
                    network === 'h2' ||
                    network === 'httpupgrade' ||
                    network === 'xhttp') && (
                    <>
                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between gap-2">
                          <Label>{t('nodeForm.k052')}</Label>
                          <RandomPathButton
                            onGenerate={() =>
                              form.setValue('wsPath', generateTransportPath(), {
                                shouldDirty: true,
                                shouldTouch: true,
                              })
                            }
                          />
                        </div>
                        <Input placeholder="/assets/a1b2c3d4e5f6" className="font-mono" autoCapitalize="off" autoCorrect="off" spellCheck={false} {...form.register('wsPath')} />
                      </div>
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k053')}</Label>
                        <Input
                          placeholder="cdn.example.com"
                          className="font-mono"
                          autoCapitalize="off" autoCorrect="off" spellCheck={false} {...form.register('wsHost')}
                        />
                      </div>
                    </>
                  )}

                  {network === 'grpc' && (
                    <div className="space-y-1.5 sm:col-span-2">
                      <Label>gRPC ServiceName</Label>
                      <Input
                        placeholder="grpc"
                        className="font-mono"
                        {...form.register('grpcServiceName')}
                      />
                    </div>
                  )}
                </div>

                {/* TCP + HTTP camouflage header (original `tcp-http` preset). */}
                {network === 'tcp' && (
                  <div className="space-y-3 rounded-xl border border-border bg-subtle/25 p-4">
                    <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k216')}</Label>
                        <Select {...form.register('tcpHeaderType')}>
                          <option value="none">{t('nodeForm.k224')}</option>
                          <option value="http">{t('nodeForm.k225')}</option>
                        </Select>
                      </div>
                      {tcpHeaderType === 'http' && (
                        <>
                          <div className="space-y-1.5">
                            <Label>{t('nodeForm.k217')}</Label>
                            <Input
                              placeholder="www.example.com"
                              className="font-mono"
                              autoCapitalize="off" autoCorrect="off" spellCheck={false} {...form.register('tcpHttpHost')}
                            />
                          </div>
                          <div className="space-y-1.5">
                            <div className="flex items-center justify-between gap-2">
                              <Label>{t('nodeForm.k218')}</Label>
                              <RandomPathButton
                                onGenerate={() =>
                                  form.setValue('tcpHttpPath', generateTransportPath(), {
                                    shouldDirty: true,
                                    shouldTouch: true,
                                  })
                                }
                              />
                            </div>
                            <Input
                              placeholder="/"
                              className="font-mono"
                              autoCapitalize="off" autoCorrect="off" spellCheck={false} {...form.register('tcpHttpPath')}
                            />
                          </div>
                          <div className="space-y-1.5">
                            <Label>{t('nodeForm.k219')}</Label>
                            <Select {...form.register('tcpHttpMethod')}>
                              <option value="GET">GET</option>
                              <option value="POST">POST</option>
                              <option value="HEAD">HEAD</option>
                            </Select>
                          </div>
                          <div className="space-y-1.5">
                            <Label>{t('nodeForm.k220')}</Label>
                            <Select {...form.register('tcpHttpVersion')}>
                              <option value="1.1">1.1</option>
                              <option value="1.0">1.0</option>
                            </Select>
                          </div>
                          <div className="space-y-1.5 sm:col-span-2">
                            <Label>{t('nodeForm.k221')}</Label>
                            <Textarea
                              rows={2}
                              className="font-mono text-xs"
                              placeholder="User-Agent: Mozilla/5.0"
                              {...form.register('tcpHttpExtraHeadersText')}
                            />
                            <p className="text-[11px] text-secondary">{t('nodeForm.k222')}</p>
                          </div>
                        </>
                      )}
                    </div>
                  </div>
                )}

                {/* One-click transport templates for the selected network. */}
                {templatesForNetwork.length > 0 && (
                  <div className="flex flex-wrap items-center gap-2 pt-1">
                    <span className="font-mono text-[12px] font-medium text-secondary">
                      {t('nodeForm.k203')}
                    </span>
                    {templatesForNetwork.map((tpl) => (
                      <button
                        key={tpl.id}
                        type="button"
                        onClick={() => requestApplyTemplate(tpl)}
                        className="cursor-pointer rounded-md border border-border bg-surface px-2.5 py-1 font-mono text-xs font-medium text-foreground transition-colors hover:border-brand hover:text-brand"
                      >
                        {t(tpl.labelKey)}
                      </button>
                    ))}
                    {network === 'xhttp' && (
                      <span className="font-mono text-[11px] text-secondary">
                        {t('nodeForm.k215')}
                      </span>
                    )}
                  </div>
                )}

                {network === 'xhttp' && (
                  <div className="grid grid-cols-1 gap-3 rounded-xl border border-border bg-subtle/25 p-4 sm:grid-cols-3">
                    <div className="space-y-1.5">
                      <Label>{t('nodeForm.k054')}</Label>
                      <Select {...form.register('xhttpMode')}>
                        <option value="auto">{t('nodeForm.k055')}</option>
                        <option value="packet-up">{t('nodeForm.k056')}</option>
                        <option value="stream-up">{t('nodeForm.k057')}</option>
                        <option value="stream-one">{t('nodeForm.k058')}</option>
                      </Select>
                    </div>
                    <div className="space-y-1.5 sm:col-span-2">
                      <Label>{t('nodeForm.k059')}</Label>
                      <Textarea
                        rows={3}
                        className="font-mono text-xs"
                        placeholder='{"noGRPCHeader":true,"xPaddingBytes":"100-1000","scMaxEachPostBytes":1000000}'
                        {...form.register('xhttpExtraText')}
                      />
                      <p className="text-[11px] text-secondary">
                        {t('nodeForm.k114')}
                      </p>
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* 4. Security Mode Selector for VMess / VLESS / Trojan */}
            {supportsTransport && (
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k060')}</Label>
                  <Select {...form.register('tlsMode')}>
                    {serverType !== 'trojan' && <option value={0}>{t('nodeForm.k061')}</option>}
                    <option value={1}>{t('nodeForm.k062')}</option>
                    {(serverType === 'vless' || serverType === 'trojan') && (
                      <option value={2}>{t('nodeForm.k063')}</option>
                    )}
                  </Select>
                </div>

                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k064')}</Label>
                  <Select {...form.register('utlsFingerprint')}>
                    <option value="chrome">{t('nodeForm.k065')}</option>
                    <option value="firefox">Firefox</option>
                    <option value="safari">Safari</option>
                    <option value="ios">iOS</option>
                    <option value="android">Android</option>
                    <option value="edge">Edge</option>
                    <option value="360">360</option>
                    <option value="qq">QQ</option>
                    <option value="random">Random</option>
                    <option value="randomized">Randomized</option>
                  </Select>
                </div>
              </div>
            )}

            {/* 5. Reality Keypair Generator & Settings */}
            {supportsReality && (
              <div className="space-y-4 rounded-xl border border-brand/30 bg-brand-soft/35 p-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <h4 className="text-xs font-semibold text-foreground">
                      {t('nodeForm.k113')}
                    </h4>
                    <p className="text-xs text-secondary">
                      {t('nodeForm.k112')}
                    </p>
                  </div>
                  <Button
                    type="button"
                    size="sm"
                    onClick={handleGenerateReality}
                  >
                    <KeyRound className="h-3.5 w-3.5" />
                    <span>{t('nodeForm.k066')}</span>
                  </Button>
                </div>

                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k067')}</Label>
                    <Input
                      placeholder="www.microsoft.com"
                      {...form.register('realityServerName')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k068')}</Label>
                    <Input
                      type="number"
                      className="tabular-nums"
                      {...form.register('realityServerPort')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label>{t('nodeForm.k069')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k070')}
                      {...form.register('realityPrivateKey')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k071')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k072')}
                      {...form.register('realityPublicKey')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>Short ID (Hex)</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k073')}
                      {...form.register('realityShortId')}
                    />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k074')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder="/"
                      {...form.register('realitySpiderX')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label>{t('nodeForm.k075')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k076')}
                      {...form.register('realityMldsa65Seed')}
                    />
                  </div>
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label>{t('nodeForm.k077')}</Label>
                    <Input
                      className="font-mono text-xs"
                      placeholder={t('nodeForm.k078')}
                      {...form.register('realityMldsa65Verify')}
                    />
                    <p className="text-[11px] text-secondary">
                      {t('nodeForm.k111')}
                    </p>
                  </div>
                  <div className="sm:col-span-2 pt-1">
                    <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                      <Switch
                        checked={form.watch('realitySupportX25519Mlkem768')}
                        onCheckedChange={(v) => form.setValue('realitySupportX25519Mlkem768', v)}
                      />
                      <span>
                        {t('nodeForm.k110')}
                      </span>
                    </label>
                  </div>
                </div>
              </div>
            )}

            {/* 6. Hysteria2 Bandwidth & Salamander Obfs */}
            {serverType === 'hysteria' && (
              <div className="space-y-4 rounded-xl border border-border bg-subtle/30 p-4">
                <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
                  <div className="min-w-0 space-y-1.5">
                    <Label>{t('nodeForm.k079')}</Label>
                    <Select {...form.register('hyVersion')}>
                      <option value={2}>Hysteria 2</option>
                      <option value={1}>Hysteria 1</option>
                    </Select>
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label>{t('nodeForm.k080')}</Label>
                    <Input type="number" {...form.register('hyUpMbps')} />
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label>{t('nodeForm.k081')}</Label>
                    <Input type="number" {...form.register('hyDownMbps')} />
                  </div>
                  <div className="min-w-0 space-y-1.5">
                    <Label>{t('nodeForm.k082')}</Label>
                    <Input type="number" {...form.register('hyHopInterval')} />
                  </div>
                </div>

                <div className="flex items-center justify-between border-t border-border pt-3">
                  <span className="text-xs font-medium text-foreground">
                    {t('nodeForm.k109')}
                  </span>
                  <Switch
                    checked={hyObfsOpen}
                    onCheckedChange={(v) => form.setValue('hyObfsOpen', v)}
                  />
                </div>

                {hyObfsOpen && (
                  <div className="flex items-end gap-2">
                    <div className="min-w-0 flex-1 space-y-1.5">
                      <Label>{t('nodeForm.k083')}</Label>
                      <Input
                        className="font-mono"
                        {...form.register('hyObfsPassword')}
                      />
                    </div>
                    <Button
                      type="button"
                      variant="outline"
                      onClick={() => form.setValue('hyObfsPassword', generateRandomHex(12))}
                    >
                      {t('nodeForm.k108')}
                    </Button>
                  </div>
                )}
              </div>
            )}

            {/* 7. TUIC Specific */}
            {serverType === 'tuic' && (
              <div className="grid grid-cols-1 gap-4 sm:grid-cols-3">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k084')}</Label>
                  <Select {...form.register('tuicVersion')}>
                    <option value={5}>TUIC v5</option>
                    <option value={4}>TUIC v4</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k085')}</Label>
                  <Select {...form.register('tuicCongestion')}>
                    <option value="bbr">BBR</option>
                    <option value="cubic">Cubic</option>
                    <option value="new_reno">New Reno</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k086')}</Label>
                  <Select {...form.register('tuicUdpRelayMode')}>
                    <option value="native">Native</option>
                    <option value="quic">QUIC</option>
                  </Select>
                </div>
              </div>
            )}

            {/* 8. AnyTLS Padding Scheme */}
            {serverType === 'anytls' && (
              <div className="space-y-1.5">
                <div className="flex items-center justify-between">
                  <Label>{t('nodeForm.k087')}</Label>
                  <button
                    type="button"
                    onClick={() => form.setValue('anytlsPaddingText', DEFAULT_ANYTLS_PADDING)}
                    className="text-xs font-medium text-brand hover:underline cursor-pointer"
                  >
                    {t('nodeForm.k107')}
                  </button>
                </div>
                <Textarea
                  rows={5}
                  className="font-mono text-xs"
                  {...form.register('anytlsPaddingText')}
                />
              </div>
            )}

            {/* 8a. SOCKS5 */}
            {serverType === 'socks' && (
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k181')}</Label>
                  <Select {...form.register('socksVersion')}>
                    <option value={5}>SOCKS5</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k051')}</Label>
                  <Select {...form.register('network')}>
                    <option value="tcp">TCP</option>
                    <option value="ws">WebSocket</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k060')}</Label>
                  <Select
                    value={String(tlsMode)}
                    onChange={(e) => form.setValue('tlsMode', Number(e.target.value))}
                  >
                    <option value={0}>{t('nodeForm.k061')}</option>
                    <option value={1}>{t('nodeForm.k062')}</option>
                  </Select>
                </div>
              </div>
            )}

            {/* 8b. HTTP */}
            {serverType === 'http' && (
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k060')}</Label>
                  <Select
                    value={String(tlsMode)}
                    onChange={(e) => form.setValue('tlsMode', Number(e.target.value))}
                  >
                    <option value={0}>{t('nodeForm.k061')}</option>
                    <option value={1}>{t('nodeForm.k062')}</option>
                  </Select>
                </div>
              </div>
            )}

            {/* 8c. Mieru */}
            {serverType === 'mieru' && (
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k188')}</Label>
                  <Select {...form.register('mieruTransport')}>
                    <option value="TCP">TCP</option>
                    <option value="UDP">UDP</option>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k179')}</Label>
                  <Input placeholder="80,443" {...form.register('mieruTrafficPattern')} />
                  <p className="text-[11px] text-secondary">{t('nodeForm.k180')}</p>
                </div>
              </div>
            )}

            {/* 9. Standard TLS + Optional ECH Generator */}
            {supportsStandardTls && (
              <div className="space-y-4 rounded-xl border border-border bg-subtle/25 p-4">
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label>TLS SNI (server_name)</Label>
                    <Input placeholder="node.example.com" {...form.register('tlsServerName')} />
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k088')}</Label>
                    <Input placeholder="h2,http/1.1" {...form.register('tlsAlpnText')} />
                  </div>
                </div>

                <div className="flex flex-wrap items-center justify-between gap-4">
                  <label className="inline-flex items-center gap-2 text-xs text-foreground cursor-pointer">
                    <Switch
                      checked={form.watch('tlsAllowInsecure')}
                      onCheckedChange={(v) => form.setValue('tlsAllowInsecure', v)}
                    />
                    <span>{t('nodeForm.k089')}</span>
                  </label>

                  {serverType !== 'tuic' && serverType !== 'anytls' && (
                    <div className="flex items-center gap-2">
                      <Switch
                        checked={echEnabled}
                        onCheckedChange={(v) => form.setValue('echEnabled', v)}
                      />
                      <span className="text-xs font-medium">{t('nodeForm.k090')}</span>
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={echMutation.isPending}
                        onClick={() => {
                          const domain = resolveEchPublicName();
                          if (!domain) {
                            toast.error(t('nodeForm.k123'));
                            return;
                          }
                          echMutation.mutate(domain);
                        }}
                      >
                        <Sparkles className="h-3.5 w-3.5 text-brand" />
                        <span>{t('nodeForm.k091')}</span>
                      </Button>
                    </div>
                  )}
                </div>

                <div className="space-y-1.5">
                  <Label>{t('nodeForm.k121')}</Label>
                  <Input
                    className="font-mono text-xs"
                    placeholder="cdn.example.com"
                    {...form.register('echPublicName')}
                  />
                  <p className="text-[11px] text-secondary">{t('nodeForm.k122')}</p>
                </div>

                {echEnabled && (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2 pt-1">
                    <div className="space-y-1.5">
                      <Label>ECH Configs (PEM)</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        {...form.register('echConfig')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>ECH Private Key (PEM)</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        {...form.register('echKey')}
                      />
                    </div>
                  </div>
                )}
              </div>
            )}

            {/* 10. Xray v26 Finalmask & Advanced Protocol Settings */}
            <div className="space-y-4 rounded-xl border border-border bg-subtle/20 p-4">
              <div>
                <h4 className="text-xs font-semibold text-foreground">
                  {t('nodeForm.k106')}
                </h4>
                <p className="text-xs text-secondary">
                  {t('nodeForm.k105')} <code className="font-mono">finalmask</code>{t('nodeForm.k104')}
                </p>
              </div>
              <div className="space-y-1.5">
                <Label>{t('nodeForm.k092')}</Label>
                <Textarea
                  rows={3}
                  className="font-mono text-xs"
                  placeholder='{"tcp":[{"type":"fragment","settings":{"packets":"tlshello","length":"10-20","interval":"10-20"}}]}'
                  {...form.register('finalmaskText')}
                />
                <p className="text-[11px] text-secondary">
                  {t('nodeForm.k103')} <code className="font-mono">finalmask</code> {t('nodeForm.k102')}
                </p>
              </div>
              <div className="flex flex-wrap items-center justify-between gap-3">
                <p className="text-xs text-secondary">{t('nodeForm.k193')}</p>
                <Button type="button" variant="outline" size="sm" onClick={() => setAdvancedOpen(true)}>
                  {t('nodeForm.k131')}
                </Button>
              </div>
            </div>
          </FormSection>

          {/* Footer Switches & Submit */}
          <div className="sticky bottom-0 z-10 -mx-6 flex flex-wrap items-center justify-between gap-4 border-t border-border xb-glass px-6 py-4">
            <div className="flex flex-wrap items-center gap-x-6 gap-y-2">
              <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                <Switch
                  checked={form.watch('show')}
                  onCheckedChange={(v) => form.setValue('show', v)}
                />
                <span>{t('nodeForm.k095')}</span>
              </label>

              <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                <Switch
                  checked={form.watch('enabled')}
                  onCheckedChange={(v) => form.setValue('enabled', v)}
                />
                <span>{t('nodeForm.k096')}</span>
              </label>
            </div>

            <div className="flex items-center gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>
                {t('users.k091')}
              </Button>
              <Button type="submit" disabled={saveMutation.isPending}>
                {saveMutation.isPending ? t('nodeForm.k097') : t('nodeForm.k098')}
              </Button>
            </div>
          </div>
        </form>

        {/* Advanced protocol settings dialog (original "高级协议配置"). */}
        <Dialog open={advancedOpen} onOpenChange={setAdvancedOpen}>
          <DialogContent className="max-w-2xl" disableOverlayDismiss>
            <DialogHeader>
              <DialogTitle>{t('nodeForm.k132')}</DialogTitle>
              <DialogDescription>{t('nodeForm.k192')}</DialogDescription>
            </DialogHeader>
            <Tabs value={advancedTab} onValueChange={setAdvancedTab} className="space-y-4">
              <TabsList>
                <TabsTrigger value="tls">{t('nodeForm.k136')}</TabsTrigger>
                <TabsTrigger value="multiplex">{t('nodeForm.k133')}</TabsTrigger>
                <TabsTrigger value="outbounds">{t('nodeForm.k134')}</TabsTrigger>
                <TabsTrigger value="routes">{t('nodeForm.k135')}</TabsTrigger>
              </TabsList>

              <TabsContent value="tls" className="space-y-3">
                <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k137')}</Label>
                    <Select {...form.register('certMode')}>
                      <option value="none">{t('nodeForm.k138')}</option>
                      <option value="http">{t('nodeForm.k140')}</option>
                      <option value="dns">{t('nodeForm.k141')}</option>
                      <option value="self">{t('nodeForm.k139')}</option>
                      <option value="file">{t('nodeForm.k194')}</option>
                      <option value="content">{t('nodeForm.k142')}</option>
                    </Select>
                  </div>
                  <div className="space-y-1.5">
                    <Label>{t('nodeForm.k143')}</Label>
                    <Input placeholder="node.example.com" {...form.register('certDomain')} />
                  </div>
                  {(certMode === 'http' || certMode === 'dns') && (
                    <>
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k144')}</Label>
                        <Input placeholder="admin@example.com" {...form.register('certEmail')} />
                      </div>
                      {certMode === 'http' && (
                        <div className="space-y-1.5">
                          <Label>{t('nodeForm.k145')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            {...form.register('certHttpPort')}
                          />
                        </div>
                      )}
                    </>
                  )}
                  {certMode === 'dns' && (
                    <>
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k146')}</Label>
                        <Select {...form.register('certDnsProvider')}>
                          {DNS_PROVIDERS.map((p) => (
                            <option key={p} value={p}>
                              {p}
                            </option>
                          ))}
                        </Select>
                      </div>
                      <div className="space-y-1.5">
                        <div className="flex items-center justify-between">
                          <Label>{t('nodeForm.k147')}</Label>
                          <button
                            type="button"
                            aria-label={
                              certDnsEnvVisible
                                ? t('nodeForm.k199')
                                : t('nodeForm.k198')
                            }
                            title={
                              certDnsEnvVisible
                                ? t('nodeForm.k199')
                                : t('nodeForm.k198')
                            }
                            className="text-secondary transition-colors hover:text-foreground"
                            onClick={() =>
                              setCertDnsEnvVisible((visible) => !visible)
                            }
                          >
                            {certDnsEnvVisible ? (
                              <EyeOff className="h-4 w-4" />
                            ) : (
                              <Eye className="h-4 w-4" />
                            )}
                          </button>
                        </div>
                        <Textarea
                          rows={2}
                          className="font-mono text-xs"
                          style={
                            !certDnsEnvVisible && certDnsEnvHasValue
                              ? ({
                                  WebkitTextSecurity: 'disc',
                                } as React.CSSProperties)
                              : undefined
                          }
                          placeholder={
                            DNS_PROVIDER_ENV_VARS[certDnsProvider] ?? 'KEY=VALUE'
                          }
                          {...form.register('certDnsEnv', {
                            onChange: (e: React.ChangeEvent<HTMLTextAreaElement>) =>
                              updateCertDnsEnvHasValue(Boolean(e.target.value)),
                          })}
                        />
                      </div>
                    </>
                  )}
                  {certMode === 'file' && (
                    <>
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k195')}</Label>
                        <Input
                          placeholder="/etc/ssl/certs/node.crt"
                          className="font-mono text-xs"
                          {...form.register('certFilePath')}
                        />
                      </div>
                      <div className="space-y-1.5">
                        <Label>{t('nodeForm.k196')}</Label>
                        <Input
                          placeholder="/etc/ssl/private/node.key"
                          className="font-mono text-xs"
                          {...form.register('certKeyPath')}
                        />
                      </div>
                    </>
                  )}
                </div>
                {certMode === 'content' ? (
                  <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                    <div className="space-y-1.5">
                      <Label>{t('nodeForm.k149')}</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        placeholder="-----BEGIN CERTIFICATE-----"
                        {...form.register('certContent')}
                      />
                    </div>
                    <div className="space-y-1.5">
                      <Label>{t('nodeForm.k150')}</Label>
                      <Textarea
                        rows={4}
                        className="font-mono text-xs"
                        placeholder="-----BEGIN PRIVATE KEY-----"
                        {...form.register('certKeyContent')}
                      />
                    </div>
                  </div>
                ) : null}
                <p className="text-[11px] text-secondary">
                  {certMode === 'self'
                    ? t('nodeForm.k151')
                    : certMode === 'http'
                      ? t('nodeForm.k152')
                      : certMode === 'dns'
                        ? t('nodeForm.k153')
                        : certMode === 'file'
                          ? t('nodeForm.k197')
                          : certMode === 'content'
                            ? t('nodeForm.k154')
                            : t('nodeForm.k155')}
                </p>
              </TabsContent>

              <TabsContent value="multiplex" className="space-y-3">
                {supportsMultiplex ? (
                  <>
                    <div className="flex items-center justify-between gap-3">
                      <div>
                        <h4 className="text-sm font-semibold">{t('nodeForm.k133')}</h4>
                        <p className="text-xs text-secondary">{t('nodeForm.k156')}</p>
                      </div>
                      <Switch
                        checked={muxEnabled}
                        onCheckedChange={(v) => form.setValue('muxEnabled', v)}
                      />
                    </div>
                    {muxEnabled ? (
                      <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                        <div className="space-y-1.5">
                          <Label>{t('nodeForm.k157')}</Label>
                          <Select {...form.register('muxProtocol')}>
                            <option value="yamux">yamux</option>
                            <option value="smux">smux</option>
                            <option value="h2mux">h2mux</option>
                          </Select>
                        </div>
                        <div className="space-y-1.5">
                          <Label>{t('nodeForm.k158')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            {...form.register('muxMaxConnections')}
                          />
                        </div>
                        <div className="space-y-1.5">
                          <Label>{t('nodeForm.k186')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            {...form.register('muxMinStreams')}
                          />
                        </div>
                        <div className="space-y-1.5">
                          <Label>{t('nodeForm.k187')}</Label>
                          <Input
                            type="number"
                            className="tabular-nums"
                            {...form.register('muxMaxStreams')}
                          />
                        </div>
                        <label className="inline-flex items-center gap-2 text-xs font-medium text-foreground cursor-pointer">
                          <Switch
                            checked={form.watch('muxPadding')}
                            onCheckedChange={(v) => form.setValue('muxPadding', v)}
                          />
                          <span>{t('nodeForm.k159')}</span>
                        </label>
                      </div>
                    ) : null}
                    <div className="space-y-3 rounded-lg border border-border bg-subtle/25 p-3">
                      <div className="flex items-center justify-between gap-3">
                        <div>
                          <h4 className="text-sm font-semibold">{t('nodeForm.k160')}</h4>
                          <p className="text-xs text-secondary">{t('nodeForm.k163')}</p>
                        </div>
                        <Switch
                          checked={brutalEnabled}
                          onCheckedChange={(v) => form.setValue('brutalEnabled', v)}
                        />
                      </div>
                      {brutalEnabled ? (
                        <div className="grid grid-cols-2 gap-3">
                          <div className="min-w-0 space-y-1.5">
                            <Label>{t('nodeForm.k161')}</Label>
                            <Input
                              type="number"
                              className="tabular-nums"
                              {...form.register('brutalUpMbps')}
                            />
                          </div>
                          <div className="min-w-0 space-y-1.5">
                            <Label>{t('nodeForm.k162')}</Label>
                            <Input
                              type="number"
                              className="tabular-nums"
                              {...form.register('brutalDownMbps')}
                            />
                          </div>
                        </div>
                      ) : null}
                    </div>
                  </>
                ) : (
                  <p className="text-sm text-secondary">{t('nodeForm.k164')}</p>
                )}
              </TabsContent>

              <TabsContent value="outbounds" className="space-y-1.5">
                <Label>{t('nodeForm.k093')}</Label>
                <Textarea
                  rows={10}
                  className="font-mono text-xs"
                  placeholder='[{"tag":"direct","protocol":"freedom"}]'
                  {...form.register('customOutboundsText')}
                />
                <p className="text-[11px] text-secondary">{t('nodeForm.k189')}</p>
              </TabsContent>

              <TabsContent value="routes" className="space-y-1.5">
                <Label>{t('nodeForm.k094')}</Label>
                <Textarea
                  rows={10}
                  className="font-mono text-xs"
                  placeholder='[{"type":"field","domain":["geosite:cn"],"outboundTag":"direct"}]'
                  {...form.register('customRoutesText')}
                />
                <p className="text-[11px] text-secondary">{t('nodeForm.k190')}</p>
              </TabsContent>
            </Tabs>
            <div className="flex justify-end gap-2">
              <Button type="button" onClick={() => setAdvancedOpen(false)}>
                {t('nodeForm.k191')}
              </Button>
            </div>
          </DialogContent>
        </Dialog>

        {/* Overwrite confirmation for transport template application */}
        <Dialog open={templateConfirm !== null} onOpenChange={(open) => !open && setTemplateConfirm(null)}>
          <DialogContent>
            <DialogHeader>
              <DialogTitle>{t('nodeForm.k212')}</DialogTitle>
              <DialogDescription>{t('nodeForm.k213')}</DialogDescription>
            </DialogHeader>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setTemplateConfirm(null)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                onClick={() => {
                  if (templateConfirm) applyTransportTemplate(templateConfirm);
                  setTemplateConfirm(null);
                }}
              >
                {t('settings.k108')}
              </Button>
            </div>
          </DialogContent>
        </Dialog>

        {/* Overwrite confirmation for vlessenc regeneration */}
        <Dialog open={vlessencConfirmOpen} onOpenChange={setVlessencConfirmOpen}>
          <DialogContent>
            <DialogHeader>
              <DialogTitle>{t('nodeForm.k124')}</DialogTitle>
              <DialogDescription>{t('nodeForm.k128')}</DialogDescription>
            </DialogHeader>
            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setVlessencConfirmOpen(false)}>
                {t('users.k091')}
              </Button>
              <Button
                type="button"
                disabled={vlessencMutation.isPending}
                onClick={() => {
                  setVlessencConfirmOpen(false);
                  vlessencMutation.mutate(vlessencPendingAuth);
                }}
              >
                {t('settings.k108')}
              </Button>
            </div>
          </DialogContent>
        </Dialog>
      </DrawerContent>
    </Dialog>
  );
}
